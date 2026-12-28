//! Shared application state: `AppState` and the connection plumbing
//! it is typed on (`SharedConn`, `ReadWrite`, `ClosedStream`).
//!
//! # Lock ordering
//!
//! `AppState` holds one `Mutex` per field, plus a few atomics. The
//! rules below are what Phases 0–2 established; a new lock must
//! follow them, not invent its own order.
//!
//! 1. Never hold two `AppState` locks at once. Take one lock, copy
//!    what you need, drop the guard, then take the next. The one
//!    exception is a deliberate handoff, documented at the call site.
//! 2. `conns` is cloned first and its guard dropped; each connection
//!    lock is then taken on its own (see `drop_all_conns`). A reader
//!    thread holds its connection lock for at most
//!    `READ_POLL_TIMEOUT`, so a blocking take on it is bounded.
//! 3. `send_bps` is taken on its own, never while holding another
//!    `AppState` lock — the sender worker updates it after releasing
//!    the connection lock, and the file sender reads it before
//!    queueing.
//! 4. Capability maps (`peer_file_caps`, `peer_image_caps`,
//!    `peer_pong_caps`) are released before any send: a manifest or
//!    Hello reply is queued only after the caps guard is dropped.
//! 5. A poisoned lock is recovered, never fatal: `lock_or_recover`
//!    takes the guarded value and logs a warn through the file
//!    logger (Phase 0, Issue #3).

use crate::logger::lock_or_recover;
use crate::logger::FileLogger;
use crate::sender::FileTransferRequest;
use crate::util::short_id;
use macwinsync_core::crypto::PairingCode;
use macwinsync_core::device::DeviceIdentity;
use macwinsync_core::discovery::{DiscoveredPeer, Discovery};
use macwinsync_core::filesync::FileEngine;
use macwinsync_core::history::{
    looks_like_secret, prune_expired, record as record_history_entry, HistoryEntry, HistoryKind,
};
use macwinsync_core::protocol::{
    paginate_manifest, update_send_ewma, Envelope, HeartbeatState, PeerFileCaps, PeerHeartbeatCaps,
    PeerImageCaps, MAX_FRAME_BYTES,
};
use macwinsync_core::store::Store;
use macwinsync_core::sync::SyncEngine;
use macwinsync_core::transport::{TlsClientStream, TlsServerStream};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::MenuItem;

/// Read + Write as a single trait: a trait object allows only one
/// non-auto trait, so `dyn Read + Write` does not compile. This erases
/// the client/server stream types into one shared connection type.
///
/// `set_write_timeout` sets the socket's SO_SNDTIMEO when the
/// underlying transport is a socket (Phase 2, #9): the sender worker
/// sets a per-envelope adaptive timeout before each write, so a slow
/// link can deliver a 64 KiB chunk frame. The default is a no-op for
/// streams without a socket (ClosedStream). The blanket impl is
/// deliberately NOT used here: each stream type gets an explicit impl
/// so the TLS streams can reach their inner TcpStream.
pub(crate) trait ReadWrite: Read + Write {
    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        let _ = timeout;
        Ok(())
    }
}

impl ReadWrite for TlsClientStream {
    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.get_ref().set_write_timeout(timeout)
    }
}

impl ReadWrite for TlsServerStream {
    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.get_ref().set_write_timeout(timeout)
    }
}

impl ReadWrite for ClosedStream {}

/// One live sync connection, shared between the sender worker (writes)
/// and its reader thread (reads). Both directions run on the same TLS
/// stream — a peer no longer has to dial back for its data to arrive.
/// The boxed `dyn ReadWrite` erases the client/server stream types
/// so inbound and outbound connections share one map.
pub(crate) type SharedConn = Arc<Mutex<Box<dyn ReadWrite + Send>>>;

/// Stand-in stream used to close a live connection from the outside.
///
/// Replacing the real stream with this one and dropping the original
/// shuts the socket down; the reader thread then sees EOF
/// (`read` → `Ok(0)`) instead of blocking until its next poll timeout.
/// This is how `remove_peer` makes a deleted device stop talking
/// immediately rather than at the next reconnect.
pub(crate) struct ClosedStream;

impl Read for ClosedStream {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
}

