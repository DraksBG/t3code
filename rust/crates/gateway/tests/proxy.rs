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
                        match t.as_str() {
                            // A frame split into parts, as upstream sends large frames.
                            "SPLIT" => {
                                ws.send(Message::Text("\u{1e}part-a".into())).await.unwrap();
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                ws.send(Message::Text("part-b".into())).await.unwrap();
                            }
                            // The server process dies without a close handshake.
                            "DIE" => return,
                            _ => ws.send(Message::Text(format!("upstream:{t}").into())).await.unwrap(),
                        }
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

struct Many;
#[async_trait]
impl NativeMethod for Many {
    async fn call(&self, _request: wire::Request, sink: ResponseSink) {
        for i in 0..12 {
            sink.chunk(&[json!(i)]).await;
        }
        sink.succeed_void().await;
    }
}

fn registry() -> Registry {
    Registry::new()
        .register("test.echo", Echo)
        .register("test.count", Count)
        .register("test.forever", Forever)
        .register("test.many", Many)
}

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(gateway: SocketAddr) -> Client {
    connect_query(gateway, "token=abc").await
}

async fn connect_query(gateway: SocketAddr, query: &str) -> Client {
    let mut req = format!("ws://{gateway}/ws?{query}").into_client_request().unwrap();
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


#[tokio::test]
async fn discard_gets_one_void_exit_and_nothing_else() {
    let up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text(r#"{"_tag":"Request","id":"4","tag":"test.echo","payload":1,"headers":[],"discard":true}"#.into())).await.unwrap();
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v, json!({"_tag":"Exit","requestId":"4","exit":{"_tag":"Success"}}));
    assert!(tokio::time::timeout(Duration::from_millis(200), ws.next()).await.is_err(), "no handler output after the ack");
}

static NOTIFIED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct CountCalls;
#[async_trait]
impl NativeMethod for CountCalls {
    async fn call(&self, _request: wire::Request, sink: ResponseSink) {
        NOTIFIED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        sink.succeed(&json!("would be a reply")).await;
    }
}

#[tokio::test]
async fn notifications_run_but_get_no_reply() {
    let up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, Registry::new().register("test.notify", CountCalls)).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text(r#"{"_tag":"Request","id":"6","tag":"test.notify","payload":1,"headers":[],"isNotification":true}"#.into())).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(200), ws.next()).await.is_err());
    assert_eq!(NOTIFIED.load(std::sync::atomic::Ordering::SeqCst), 1, "the handler must still run");
}

#[tokio::test]
async fn negotiated_ack_window_matches_upstream_output_window() {
    let up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect_query(gw, "token=abc&ackWindow=4&frameParts=1").await;
    ws.send(Message::Text(r#"{"_tag":"Request","id":"9","tag":"test.many","payload":null,"headers":[]}"#.into())).await.unwrap();
    // Eight chunks flow without any Ack (MAX_PENDING_CHUNKS), then the stream waits.
    for i in 0..8 {
        let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(v["values"][0], i);
    }
    assert!(tokio::time::timeout(Duration::from_millis(150), ws.next()).await.is_err(), "ninth chunk must wait");
    // One Ack retires a window of four.
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"9"}"#.into())).await.unwrap();
    for i in 8..12 {
        let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(v["values"][0], i);
    }
    // The window is full again; Effect waits for the last chunk's Ack before Exit.
    assert!(tokio::time::timeout(Duration::from_millis(150), ws.next()).await.is_err(), "Exit must wait for the Ack");
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"9"}"#.into())).await.unwrap();
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v, json!({"_tag":"Exit","requestId":"9","exit":{"_tag":"Success"}}));
}

#[tokio::test]
async fn native_frames_never_split_upstream_frame_parts() {
    let up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text("SPLIT".into())).await.unwrap();
    assert_eq!(next_text(&mut ws).await, "\u{1e}part-a");
    ws.send(Message::Text(r#"{"_tag":"Request","id":"1","tag":"test.echo","payload":null,"headers":[]}"#.into())).await.unwrap();
    assert_eq!(next_text(&mut ws).await, "part-b", "the native reply must wait for the last part");
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v["requestId"], "1");
}

#[tokio::test]
async fn upstream_dying_closes_the_client_with_1011() {
    let up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text("DIE".into())).await.unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(frame))) => return frame,
                Some(Ok(_)) => continue,
                _ => return None,
            }
        }
    })
    .await
    .expect("client must be closed promptly");
    assert_eq!(u16::from(msg.expect("close frame").code), 1011);
}

