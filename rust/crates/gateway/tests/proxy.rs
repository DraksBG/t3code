//! The gateway must be invisible: frames and HTTP requests reach a fake
//! upstream exactly as the client sent them, and native methods answer in the
//! Effect RPC shapes without the upstream ever seeing them.

use async_trait::async_trait;
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use gateway::{ForceNode, Gateway, GatewayConfig, NativeMethod, Registry, ResponseSink};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{Request as HsRequest, Response as HsResponse};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

struct Echo;
#[async_trait]
impl NativeMethod for Echo {
    async fn call(&self, request: wire::Request, sink: ResponseSink) {
        sink.succeed(&json!({ "echo": request.payload })).await;
    }
}

struct Count;
#[async_trait]
impl NativeMethod for Count {
    async fn call(&self, _request: wire::Request, sink: ResponseSink) {
        for i in 0..3 {
            sink.chunk(&[json!(i)]).await;
        }
        sink.succeed(&Value::Null).await;
    }
}

struct Forever;
#[async_trait]
impl NativeMethod for Forever {
    async fn call(&self, _request: wire::Request, sink: ResponseSink) {
        sink.chunk(&[json!("first")]).await;
        std::future::pending::<()>().await;
    }
}

struct Upstream {
    addr: SocketAddr,
    frames: mpsc::UnboundedReceiver<String>,
    handshakes: mpsc::UnboundedReceiver<(String, Option<String>)>,
}

/// Fake Node server: records every text frame and replies `upstream:<frame>`.
async fn fake_upstream() -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (frames_tx, frames) = mpsc::unbounded_channel();
    let (hs_tx, handshakes) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let frames_tx = frames_tx.clone();
            let hs_tx = hs_tx.clone();
            tokio::spawn(async move {
                let callback = |req: &HsRequest, mut resp: HsResponse| {
                    let protocol = req.headers().get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).map(str::to_owned);
                    hs_tx.send((req.uri().to_string(), protocol.clone())).unwrap();
                    if let Some(p) = protocol {
                        let first = p.split(',').next().unwrap().trim().to_owned();
                        resp.headers_mut().insert("sec-websocket-protocol", HeaderValue::from_str(&first).unwrap());
                    }
                    Ok(resp)
                };
                let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback).await.unwrap();
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(t) = msg {
                        frames_tx.send(t.to_string()).unwrap();
                        ws.send(Message::Text(format!("upstream:{t}").into())).await.unwrap();
                    }
                }
            });
        }
    });
    Upstream { addr, frames, handshakes }
}

async fn start_gateway(upstream: SocketAddr, force_node: ForceNode, registry: Registry) -> SocketAddr {
    let config = GatewayConfig { upstream: format!("http://{upstream}").parse().unwrap(), force_node };
    let app = Gateway::new(config, registry).unwrap().router();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn registry() -> Registry {
    Registry::new().register("test.echo", Echo).register("test.count", Count).register("test.forever", Forever)
}

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(gateway: SocketAddr) -> Client {
    let mut req = format!("ws://{gateway}/ws?token=abc").into_client_request().unwrap();
    req.headers_mut().insert("sec-websocket-protocol", HeaderValue::from_static("t3, other"));
    let (ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(resp.headers().get("sec-websocket-protocol").unwrap(), "t3");
    ws
}

async fn next_text(ws: &mut Client) -> String {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("timed out").unwrap().unwrap() {
            Message::Text(t) => return t.to_string(),
            _ => continue,
        }
    }
}

async fn recv<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out").unwrap()
}

#[tokio::test]
async fn unrouted_frames_pass_through_byte_for_byte() {
    let mut up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    let (uri, protocol) = recv(&mut up.handshakes).await;
    assert_eq!(uri, "/ws?token=abc");
    assert_eq!(protocol.as_deref(), Some("t3, other"));

    // Odd spacing and float formatting must survive untouched.
    let frame = r#"{"_tag":"Request", "id":"1","tag":"server.getConfig","payload":{"n":1.50},"headers":[]}"#;
    ws.send(Message::Text(frame.into())).await.unwrap();
    assert_eq!(recv(&mut up.frames).await, frame);
    assert_eq!(next_text(&mut ws).await, format!("upstream:{frame}"));

    ws.send(Message::Text("not json".into())).await.unwrap();
    assert_eq!(recv(&mut up.frames).await, "not json");
}

