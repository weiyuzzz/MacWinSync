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
/// One file chunk on the wire (v0.2). Base64 inflates it ~33%, so a
/// 64 KiB chunk is ~87 KiB of JSON — far under the 4 MiB frame cap.
pub const FILE_CHUNK_BYTES: usize = 64 * 1024;
/// Largest single file v0.2 will sync (256 MiB). Larger files are
/// skipped and logged, not silently truncated.
pub const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Directory inside the sync folder where incoming files land before
/// they are verified and atomically renamed into place. Skipped by
/// the scanner, never synced itself.
pub const FILE_TMP_DIR: &str = ".macwinsync-tmp";

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Hello,
    Ping,
    ClipboardText,
    Bye,
    /// Full manifest of the sender's sync folder (v0.2).
    FileManifest,
    /// Ask the peer to send one file (v0.2).
    FileRequest,
    /// One file's metadata, ahead of its chunks (v0.2).
    FileMeta,
    /// One chunk of a file (v0.2).
    FileChunk,
    /// All chunks sent; receiver verifies the hash and commits (v0.2).
    FileDone,
    /// A file was deleted on the sender (v0.2).
    FileDelete,
}

/// One file in a manifest: path relative to the sync folder (forward
/// slashes), size, SHA-256 hex, and sender mtime (ms since epoch).
/// The mtime decides last-write-wins; the hash verifies the transfer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub hash: String,
    pub mtime_ms: u64,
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
    /// File path relative to the sync folder, forward slashes
    /// (FileRequest / FileMeta / FileChunk / FileDone / FileDelete).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// File size in bytes (FileMeta / FileDone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Sender mtime of the file, ms since epoch (FileMeta / FileDone /
    /// FileDelete — the delete's mtime is when it was deleted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<u64>,
    /// Byte offset of this chunk within the file (FileChunk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// Base64 chunk bytes (FileChunk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// Manifest entries (FileManifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<FileEntry>>,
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
            path: None,
            size: None,
            mtime_ms: None,
            offset: None,
            data: None,
            files: None,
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
            path: None,
            size: None,
            mtime_ms: None,
            offset: None,
            data: None,
            files: None,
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
            path: None,
            size: None,
            mtime_ms: None,
            offset: None,
            data: None,
            files: None,
        }
    }

    pub fn file_manifest(origin: &str, seq: u64, ts_ms: u64, files: Vec<FileEntry>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileManifest,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: None,
            path: None,
            size: None,
            mtime_ms: None,
            offset: None,
            data: None,
            files: Some(files),
        }
    }

    pub fn file_request(origin: &str, seq: u64, ts_ms: u64, path: &str) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileRequest,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: None,
            path: Some(path.to_string()),
            size: None,
            mtime_ms: None,
            offset: None,
            data: None,
            files: None,
        }
    }

    pub fn file_meta(origin: &str, seq: u64, ts_ms: u64, entry: &FileEntry) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileMeta,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: Some(entry.hash.clone()),
            path: Some(entry.path.clone()),
            size: Some(entry.size),
            mtime_ms: Some(entry.mtime_ms),
            offset: None,
            data: None,
            files: None,
        }
    }

    pub fn file_chunk(
        origin: &str,
        seq: u64,
        ts_ms: u64,
        path: &str,
        offset: u64,
        data_base64: &str,
    ) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileChunk,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: None,
            path: Some(path.to_string()),
            size: None,
            mtime_ms: None,
            offset: Some(offset),
            data: Some(data_base64.to_string()),
            files: None,
        }
    }

    pub fn file_done(origin: &str, seq: u64, ts_ms: u64, entry: &FileEntry) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileDone,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: Some(entry.hash.clone()),
            path: Some(entry.path.clone()),
            size: Some(entry.size),
            mtime_ms: Some(entry.mtime_ms),
            offset: None,
            data: None,
            files: None,
        }
    }

    pub fn file_delete(origin: &str, seq: u64, ts_ms: u64, path: &str, deleted_ms: u64) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileDelete,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: None,
            path: Some(path.to_string()),
            size: None,
            mtime_ms: Some(deleted_ms),
            offset: None,
            data: None,
            files: None,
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
