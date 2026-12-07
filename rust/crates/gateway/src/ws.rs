use crate::native::{AckWindow, Reply, ResponseSink};
use crate::Gateway;
use axum::extract::ws::{CloseFrame as AxumClose, Message as AxumMessage, WebSocket};
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as UpClose;
use tokio_tungstenite::tungstenite::Message as UpMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use wire::{RawValue, RequestId};

pub type Upstream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 1011: the server hit an unexpected condition (upstream vanished).
const CLOSE_UPSTREAM_GONE: u16 = 1011;

struct InFlight {
    abort: AbortHandle,
    window: Arc<AckWindow>,
}

enum Outbound {
    Upstream(AxumMessage),
    Native(String),
}

/// Writes to the client. Native frames never land between the parts of a
/// split upstream frame: the client joins parts until a frame without the
/// part prefix arrives, so an injected frame would corrupt both messages.
async fn write_client(mut tx: futures_util::stream::SplitSink<WebSocket, AxumMessage>, mut rx: mpsc::Receiver<Outbound>) {
    let mut in_split = false;
    let mut held: VecDeque<String> = VecDeque::new();
    while let Some(out) = rx.recv().await {
        let mut batch = Vec::new();
        match out {
            Outbound::Upstream(msg) => {
                if let AxumMessage::Text(t) = &msg {
                    in_split = t.as_str().starts_with(wire::FRAME_PART_PREFIX);
                }
                batch.push(msg);
                if !in_split {
                    batch.extend(held.drain(..).map(|f| AxumMessage::Text(f.into())));
                }
            }
            Outbound::Native(frame) if in_split => held.push_back(frame),
            Outbound::Native(frame) => batch.push(AxumMessage::Text(frame.into())),
        }
        for msg in batch {
            let closing = matches!(msg, AxumMessage::Close(_));
            if tx.send(msg).await.is_err() || closing {
                return;
            }
        }
    }
}

/// Pumps one client connection. Frames go to the Node server unchanged unless
/// they carry a request for a native method (or an Ack/Interrupt for one).
pub async fn pump(gateway: Gateway, client: WebSocket, upstream: Upstream, ack_window: usize) {
    let (client_tx, mut client_rx) = client.split();
    let (mut up_tx, mut up_rx) = upstream.split();
    let (out_tx, out_rx) = mpsc::channel::<Outbound>(256);
    let (native_tx, mut native_rx) = mpsc::channel::<String>(256);
    let writer = tokio::spawn(write_client(client_tx, out_rx));

    let relay = out_tx.clone();
    let native_relay = tokio::spawn(async move {
        while let Some(frame) = native_rx.recv().await {
            if relay.send(Outbound::Native(frame)).await.is_err() {
                break;
            }
        }
    });

    let relay = out_tx.clone();
    let mut upstream_reader = tokio::spawn(async move {
        while let Some(Ok(msg)) = up_rx.next().await {
            let forwarded = match msg {
                UpMessage::Text(t) => AxumMessage::Text(t.as_str().into()),
                UpMessage::Binary(b) => AxumMessage::Binary(b),
                UpMessage::Close(frame) => {
                    let close = frame.map(|f| AxumClose { code: f.code.into(), reason: f.reason.as_str().into() });
                    let _ = relay.send(Outbound::Upstream(AxumMessage::Close(close))).await;
                    return true;
                }
                UpMessage::Ping(_) | UpMessage::Pong(_) | UpMessage::Frame(_) => continue,
            };
            if relay.send(Outbound::Upstream(forwarded)).await.is_err() {
                return true;
            }
        }
        false
    });

    let mut in_flight: HashMap<RequestId, InFlight> = HashMap::new();
    loop {
        tokio::select! {
            closed_cleanly = &mut upstream_reader => {
                if !matches!(closed_cleanly, Ok(true)) {
                    let close = AxumClose { code: CLOSE_UPSTREAM_GONE, reason: "upstream server closed".into() };
                    let _ = out_tx.send(Outbound::Upstream(AxumMessage::Close(Some(close)))).await;
                }
                break;
            }
            next = client_rx.next() => {
                let Some(Ok(msg)) = next else { break };
                in_flight.retain(|_, f| !f.abort.is_finished());
                let forward = match msg {
                    AxumMessage::Text(text) => route_text(&gateway, text.as_str(), &native_tx, &mut in_flight, ack_window)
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

fn send_native(native_tx: &mpsc::Sender<String>, frame: String) {
    let tx = native_tx.clone();
    // Never dropped, never blocking the read loop.
    tokio::spawn(async move {
        let _ = tx.send(frame).await;
    });
}

/// Returns the text to forward upstream, or `None` when every message in the
/// frame was handled natively. Unchanged frames are forwarded byte-for-byte.
fn route_text(
    gateway: &Gateway,
    text: &str,
    native_tx: &mpsc::Sender<String>,
    in_flight: &mut HashMap<RequestId, InFlight>,
    ack_window: usize,
) -> Option<String> {
    if gateway.inner.registry.is_empty() {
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
                        let id = request.id.clone();
                        if let Some(previous) = in_flight.remove(&id) {
                            previous.abort.abort();
                        }
                        // Effect: notifications get no reply at all; a discarded request
                        // gets one Exit.void once its handler starts, then nothing.
                        let reply = if request.is_notification {
                            Reply::None
                        } else if request.discard {
                            send_native(native_tx, wire::exit_void(&id));
                            Reply::None
                        } else {
                            Reply::All
                        };
                        let window = Arc::new(AckWindow::new(&request.tag, ack_window));
                        let sink = ResponseSink::new(id.clone(), reply, native_tx.clone(), window.clone());
                        let task = tokio::spawn(async move { method.call(request, sink).await });
                        in_flight.insert(id, InFlight { abort: task.abort_handle(), window });
                    }
                    _ => forward.push(&message.raw),
                }
            }
            "Ack" | "Interrupt" => match peek.request().filter(|id| in_flight.contains_key(*id)).cloned() {
                Some(id) => {
                    handled = true;
                    if peek.kind == "Ack" {
                        in_flight[&id].window.on_ack();
                    } else if let Some(flight) = in_flight.remove(&id) {
                        flight.abort.abort();
                        send_native(native_tx, wire::exit_interrupt(&id));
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