#[tokio::test]
async fn native_requests_never_reach_upstream() {
    let mut up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text(r#"{"_tag":"Request","id":"5","tag":"test.echo","payload":{"a":1},"headers":[]}"#.into())).await.unwrap();
    let reply: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(reply, json!({"_tag":"Exit","requestId":"5","exit":{"_tag":"Success","value":{"echo":{"a":1}}}}));
    assert!(up.frames.try_recv().is_err());
}

#[tokio::test]
async fn mixed_frames_are_split() {
    let mut up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    let frame = r#"[{"_tag":"Ping"},{"_tag":"Request","id":"2","tag":"test.echo","payload":null,"headers":[]},{"_tag":"Ack","requestId":"99"}]"#;
    ws.send(Message::Text(frame.into())).await.unwrap();
    assert_eq!(recv(&mut up.frames).await, r#"[{"_tag":"Ping"},{"_tag":"Ack","requestId":"99"}]"#);
    let mut saw_native = false;
    for _ in 0..2 {
        let text = next_text(&mut ws).await;
        if !text.starts_with("upstream:") {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["requestId"], "2");
            saw_native = true;
        }
    }
    assert!(saw_native);
}

#[tokio::test]
async fn streams_wait_for_ack() {
    let up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text(r#"{"_tag":"Request","id":"7","tag":"test.count","payload":null,"headers":[]}"#.into())).await.unwrap();
    for i in 0..3 {
        let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(v, json!({"_tag":"Chunk","requestId":"7","values":[i]}));
        // No second chunk may arrive before this chunk is acknowledged.
        assert!(tokio::time::timeout(Duration::from_millis(100), ws.next()).await.is_err());
        ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"7"}"#.into())).await.unwrap();
    }
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v["exit"]["_tag"], "Success");
}

#[tokio::test]
async fn interrupt_stops_a_native_stream() {
    let mut up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text(r#"{"_tag":"Request","id":"8","tag":"test.forever","payload":null,"headers":[]}"#.into())).await.unwrap();
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v["_tag"], "Chunk");
    ws.send(Message::Text(r#"{"_tag":"Interrupt","requestId":"8","interruptors":[]}"#.into())).await.unwrap();
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v["exit"]["cause"][0]["_tag"], "Interrupt");
    assert!(up.frames.try_recv().is_err());
}

#[tokio::test]
async fn force_node_routes_native_methods_upstream() {
    let mut up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::parse("test.echo"), registry()).await;
    let mut ws = connect(gw).await;
    let frame = r#"{"_tag":"Request","id":"3","tag":"test.echo","payload":null,"headers":[]}"#;
    ws.send(Message::Text(frame.into())).await.unwrap();
    assert_eq!(recv(&mut up.frames).await, frame);
}

#[tokio::test]
async fn http_requests_are_forwarded() {
    let app = axum::Router::new()
        .route("/api/info", get(|headers: axum::http::HeaderMap| async move {
            let auth = headers.get("authorization").map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
            ([("x-upstream", "yes")], format!("auth={auth}"))
        }))
        .route("/api/echo", post(|body: String| async move { body }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let gw = start_gateway(upstream, ForceNode::None, Registry::new()).await;

    let (status, headers, body) = http_request(gw, "GET", "/api/info?x=1", Some("Bearer t"), "").await;
    assert_eq!(status, 200);
    assert!(headers.contains("x-upstream: yes"));
    assert_eq!(body, "auth=Bearer t");
    let (status, _, body) = http_request(gw, "POST", "/api/echo", None, "hello").await;
    assert_eq!(status, 200);
    assert_eq!(body, "hello");
}

#[tokio::test]
async fn unreachable_upstream_is_a_502() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let gw = start_gateway(closed, ForceNode::None, Registry::new()).await;
    let (status, _, _) = http_request(gw, "GET", "/", None, "").await;
    assert_eq!(status, 502);
}

async fn http_request(addr: SocketAddr, method: &str, path: &str, auth: Option<&str>, body: &str) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let auth = auth.map(|a| format!("authorization: {a}\r\n")).unwrap_or_default();
    let req = format!("{method} {path} HTTP/1.1\r\nhost: {addr}\r\n{auth}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    let (head, body) = buf.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, head.to_ascii_lowercase(), body.to_owned())
}
