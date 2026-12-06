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

/// Wire envelope version. Deliberately kept at 1: old builds hard-reject
/// any envelope with `v != 1`, so bumping this would make a new build
/// unable to even say Hello to an old build. Capability negotiation
/// happens in the Hello envelope's `caps` field instead, not in `v`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Capability bit: the peer speaks the v0.2 file-sync message types.
/// Advertised in the Hello envelope's `caps` field.
pub const CAP_FILE_SYNC: u32 = 0x01;

/// Capability bit: the peer speaks the v0.4 clipboard-image message
/// type (ClipboardImage). Advertised in the Hello envelope's `caps`
/// field. A v0.3.4 peer parses a ClipboardImage envelope as
/// `MessageType::Unknown` (serde `#[serde(other)]`) and skips it, so
/// image envelopes must only be sent to peers that advertise this bit.
pub const CAP_CLIPBOARD_IMAGE: u32 = 0x02;

/// Capability bit: the peer answers a heartbeat Ping with a Pong
/// carrying the same `seq` (Phase 1, Issue #6). Advertised in the
/// Hello envelope's `caps` field. The wire version stays 1 — caps
/// negotiate without upgrading `v`, as with file sync and images.
/// A peer without this bit (v0.4.2 and earlier) never sends Pong;
/// it must never be dropped for missing Pongs — its liveness is
/// still its own Ping every 5 s (see `HeartbeatState` and the
/// desktop's `peer_sends_heartbeat` set).
pub const CAP_HEARTBEAT_ACK: u32 = 0x04;

/// Largest clipboard image we will send, in raw PNG bytes (v0.4).
/// The wire frame cap is 4 MiB and base64 inflates by 4/3, so a 2 MiB
/// PNG is ~2.8 MiB of JSON — inside the frame with room to spare. A
/// 1080p/1440p screenshot PNG is usually well under this; a bigger
/// image stays local and is logged, not silently truncated or
/// downscaled. Raising the cap later means chunking images or a
/// bigger frame, not a bigger constant.
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 2 * 1024 * 1024;

/// How often a peer sends a heartbeat Ping while idle. Must stay below
/// `CONNECTED_RECENCY_MS` so a healthy idle peer always has a fresh
/// heartbeat inside the recency window.
pub const HEARTBEAT_INTERVAL_MS: u64 = 5_000;

/// A peer counts as connected while its last activity (any envelope, or
/// a heartbeat) is this recent.
pub const CONNECTED_RECENCY_MS: u64 = 10_000;

/// Consecutive heartbeat Pings left unanswered (no Pong echoing one
/// of them) before a Pong-capable peer is presumed wedged and its
/// connection dropped (Phase 1, Issue #6). At the 5 s heartbeat
/// interval this detects a zombie peer ~15 s after its last Pong.
/// Only applies to peers that advertised `CAP_HEARTBEAT_ACK` —
/// legacy peers never send Pong and are never counted here.
pub const MAX_MISSED_HEARTBEATS: u32 = 3;

/// Max consecutive undecodable frames `recv_envelope` will skip before
/// giving up; bounds how long a peer spamming garbage can spin the
/// reader.
pub const MAX_SKIPPED_FRAMES: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Hello,
    Ping,
    /// Heartbeat reply (Phase 1, Issue #6): echoes the Ping's `seq`.
    /// A peer without `CAP_HEARTBEAT_ACK` parses this as
    /// `MessageType::Unknown` and ignores it, so Pongs must only be
    /// sent to peers that advertised the capability.
    Pong,
    ClipboardText,
    /// One clipboard image, PNG bytes base64'd in `data` (v0.4).
    /// `size` is the PNG byte length, `hash` its SHA-256 hex.
    ClipboardImage,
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
    /// Fallback for message types this build does not know (e.g. a newer
    /// peer's types, or a garbled `type` field). Unknown frames parse
    /// instead of killing the connection; the reader can skip them.
    #[serde(other)]
    Unknown,
}

impl MessageType {
    /// True for the v0.2 file-sync message types.
    pub fn is_file_type(&self) -> bool {
        matches!(
            self,
            MessageType::FileManifest
                | MessageType::FileRequest
                | MessageType::FileMeta
                | MessageType::FileChunk
                | MessageType::FileDone
                | MessageType::FileDelete
        )
    }

