//! Wire protocol: length-prefixed JSON envelopes over the TLS stream.
//!
//! Frame: `[u32 big-endian length][UTF-8 JSON, length bytes]`
//! Max frame: 4 MiB. v0.1 text clipboard payloads over 1 MiB are rejected
//! by the sync engine before they ever reach the wire.

use crate::{err, Error, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Max clipboard text we will send (v0.1). Larger copies stay local.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 1024 * 1024;
/// One file chunk on the wire (v0.2). Base64 inflates it ~33%, so a
/// 64 KiB chunk is ~87 KiB of JSON — far under the 4 MiB frame cap.
pub const FILE_CHUNK_BYTES: usize = 64 * 1024;
/// Smallest chunk the sender will use on a slow link (Phase 2,
/// #9): a chunk frame must fit inside the adaptive write timeout,
/// so a link that cannot deliver 64 KiB in `WRITE_TIMEOUT_MAX`
/// gets smaller frames instead of looping forever. See
/// `chunk_bytes_for`.
pub const FILE_CHUNK_MIN_BYTES: usize = 8 * 1024;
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

/// A one-shot reachability Hello. Never install this socket as a sync session.
/// An explicit bit keeps legacy, capability-free sync clients working.
pub const CAP_PROBE_ONLY: u32 = 0x08;
pub const CAP_HANDOFF: u32 = 0x10;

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

/// Adaptive write timeout (Phase 2, Issue #9): the floor is the old
/// fixed 1500 ms `WRITE_TIMEOUT` — a small frame on a healthy link
/// still gets at most that long, so a dead peer cannot hold the
/// connection lock for longer than before. The timeout scales with
/// the frame size and the peer's measured send bandwidth (see
/// `write_timeout_for`): a link sustaining under ~43 KB/s can now
/// deliver one 64 KiB chunk instead of looping on timeout → drop →
/// resend. The ceiling bounds the worst case: a peer that is truly
/// wedged is dropped after 30 s per frame at most, and the
/// missed-heartbeat drop (3 unanswered Pings, ~15 s) still catches
/// it first in practice. Never raised to infinity: below ~1 KB/s
/// sustained even an 8 KiB chunk frame cannot complete inside the
/// ceiling — that link is left to resume, one chunk per reconnect,
/// rather than to a boundless wait.
pub const WRITE_TIMEOUT_MIN: Duration = Duration::from_millis(1_500);
pub const WRITE_TIMEOUT_MAX: Duration = Duration::from_secs(30);
/// Assumed minimum sustained bandwidth when nothing has been
/// measured yet for a peer (bytes/s). 16 KiB/s: a 64 KiB chunk frame
/// (~87 KiB of JSON) gets ~11 s, which covers the 30 KB/s link in
/// the #9 acceptance test with margin, without assuming the LAN
/// speeds this app was designed for.
pub const ASSUMED_MIN_BANDWIDTH_BPS: u64 = 16 * 1024;

/// Per-frame write timeout for one envelope: twice the time the
/// frame needs at the measured (or assumed) bandwidth, plus
/// 500 ms of slack, clamped to [`WRITE_TIMEOUT_MIN`] /
/// [`WRITE_TIMEOUT_MAX`]. The 2x margin absorbs jitter and the
/// TCP/TLS overhead the estimate does not model; the clamp keeps
/// the wait bounded (see the constants above). A `measured_bps`
/// of 0 or `None` means "not measured yet" and falls back to
/// [`ASSUMED_MIN_BANDWIDTH_BPS`].
pub fn write_timeout_for(frame_bytes: usize, measured_bps: Option<u64>) -> Duration {
    let bps = measured_bps
        .filter(|b| *b > 0)
        .unwrap_or(ASSUMED_MIN_BANDWIDTH_BPS);
    let needed = Duration::from_secs_f64(frame_bytes as f64 * 2.0 / bps as f64);
    (needed + Duration::from_millis(500)).clamp(WRITE_TIMEOUT_MIN, WRITE_TIMEOUT_MAX)
}

/// Exact encoded frame length of a manifest envelope carrying these
/// entries (4-byte length prefix + JSON), measured with the real
/// origin so the sender's budget check is exact, not estimated.
fn manifest_frame_len(origin: &str, files: &[FileEntry]) -> usize {
    let probe = Envelope::file_manifest(origin, 0, 0, files.to_vec());
    serde_json::to_vec(&probe)
        .map(|v| v.len() + 4)
        .unwrap_or(usize::MAX)
}

/// Split a manifest into pages whose encoded frames fit within
/// `max_frame_bytes` (Round 2, #36): a manifest over the single-frame
/// limit used to fail `encode()` as a whole and could never be sent,
/// even after a reconnect. Pages are measured exactly (see
/// `manifest_frame_len`), with 64 bytes of headroom for the seq/ts
/// digit growth between the probe (seq 0, ts 0) and the real send.
/// A manifest that fits in one frame returns a single page, and the
/// sender sends it as a plain (unpaged) FileManifest. A single entry
/// that cannot fit even alone (an absurdly long path) still gets its
/// own page — its send fails loudly like today's whole-manifest
/// failure, but the other pages go through instead of the whole
/// manifest being lost. Entry order is preserved across pages.
pub fn paginate_manifest(
    origin: &str,
    files: &[FileEntry],
    max_frame_bytes: usize,
) -> Vec<Vec<FileEntry>> {
    let budget = max_frame_bytes.saturating_sub(64);
    let mut pages: Vec<Vec<FileEntry>> = Vec::new();
    let mut current: Vec<FileEntry> = Vec::new();
    // Encoded length of the page so far: the empty-manifest probe,
    // plus each entry's JSON, plus one comma per entry after the
    // first (the probe already carries the `[]` brackets).
    let mut current_len = manifest_frame_len(origin, &[]);
    for entry in files {
        let entry_len = serde_json::to_vec(entry)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        let add = entry_len + usize::from(!current.is_empty());
        if current_len + add > budget && !current.is_empty() {
            pages.push(std::mem::take(&mut current));
            current_len = manifest_frame_len(origin, &[]);
        }
        current_len += entry_len + usize::from(!current.is_empty());
        current.push(entry.clone());
    }
    pages.push(current);
    pages
}

/// Estimated encoded frame size of an envelope, for the adaptive
/// write timeout: the timeout scales with the frame, so it needs
/// the size without serializing twice (`send_envelope` encodes
/// again). The base overhead covers the JSON envelope fields;
/// payloads add their own size (base64 chunk data, clipboard text,
/// manifest entries at ~200 bytes each). An estimate, not exact —
/// the timeout carries a 2x margin, so a small error is harmless.
pub fn envelope_frame_bytes(env: &Envelope) -> usize {
    const OVERHEAD: usize = 256;
    let payload = match env.msg_type {
        MessageType::FileChunk | MessageType::HandoffChunk | MessageType::ClipboardImage => {
            env.data.as_ref().map(|d| d.len()).unwrap_or(0)
        }
        MessageType::ClipboardText => env.text.as_ref().map(|t| t.len()).unwrap_or(0),
        MessageType::FileManifest => env.files.as_ref().map(|f| f.len() * 200).unwrap_or(0),
        _ => 0,
    };
    OVERHEAD + payload
}

/// Blend one successful send into a peer's measured send bandwidth
/// (exponentially weighted moving average, 0.7 old / 0.3 new).
/// Samples under 1 ms are skipped — too noisy to measure — and the
/// current value is returned unchanged; the first real sample seeds
/// the average. Pure, so the desktop's sender worker can unit-test
/// the policy here and keep only the map in `AppState`.
pub fn update_send_ewma(current_bps: Option<u64>, bytes: usize, elapsed: Duration) -> Option<u64> {
    if bytes == 0 || elapsed < Duration::from_millis(1) {
        return current_bps;
    }
    let sample = (bytes as f64 / elapsed.as_secs_f64()) as u64;
    Some(match current_bps {
        None => sample,
        Some(current) => ((current as f64 * 0.7) + (sample as f64 * 0.3)) as u64,
    })
}

/// Chunk size the sender should use for one file to this peer
/// (Phase 2, #9): aim for ~1 s of transfer per frame at the
/// measured bandwidth, so a slow link gets smaller frames instead
/// of one 64 KiB frame it cannot deliver inside the write-timeout
/// ceiling. Unmeasured (or fast) peers get the full
/// [`FILE_CHUNK_BYTES`], exactly as before. The floor is
/// [`FILE_CHUNK_MIN_BYTES`]; the count guard keeps the whole file
/// under ~8000 envelopes, so a slow peer's transfer stays
/// manageable — and since Round 2, #36 the sender works one
/// transfer task per file instead of queueing one envelope per
/// chunk, a long file can no longer be cut short by a queue drop
/// mid-stream at all.
pub fn chunk_bytes_for(measured_bps: Option<u64>, file_size: u64) -> usize {
    let by_bandwidth = match measured_bps.filter(|b| *b > 0) {
        Some(bps) => (bps as usize).clamp(FILE_CHUNK_MIN_BYTES, FILE_CHUNK_BYTES),
        None => FILE_CHUNK_BYTES,
    };
    // Whole-file envelope count guard: ceil(file_size / 8000).
    let by_count = file_size.div_ceil(8000) as usize;
    by_bandwidth.max(by_count).min(FILE_CHUNK_BYTES)
}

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
    HandoffStart,
    HandoffChunk,
    HandoffEnd,
    HandoffCancel,
    HandoffSaved,
    HandoffRejected,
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
    /// The receiver committed a file we sent (Round 2, #36). It
    /// carries the committed version's `path`, `hash`, and `size`,
    /// so the sender can distinguish "sent" (FileDone written) from
    /// "saved by the peer" (FileAck received). A peer that does not
    /// know this type parses it as Unknown and ignores it — a
    /// missing ack is never a failure, only "sent, not yet confirmed
    /// saved". Not a file type for the paused gate: an ack is
    /// bookkeeping, not file content, and must still apply while
    /// paused.
    FileAck,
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
    /// SHA-256 hex: of the text payload (ClipboardText), of the
    /// file (FileMeta / FileDone), or the version a FileDelete
    /// targets (Round 2, #32). None for other types, and None on a
    /// FileDelete from an older peer (no target known).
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
    /// Byte offset of this chunk within the file (FileChunk). Also
    /// the resume offset requested in FileRequest (Phase 2, #10):
    /// the receiver's already-received byte count for this path, so
    /// the sender can resume from there instead of from 0. Absent
    /// (None) means 0. An old peer ignores the field on FileRequest
    /// and sends from 0, as before — the receiver then restarts the
    /// transfer from 0 on the first chunk (see filesync.rs).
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
    /// 0-based page index of this FileManifest within a paged
    /// manifest (Round 2, #36). Absent means the manifest is
    /// complete in this one envelope, exactly as before — a
    /// single-page manifest is byte-identical to the pre-#36 form.
    /// An old peer ignores these fields and treats each page as a
    /// full manifest, which is safe: a partial manifest only
    /// under-syncs for that round (downloads and deletes are decided
    /// per listed entry, and the 60 s cycle re-drives the rest), so
    /// no page can delete or overwrite anything the full manifest
    /// would not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    /// Total page count of a paged manifest. Present only with `page`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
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
            page: None,
            pages: None,
        }
    }

    pub fn is_probe_hello(&self) -> bool {
        self.msg_type == MessageType::Hello && self.caps() & CAP_PROBE_ONLY != 0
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
            page: None,
            pages: None,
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
            page: None,
            pages: None,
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
            page: None,
            pages: None,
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
            page: None,
            pages: None,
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
            page: None,
            pages: None,
        }
    }

    /// One page of a paged manifest (Round 2, #36): `page` is the
    /// 0-based page index, `pages` the total page count. Only used
    /// when the manifest does not fit in one frame — a manifest that
    /// fits is sent as a plain `file_manifest`, byte-identical to
    /// before, so an old peer never sees these fields at all.
    pub fn file_manifest_paged(
        origin: &str,
        seq: u64,
        ts_ms: u64,
        files: Vec<FileEntry>,
        page: u32,
        pages: u32,
    ) -> Self {
        let mut env = Self::file_manifest(origin, seq, ts_ms, files);
        env.page = Some(page);
        env.pages = Some(pages);
        env
    }

    /// Tell the sender we committed the file it sent (Round 2,
    /// #36): `path` + `hash` of the committed version, `size` its
    /// size. The sender treats the ack as "saved by the peer", as
    /// opposed to merely "FileDone written". An old peer parses this
    /// as Unknown and ignores it.
    pub fn file_ack(origin: &str, seq: u64, ts_ms: u64, path: &str, hash: &str, size: u64) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileAck,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: Some(hash.to_string()),
            path: Some(path.to_string()),
            size: Some(size),
            mtime_ms: None,
            offset: None,
            data: None,
            files: None,
            caps: None,
            page: None,
            pages: None,
        }
    }

    /// Ask the peer to send one file (v0.2). `resume_from` is the
    /// receiver's already-received byte count for this path
    /// (Phase 2, #10): a peer that supports resume starts its
    /// chunks there; a peer that does not ignores the field and
    /// sends from 0, as before. 0 is encoded as absent, so a fresh
    /// request is byte-identical to the pre-resume form.
    pub fn file_request(origin: &str, seq: u64, ts_ms: u64, path: &str, resume_from: u64) -> Self {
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
            offset: if resume_from > 0 {
                Some(resume_from)
            } else {
                None
            },
            data: None,
            files: None,
            caps: None,
            page: None,
            pages: None,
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
            page: None,
            pages: None,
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
            page: None,
            pages: None,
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
            page: None,
            pages: None,
        }
    }

    pub fn file_delete(origin: &str, seq: u64, ts_ms: u64, path: &str, deleted_ms: u64) -> Self {
        Self::file_delete_with_target(origin, seq, ts_ms, path, deleted_ms, None)
    }

    /// Like `file_delete`, but carries the hash of the version being
    /// deleted (the last content both sides agreed on, Round 2,
    /// #32) in the existing optional `hash` field: the receiver
    /// only applies the delete while its disk copy still holds that
    /// version. No wire version bump: the field is `#[serde(default)]`
    /// and an older peer ignores `hash` on a FileDelete (its reader
    /// only reads `path` + `mtime_ms`), while a newer peer treats a
    /// missing target as "unknown" and falls back to the agreement
    /// rule — the same additive-optional-field compat rule as the
    /// heartbeat-ACK capability.
    pub fn file_delete_with_target(
        origin: &str,
        seq: u64,
        ts_ms: u64,
        path: &str,
        deleted_ms: u64,
        target_hash: Option<&str>,
    ) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: MessageType::FileDelete,
            origin: origin.to_string(),
            seq,
            ts_ms,
            text: None,
            hash: target_hash.map(|h| h.to_string()),
            path: Some(path.to_string()),
            size: None,
            mtime_ms: Some(deleted_ms),
            offset: None,
            data: None,
            files: None,
            caps: None,
            page: None,
            pages: None,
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
    fn probe_hello_is_distinct_from_legacy_and_sync_handshakes() {
        let probe = Envelope::hello_caps("peer", 0, 1, CAP_PROBE_ONLY);
        let (decoded, _) = decode(&encode(&probe).unwrap()).unwrap().unwrap();
        assert!(decoded.is_probe_hello());
        assert!(!Envelope::hello("peer", 0, 1).is_probe_hello());
        assert!(!Envelope::hello_caps("peer", 0, 1, CAP_FILE_SYNC).is_probe_hello());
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
        // FileAck is bookkeeping about a committed file, not file
        // content: it must still apply while paused (Round 2, #36).
        assert!(!MessageType::FileAck.is_file_type());
    }

    #[test]
    fn is_image_type_covers_only_clipboard_image() {
        assert!(MessageType::ClipboardImage.is_image_type());
        assert!(!MessageType::ClipboardText.is_image_type());
        assert!(!MessageType::Hello.is_image_type());
        assert!(!MessageType::Pong.is_image_type());
        assert!(!MessageType::FileChunk.is_image_type());
        assert!(!MessageType::FileAck.is_image_type());
        assert!(!MessageType::Unknown.is_image_type());
    }

    #[test]
    fn file_ack_round_trips_and_carries_committed_version() {
        // Round 2, #36: the ack names the committed path + hash, so
        // the sender can tell "saved by the peer" from merely sent.
        let env = Envelope::file_ack("dev-a", 7, 1_700_000_000_000, "a/b.txt", "deadbeef", 1234);
        assert_eq!(env.msg_type, MessageType::FileAck);
        assert!(!env.is_file_type());
        let frame = encode(&env).unwrap();
        let (decoded, consumed) = decode(&frame).unwrap().unwrap();
        assert_eq!(consumed, frame.len());
        assert_eq!(decoded.msg_type, MessageType::FileAck);
        assert_eq!(decoded.path.as_deref(), Some("a/b.txt"));
        assert_eq!(decoded.hash.as_deref(), Some("deadbeef"));
        assert_eq!(decoded.size, Some(1234));
    }

    #[test]
    fn manifest_page_fields_are_absent_on_a_plain_manifest() {
        // A manifest that fits in one frame is byte-identical to the
        // pre-#36 form: no `page`/`pages` keys on the wire, and an
        // old-style manifest (no such keys) parses with None.
        let manifest = Envelope::file_manifest("dev", 1, 100, vec![]);
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(!json.contains("\"page\""));
        assert!(!json.contains("\"pages\""));
        let old_style: Envelope = serde_json::from_str(
            r#"{"v":1,"type":"file_manifest","origin":"dev","seq":1,"ts_ms":100,"files":[]}"#,
        )
        .unwrap();
        assert_eq!(old_style.page, None);
        assert_eq!(old_style.pages, None);
        // A paged manifest carries both fields, and they round-trip.
        let paged = Envelope::file_manifest_paged(
            "dev",
            2,
            100,
            vec![FileEntry {
                path: "a.txt".to_string(),
                size: 3,
                hash: "abc".to_string(),
                mtime_ms: 1,
            }],
            1,
            3,
        );
        assert_eq!(paged.page, Some(1));
        assert_eq!(paged.pages, Some(3));
        let frame = encode(&paged).unwrap();
        let (decoded, _) = decode(&frame).unwrap().unwrap();
        assert_eq!(decoded.page, Some(1));
        assert_eq!(decoded.pages, Some(3));
    }

    fn manifest_entry(i: usize) -> FileEntry {
        FileEntry {
            path: format!("dir/file-{i:05}.txt"),
            size: 1000 + i as u64,
            hash: format!("{i:064x}"),
            mtime_ms: 1_700_000_000_000 + i as u64,
        }
    }

    #[test]
    fn paginate_manifest_single_page_when_it_fits() {
        // A small manifest, and an empty one, stay one page — the
        // sender sends them as a plain FileManifest, as before.
        assert_eq!(paginate_manifest("dev-a", &[], MAX_FRAME_BYTES).len(), 1);
        assert!(paginate_manifest("dev-a", &[], MAX_FRAME_BYTES)[0].is_empty());
        let files: Vec<FileEntry> = (0..10).map(manifest_entry).collect();
        let pages = paginate_manifest("dev-a", &files, MAX_FRAME_BYTES);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0], files);
    }

    #[test]
    fn paginate_manifest_splits_by_exact_encoded_size() {
        // Round 2, #36: with a small frame budget a 200-entry
        // manifest splits into pages that each fit, keep every entry
        // exactly once, and preserve order.
        let files: Vec<FileEntry> = (0..200).map(manifest_entry).collect();
        let budget = 4096;
        let pages = paginate_manifest("dev-a", &files, budget);
        assert!(
            pages.len() > 1,
            "200 entries must not fit in one 4 KiB page"
        );
        let mut seen: Vec<FileEntry> = Vec::new();
        for page in &pages {
            // Each page's real envelope fits the budget (64 bytes of
            // headroom are kept for seq/ts digit growth).
            let frame = encode(&Envelope::file_manifest("dev-a", 1, 100, page.clone())).unwrap();
            assert!(frame.len() <= budget);
            seen.extend(page.iter().cloned());
        }
        assert_eq!(seen, files);
    }

    #[test]
    fn paginate_manifest_oversize_single_entry_gets_its_own_page() {
        // One entry that cannot fit even alone still gets its own
        // page (its send fails loudly, like today's whole-manifest
        // failure) instead of taking the other entries down with it.
        let huge = FileEntry {
            path: "x".repeat(5000),
            size: 1,
            hash: "abc".to_string(),
            mtime_ms: 1,
        };
        let files = vec![manifest_entry(0), huge, manifest_entry(1)];
        let pages = paginate_manifest("dev-a", &files, 4096);
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].len(), 1);
        assert_eq!(pages[1].len(), 1);
        assert_eq!(pages[2].len(), 1);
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

    #[test]
    fn file_request_resume_offset_round_trips_and_zero_is_absent() {
        // A fresh request (offset 0) is byte-identical to the
        // pre-resume form: no `offset` field on the wire, so an old
        // peer sees exactly what it saw before.
        let fresh = Envelope::file_request("dev", 1, 100, "a.txt", 0);
        assert_eq!(fresh.offset, None);
        let json = serde_json::to_string(&fresh).unwrap();
        assert!(!json.contains("offset"));
        // A resume request carries the receiver's offset, and an old
        // peer parsing it just ignores the unknown-to-it field
        // (serde default): the same JSON without the field parses
        // back to offset None.
        let resumed = Envelope::file_request("dev", 2, 100, "a.txt", 1_048_576);
        assert_eq!(resumed.offset, Some(1_048_576));
        let frame = encode(&resumed).unwrap();
        let (decoded, _) = decode(&frame).unwrap().unwrap();
        assert_eq!(decoded.offset, Some(1_048_576));
        let old_style: Envelope = serde_json::from_str(
            r#"{"v":1,"type":"file_request","origin":"dev","seq":2,"ts_ms":100,"path":"a.txt"}"#,
        )
        .unwrap();
        assert_eq!(old_style.offset, None);
    }

    #[test]
    fn write_timeout_floor_for_small_frames() {
        // A tiny frame (Ping, Pong, clipboard) never gets more than
        // the old 1500 ms, measured or not — a dead peer still
        // cannot hold the connection lock longer than before.
        assert_eq!(write_timeout_for(200, None), Duration::from_millis(1_500));
        assert_eq!(
            write_timeout_for(200, Some(10_000_000)),
            Duration::from_millis(1_500)
        );
    }

    #[test]
    fn write_timeout_scales_with_frame_and_bandwidth() {
        // A 64 KiB chunk frame is ~87 KiB of JSON. Unmeasured it
        // gets ~11 s (2x at the assumed 16 KiB/s floor + slack) —
        // comfortably over the ~2.9 s a 30 KB/s link needs for it,
        // which is the #9 acceptance case.
        let chunk_frame = 87 * 1024;
        let unmeasured = write_timeout_for(chunk_frame, None);
        assert!(unmeasured > Duration::from_secs(3));
        assert!(unmeasured < Duration::from_secs(12));
        // Measured slow link: 30 KB/s -> ~6 s for the same frame.
        let at_30k = write_timeout_for(chunk_frame, Some(30 * 1024));
        assert!(at_30k > Duration::from_secs(3));
        assert!(at_30k < unmeasured);
        // Measured fast link: the floor still applies, never less.
        assert_eq!(
            write_timeout_for(chunk_frame, Some(100 * 1024 * 1024)),
            Duration::from_millis(1_500)
        );
    }

    #[test]
    fn write_timeout_is_capped_never_infinite() {
        // A huge frame on a near-dead link caps at 30 s, never more:
        // the wait stays bounded, and resume (not a longer wait)
        // is what makes progress below ~1 KB/s.
        assert_eq!(
            write_timeout_for(4 * 1024 * 1024, Some(100)),
            WRITE_TIMEOUT_MAX
        );
        assert_eq!(write_timeout_for(87 * 1024, Some(1)), WRITE_TIMEOUT_MAX);
        assert!(WRITE_TIMEOUT_MAX <= Duration::from_secs(30));
    }

    #[test]
    fn envelope_frame_bytes_estimates_payloads() {
        let ping = Envelope::ping("dev", 1, 100);
        assert_eq!(envelope_frame_bytes(&ping), 256);
        let chunk = Envelope::file_chunk("dev", 1, 100, "a.bin", 0, &"x".repeat(1000));
        assert_eq!(envelope_frame_bytes(&chunk), 1256);
        let manifest = Envelope::file_manifest(
            "dev",
            1,
            100,
            vec![FileEntry {
                path: "a.txt".to_string(),
                size: 3,
                hash: "abc".to_string(),
                mtime_ms: 1,
            }],
        );
        assert_eq!(envelope_frame_bytes(&manifest), 456);
    }

    #[test]
    fn send_ewma_seeds_then_blends_and_skips_noise() {
        // First real sample seeds the average.
        let seeded = update_send_ewma(None, 65_536, Duration::from_millis(1000));
        assert_eq!(seeded, Some(65_536));
        // A sub-millisecond sample is noise: the value is unchanged.
        assert_eq!(
            update_send_ewma(seeded, 65_536, Duration::from_micros(100)),
            seeded
        );
        // A second sample at half the speed blends 0.7 / 0.3.
        let blended = update_send_ewma(seeded, 32_768, Duration::from_millis(1000)).unwrap();
        assert_eq!(blended, (65_536f64 * 0.7 + 32_768f64 * 0.3) as u64);
        // An empty send leaves the value alone.
        assert_eq!(
            update_send_ewma(seeded, 0, Duration::from_millis(1000)),
            seeded
        );
        assert_eq!(update_send_ewma(None, 0, Duration::from_secs(1)), None);
    }

    #[test]
    fn chunk_bytes_for_prefers_full_chunks_when_fast_or_unmeasured() {
        assert_eq!(chunk_bytes_for(None, 1_000_000), FILE_CHUNK_BYTES);
        assert_eq!(
            chunk_bytes_for(Some(10 * 1024 * 1024), 1_000_000),
            FILE_CHUNK_BYTES
        );
        // ~1 s per frame at the measured rate: 30 KB/s -> 30 KiB.
        assert_eq!(chunk_bytes_for(Some(30 * 1024), 1_000_000), 30 * 1024);
        // The floor is 8 KiB, even on a near-dead link.
        assert_eq!(chunk_bytes_for(Some(100), 1_000_000), FILE_CHUNK_MIN_BYTES);
        assert_eq!(chunk_bytes_for(Some(0), 1_000_000), FILE_CHUNK_BYTES);
    }

    #[test]
    fn chunk_bytes_for_keeps_big_files_under_the_bulk_cap() {
        // A 256 MiB file at 5 KB/s would want 8 KiB chunks (32,768
        // envelopes, over the 8192 bulk cap — the oldest would be
        // dropped mid-stream). The count guard lifts the chunk to
        // ~33 KiB so the whole file stays under ~8000 envelopes.
        let chunk = chunk_bytes_for(Some(5 * 1024), MAX_FILE_BYTES);
        assert!(chunk >= 32 * 1024 && chunk <= FILE_CHUNK_BYTES as usize);
        assert!(MAX_FILE_BYTES.div_ceil(chunk as u64) <= 8000);
        // A small file is unaffected by the guard.
        assert_eq!(
            chunk_bytes_for(Some(5 * 1024), 1_000_000),
            FILE_CHUNK_MIN_BYTES
        );
    }
}
