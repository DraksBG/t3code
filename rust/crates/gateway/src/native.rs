use async_trait::async_trait;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Notify};
use wire::RequestId;

/// An RPC method implemented in Rust. Output must match the upstream Node
/// handler frame for frame; see rust/AGENTS.md before adding one.
#[async_trait]
pub trait NativeMethod: Send + Sync + 'static {
    async fn call(&self, request: wire::Request, sink: ResponseSink);
}

/// Streams upstream windows by bytes and acks 1-for-1
/// (SOCKET_BYTE_WINDOWED_STREAMS). Not supported natively yet.
pub const BYTE_WINDOWED_STREAMS: &[&str] = &["terminal.attach", "terminal.observe"];

/// Streams upstream always count-windows (COUNT_WINDOWED_STREAMS in
/// apps/server/src/terminal/OutputProtocol.ts).
pub const COUNT_WINDOWED_STREAMS: &[&str] = &["subscribeServerConfig", "orchestration.subscribeShell", "orchestration.subscribeThread"];

/// MAX_PENDING_CHUNKS in OutputProtocol.ts.
pub const MAX_PENDING_CHUNKS: usize = 8;

#[derive(Default, Clone)]
pub struct Registry {
    methods: HashMap<String, Arc<dyn NativeMethod>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Panics for byte-windowed streams: their ack accounting is not ported.
    pub fn register(mut self, tag: impl Into<String>, method: impl NativeMethod) -> Self {
        let tag = tag.into();
        assert!(!BYTE_WINDOWED_STREAMS.contains(&tag.as_str()), "{tag}: byte-windowed streams are not supported natively yet");
        self.methods.insert(tag, Arc::new(method));
        self
    }

    pub fn get(&self, tag: &str) -> Option<Arc<dyn NativeMethod>> {
        self.methods.get(tag).cloned()
    }

    pub fn tags(&self) -> impl Iterator<Item = &str> {
        self.methods.keys().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.methods.is_empty()
    }
}

/// The methods this build runs in Rust. Every binary and test that claims
/// "via gateway" must use this, so parity always exercises the shipped set.
pub fn native_registry() -> Registry {
    Registry::new()
}

/// Methods forced back to the Node server at runtime (`RSCODE_FORCE_NODE`).
#[derive(Debug, Clone, Default)]
pub enum ForceNode {
    #[default]
    None,
    All,
    Methods(HashSet<String>),
}

impl ForceNode {
    /// Parses `all`, an empty string, or a comma-separated method list.
    pub fn parse(value: &str) -> Self {
        let value = value.trim();
        if value.is_empty() {
            ForceNode::None
        } else if value.eq_ignore_ascii_case("all") {
            ForceNode::All
        } else {
            ForceNode::Methods(value.split(',').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect())
        }
    }

    pub fn forces(&self, tag: &str) -> bool {
        match self {
            ForceNode::None => false,
            ForceNode::All => true,
            ForceNode::Methods(set) => set.contains(tag),
        }
    }
}

/// Upstream's `withOutputWindow` for one request. Windowed streams self-ack up
/// to MAX_PENDING_CHUNKS outstanding chunks and each client Ack retires
/// `ack_window` of them; unwindowed streams wait for one Ack per chunk.
pub struct AckWindow {
    windowed: bool,
    ack_window: usize,
    pending: Mutex<usize>,
    changed: Notify,
}

impl AckWindow {
    /// `ack_window` is the connection's negotiated `ackWindow` (1 when absent).
    pub fn new(tag: &str, ack_window: usize) -> Self {
        Self {
            windowed: ack_window > 1 || COUNT_WINDOWED_STREAMS.contains(&tag),
            ack_window: ack_window.max(1),
            pending: Mutex::new(0),
            changed: Notify::new(),
        }
    }

    pub fn on_ack(&self) {
        let mut pending = self.pending.lock().expect("ack window lock");
        *pending = pending.saturating_sub(if self.windowed { self.ack_window } else { 1 });
        self.changed.notify_one();
    }

    async fn after_send(&self) {
        let limit = if self.windowed { MAX_PENDING_CHUNKS } else { 1 };
        loop {
            // Created before the check so an Ack between check and await is not lost.
            let wait = self.changed.notified();
            if *self.pending.lock().expect("ack window lock") < limit {
                return;
            }
            wait.await;
        }
    }

    fn record_send(&self) {
        *self.pending.lock().expect("ack window lock") += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    /// Normal request: every frame goes to the client.
    All,
    /// `discard`: the Exit.void ack was already sent; nothing else goes out.
    None,
}

/// Where a native handler writes its response frames.
pub struct ResponseSink {
    id: RequestId,
    reply: Reply,
    tx: mpsc::Sender<(RequestId, String)>,
    window: Arc<AckWindow>,
}

impl ResponseSink {
    pub(crate) fn new(id: RequestId, reply: Reply, tx: mpsc::Sender<(RequestId, String)>, window: Arc<AckWindow>) -> Self {
        Self { id, reply, tx, window }
    }

    pub fn request_id(&self) -> &RequestId {
        &self.id
    }

    async fn send(&self, frame: String) {
        if self.reply == Reply::All {
            // A closed channel means the client left; the handler is aborted next.
            let _ = self.tx.send((self.id.clone(), frame)).await;
        }
    }

    pub async fn succeed(self, value: &impl Serialize) {
        self.send(wire::exit_success(&self.id, value)).await;
    }

    /// For methods whose success schema is Void.
    pub async fn succeed_void(self) {
        self.send(wire::exit_void(&self.id)).await;
    }

    pub async fn fail(self, error: &impl Serialize) {
        self.send(wire::exit_fail(&self.id, error)).await;
    }

    pub async fn die(self, defect: &str) {
        self.send(wire::exit_die(&self.id, defect)).await;
    }

    /// Sends one stream chunk, then waits only if the ack window is full.
    pub async fn chunk(&self, values: &[serde_json::Value]) {
        if self.reply != Reply::All || values.is_empty() {
            return;
        }
        self.window.record_send();
        self.send(wire::chunk(&self.id, values)).await;
        self.window.after_send().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn windowed_streams_send_up_to_eight_before_waiting() {
        let window = Arc::new(AckWindow::new("orchestration.subscribeThread", 4));
        for _ in 0..7 {
            window.record_send();
            tokio::time::timeout(Duration::from_millis(50), window.after_send()).await.expect("must not wait below 8");
        }
        window.record_send();
        assert!(tokio::time::timeout(Duration::from_millis(50), window.after_send()).await.is_err(), "8 pending must wait");
        window.on_ack(); // retires 4
        tokio::time::timeout(Duration::from_millis(50), window.after_send()).await.expect("ack opens the window");
    }

    #[tokio::test]
    async fn unwindowed_streams_wait_for_every_ack() {
        let window = Arc::new(AckWindow::new("server.someStream", 1));
        window.record_send();
        assert!(tokio::time::timeout(Duration::from_millis(50), window.after_send()).await.is_err());
        window.on_ack();
        tokio::time::timeout(Duration::from_millis(50), window.after_send()).await.expect("acked");
    }

    #[test]
    #[should_panic(expected = "byte-windowed")]
    fn byte_windowed_streams_cannot_be_registered() {
        struct Noop;
        #[async_trait]
        impl NativeMethod for Noop {
            async fn call(&self, _: wire::Request, _: ResponseSink) {}
        }
        let _ = Registry::new().register("terminal.attach", Noop);
    }
}