#[tokio::test]
async fn reused_request_id_is_ignored_like_effect() {
    let mut up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    let first = r#"{"_tag":"Request","id":"5","tag":"test.count","payload":null,"headers":[]}"#;
    ws.send(Message::Text(first.into())).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&next_text(&mut ws).await).unwrap()["values"][0], 0);
    // Same id while the first is still running: Effect ignores it (RpcServer.ts client.fibers check).
    ws.send(Message::Text(r#"{"_tag":"Request","id":"5","tag":"test.echo","payload":1,"headers":[]}"#.into())).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(150), ws.next()).await.is_err(), "the duplicate gets no reply");
    // The first stream carries on to its end.
    for i in 1..3 {
        ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"5"}"#.into())).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&next_text(&mut ws).await).unwrap()["values"][0], i);
    }
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"5"}"#.into())).await.unwrap();
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v["exit"]["_tag"], "Success");
    assert!(up.frames.try_recv().is_err());
}

#[tokio::test]
async fn interrupting_a_discarded_request_sends_nothing() {
    let up = fake_upstream().await;
    let gw = start_gateway(up.addr, ForceNode::None, registry()).await;
    let mut ws = connect(gw).await;
    ws.send(Message::Text(r#"{"_tag":"Request","id":"3","tag":"test.forever","payload":null,"headers":[],"discard":true}"#.into())).await.unwrap();
    let v: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(v["exit"], json!({"_tag":"Success"}));
    ws.send(Message::Text(r#"{"_tag":"Interrupt","requestId":"3","interruptors":[]}"#.into())).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(200), ws.next()).await.is_err(), "acknowledged requests get no interrupt Exit");
}

/// The window lists mirror upstream; fail loudly when upstream changes them.
#[test]
fn window_lists_match_upstream_sources() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
    let rpc = read("packages/contracts/src/rpc.ts");
    let orch = read("packages/contracts/src/orchestrationV2.ts");
    let value_of = |source: &str, key: &str| {
        let line = source.lines().find(|l| l.trim_start().starts_with(&format!("{key}:"))).unwrap_or_else(|| panic!("{key} not found"));
        line.split('"').nth(1).unwrap().to_owned()
    };
    let output = read("apps/server/src/terminal/OutputProtocol.ts");
    let block = &output[output.find("COUNT_WINDOWED_STREAMS").unwrap()..];
    let block = &block[..block.find("]);").unwrap()];
    let mut count: Vec<String> = block
        .lines()
        .filter_map(|l| l.trim().strip_suffix(','))
        .map(|entry| match entry.split_once('.') {
            Some(("WS_METHODS", key)) => value_of(&rpc, key),
            Some(("ORCHESTRATION_V2_WS_METHODS", key)) => value_of(&orch, key),
            _ => panic!("unexpected entry {entry}"),
        })
        .collect();
    count.sort();
    let mut ours: Vec<String> = gateway::COUNT_WINDOWED_STREAMS.iter().map(|s| s.to_string()).collect();
    ours.sort();
    assert_eq!(ours, count, "COUNT_WINDOWED_STREAMS drifted from upstream");

    let shared = read("packages/shared/src/socketFrameParts.ts");
    let block = &shared[shared.find("SOCKET_BYTE_WINDOWED_STREAMS").unwrap()..];
    let block = &block[..block.find("]);").unwrap()];
    let bytes: Vec<String> = block
        .lines()
        .filter_map(|l| l.trim().strip_prefix("WS_METHODS.").and_then(|k| k.strip_suffix(',')))
        .map(|k| value_of(&rpc, k))
        .collect();
    assert_eq!(gateway::BYTE_WINDOWED_STREAMS, bytes.iter().map(String::as_str).collect::<Vec<_>>().as_slice());
    assert!(shared.contains(r#"const PART_PREFIX = "\u001e";"#), "frame part prefix changed upstream");
}


/// status.json and the shipped registry must agree: a method is "native" in
/// the parity checklist exactly when native_registry() runs it.
#[test]
fn parity_status_matches_the_shipped_registry() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let status: Value = serde_json::from_str(&std::fs::read_to_string(root.join("parity/status.json")).unwrap()).unwrap();
    let mut claimed: Vec<String> = status["server"]
        .as_object()
        .map(|m| m.iter().filter(|(_, e)| e["status"] == "native").map(|(k, _)| k.clone()).collect())
        .unwrap_or_default();
    claimed.sort();
    let registry = gateway::native_registry();
    let mut shipped: Vec<String> = registry.tags().map(str::to_owned).collect();
    shipped.sort();
    assert_eq!(claimed, shipped);
}