impl Write for ClosedStream {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "connection removed",
        ))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) struct AppState {
    pub(crate) input: crate::input::Gate,
    pub(crate) streamed: crate::streamed::Transfers,
    pub(crate) store: Store,
    pub(crate) identity: DeviceIdentity,
    pub(crate) engine: Mutex<SyncEngine>,
    /// peer id -> all known socket addresses, IPv4 first (finding 6)
    pub(crate) peers: Mutex<HashMap<String, Vec<SocketAddr>>>,
    /// Current mDNS announcements for the UI, separate from remembered dial addresses.
    pub(crate) discovered_devices: Mutex<HashMap<String, DiscoveredPeer>>,
    pub(crate) pairing_code: Mutex<PairingCode>,
    /// Pairing is only accepted while `now_ms < pairing_open_until`.
    /// The user opens this window from the tray menu or status window
    /// (60 s).
    pub(crate) pairing_open_until: Mutex<u64>,
    /// Failed pairing attempts in the current window (finding 4).
    pub(crate) pairing_failures: Mutex<u32>,
    /// Single-use gate for the pairing window (Round 2, #35): held
    /// from the code/window check through the pinning and the
    /// code rotation/close, so one code authorises exactly one
    /// pairing — two simultaneous requests with the same code cannot
    /// both pass the check before either consumes it. `allow_pairing`
    /// does not take it: re-opening the window is a fresh user
    /// authorisation, and a request already past the check under the
    /// old window is still that window's single use.
    pub(crate) pairing_gate: Mutex<()>,
    /// Channel to the sender worker thread (finding 3).
    pub(crate) send_tx: Mutex<Option<std::sync::mpsc::Sender<Envelope>>>,
    /// The tray "Pause sync" item, so its label can flip (nit 18).
    pub(crate) pause_item: Mutex<Option<MenuItem<tauri::Wry>>>,
    /// Live sync connections, for the cap (finding 7).
    pub(crate) sync_connections: AtomicUsize,
    /// Live pairing connections, for the cap (NEW-4).
    pub(crate) pairing_connections: AtomicUsize,
    /// Effective sync folder (settings override or the default).
    pub(crate) sync_folder: Mutex<PathBuf>,
    /// Live sync connections per peer id (inbound + outbound).
    pub(crate) peer_live: Mutex<HashMap<String, usize>>,
    /// Last reachability probe per peer id: (reachable, checked_at_ms).
    pub(crate) peer_probe: Mutex<HashMap<String, (bool, u64)>>,
    /// True while a probe pass is running (debounce).
    pub(crate) probing: AtomicBool,
    /// In-app log ring buffer (shown in the status window).
    pub(crate) logs: Mutex<VecDeque<LogEntry>>,
    /// Live sync connections per peer id (first connection wins; a
    /// second one is dropped). Shared between the sender worker and
    /// the per-connection reader threads.
    pub(crate) conns: Mutex<HashMap<String, SharedConn>>,
    /// Last clipboard sync overall: (ms, "sent" | "received").
    pub(crate) last_sync: Mutex<(u64, String)>,
    /// Last clipboard sync per peer id: (ms, "sent" | "received").
    pub(crate) peer_last_sync: Mutex<HashMap<String, (u64, String)>>,
    /// Envelopes waiting in the sender worker's outbox (all peers).
    pub(crate) outbox_depth: AtomicUsize,
    /// Clipboard envelopes dropped from a full per-peer outbox
    /// since start (Phase 3, #11): each one is a user copy lost
    /// while its peer was offline. Shown in the status window and
    /// the log, so a lost copy is never silent.
    pub(crate) clipboard_dropped_total: AtomicU64,
    /// File sync engine (v0.2): manifests, tombstones, transfers.
    pub(crate) file_engine: Mutex<FileEngine>,
    /// Sequence numbers for file envelopes (clipboard has its own).
    pub(crate) file_seq: AtomicU64,
    /// Outgoing file envelopes, by target peer id. Producers: the
    /// file scanner (local changes, manifests) and the reader threads
    /// (FileRequest replies, DeleteRemote). Consumer: sender worker.
    pub(crate) file_tx: std::sync::mpsc::Sender<(String, Envelope)>,
    /// Outgoing file-transfer tasks, by target peer id (Round 2,
    /// #36): one task per file, worked by the sender worker on
    /// demand instead of one envelope per chunk. Producers: the file
    /// scanner (local Upsert) and the reader threads (FileRequest).
    pub(crate) file_task_tx: std::sync::mpsc::Sender<FileTransferRequest>,
    /// Files whose FileDone we wrote but whose FileAck has not
    /// arrived yet (Round 2, #36): (peer id, path). "Sent" is not
    /// "saved by the peer" until the ack clears the entry; a peer
    /// that never acks (an old build) leaves the entry until the
    /// next manifest cycle re-drives the file.
    pub(crate) files_awaiting_save: Mutex<std::collections::HashSet<(String, String)>>,
    /// Files fully sent (FileDone written) since start (Round 2, #36).
    pub(crate) files_sent_total: AtomicU64,
    /// Files the peer confirmed saved (FileAck) since start.
    pub(crate) files_saved_total: AtomicU64,
    /// Sync-folder generation (Round 2, #38): bumped every time the
    /// sync folder changes. The scanner and the sender worker watch
    /// it — a change means the old folder's cached manifests and
    /// queued file tasks/envelopes must be discarded, never applied
    /// to the new folder.
    pub(crate) sync_root_gen: AtomicU64,
    /// Clipboard queue wait per peer id, ms (Round 2, #36): (last
    /// observed wait, max observed wait). The wait is measured from
    /// the envelope reaching the sender worker to the send — a paste
    /// that queued behind a big file transfer is measurable in the
    /// status window instead of only felt.
    pub(crate) clipboard_wait_ms: Mutex<HashMap<String, (u64, u64)>>,
    /// Rotating log file on disk (C8). Shared (`Arc`) so the panic
    /// hook installed in `main()` can write to it before the state
    /// exists (Phase 0, Issue #3).
    pub(crate) file_logger: Arc<FileLogger>,
    /// File-sync capability per peer id, learned from Hello caps and
    /// file envelopes (A1). File traffic is gated on this.
    pub(crate) peer_file_caps: Mutex<HashMap<String, PeerFileCaps>>,
    /// Clipboard-image capability per peer id (v0.4), same pattern as
    /// file caps. Image traffic is gated on this.
    pub(crate) peer_image_caps: Mutex<HashMap<String, PeerImageCaps>>,
    /// Pong capability per peer id, learned from Hello caps and from
    /// a received Pong (Phase 1, #6). Only a peer that advertised
    /// it is expected to answer Pings; a legacy peer (v0.4.2 and
    /// earlier) never sends Pong and must never be dropped for
    /// missing one.
    pub(crate) peer_pong_caps: Mutex<HashMap<String, PeerHeartbeatCaps>>,
    /// Per-connection heartbeat seq tracking per peer id (Phase 1,
    /// #6): last Ping seq sent, last Pong seq received, Pings still
    /// unanswered. A Pong-capable peer is dropped after
    /// MAX_MISSED_HEARTBEATS unanswered Pings.
    pub(crate) peer_heartbeat: Mutex<HashMap<String, HeartbeatState>>,
    /// Per-peer measured send bandwidth, bytes/s (Phase 2, #9):
    /// the sender worker updates it after each successful envelope
    /// write (EWMA, see `protocol::update_send_ewma`), and the file
    /// sender reads it to size chunks for slow peers
    /// (`protocol::chunk_bytes_for`) and to scale the per-envelope
    /// write timeout. Survives reconnects (it describes the link,
    /// not the connection); cleared when a peer is unpaired.
    /// Lock order: taken on its own, never while holding another
    /// AppState lock — the worker updates it after releasing the
    /// connection lock, and the sender reads it before queueing.
    pub(crate) send_bps: Mutex<HashMap<String, u64>>,
    /// Peers that send heartbeats (Phase 1, #6): a peer proves it
    /// by advertising any caps field in its Hello (v0.3+) or by
    /// sending us a Ping. Send-side activity only counts toward
    /// `connected` for peers NOT in this set — a pre-0.3 peer never
    /// sends a heartbeat, so a successful send is the only
    /// liveness signal it has; for every newer peer, liveness is
    /// receive-only (a zombie peer's TCP still accepts our writes).
    pub(crate) peer_sends_heartbeat: Mutex<std::collections::HashSet<String>>,
    /// Peers already warned about a dropped clipboard image (v0.4).
    /// Lives in AppState, not the sender worker, so it clears with
    /// the caps on disconnect and on a fresh Hello — a peer that
    /// upgrades then downgrades must warn again instead of dropping
    /// images silently (review S7).
    pub(crate) image_drop_warned: Mutex<std::collections::HashSet<String>>,
    /// Clipboard history, newest first (v0.4). Local only, capped,
    /// persisted to history.json on every record.
    pub(crate) history: Mutex<VecDeque<HistoryEntry>>,
    /// Suspected-secret clips dropped from history since start
    /// (Phase 2, Issue #5): the status window shows the count, so a
    /// filtered clip is visible instead of silently missing.
    pub(crate) history_secret_dropped: AtomicU64,
    /// The tray "Start at login" item, so its label can flip (v0.4).
    pub(crate) autostart_item: Mutex<Option<MenuItem<tauri::Wry>>>,
    /// ms of the last envelope sent to or received from each peer
    /// (B4/B5). Drives the recency-based `connected` flag.
    pub(crate) peer_last_activity: Mutex<HashMap<String, u64>>,
    /// mDNS discovery session, kept so the wake / network-change
    /// handlers can re-register it with fresh addresses (Phase 1,
    /// #1/#2). None when discovery never started.
    pub(crate) discovery: Mutex<Option<Discovery>>,
    /// The address set currently advertised via mDNS (Phase 1, #2).
    /// The network watcher compares fresh enumeration against this;
    /// a mismatch means the Wi-Fi / DHCP address changed and the
    /// service must be re-registered.
    pub(crate) advertised_addrs: Mutex<Vec<IpAddr>>,
    pub(crate) wake_detector: Mutex<macwinsync_core::wake::WakeDetector>,
    /// ms until which the status window shows "Waking up…
    /// reconnecting" (Phase 1, #1). Set by the wake handler; read
    /// by `get_status`. A deadline, not a flag, so no thread ever
    /// has to remember to clear it.
    pub(crate) reconnecting_until_ms: AtomicU64,
    /// Set by the wake / network-change handlers; the sender worker
    /// clears its per-peer exponential backoff (`backoffs:
    /// HashMap<String, ReconnectBackoff>`) on its next iteration
    /// (Phase 1, #1/#2, #8). The backoff itself stays local to the
    /// worker — this flag is the only cross-thread signal, so no
    /// lock ordering changes.
    pub(crate) reset_backoff: AtomicBool,
    /// Set by the wake handler; the file scanner runs a scan
    /// immediately instead of waiting out its 2 s tick, and forces
    /// a manifest send (Phase 1, #1).
    pub(crate) scan_now: AtomicBool,
    /// Set by the wake handler; the clipboard watcher re-reads the
    /// clipboard into its baseline without sending, so pre-sleep
    /// content is not re-sent as if it were a fresh copy
    /// (Phase 1, #1).
    pub(crate) rebaseline_clipboard: AtomicBool,
}

