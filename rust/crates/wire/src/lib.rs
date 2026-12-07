//! Effect RPC messages as the upstream server and web client exchange them:
//! JSON text frames holding one message or an array of messages
//! (`RpcSerialization.json` in effect/rpc).
//!
//! Messages are kept as raw JSON so a frame that is only forwarded is never
//! re-serialized: forwarding stays byte-for-byte identical to upstream.

use serde::{Deserialize, Serialize};
pub use serde_json::value::RawValue;
use std::fmt;

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("frame is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Request ids are client-chosen and encoded as a string or a number.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Str(String),
    Num(i64),
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestId::Str(s) => f.write_str(s),
            RequestId::Num(n) => write!(f, "{n}"),
        }
    }
}

/// The fields the gateway needs for routing; everything else stays raw.
#[derive(Debug, Clone, Deserialize)]
pub struct Peek {
    #[serde(rename = "_tag")]
    pub kind: String,
    /// RPC method name on `Request`.
    pub tag: Option<String>,
    /// Request id on `Request`.
    pub id: Option<RequestId>,
    /// Request id on `Ack`, `Interrupt`, `Chunk`, `Exit`.
    #[serde(rename = "requestId")]
    pub request_id: Option<RequestId>,
}

impl Peek {
    /// The request a message belongs to, whichever field carries it.
    pub fn request(&self) -> Option<&RequestId> {
        self.id.as_ref().or(self.request_id.as_ref())
    }
}

#[derive(Debug)]
pub struct Message {
    pub peek: Peek,
    pub raw: Box<RawValue>,
}

#[derive(Debug)]
pub struct Frame {
    pub messages: Vec<Message>,
    pub was_array: bool,
}

pub fn decode_frame(text: &str) -> Result<Frame, WireError> {
    let trimmed = text.trim_start();
    let (raws, was_array): (Vec<Box<RawValue>>, bool) = if trimmed.starts_with('[') {
        (serde_json::from_str(text)?, true)
    } else {
        (vec![serde_json::from_str(text)?], false)
    };
    let messages = raws
        .into_iter()
        .map(|raw| Ok(Message { peek: serde_json::from_str(raw.get())?, raw }))
        .collect::<Result<_, WireError>>()?;
    Ok(Frame { messages, was_array })
}

/// Joins raw messages back into a frame without touching their bytes.
pub fn encode_frame(messages: &[&RawValue], as_array: bool) -> String {
    if !as_array && messages.len() == 1 {
        return messages[0].get().to_owned();
    }
    let mut out = String::with_capacity(messages.iter().map(|m| m.get().len() + 1).sum::<usize>() + 2);
    out.push('[');
    for (i, m) in messages.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(m.get());
    }
    out.push(']');
    out
}

/// A decoded request for a natively handled method.
#[derive(Debug, Clone, Deserialize)]
pub struct Request {
    pub id: RequestId,
    pub tag: String,
    pub payload: serde_json::Value,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(rename = "isNotification", default)]
    pub is_notification: bool,
    #[serde(default)]
    pub discard: bool,
}

pub fn exit_success(request_id: &RequestId, value: &impl Serialize) -> String {
    serde_json::json!({
        "_tag": "Exit",
        "requestId": request_id,
        "exit": { "_tag": "Success", "value": value },
    })
    .to_string()
}

/// `Exit.void` as Effect encodes it: the undefined value is dropped by
/// JSON.stringify, so there is no `value` key. Void methods must use this.
pub fn exit_void(request_id: &RequestId) -> String {
    serde_json::json!({ "_tag": "Exit", "requestId": request_id, "exit": { "_tag": "Success" } }).to_string()
}

/// Upstream splits server frames longer than one part into consecutive
/// frames prefixed with this character (packages/shared socketFrameParts.ts).
pub const FRAME_PART_PREFIX: char = '\u{1e}';

/// A typed failure: `error` must match the method's declared error schema.
pub fn exit_fail(request_id: &RequestId, error: &impl Serialize) -> String {
    serde_json::json!({
        "_tag": "Exit",
        "requestId": request_id,
        "exit": { "_tag": "Failure", "cause": [{ "_tag": "Fail", "error": error }] },
    })
    .to_string()
}

pub fn exit_die(request_id: &RequestId, defect: &str) -> String {
    serde_json::json!({
        "_tag": "Exit",
        "requestId": request_id,
        "exit": { "_tag": "Failure", "cause": [{ "_tag": "Die", "defect": defect }] },
    })
    .to_string()
}

pub fn exit_interrupt(request_id: &RequestId) -> String {
    serde_json::json!({
        "_tag": "Exit",
        "requestId": request_id,
        "exit": { "_tag": "Failure", "cause": [{ "_tag": "Interrupt", "fiberId": null }] },
    })
    .to_string()
}

pub fn chunk(request_id: &RequestId, values: &[serde_json::Value]) -> String {
    serde_json::json!({ "_tag": "Chunk", "requestId": request_id, "values": values }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_message_round_trips_byte_for_byte() {
        let text = r#"{"_tag":"Request","id":"7","tag":"server.getConfig","payload":{"x":1.0},"headers":[]}"#;
        let frame = decode_frame(text).unwrap();
        assert!(!frame.was_array);
        assert_eq!(frame.messages[0].peek.tag.as_deref(), Some("server.getConfig"));
        assert_eq!(frame.messages[0].peek.request(), Some(&RequestId::Str("7".into())));
        let raws: Vec<&RawValue> = frame.messages.iter().map(|m| m.raw.as_ref()).collect();
        assert_eq!(encode_frame(&raws, frame.was_array), text);
    }

    #[test]
    fn array_frame_keeps_each_message_raw() {
        let text = r#"[{"_tag":"Ack","requestId":"3"},{"_tag":"Ping"},{"_tag":"Interrupt","requestId":4,"interruptors":[]}]"#;
        let frame = decode_frame(text).unwrap();
        assert!(frame.was_array);
        assert_eq!(frame.messages.len(), 3);
        assert_eq!(frame.messages[2].peek.request(), Some(&RequestId::Num(4)));
        let raws: Vec<&RawValue> = frame.messages.iter().map(|m| m.raw.as_ref()).collect();
        assert_eq!(encode_frame(&raws, true), text);
    }

    #[test]
    fn exit_encodings_match_effect_shapes() {
        let id = RequestId::Str("9".into());
        let v: serde_json::Value = serde_json::from_str(&exit_success(&id, &serde_json::json!({"ok":true}))).unwrap();
        assert_eq!(v["exit"]["_tag"], "Success");
        assert_eq!(v["requestId"], "9");
        let v: serde_json::Value = serde_json::from_str(&exit_fail(&id, &serde_json::json!({"_tag":"E"}))).unwrap();
        assert_eq!(v["exit"]["cause"][0]["_tag"], "Fail");
        let v: serde_json::Value = serde_json::from_str(&chunk(&id, &[serde_json::json!(1)])).unwrap();
        assert_eq!(v["values"][0], 1);
    }

    #[test]
    fn invalid_json_is_an_error() {
        assert!(decode_frame("{nope").is_err());
    }
}
