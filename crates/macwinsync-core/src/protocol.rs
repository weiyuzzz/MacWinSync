//! Wire protocol: length-prefixed JSON envelopes over the TLS stream.
//!
//! Frame: `[u32 big-endian length][UTF-8 JSON, length bytes]`
//! Max frame: 4 MiB. v0.1 text clipboard payloads over 1 MiB are rejected
//! by the sync engine before they ever reach the wire.

use crate::{err, Error, Result};
use serde::{Deserialize, Serialize};

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Max clipboard text we will send (v0.1). Larger copies stay local.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 1024 * 1024;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Hello,
    Ping,
    ClipboardText,
    Bye,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Envelope {
    pub v: u32,
    #[serde(rename = "type")]
    pub msg_type: MessageType,
    /// Device id of the sender.
    pub origin: String,
    /// Monotonic per-origin sequence number.
    pub seq: u64,
    /// Sender wall-clock time, ms since epoch.
    pub ts_ms: u64,
    /// Payload for ClipboardText (None for other types).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// SHA-256 hex of the text payload (None for other types).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

impl Envelope {
    pub fn hello(origin: &str, seq: u64, ts_ms: u64) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::Hello,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: None,
        }
    }

    pub fn clipboard_text(origin: &str, seq: u64, ts_ms: u64, text: &str) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::ClipboardText,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: Some(text.to_string()),
            hash: Some(crate::sync::hash_text(text)),
        }
    }

    pub fn ping(origin: &str, seq: u64, ts_ms: u64) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::Ping,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: None,
        }
    }
}

/// Encode one envelope into a length-prefixed frame.
pub fn encode(env: &Envelope) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(env)?;
    if json.len() > MAX_FRAME_BYTES {
        return Err(err(format!(
            "frame too large: {} bytes (max {})",
            json.len(),
            MAX_FRAME_BYTES
        )));
    }
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    Ok(out)
}

/// Decode one frame from a byte buffer. Returns the envelope and the number
/// of bytes consumed, or Ok(None) if the buffer does not yet hold a full
/// frame. This is deliberately buffer-based so the sync engine can be
/// tested without a socket.
pub fn decode(buf: &[u8]) -> Result<Option<(Envelope, usize)>> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(err(format!(
            "frame length {len} exceeds max {MAX_FRAME_BYTES}"
        )));
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let env: Envelope = serde_json::from_slice(&buf[4..4 + len])?;
    if env.v != PROTOCOL_VERSION {
        return Err(Error(format!("unsupported protocol version {}", env.v)));
    }
    Ok(Some((env, 4 + len)))
}