impl AppState {
    pub(crate) fn is_paused(&self) -> bool {
        lock_or_recover(&self.engine, "engine", &self.file_logger).is_paused()
    }

    /// Append a line to the in-app log (oldest drops off past the cap)
    /// and to the log file on disk.
    pub(crate) fn push_log(&self, level: &str, message: String) {
        let ts_ms = macwinsync_core::now_ms();
        {
            let mut logs = lock_or_recover(&self.logs, "logs", &self.file_logger);
            logs.push_back(LogEntry {
                ts_ms,
                level: level.to_string(),
                message: message.clone(),
            });
            while logs.len() > MAX_LOG_ENTRIES {
                logs.pop_front();
            }
        }
        self.file_logger
            .write_line(&format!("[{ts_ms}] [{level}] {message}"));
    }

    /// Record that a sync connection to this peer just opened.
    /// Logs only on the 0 -> 1 transition (one peer can hold two
    /// connections at once, inbound + outbound).
    fn mark_peer_live(&self, peer_id: &str) {
        let first = {
            let mut live = lock_or_recover(&self.peer_live, "peer_live", &self.file_logger);
            let n = live.entry(peer_id.to_string()).or_insert(0);
            *n += 1;
            *n == 1
        };
        if first {
            self.push_log("info", format!("connected to peer {}", short_id(peer_id)));
        }
    }