    /// True for the v0.4 clipboard-image message type.
    pub fn is_image_type(&self) -> bool {
        matches!(self, MessageType::ClipboardImage)
    }
}

/// One file in a manifest: path relative to the sync folder (forward
/// slashes), size, SHA-256 hex, and sender mtime (ms since epoch).
/// The mtime is the sender's wall clock, kept for tombstone
/// comparison and stamped onto received files; it no longer decides
/// which version wins — the hash verifies the transfer and the
/// agreement history in filesync.rs decides conflicts (Phase 2, #4).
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
    /// Capability bits advertised by the sender (Hello only, v0.3).
    /// Absent on envelopes from older builds, which advertise nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<u32>,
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
            caps: None,
        }
    }

    /// Like `hello`, but advertises capability bits (e.g. CAP_FILE_SYNC).
    pub fn hello_caps(origin: &str, seq: u64, ts_ms: u64, caps: u32) -> Self {
        let mut env = Self::hello(origin, seq, ts_ms);
        env.caps = Some(caps);
        env
    }

    /// Capability bits advertised by the sender; 0 for envelopes from
    /// older builds, which carry no `caps` field.
    pub fn caps(&self) -> u32 {
        self.caps.unwrap_or(0)
    }

    /// True when this envelope carries a file-sync message type.
    pub fn is_file_type(&self) -> bool {
        self.msg_type.is_file_type()
    }

    /// True when this envelope carries a clipboard-image message type.
    pub fn is_image_type(&self) -> bool {
        self.msg_type.is_image_type()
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
            caps: None,
        }
    }

    pub fn clipboard_image(origin: &str, seq: u64, ts_ms: u64, png: &[u8]) -> Self {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::ClipboardImage,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: Some(crate::sync::hash_bytes(png)),
            path: None,
            size: Some(png.len() as u64),
            mtime_ms: None,
            offset: None,
            data: Some(B64.encode(png)),
            files: None,
            caps: None,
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
            caps: None,
        }
    }

    /// Heartbeat reply (Phase 1, Issue #6): `seq` echoes the Ping
    /// being answered, so the sender can tell which Pings are still
    /// unanswered. All other fields are empty, as for Ping.
    pub fn pong(origin: &str, seq: u64, ts_ms: u64) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::Pong,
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
            caps: None,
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
            caps: None,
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
            caps: None,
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
            caps: None,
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
            caps: None,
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
            caps: None,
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
            caps: None,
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

