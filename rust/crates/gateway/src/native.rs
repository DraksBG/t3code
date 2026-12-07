use async_trait::async_trait;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{mpsc, Notify};
use wire::RequestId;

/// An RPC method implemented in Rust. Output must match the upstream Node
/// handler frame for frame; see rust/AGENTS.md before adding one.
#[async_trait]
pub trait NativeMethod: Send + Sync + 'static {
    async fn call(&self, request: wire::Request, sink: ResponseSink);
}

#[derive(Default, Clone)]
pub struct Registry {
    methods: HashMap<String, Arc<dyn NativeMethod>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(mut self, tag: impl Into<String>, method: impl NativeMethod) -> Self {
        self.methods.insert(tag.into(), Arc::new(method));
        self
    }

    pub fn get(&self, tag: &str) -> Option<Arc<dyn NativeMethod>> {
        self.methods.get(tag).cloned()
    }

    pub fn tags(&self) -> impl Iterator<Item = &str> {
        self.methods.keys().map(String::as_str)
    }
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

/// Where a native handler writes its response frames.
pub struct ResponseSink {
    id: RequestId,
    discard: bool,
    tx: mpsc::Sender<String>,
    ack: Arc<Notify>,
}

impl ResponseSink {
    pub(crate) fn new(id: RequestId, discard: bool, tx: mpsc::Sender<String>, ack: Arc<Notify>) -> Self {
        Self { id, discard, tx, ack }
    }

    pub fn request_id(&self) -> &RequestId {
        &self.id
    }

    async fn send(&self, frame: String) {
        if !self.discard {
            // A closed channel means the client left; the handler is aborted next.
            let _ = self.tx.send(frame).await;
        }
    }

    pub async fn succeed(self, value: &impl Serialize) {
        self.send(wire::exit_success(&self.id, value)).await;
    }

    pub async fn fail(self, error: &impl Serialize) {
        self.send(wire::exit_fail(&self.id, error)).await;
    }

    pub async fn die(self, defect: &str) {
        self.send(wire::exit_die(&self.id, defect)).await;
    }

    /// Sends one stream chunk and waits for the client's `Ack`, as the
    /// upstream Effect RPC server does on socket protocols.
    pub async fn chunk(&self, values: &[serde_json::Value]) {
        if self.discard || values.is_empty() {
            return;
        }
        let acked = self.ack.notified();
        self.send(wire::chunk(&self.id, values)).await;
        acked.await;
    }
}