    /// Record that a sync connection to this peer just closed.
    /// Logs only on the 1 -> 0 transition.
    pub(crate) fn unmark_peer_live(&self, peer_id: &str) {
        let gone = {
            let mut live = lock_or_recover(&self.peer_live, "peer_live", &self.file_logger);
            match live.get_mut(peer_id) {
                Some(n) => {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        live.remove(peer_id);
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        };
        if gone {
            self.push_log(
                "info",
                format!("disconnected from peer {}", short_id(peer_id)),
            );
        }
    }

    /// Refresh a peer's last-seen time to now (a sync connection just
    /// opened to or from it), so the status window shows when it was
    /// last actually reachable instead of only the pairing time.
    fn touch_peer_seen(&self, peer_id: &str) {
        if let Some(mut d) = self
            .store
            .load_paired()
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.id == peer_id)
        {
            d.last_seen_ms = macwinsync_core::now_ms();
            let _ = self.store.upsert_paired(d);
        }
    }

    /// Register a connection for a peer. First wins — a second
    /// connection (e.g. both sides dialled at the same moment) is
    /// dropped by the caller. Marks the peer live and refreshes
    /// last-seen on success.
    ///
    /// First-wins is the backstop, not the plan: the deterministic
    /// tie-break in `connect_and_register` (Issue #12 — only the
    /// larger device id dials) normally prevents a second connection
    /// from existing at all. A duplicate can still arrive from an
    /// old peer that dials unconditionally; first-wins drops it
    /// exactly as before, with no redial loop (the loser backs off
    /// like any other failed dial).
    pub(crate) fn register_conn(&self, peer_id: &str, conn: SharedConn) -> bool {
        {
            let mut conns = lock_or_recover(&self.conns, "conns", &self.file_logger);
            if conns.contains_key(peer_id) {
                return false;
            }
            conns.insert(peer_id.to_string(), conn);
        }
        self.mark_peer_live(peer_id);
        self.touch_peer_seen(peer_id);
        // A fresh connection starts with a manifest exchange, so the
        // peer learns what we have (and what we deleted) right away.
        self.send_manifest_to(peer_id);
        true
    }

    pub(crate) fn get_conn(&self, peer_id: &str) -> Option<SharedConn> {
        lock_or_recover(&self.conns, "conns", &self.file_logger)
            .get(peer_id)
            .cloned()
    }

    /// Drop the registered connection, but only if it is still the one
    /// in the map (a newer connection may have replaced it).
    pub(crate) fn drop_conn(&self, peer_id: &str, conn: &SharedConn) {
        let removed = {
            let mut conns = lock_or_recover(&self.conns, "conns", &self.file_logger);
            let same = conns
                .get(peer_id)
                .map(|c| Arc::ptr_eq(c, conn))
                .unwrap_or(false);
            if same {
                conns.remove(peer_id);
                true
            } else {
                false
            }
        };
        if removed {
            self.input.sync_lost(peer_id);
            self.unmark_peer_live(peer_id);
            // Review fix (v0.3.0): capability is per-connection, not
            // per-process. A peer that reconnects as an older build
            // (same device id) must re-prove file support from its
            // Hello caps or its first file envelope; a stale
            // capable=true would send it a FileManifest its reader
            // cannot parse — the exact bug this batch fixes.
            // (Do NOT clear in register_conn: it runs after
            // note_peer_hello in handle_sync_connection and would
            // wipe just-learned caps.)
            // Same for image capability (v0.4): a v0.3.4 peer
            // re-connecting must not be sent ClipboardImage envelopes
            // it parses as Unknown and drops.
            lock_or_recover(&self.peer_file_caps, "peer_file_caps", &self.file_logger)
                .remove(peer_id);
            lock_or_recover(&self.peer_image_caps, "peer_image_caps", &self.file_logger)
                .remove(peer_id);
            // And the warn-once flag with it, so the next
            // connection warns again if the peer still cannot
            // receive images (review S7).
            lock_or_recover(
                &self.image_drop_warned,
                "image_drop_warned",
                &self.file_logger,
            )
            .remove(peer_id);
            // Heartbeat state is per-connection too (Phase 1, #6):
            // a peer that reconnects (possibly as an older build)
            // must re-prove Pong support from its Hello, and the
            // missed-Ping count restarts at zero — a stale count
            // would drop the fresh connection on its first Ping.
            lock_or_recover(&self.peer_pong_caps, "peer_pong_caps", &self.file_logger)
                .remove(peer_id);
            lock_or_recover(&self.peer_heartbeat, "peer_heartbeat", &self.file_logger)
                .remove(peer_id);
            lock_or_recover(
                &self.peer_sends_heartbeat,
                "peer_sends_heartbeat",
                &self.file_logger,
            )
            .remove(peer_id);
        }
    }

    /// Drop every live sync connection right now (Phase 1, #1/#2).
    ///
    /// Wake / network-change recovery must not wait out the 60 s
    /// read timeout: each connection's stream is replaced with a
    /// dead one (the `ClosedStream` pattern from `remove_peer`),
    /// so its reader thread sees EOF and exits promptly, and the
    /// socket itself is closed when the old stream is dropped.
    /// Bookkeeping goes through `drop_conn` per peer, so
    /// `peer_live`, caps and the warn-once flags are cleared
    /// exactly as on any other disconnect.
    ///
    /// Lock order: the conns map is cloned first and its guard
    /// dropped; each connection lock is then taken on its own
    /// (never while holding another AppState lock), and `drop_conn`
    /// takes the map lock after the stream swap. A reader thread
    /// holds its connection lock for at most `READ_POLL_TIMEOUT`
    /// (50 ms), so the blocking take below is bounded.
    pub(crate) fn drop_all_conns(&self) {
        self.input.wake();
        self.streamed.cancel();
        let conns: Vec<(String, SharedConn)> =
            lock_or_recover(&self.conns, "conns", &self.file_logger)
                .iter()
                .map(|(id, conn)| (id.clone(), conn.clone()))
                .collect();
        for (peer_id, conn) in &conns {
            {
                let mut guard = lock_or_recover(conn, "connection", &self.file_logger);
                let dead: Box<dyn ReadWrite + Send> = Box::new(ClosedStream);
                let old = std::mem::replace(&mut *guard, dead);
                drop(old);
            }
            self.drop_conn(peer_id, conn);
        }
    }

    /// Whether this peer advertised file-sync capability (A1).
    pub(crate) fn peer_file_capable(&self, peer_id: &str) -> bool {
        self.peer_file_caps
            .lock()
            .unwrap()
            .get(peer_id)
            .map(|c| c.capable())
            .unwrap_or(false)
    }

    /// Whether this peer advertised clipboard-image capability (v0.4).
    pub(crate) fn peer_image_capable(&self, peer_id: &str) -> bool {
        self.peer_image_caps
            .lock()
            .unwrap()
            .get(peer_id)
            .map(|c| c.capable())
            .unwrap_or(false)
    }

    /// Whether this peer advertised heartbeat-ACK capability
    /// (Phase 1, #6): it answers our Pings with Pongs.
    pub(crate) fn peer_pong_capable(&self, peer_id: &str) -> bool {
        lock_or_recover(&self.peer_pong_caps, "peer_pong_caps", &self.file_logger)
            .get(peer_id)
            .map(|c| c.capable())
            .unwrap_or(false)
    }

    /// Measured send bandwidth to this peer, bytes/s (Phase 2,
    /// #9): None when nothing has been measured yet, in which case
    /// the sender assumes the minimum (see
    /// `protocol::ASSUMED_MIN_BANDWIDTH_BPS`).
    pub(crate) fn peer_send_bps(&self, peer_id: &str) -> Option<u64> {
        lock_or_recover(&self.send_bps, "send_bps", &self.file_logger)
            .get(peer_id)
            .copied()
    }

    /// Blend one successful send into this peer's measured send
    /// bandwidth (Phase 2, #9). Called by the sender worker after
    /// a send that actually went out; a failed send records nothing
    /// (the connection is dropped instead).
    pub(crate) fn note_send_sample(&self, peer_id: &str, bytes: usize, elapsed: Duration) {
        let mut map = lock_or_recover(&self.send_bps, "send_bps", &self.file_logger);
        let current = map.get(peer_id).copied();
        if let Some(next) = update_send_ewma(current, bytes, elapsed) {
            map.insert(peer_id.to_string(), next);
        }
    }

    /// Whether this peer sends heartbeats (Phase 1, #6): proven by
    /// a caps field in its Hello (v0.3+) or by a Ping received
    /// from it. Send-side activity only counts toward `connected`
    /// while this is false (see `record_send_activity`).
    fn peer_sends_heartbeat(&self, peer_id: &str) -> bool {
        lock_or_recover(
            &self.peer_sends_heartbeat,
            "peer_sends_heartbeat",
            &self.file_logger,
        )
        .contains(peer_id)
    }

    /// Record a Ping we just wrote to the socket (sender worker):
    /// advances this peer's unanswered-Ping count. Only called for
    /// Pings that actually went out — a Ping still queued does not
    /// count, and a re-sent Ping (same seq) is not double-counted.
    pub(crate) fn note_ping_sent(&self, peer_id: &str, seq: u64) {
        lock_or_recover(&self.peer_heartbeat, "peer_heartbeat", &self.file_logger)
            .entry(peer_id.to_string())
            .or_default()
            .on_ping_sent(seq);
    }

    /// Record a Pong received from a peer (reader thread): learns
    /// Pong capability (a Pong proves it even if the Hello said
    /// nothing) and advances the heartbeat tracker. A Pong also
    /// proves the peer sends heartbeats.
    pub(crate) fn note_pong(&self, peer_id: &str, env: &Envelope) {
        lock_or_recover(&self.peer_pong_caps, "peer_pong_caps", &self.file_logger)
            .entry(peer_id.to_string())
            .or_default()
            .on_envelope(env);
        lock_or_recover(&self.peer_heartbeat, "peer_heartbeat", &self.file_logger)
            .entry(peer_id.to_string())
            .or_default()
            .on_pong(env.seq);
        lock_or_recover(
            &self.peer_sends_heartbeat,
            "peer_sends_heartbeat",
            &self.file_logger,
        )
        .insert(peer_id.to_string());
    }

    /// Pings sent to this peer since its last Pong (0 when nothing
    /// sent yet, or after a disconnect cleared the tracker).
    pub(crate) fn missed_heartbeats(&self, peer_id: &str) -> u32 {
        lock_or_recover(&self.peer_heartbeat, "peer_heartbeat", &self.file_logger)
            .get(peer_id)
            .map(|s| s.missed())
            .unwrap_or(0)
    }

    /// Forget a peer's last-activity timestamp (Phase 1, #6): used
    /// when a peer is dropped for missed heartbeats, so the status
    /// window stops claiming Online the moment the drop happens
    /// instead of for the rest of the 10 s recency window.
    pub(crate) fn clear_peer_activity(&self, peer_id: &str) {
        lock_or_recover(
            &self.peer_last_activity,
            "peer_last_activity",
            &self.file_logger,
        )
        .remove(peer_id);
    }

    /// Record a peer's file-sync, image, and heartbeat-ACK
    /// capability from its Hello. No manifest is sent here — the
    /// caller sends it once the connection is registered.
    /// A Hello that carries a caps field at all (even 0) is a v0.3+
    /// peer, and v0.3+ peers send a heartbeat Ping every 5 s — so
    /// from here on, send-side activity stops counting toward
    /// `connected` for this peer (see `record_send_activity`).
    /// A pre-0.3 Hello has no caps field and is left unmarked: it
    /// never sends heartbeats, so successful sends stay its only
    /// liveness signal.
    pub(crate) fn note_peer_hello(&self, peer_id: &str, env: &Envelope) {
        let caps = env.caps();
        self.peer_file_caps
            .lock()
            .unwrap()
            .entry(peer_id.to_string())
            .or_default()
            .on_hello(caps);
        self.peer_image_caps
            .lock()
            .unwrap()
            .entry(peer_id.to_string())
            .or_default()
            .on_hello(caps);
        lock_or_recover(&self.peer_pong_caps, "peer_pong_caps", &self.file_logger)
            .entry(peer_id.to_string())
            .or_default()
            .on_hello(caps);
        if env.caps.is_some() {
            lock_or_recover(
                &self.peer_sends_heartbeat,
                "peer_sends_heartbeat",
                &self.file_logger,
            )
            .insert(peer_id.to_string());
        }
        // A fresh Hello means a fresh connection: the warn-once flag
        // resets so a peer that still cannot receive images warns
        // again (review S7).
        lock_or_recover(
            &self.image_drop_warned,
            "image_drop_warned",
            &self.file_logger,
        )
        .remove(peer_id);
    }

    /// Record one clipboard history entry (v0.4): newest first, caps
    /// enforced by `history::record`, persisted to history.json.
    /// A failed save is logged, not fatal — history is a convenience.
    ///
    /// Phase 2, Issue #5 gates, in order: (1) paused recording
    /// drops the entry silently — the status window shows the paused
    /// state, so there is nothing to log per clip; (2) the secret
    /// filter (on by default) drops text that looks like a password
    /// or token, counts it, and logs one generic line — never the
    /// content; images are never scanned. (3) Expired entries are
    /// pruned before the record, so the saved snapshot is already
    /// pruned. A failed history write can never lose the identity
    /// key or the paired list: `save_history` only touches
    /// history.json, and the failure is logged here.
    pub(crate) fn record_history(&self, entry: HistoryEntry) {
        let settings = self.store.load_settings().unwrap_or_default();
        if settings.history_paused {
            return;
        }
        if settings.history_filter_secrets {
            if let HistoryKind::Text = entry.kind {
                if let Some(text) = &entry.text {
                    if looks_like_secret(text) {
                        self.history_secret_dropped.fetch_add(1, Ordering::Relaxed);
                        self.push_log(
                            "info",
                            "skipped recording a suspected secret from clipboard history"
                                .to_string(),
                        );
                        return;
                    }
                }
            }
        }
        let mut history = lock_or_recover(&self.history, "history", &self.file_logger);
        prune_expired(
            &mut history,
            macwinsync_core::now_ms(),
            settings.history_max_age_ms(),
        );
        record_history_entry(&mut history, entry);
        let snapshot: Vec<HistoryEntry> = history.iter().cloned().collect();
        // Round 2, #39: the lock is held across the save — a
        // concurrent clear_history must not slip in between the
        // snapshot and the write and resurrect entries on disk.
        let saved = self.store.save_history(&snapshot);
        drop(history);
        if let Err(e) = saved {
            self.push_log("warn", format!("failed to save clipboard history: {e}"));
        }
    }

    /// Send a file envelope to a peer, but only if the peer advertised
    /// file-sync capability (A1). File traffic to a v0.1 peer is
    /// dropped — its reader cannot parse file envelopes at all.
    pub(crate) fn send_file_envelope(&self, peer_id: &str, env: Envelope) {
        if !self.peer_file_capable(peer_id) {
            return;
        }
        let _ = self.file_tx.send((peer_id.to_string(), env));
    }

    /// Record recent activity from a peer (B4/B5): drives the
    /// recency-based `connected` flag in the status window.
    /// RECEIVE side only (Phase 1, #6): call this when an envelope
    /// arrives from the peer. A successful send is NOT activity —
    /// a zombie peer's TCP still accepts our writes, so counting
    /// sends kept it "Online" for minutes. Use
    /// `record_send_activity` for the send side.
    pub(crate) fn record_activity(&self, peer_id: &str) {
        self.peer_last_activity
            .lock()
            .unwrap()
            .insert(peer_id.to_string(), macwinsync_core::now_ms());
    }

    /// Send-side counterpart of `record_activity` (Phase 1, #6):
    /// counts a successful send toward `connected` ONLY for peers
    /// that never send heartbeats (pre-0.3: no caps field in Hello
    /// and no Ping ever received). Every newer peer proves it is
    /// alive by sending a Ping at least every 5 s, so its liveness
    /// is receive-only; counting our own writes for it would
    /// resurrect the zombie-peer false Online.
    pub(crate) fn record_send_activity(&self, peer_id: &str) {
        if !self.peer_sends_heartbeat(peer_id) {
            self.record_activity(peer_id);
        }
    }

    /// Send our manifest plus a FileDelete for every tombstone to one
    /// peer. Sent when a connection to the peer opens and every 60 s
    /// by the file scanner, so deletes and missed transfers converge.
    ///
    /// Manifest paging (Round 2, #36): a manifest that does not fit
    /// in one frame is split into pages by encoded size and sent as
    /// several FileManifest envelopes; the receiver accumulates the
    /// pages and only processes the complete manifest. A manifest
    /// that fits is sent as one plain FileManifest, exactly as
    /// before.
    pub(crate) fn send_manifest_to(&self, peer_id: &str) {
        // Review fix (v0.3.0): paused means no file sync at all —
        // not even a manifest. The 60 s scanner cycle re-drives it
        // after resume (last_manifest_sent is stale while paused, so
        // a manifest goes out on the first post-resume scan once the
        // 60 s cadence is due).
        if self.is_paused() {
            return;
        }
        // Capability gating (A1): a v0.1 peer cannot parse file
        // envelopes at all — its reader breaks the connection on the
        // first FileManifest. Send nothing until the peer proves it
        // speaks file sync (Hello caps or a file envelope).
        if !self.peer_file_capable(peer_id) {
            return;
        }
        let (entries, tombs) = {
            let eng = lock_or_recover(&self.file_engine, "file_engine", &self.file_logger);
            (eng.local_manifest(), eng.tombstone_deletes())
        };
        let now = macwinsync_core::now_ms();
        let pages = paginate_manifest(&self.identity.id, &entries, MAX_FRAME_BYTES);
        let page_count = pages.len() as u32;
        for (i, page) in pages.into_iter().enumerate() {
            let env = if page_count > 1 {
                Envelope::file_manifest_paged(
                    &self.identity.id,
                    self.next_file_seq(),
                    now,
                    page,
                    i as u32,
                    page_count,
                )
            } else {
                Envelope::file_manifest(&self.identity.id, self.next_file_seq(), now, page)
            };
            let _ = self.file_tx.send((peer_id.to_string(), env));
        }
        for (path, deleted_ms, target_hash) in &tombs {
            let _ = self.file_tx.send((
                peer_id.to_string(),
                Envelope::file_delete_with_target(
                    &self.identity.id,
                    self.next_file_seq(),
                    now,
                    path,
                    *deleted_ms,
                    target_hash.as_deref(),
                ),
            ));
        }
    }

    pub(crate) fn next_file_seq(&self) -> u64 {
        self.file_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Record that a file's FileDone was written to this peer (Round
    /// 2, #36): the file is "sent" now, and stays in
    /// `files_awaiting_save` until the peer's FileAck confirms it
    /// actually saved the file.
    pub(crate) fn note_file_sent(&self, peer_id: &str, path: &str) {
        self.files_sent_total.fetch_add(1, Ordering::SeqCst);
        lock_or_recover(
            &self.files_awaiting_save,
            "files_awaiting_save",
            &self.file_logger,
        )
        .insert((peer_id.to_string(), path.to_string()));
    }

    /// Record that the peer confirmed it saved this file (FileAck,
    /// Round 2, #36). Returns true when the file was awaiting its
    /// ack — a duplicate or unexpected ack returns false and is
    /// still counted as saved.
    pub(crate) fn note_file_saved(&self, peer_id: &str, path: &str) -> bool {
        self.files_saved_total.fetch_add(1, Ordering::SeqCst);
        lock_or_recover(
            &self.files_awaiting_save,
            "files_awaiting_save",
            &self.file_logger,
        )
        .remove(&(peer_id.to_string(), path.to_string()))
    }

    /// Drop the awaiting-save entries for peers that are no longer
    /// paired (Round 2, #36): an unpaired peer will never ack them.
    pub(crate) fn prune_files_awaiting_save(&self, paired_ids: &std::collections::HashSet<&str>) {
        lock_or_recover(
            &self.files_awaiting_save,
            "files_awaiting_save",
            &self.file_logger,
        )
        .retain(|(peer_id, _)| paired_ids.contains(peer_id.as_str()));
    }

    /// Record one clipboard queue-wait sample for this peer (Round 2,
    /// #36): the ms a clipboard envelope sat in the sender worker's
    /// outbox before it was written. Keeps the last and the max
    /// observed wait, for the status window.
    pub(crate) fn note_clipboard_wait(&self, peer_id: &str, wait_ms: u64) {
        let mut map = lock_or_recover(
            &self.clipboard_wait_ms,
            "clipboard_wait_ms",
            &self.file_logger,
        );
        let entry = map.entry(peer_id.to_string()).or_insert((0, 0));
        entry.0 = wait_ms;
        entry.1 = entry.1.max(wait_ms);
    }

    /// Last + max clipboard queue wait (ms) observed for this peer,
    /// (0, 0) when nothing was ever sent (Round 2, #36).
    pub(crate) fn clipboard_wait_for(&self, peer_id: &str) -> (u64, u64) {
        lock_or_recover(
            &self.clipboard_wait_ms,
            "clipboard_wait_ms",
            &self.file_logger,
        )
        .get(peer_id)
        .copied()
        .unwrap_or((0, 0))
    }

    /// Record a clipboard sync (status window + log), both directions.
    pub(crate) fn record_sync_sent(&self, peer_id: &str) {
        let now = macwinsync_core::now_ms();
        *lock_or_recover(&self.last_sync, "last_sync", &self.file_logger) =
            (now, "sent".to_string());
        self.peer_last_sync
            .lock()
            .unwrap()
            .insert(peer_id.to_string(), (now, "sent".to_string()));
        self.push_log(
            "info",
            format!("sent clipboard to peer {}", short_id(peer_id)),
        );
    }

    pub(crate) fn record_sync_received(&self, peer_id: &str) {
        let now = macwinsync_core::now_ms();
        *lock_or_recover(&self.last_sync, "last_sync", &self.file_logger) =
            (now, "received".to_string());
        self.peer_last_sync
            .lock()
            .unwrap()
            .insert(peer_id.to_string(), (now, "received".to_string()));
        self.push_log(
            "info",
            format!("received clipboard from peer {}", short_id(peer_id)),
        );
    }

    /// Look up a paired device by certificate fingerprint.
    pub(crate) fn paired_by_fingerprint(
        &self,
        fp: &str,
    ) -> Option<macwinsync_core::store::PairedDevice> {
        self.store
            .load_paired()
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.fingerprint == fp)
    }
}

/// One line of the in-app log (shown in the status window). The app is
/// a tray app, so stdout is invisible — this ring buffer is the log
/// the user can actually see. Capped at 200 entries, newest last.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct LogEntry {
    ts_ms: u64,
    level: String,
    message: String,
}

const MAX_LOG_ENTRIES: usize = 200;