/// Typed decode failures, so callers can tell a merely undecodable
/// frame (skip it and keep reading) from a fatal one (drop the peer).
#[derive(Debug)]
pub enum DecodeError {
    /// Frame length prefix exceeds MAX_FRAME_BYTES.
    TooLarge,
    /// Envelope version is not PROTOCOL_VERSION.
    UnsupportedVersion(u32),
    /// The frame's JSON does not parse into an Envelope.
    InvalidJson(String),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::TooLarge => {
                write!(f, "frame length exceeds max {MAX_FRAME_BYTES}")
            }
            DecodeError::UnsupportedVersion(v) => {
                write!(f, "unsupported protocol version {v}")
            }
            DecodeError::InvalidJson(msg) => write!(f, "invalid envelope JSON: {msg}"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<DecodeError> for Error {
    fn from(e: DecodeError) -> Self {
        Error(e.to_string())
    }
}

/// Capability state machine for one peer: tracks whether the peer can
/// speak file sync, from its Hello caps and from any file-type envelope
/// it sends. Capability is sticky — once observed, it is never revoked
/// for the lifetime of the connection.
#[derive(Debug, Clone, Default)]
pub struct PeerFileCaps {
    capable: bool,
}

impl PeerFileCaps {
    pub fn new() -> Self {
        Self::default()
    }

    /// Learn from a Hello envelope's advertised capability bits.
    pub fn on_hello(&mut self, caps: u32) {
        self.capable |= caps & CAP_FILE_SYNC != 0;
    }

    /// Learn from any envelope: a peer sending a file-type envelope
    /// speaks file sync even if its Hello advertised no caps.
    pub fn on_envelope(&mut self, env: &Envelope) {
        if env.is_file_type() {
            self.capable = true;
        }
    }

    pub fn capable(&self) -> bool {
        self.capable
    }
}

/// Capability state machine for one peer: tracks whether the peer can
/// speak clipboard images, from its Hello caps and from any image
/// envelope it sends. Mirrors PeerFileCaps; capability is sticky —
/// once observed, it is never revoked for the lifetime of the
/// connection.
#[derive(Debug, Clone, Default)]
pub struct PeerImageCaps {
    capable: bool,
}

impl PeerImageCaps {
    pub fn new() -> Self {
        Self::default()
    }

    /// Learn from a Hello envelope's advertised capability bits.
    pub fn on_hello(&mut self, caps: u32) {
        self.capable |= caps & CAP_CLIPBOARD_IMAGE != 0;
    }

    /// Learn from any envelope: a peer sending an image envelope
    /// speaks clipboard images even if its Hello advertised no caps.
    pub fn on_envelope(&mut self, env: &Envelope) {
        if env.is_image_type() {
            self.capable = true;
        }
    }

    pub fn capable(&self) -> bool {
        self.capable
    }
}

/// Capability state machine for one peer: tracks whether the peer
/// answers heartbeat Pings with Pongs, from its Hello caps and from
/// any Pong it sends. Mirrors PeerFileCaps; capability is sticky —
/// once observed, it is never revoked for the lifetime of the
/// connection. A peer without this capability is a legacy peer
/// (v0.4.2 and earlier): it must never be dropped for missing
/// Pongs, because it never sends one.
#[derive(Debug, Clone, Default)]
pub struct PeerHeartbeatCaps {
    capable: bool,
}

impl PeerHeartbeatCaps {
    pub fn new() -> Self {
        Self::default()
    }

    /// Learn from a Hello envelope's advertised capability bits.
    pub fn on_hello(&mut self, caps: u32) {
        self.capable |= caps & CAP_HEARTBEAT_ACK != 0;
    }

    /// Learn from any envelope: a peer sending a Pong speaks
    /// heartbeat ACK even if its Hello advertised no caps.
    pub fn on_envelope(&mut self, env: &Envelope) {
        if env.msg_type == MessageType::Pong {
            self.capable = true;
        }
    }

    pub fn capable(&self) -> bool {
        self.capable
    }
}

/// Per-connection heartbeat bookkeeping for one peer (Phase 1,
/// Issue #6): which Pings were sent, which Pong answered them, and
/// how many Pings are still unanswered.
///
/// Counting is by unanswered Pings, not by wall-clock time, and it
/// is immune to sequence-number restarts: `on_ping_sent` only
/// counts a Ping whose `seq` is newer than every Ping seen before,
/// so a Ping re-sent after a reconnect (same `seq`, still at the
/// queue head) is not double-counted, and a fresh tracker after a
/// reconnect starts at 0 even when the sender's per-peer `seq`
/// counter kept incrementing across the drop. A Pong only counts
/// when it echoes a Ping that was actually sent (`seq` at most the
/// last sent one) and newer than the last Pong seen — stale,
/// duplicate, or future Pongs are ignored.
#[derive(Debug, Clone, Default)]
pub struct HeartbeatState {
    last_ping_seq: u64,
    last_pong_seq: u64,
    unanswered: u32,
}

impl HeartbeatState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a Ping that was actually written to the socket.
    pub fn on_ping_sent(&mut self, seq: u64) {
        if seq > self.last_ping_seq {
            self.last_ping_seq = seq;
            self.unanswered = self.unanswered.saturating_add(1);
        }
    }

    /// Record a Pong received from the peer. A Pong for the newest
    /// Ping clears the count; a Pong for an older Ping leaves the
    /// newer Pings still unanswered (`last_ping_seq - seq` of them).
    pub fn on_pong(&mut self, seq: u64) {
        if seq > self.last_pong_seq && seq <= self.last_ping_seq {
            self.last_pong_seq = seq;
            self.unanswered = self.last_ping_seq.saturating_sub(seq).min(u32::MAX as u64) as u32;
        }
    }

    /// Pings sent since the last Pong that answered one of them.
    pub fn missed(&self) -> u32 {
        self.unanswered
    }

    /// True once `MAX_MISSED_HEARTBEATS` consecutive Pings went
    /// unanswered: the peer is presumed wedged.
    pub fn is_dead(&self) -> bool {
        self.unanswered >= MAX_MISSED_HEARTBEATS
    }

    /// Forget all heartbeat state (disconnect / reconnect).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// True when `last_activity_ms` is within CONNECTED_RECENCY_MS of
/// `now_ms` — the peer counts as recently active / connected.
pub fn is_recently_active(last_activity_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_activity_ms) <= CONNECTED_RECENCY_MS
}

/// Decode one frame from a byte buffer. Returns the envelope and the number
/// of bytes consumed, or Ok(None) if the buffer does not yet hold a full
/// frame. This is deliberately buffer-based so the sync engine can be
/// tested without a socket.
pub fn decode(buf: &[u8]) -> std::result::Result<Option<(Envelope, usize)>, DecodeError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(DecodeError::TooLarge);
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let env: Envelope = serde_json::from_slice(&buf[4..4 + len])
        .map_err(|e| DecodeError::InvalidJson(e.to_string()))?;
    if env.v != PROTOCOL_VERSION {
        return Err(DecodeError::UnsupportedVersion(env.v));
    }
    Ok(Some((env, 4 + len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_bytes(json: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + json.len());
        out.extend_from_slice(&(json.len() as u32).to_be_bytes());
        out.extend_from_slice(json);
        out
    }

    #[test]
    fn hello_caps_round_trip() {
        let env = Envelope::hello_caps("dev-a", 1, 1_700_000_000_000, CAP_FILE_SYNC);
        let frame = encode(&env).unwrap();
        let (decoded, consumed) = decode(&frame).unwrap().unwrap();
        assert_eq!(consumed, frame.len());
        assert_eq!(decoded.msg_type, MessageType::Hello);
        assert_eq!(decoded.caps(), CAP_FILE_SYNC);
        // Plain hello() advertises no caps.
        assert_eq!(Envelope::hello("dev-a", 1, 1).caps(), 0);
    }

    #[test]
    fn hello_without_caps_field_parses_as_zero() {
        // Old builds send no `caps` field at all; it must default to 0.
        let json = br#"{"v":1,"type":"hello","origin":"old-dev","seq":1,"ts_ms":100}"#;
        let env: Envelope = serde_json::from_slice(json).unwrap();
        assert_eq!(env.msg_type, MessageType::Hello);
        assert_eq!(env.caps, None);
        assert_eq!(env.caps(), 0);
    }

    #[test]
    fn unknown_message_type_falls_back() {
        let json = br#"{"v":1,"type":"teleport","origin":"new-dev","seq":1,"ts_ms":100}"#;
        let env: Envelope = serde_json::from_slice(json).unwrap();
        assert_eq!(env.msg_type, MessageType::Unknown);
        assert!(!env.is_file_type());
        // Known file types still parse to their own variant.
        let json =
            br#"{"v":1,"type":"file_manifest","origin":"dev","seq":1,"ts_ms":100,"files":[]}"#;
        let env: Envelope = serde_json::from_slice(json).unwrap();
        assert_eq!(env.msg_type, MessageType::FileManifest);
        assert!(env.is_file_type());
    }

    #[test]
    fn decode_version_rule() {
        let mut env = Envelope::ping("dev", 1, 100);
        env.v = 1;
        let frame = encode(&env).unwrap();
        assert!(decode(&frame).unwrap().is_some());

        // The wire version intentionally did not change: v=2 is rejected.
        let json = br#"{"v":2,"type":"ping","origin":"dev","seq":1,"ts_ms":100}"#;
        let frame = frame_bytes(json);
        match decode(&frame) {
            Err(DecodeError::UnsupportedVersion(2)) => {}
            other => panic!("expected UnsupportedVersion(2), got {other:?}"),
        }
    }

    #[test]
    fn decode_rejects_oversize_and_bad_json() {
        let mut oversize = Vec::new();
        oversize.extend_from_slice(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes());
        assert!(matches!(decode(&oversize), Err(DecodeError::TooLarge)));

        let bad = frame_bytes(b"{not json");
        assert!(matches!(decode(&bad), Err(DecodeError::InvalidJson(_))));
    }

    #[test]
    fn peer_file_caps_state_machine() {
        let mut caps = PeerFileCaps::new();
        assert!(!caps.capable());
        caps.on_hello(0);
        assert!(!caps.capable());
        caps.on_hello(CAP_FILE_SYNC);
        assert!(caps.capable());

        let mut caps = PeerFileCaps::new();
        let clip = Envelope::clipboard_text("dev", 1, 100, "hi");
        caps.on_envelope(&clip);
        assert!(!caps.capable());
        let manifest = Envelope::file_manifest("dev", 2, 100, vec![]);
        caps.on_envelope(&manifest);
        assert!(caps.capable());
    }

    #[test]
    fn clipboard_image_round_trip() {
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        let env = Envelope::clipboard_image("dev-a", 7, 1_700_000_000_000, &png);
        assert_eq!(env.msg_type, MessageType::ClipboardImage);
        assert!(env.is_image_type());
        assert!(!env.is_file_type());
        assert_eq!(env.size, Some(png.len() as u64));
        assert_eq!(
            env.hash.as_deref(),
            Some(crate::sync::hash_bytes(&png).as_str())
        );
        let frame = encode(&env).unwrap();
        let (decoded, consumed) = decode(&frame).unwrap().unwrap();
        assert_eq!(consumed, frame.len());
        assert_eq!(decoded.msg_type, MessageType::ClipboardImage);
        // The base64 payload decodes back to the same PNG bytes.
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        assert_eq!(B64.decode(decoded.data.unwrap()).unwrap(), png);
    }

    #[test]
    fn peer_image_caps_state_machine() {
        let mut caps = PeerImageCaps::new();
        assert!(!caps.capable());
        caps.on_hello(0);
        assert!(!caps.capable());
        // File-sync alone does not imply image support.
        caps.on_hello(CAP_FILE_SYNC);
        assert!(!caps.capable());
        caps.on_hello(CAP_CLIPBOARD_IMAGE);
        assert!(caps.capable());

        let mut caps = PeerImageCaps::new();
        let clip = Envelope::clipboard_text("dev", 1, 100, "hi");
        caps.on_envelope(&clip);
        assert!(!caps.capable());
        let img = Envelope::clipboard_image("dev", 2, 100, &[1, 2, 3]);
        caps.on_envelope(&img);
        assert!(caps.capable());
    }

    #[test]
    fn pong_round_trip_echoes_ping_seq() {
        let env = Envelope::pong("dev-a", 7, 1_700_000_000_000);
        assert_eq!(env.msg_type, MessageType::Pong);
        assert!(!env.is_file_type());
        assert!(!env.is_image_type());
        let frame = encode(&env).unwrap();
        let (decoded, consumed) = decode(&frame).unwrap().unwrap();
        assert_eq!(consumed, frame.len());
        assert_eq!(decoded.msg_type, MessageType::Pong);
        assert_eq!(decoded.seq, 7);
        // A legacy peer parses "pong" as Unknown and ignores it.
        let json = br#"{"v":1,"type":"pong","origin":"new-dev","seq":7,"ts_ms":100}"#;
        let env: Envelope = serde_json::from_slice(json).unwrap();
        assert_eq!(env.msg_type, MessageType::Pong);
    }

    #[test]
    fn peer_heartbeat_caps_state_machine() {
        let mut caps = PeerHeartbeatCaps::new();
        assert!(!caps.capable());
        caps.on_hello(0);
        assert!(!caps.capable());
        // File/image bits alone do not imply heartbeat ACK.
        caps.on_hello(CAP_FILE_SYNC | CAP_CLIPBOARD_IMAGE);
        assert!(!caps.capable());
        caps.on_hello(CAP_HEARTBEAT_ACK);
        assert!(caps.capable());

        let mut caps = PeerHeartbeatCaps::new();
        let ping = Envelope::ping("dev", 1, 100);
        caps.on_envelope(&ping);
        assert!(!caps.capable());
        let pong = Envelope::pong("dev", 1, 100);
        caps.on_envelope(&pong);
        assert!(caps.capable());
    }

    #[test]
    fn heartbeat_state_counts_unanswered_pings() {
        let mut st = HeartbeatState::new();
        assert_eq!(st.missed(), 0);
        assert!(!st.is_dead());
        st.on_ping_sent(1);
        st.on_ping_sent(2);
        assert_eq!(st.missed(), 2);
        assert!(!st.is_dead());
        st.on_ping_sent(3);
        assert_eq!(st.missed(), 3);
        assert!(st.is_dead());
        // A Pong for the newest Ping clears the count.
        st.on_pong(3);
        assert_eq!(st.missed(), 0);
        assert!(!st.is_dead());
    }

    #[test]
    fn heartbeat_state_pong_for_older_ping_leaves_newer_unanswered() {
        let mut st = HeartbeatState::new();
        st.on_ping_sent(1);
        st.on_ping_sent(2);
        st.on_ping_sent(3);
        st.on_pong(1);
        assert_eq!(st.missed(), 2);
        st.on_pong(3);
        assert_eq!(st.missed(), 0);
    }

    #[test]
    fn heartbeat_state_ignores_stale_and_future_pongs() {
        let mut st = HeartbeatState::new();
        st.on_ping_sent(1);
        st.on_ping_sent(2);
        // A Pong for a Ping never sent (future seq) is ignored.
        st.on_pong(99);
        assert_eq!(st.missed(), 2);
        st.on_pong(2);
        assert_eq!(st.missed(), 0);
        // A duplicate / older Pong is ignored.
        st.on_pong(1);
        assert_eq!(st.missed(), 0);
    }

    #[test]
    fn heartbeat_state_resent_ping_is_not_double_counted() {
        let mut st = HeartbeatState::new();
        st.on_ping_sent(1);
        // The same Ping re-sent after a failed write keeps its seq.
        st.on_ping_sent(1);
        assert_eq!(st.missed(), 1);
    }

    #[test]
    fn heartbeat_state_survives_seq_restart_after_reconnect() {
        // The sender's per-peer seq counter keeps incrementing
        // across a reconnect while the tracker is reset: the first
        // Ping on the new connection must count as 1 missed, not
        // as (seq - 0).
        let mut st = HeartbeatState::new();
        st.on_ping_sent(12);
        assert_eq!(st.missed(), 1);
        assert!(!st.is_dead());
        st.on_pong(12);
        assert_eq!(st.missed(), 0);
        st.reset();
        assert_eq!(st.missed(), 0);
        st.on_ping_sent(13);
        assert_eq!(st.missed(), 1);
    }

    #[test]
    fn is_file_type_covers_every_variant() {
        assert!(!MessageType::Hello.is_file_type());
        assert!(!MessageType::Ping.is_file_type());
        assert!(!MessageType::Pong.is_file_type());
        assert!(!MessageType::ClipboardText.is_file_type());
        assert!(!MessageType::ClipboardImage.is_file_type());
        assert!(!MessageType::Bye.is_file_type());
        assert!(!MessageType::Unknown.is_file_type());
        assert!(MessageType::FileManifest.is_file_type());
        assert!(MessageType::FileRequest.is_file_type());
        assert!(MessageType::FileMeta.is_file_type());
        assert!(MessageType::FileChunk.is_file_type());
        assert!(MessageType::FileDone.is_file_type());
        assert!(MessageType::FileDelete.is_file_type());
    }

    #[test]
    fn is_image_type_covers_only_clipboard_image() {
        assert!(MessageType::ClipboardImage.is_image_type());
        assert!(!MessageType::ClipboardText.is_image_type());
        assert!(!MessageType::Hello.is_image_type());
        assert!(!MessageType::Pong.is_image_type());
        assert!(!MessageType::FileChunk.is_image_type());
        assert!(!MessageType::Unknown.is_image_type());
    }

    #[test]
    fn is_recently_active_window() {
        let now = 1_000_000u64;
        assert!(is_recently_active(now - 5_000, now));
        assert!(!is_recently_active(now - 15_000, now));
        assert!(is_recently_active(now, now));
        assert!(is_recently_active(now - CONNECTED_RECENCY_MS, now));
    }

    #[test]
    fn heartbeat_interval_fits_inside_recency_window() {
        // A healthy idle peer must always have a fresh heartbeat inside
        // the 10 s recency window.
        assert!(HEARTBEAT_INTERVAL_MS < CONNECTED_RECENCY_MS);
    }
}
