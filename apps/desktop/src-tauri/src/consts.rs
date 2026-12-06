//! Shared tuning constants for the desktop app.
//!
//! Timeouts, queue caps and retry limits that more than one module
//! reads. Values are behaviour, not style — changing one changes
//! sync behaviour, so they live in one place with their rationale
//! instead of scattered through the modules that use them.

use macwinsync_core::protocol::WRITE_TIMEOUT_MIN;
use std::time::Duration;

/// Cap on simultaneous sync connections (finding 7).
pub(crate) const MAX_SYNC_CONNECTIONS: usize = 16;

/// Connect timeout for a peer (finding 3).
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Idle timeout on a sync connection (finding 7).
pub(crate) const SYNC_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Read poll interval on a registered sync connection. The reader
/// thread blocks in `recv_envelope` while holding the connection lock,
/// so this interval is also the longest the sender worker can be made
/// to wait before writing one envelope. At 500 ms every 64 KiB chunk
/// waited out a full poll and file sync topped out near 60 KB/s; 50 ms
/// raises that ceiling ~10x for 20 wake-ups a second.
pub(crate) const READ_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// How long the reader sleeps after a poll timeout, before taking the
/// connection mutex again.
///
/// Reader and sender share one `Mutex<Stream>` (TLS state cannot be
/// split). On macOS the reader won the re-lock race on essentially
/// every cycle: it unlocks and immediately locks again while the sender
/// is still being woken, so the sender starved. Measured with the
/// diagnostics below: a clipboard envelope was queued at 578685 and
/// only left the socket at 592303 — 14.4 s later, while the reader sat
/// in `__psynch_mutexwait` for 42 % of the samples. Yielding a couple
/// of milliseconds per 50 ms poll costs ~4 % file throughput and hands
/// the lock to the sender deterministically.
pub(crate) const READ_YIELD: Duration = Duration::from_millis(2);

/// Sender-worker wait when the outboxes are empty (or the only queued
/// peer is unreachable): cheap, and the heartbeat check does not need
/// to run more often.
pub(crate) const IDLE_WAIT: Duration = Duration::from_millis(200);

/// Sender-worker wait when file bytes moved on the previous tick. The
/// bulk queue is drained 256 KiB per loop iteration, so sitting out the
/// full `IDLE_WAIT` between iterations capped file sync at ~320 KB/s
/// (one 64 KiB chunk per 200 ms). Looping back immediately lets the
/// budget run back to back.
pub(crate) const BULK_BUSY_WAIT: Duration = Duration::from_millis(5);

/// Write timeout floor on a sync connection (Phase 2, #9: this is
/// now the FLOOR of the adaptive write timeout, not a fixed value —
/// see `protocol::write_timeout_for`). The reader thread blocks in a
/// read while holding the connection mutex, and the sender worker takes
/// the same mutex to write; with no write timeout a full TCP window
/// deadlocks the pair (writer holds the lock, peer's reader starves,
/// neither side drains — observed as a multi-minute stall mid-transfer
/// with the sender parked in `write_all`). A bounded write turns that
/// permanent stall into one clean reconnect: the envelope stays at the
/// queue head and is sent again after the reconnect. That retry is
/// safe — a partial frame is discarded with the dropped connection,
/// and a full frame that was already delivered and processed is
/// re-sent once, which is harmless for these envelope types
/// (clipboard set and file chunks are idempotent; a manifest is
/// re-applied). The sender worker sets the per-envelope timeout
/// before each write (`send_envelope_timed`): small frames keep this
/// 1500 ms floor, a 64 KiB chunk frame on a slow link gets up to
/// `WRITE_TIMEOUT_MAX` (30 s), and a link sustaining under ~43 KB/s
/// can now complete a chunk instead of looping (timeout → drop →
/// resend); an interrupted transfer resumes from its breakpoint
/// instead of restarting from 0 (Phase 2, #10).
pub(crate) const WRITE_TIMEOUT: Duration = WRITE_TIMEOUT_MIN;

/// Failed pairing attempts before the window is force-closed (finding 4).
pub(crate) const MAX_PAIRING_FAILURES: u32 = 5;

/// How long the status window shows "Waking up… reconnecting" after
/// a wake is detected (Phase 1, #1). The recovery itself (drop conns
/// -> re-register -> probe) usually finishes in a few seconds; the
/// window covers a slow probe pass (3 s per address per peer) without
/// leaving the pill stuck if a probe thread is debounced away. It is
/// a display window only — recovery does not stop when it expires.
pub(crate) const RECONNECTING_WINDOW_MS: u64 = 15_000;

/// Outbox capacity in the sender worker (finding 3).
pub(crate) const OUTBOX_CAP: usize = 10;

/// Bulk (file) outbox capacity per peer (v0.2). A 256 MiB file is
/// ~4,100 chunks; the cap bounds memory when a peer is offline, and
/// a dropped chunk aborts cleanly at the receiver and retries on the
/// next manifest exchange.
pub(crate) const BULK_CAP: usize = 8192;
