use crate::native::ResponseSink;
use crate::Gateway;
use axum::extract::ws::{CloseFrame as AxumClose, Message as AxumMessage, WebSocket};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as UpClose;
use tokio_tungstenite::tungstenite::Message as UpMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use wire::{RequestId, RawValue};

pub type Upstream = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct InFlight {
    abort: AbortHandle,
    ack: Arc<Notify>,
}

/// Pumps one client connection. Frames go to the Node server unchanged unless
/// they carry a request for a native method (or an Ack/Interrupt for one).
pub async fn pump(gateway: Gateway, client: WebSocket, upstream: Upstream) {
    let (mut client_tx, mut client_rx) = client.split();
    let (mut up_tx, mut up_rx) = upstream.split();
    let (out_tx, mut out_rx) = mpsc::channel::<AxumMessage>(256);
    let (native_tx, mut native_rx) = mpsc::channel::<String>(256);

    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let closing = matches!(msg, AxumMessage::Close(_));
            if client_tx.send(msg).await.is_err() || closing {
                break;
            }
        }
    });

    let to_client = out_tx.clone();
    let native_relay = tokio::spawn(async move {
        while let Some(frame) = native_rx.recv().await {
            if to_client.send(AxumMessage::Text(frame.into())).await.is_err() {
                break;
            }
        }
    });

    let to_client = out_tx.clone();
    let upstream_reader = tokio::spawn(async move {
        while let Some(Ok(msg)) = up_rx.next().await {
            let forwarded = match msg {
                UpMessage::Text(t) => AxumMessage::Text(t.as_str().into()),
                UpMessage::Binary(b) => AxumMessage::Binary(b),
                UpMessage::Close(frame) => {
                    let _ = to_client
                        .send(AxumMessage::Close(frame.map(|f| AxumClose { code: f.code.into(), reason: f.reason.as_str().into() })))
                        .await;
                    break;
                }
                UpMessage::Ping(_) | UpMessage::Pong(_) | UpMessage::Frame(_) => continue,
            };
            if to_client.send(forwarded).await.is_err() {
                break;
            }
        }
    });

    let mut in_flight: HashMap<RequestId, InFlight> = HashMap::new();
    while let Some(Ok(msg)) = client_rx.next().await {
        in_flight.retain(|_, f| !f.abort.is_finished());
        let forward = match msg {
            AxumMessage::Text(text) => route_text(&gateway, text.as_str(), &native_tx, &mut in_flight)
                .map(|t| UpMessage::Text(t.into())),
            AxumMessage::Binary(b) => Some(UpMessage::Binary(b)),
            AxumMessage::Close(frame) => {
                let _ = up_tx
                    .send(UpMessage::Close(frame.map(|f| UpClose { code: CloseCode::from(f.code), reason: f.reason.as_str().into() })))
                    .await;
                break;
            }
            AxumMessage::Ping(_) | AxumMessage::Pong(_) => None,
        };
        if let Some(m) = forward {
            if up_tx.send(m).await.is_err() {
                break;
            }
        }
    }

    for (_, f) in in_flight.drain() {
        f.abort.abort();
    }
    upstream_reader.abort();
    native_relay.abort();
    drop(out_tx);
    let _ = writer.await;
}

/// Returns the text to forward upstream, or `None` when every message in the
/// frame was handled natively. Unchanged frames are forwarded byte-for-byte.
fn route_text(
    gateway: &Gateway,
    text: &str,
    native_tx: &mpsc::Sender<String>,
    in_flight: &mut HashMap<RequestId, InFlight>,
) -> Option<String> {
    if gateway.inner.registry.tags().next().is_none() {
        return Some(text.to_owned());
    }
    let Ok(frame) = wire::decode_frame(text) else {
        return Some(text.to_owned());
    };
    let mut forward: Vec<&RawValue> = Vec::with_capacity(frame.messages.len());
    let mut handled = false;
    for message in &frame.messages {
        let peek = &message.peek;
        match peek.kind.as_str() {
            "Request" => {
                let native = peek
                    .tag
                    .as_deref()
                    .filter(|tag| !gateway.inner.force_node.forces(tag))
                    .and_then(|tag| gateway.inner.registry.get(tag));
                match (native, serde_json::from_str::<wire::Request>(message.raw.get())) {
                    (Some(method), Ok(request)) => {
                        handled = true;
                        let ack = Arc::new(Notify::new());
                        let id = request.id.clone();
                        let sink = ResponseSink::new(id.clone(), request.discard, native_tx.clone(), ack.clone());
                        let task = tokio::spawn(async move { method.call(request, sink).await });
                        in_flight.insert(id, InFlight { abort: task.abort_handle(), ack });
                    }
                    _ => forward.push(&message.raw),
                }
            }
            "Ack" | "Interrupt" => match peek.request().and_then(|id| in_flight.get(id).map(|f| (id, f))) {
                Some((id, flight)) => {
                    handled = true;
                    if peek.kind == "Ack" {
                        flight.ack.notify_one();
                    } else {
                        flight.abort.abort();
                        let _ = native_tx.try_send(wire::exit_interrupt(id));
                        in_flight.remove(&id.clone());
                    }
                }
                None => forward.push(&message.raw),
            },
            _ => forward.push(&message.raw),
        }
    }
    if !handled {
        return Some(text.to_owned());
    }
    (!forward.is_empty()).then(|| wire::encode_frame(&forward, frame.was_array))
}
