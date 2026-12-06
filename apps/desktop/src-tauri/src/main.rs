//! MacWinSync tray app (Tauri v2).
//!
//! The app lives in the system tray and syncs in the background. A small
//! status window (tray -> "Show status") hosts the pairing form and shows
//! this device's pairing code — pairing cannot be done from the tray
//! menu alone (review finding 1). The heavy lifting is in
//! `macwinsync-core`; this file wires the tray menu, the status window,
//! the clipboard watcher, discovery, and the TLS server/client to it.

// Windows: always build as a GUI-subsystem binary. With the previous
// `not(debug_assertions)` gate, every debug build opened a console
// window showing `println!` output on launch. All diagnostics now go to
// the log file, and `diag()` below ignores write errors, so dropping the
// console cannot abort the app.
#![cfg_attr(windows, windows_subsystem = "windows")]

use macwinsync_core::backoff::ReconnectBackoff;
use macwinsync_core::clipboard::{
    decode_png, encode_png, missed_clipboard_changes, Clipboard, SystemClipboard,
};
use macwinsync_core::crypto::PairingCode;
use macwinsync_core::device::{default_device_name, DeviceIdentity};
use macwinsync_core::discovery::{
    addresses_changed, advertise_addresses, Discovery, DiscoveryEvent,
};
use macwinsync_core::filesync::{
    cleanup_stale_parts, read_chunk_sized, scan_dir, ChunkDecision, ConflictRecord, DeleteOutcome,
    DoneDecision, FileEngine, LocalChange, MetaDecision, RemoteAction,
};
use macwinsync_core::history::{
    looks_like_secret, prune_expired, record as record_history_entry, HistoryEntry, HistoryKind,
    HistorySource,
};
use macwinsync_core::protocol::{
    chunk_bytes_for, envelope_frame_bytes, is_recently_active, update_send_ewma, write_timeout_for,
    Envelope, FileEntry, HeartbeatState, MessageType, PeerFileCaps, PeerHeartbeatCaps,
    PeerImageCaps, CAP_CLIPBOARD_IMAGE, CAP_FILE_SYNC, CAP_HEARTBEAT_ACK, HEARTBEAT_INTERVAL_MS,
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_MISSED_HEARTBEATS, WRITE_TIMEOUT_MIN,
};
use macwinsync_core::store::Store;
use macwinsync_core::sync::{hash_bytes, hash_text, AppliedClipboard, SyncEngine};
use macwinsync_core::syncfolder::ensure_sync_folder_for;
use macwinsync_core::transport::{
    accept_tls, build_client_config, build_server_config, build_tofu_server_config,
    connect_tls_timeout, handle_pair_request, peer_fingerprint, pin_peer_from_response,
    recv_envelope, send_envelope, send_pair_request_tls, PairingRequest, TlsClientStream,
    TlsServerStream, PAIRING_PORT, SYNC_PORT,
};
use macwinsync_core::wake::{WakeDetector, WAKE_JUMP_THRESHOLD};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, State, WebviewWindowBuilder};

/// Write a diagnostic line to stderr without panicking.
///
/// `println!`/`eprintln!` abort the process when the write fails, and a
/// GUI-subsystem binary launched from Explorer has no valid std handles.
/// Anything worth keeping goes to the log file; this is only a courtesy
/// for terminal launches.
fn diag(msg: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "{msg}");
}

/// Lock a mutex, recovering from poisoning instead of panicking
/// (Phase 0, Issue #3).
///
/// A thread that panics while holding a `Mutex` poisons it, and the
/// old `.lock().unwrap()` then panicked in every other thread that
/// touched the same lock — one thread's panic cascaded into a
/// whole-app crash. Recovering with `into_inner()` is safe here:
/// the guarded values (peer maps, engines, log ring, history) are
/// rebuilt from the next scan / manifest / message, and a partially
/// written entry is at worst one stale line. The recovery is logged
/// once, at warn, to the file log so a poisoned lock stays visible
/// in diagnostics instead of silent.
///
/// Deadlock note: on the success path this takes no other lock. On
/// the poison path it only writes to the file logger, whose own
/// mutex already recovers with `unwrap_or_else(|e| e.into_inner())`
/// — and the file-logger lock is never held while an AppState lock
/// is taken, so lock ordering is unchanged from the old code.
///
/// `parking_lot` was considered and rejected for this fix: it is a
/// new dependency and would change lock semantics for every lock in
/// the app at once. The helper keeps the change reviewable and
/// confined to the 75 call sites that used to unwrap.
fn lock_or_recover<'a, T>(
    mutex: &'a Mutex<T>,
    what: &str,
    logger: &FileLogger,
) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            logger.write_line(&format!(
                "[{}] [warn] mutex poisoned ({}), recovering",
                macwinsync_core::now_ms(),
                what
            ));
            poisoned.into_inner()
        }
    }
}

/// Install a panic hook that records the panic in the file log
/// (Phase 0, Issue #3). A GUI app has no visible stdout, so without
/// this a background thread dying was silent — the tray icon stayed
/// up while sync had stopped. The hook only touches the file
/// logger, never an AppState lock, so it is safe to run on a thread
/// that panicked while holding one. Call once, before any thread
/// spawns; the logger must outlive the process, hence the `Arc`.
fn install_panic_hook(logger: Arc<FileLogger>) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "?".to_string());
        let line = format!(
            "[{}] [error] panic in thread {name} at {location}: {message}",
            macwinsync_core::now_ms()
        );
        diag(&line);
        logger.write_line(&line);
    }));
}

/// Show a startup-failure dialog (Phase 0, Issue #3). Same
/// platform pattern as `show_already_running_dialog`: native dialog
/// on macOS/Windows, stderr on anything else. Best-effort; errors
/// ignored.
fn show_startup_error_dialog(msg: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(format!(
                "display dialog \"{msg}\" buttons {{\"OK\"}} default button \"OK\" with title \"MacWinSync\""
            ))
            .status();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("powershell")
            .arg("-Command")
            .arg(format!(
                "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.MessageBox]::Show('{msg}', 'MacWinSync')"
            ))
            .status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        diag(format!("MacWinSync: {msg}"));
    }
}

/// Fail startup gracefully (Phase 0, Issue #3): record the reason in
/// the file log, show the user a dialog, and exit cleanly — instead
/// of the old `.expect(...)` panic, which crashed with no
/// explanation a GUI user could see.
fn fail_startup(logger: &FileLogger, msg: &str) -> ! {
    let line = format!(
        "[{}] [error] startup failed: {msg}",
        macwinsync_core::now_ms()
    );
    diag(&line);
    logger.write_line(&line);
    show_startup_error_dialog(msg);
    std::process::exit(1);
}

/// Cap on simultaneous sync connections (finding 7).
const MAX_SYNC_CONNECTIONS: usize = 16;
/// Connect timeout for a peer (finding 3).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Idle timeout on a sync connection (finding 7).
const SYNC_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Read poll interval on a registered sync connection. The reader
/// thread blocks in `recv_envelope` while holding the connection lock,
/// so this interval is also the longest the sender worker can be made
/// to wait before writing one envelope. At 500 ms every 64 KiB chunk
/// waited out a full poll and file sync topped out near 60 KB/s; 50 ms
/// raises that ceiling ~10x for 20 wake-ups a second.
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(50);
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
const READ_YIELD: Duration = Duration::from_millis(2);
/// Sender-worker wait when the outboxes are empty (or the only queued
/// peer is unreachable): cheap, and the heartbeat check does not need
/// to run more often.
const IDLE_WAIT: Duration = Duration::from_millis(200);
/// Sender-worker wait when file bytes moved on the previous tick. The
/// bulk queue is drained 256 KiB per loop iteration, so sitting out the
/// full `IDLE_WAIT` between iterations capped file sync at ~320 KB/s
/// (one 64 KiB chunk per 200 ms). Looping back immediately lets the
/// budget run back to back.
const BULK_BUSY_WAIT: Duration = Duration::from_millis(5);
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
const WRITE_TIMEOUT: Duration = WRITE_TIMEOUT_MIN;
/// Failed pairing attempts before the window is force-closed (finding 4).
const MAX_PAIRING_FAILURES: u32 = 5;
/// How long the status window shows "Waking up… reconnecting" after
/// a wake is detected (Phase 1, #1). The recovery itself (drop conns
/// -> re-register -> probe) usually finishes in a few seconds; the
/// window covers a slow probe pass (3 s per address per peer) without
/// leaving the pill stuck if a probe thread is debounced away. It is
/// a display window only — recovery does not stop when it expires.
const RECONNECTING_WINDOW_MS: u64 = 15_000;
/// Outbox capacity in the sender worker (finding 3).
const OUTBOX_CAP: usize = 10;
/// Bulk (file) outbox capacity per peer (v0.2). A 256 MiB file is
/// ~4,100 chunks; the cap bounds memory when a peer is offline, and
/// a dropped chunk aborts cleanly at the receiver and retries on the
/// next manifest exchange.
const BULK_CAP: usize = 8192;

#[derive(Debug, Clone, Serialize)]
struct PairedDeviceInfo {
    name: String,
    /// Full device id; the UI shows the first 8 chars.
    id: String,
    /// ms since the peer was last seen (pairing or sync connect).
    last_seen_ms: u64,
    /// Socket addresses learned via discovery, IPv4 first.
    addresses: Vec<String>,
    /// Active within the last 10 s — any envelope, heartbeat or Hello
    /// (v0.3.0 recency-based). No longer the raw live-socket count: a
    /// connection that goes quiet reads offline once it stops proving
    /// it is alive.
    connected: bool,
    /// Live sync sockets to this peer right now (diagnostic).
    live_sockets: usize,
    /// Last reachability probe said the peer answers (TLS + hello).
    reachable: bool,
    /// ms of the last reachability probe, 0 if never probed.
    checked_at_ms: u64,
    /// ms of the last clipboard sync with this peer, 0 if never.
    last_sync_ms: u64,
    /// "sent" or "received" for the last sync with this peer, "" if never.
    last_sync_kind: String,
}

#[derive(Debug, Clone, Serialize)]
struct Status {
    device_id: String,
    device_name: String,
    /// App version from tauri.conf.json (v0.3.3): the status window
    /// header used to hardcode "v0.2" in index.html and was never
    /// bumped, so every build displayed v0.2. The frontend sets the
    /// header from this field on each poll instead.
    version: String,
    paused: bool,
    paired: Vec<PairedDeviceInfo>,
    sync_folder: String,
    /// Whether this machine starts at login (v0.4). The OS mechanism
    /// is the source of truth; settings.json mirrors it.
    auto_start: bool,
    /// Seconds left on the current pairing window, 0 when closed.
    pairing_seconds_left: u64,
    /// This machine's LAN addresses, IPv4 first.
    local_addresses: Vec<String>,
    /// ms of the last clipboard sync (either direction), 0 if never.
    last_sync_ms: u64,
    /// "sent" or "received" for the last sync, "" if never.
    last_sync_kind: String,
    /// Envelopes waiting in the sender worker's outbox (all peers).
    queued: usize,
    /// Clipboard copies dropped from a full outbox since start
    /// (Phase 3, #11): the status window shows the count, so an
    /// offline copy lost to a full queue is visible without
    /// reading the log.
    clipboard_dropped: u64,
    /// Files fully synced (either direction) since start (v0.2).
    files_synced: u64,
    /// File conflicts recorded since start (Phase 2, #4): the local
    /// version was preserved as a conflict file instead of being
    /// silently overwritten or deleted.
    conflict_count: u64,
    /// The most recent conflict, if any (Phase 2, #4).
    latest_conflict: Option<ConflictRecord>,
    /// Files currently in the local sync folder (v0.2).
    file_count: usize,
    /// Live sync connections right now, inbound + outbound (v0.2.1).
    /// Diagnostic only since v0.3.0: the status text keys off the
    /// recency-based `connected` flag per device, not this count.
    connections: usize,
    /// Whether the durable file log opened (Phase 0, Issue #3).
    /// False means diagnostics live only in the 200-entry in-app
    /// ring — the status window says so instead of silently
    /// showing an empty log path.
    log_file_enabled: bool,
    /// True while a wake recovery is in progress (Phase 1, #1):
    /// the status window shows "Waking up… reconnecting" instead
    /// of a stale Online/Offline.
    reconnecting: bool,
    /// Clipboard-history privacy state (Phase 2, Issue #5): whether
    /// recording is paused, whether the secret filter is on, the
    /// retention in hours (0 = never expire), and how many
    /// suspected-secret clips were dropped since start. The drop
    /// count is shown so a filtered clip is visible instead of
    /// silently missing from history.
    history_paused: bool,
    history_filter_secrets: bool,
    history_retention_hours: u64,
    history_secret_dropped: u64,
}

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
trait ReadWrite: Read + Write {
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
type SharedConn = Arc<Mutex<Box<dyn ReadWrite + Send>>>;

/// Stand-in stream used to close a live connection from the outside.
///
/// Replacing the real stream with this one and dropping the original
/// shuts the socket down; the reader thread then sees EOF
/// (`read` → `Ok(0)`) instead of blocking until its next poll timeout.
/// This is how `remove_peer` makes a deleted device stop talking
/// immediately rather than at the next reconnect.
struct ClosedStream;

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

/// Rotating file logger (C8). Log lines go to a file on disk as well
/// as the in-app ring buffer, so diagnostics survive restarts and are
/// available when the GUI app has no visible stdout. All I/O errors
/// are swallowed — logging must never crash the app. When the file
/// cannot be opened, the logger is disabled and only the ring buffer
/// is used.
struct FileLogger {
    path: PathBuf,
    file: Mutex<Option<std::fs::File>>,
}

/// Rotate the log file once it passes this size (1 MiB).
const MAX_LOG_FILE_BYTES: u64 = 1024 * 1024;

/// Log file path, per platform (std only, no new deps). Returns None
/// when the home directory cannot be determined.
fn log_file_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var("HOME")
            .ok()
            .map(|home| PathBuf::from(home).join("Library/Logs/MacWinSync/macwinsync.log"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var("LOCALAPPDATA")
            .ok()
            .map(|dir| PathBuf::from(dir).join("MacWinSync/logs/macwinsync.log"))
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var("HOME")
            .ok()
            .map(|home| PathBuf::from(home).join(".local/share/macwinsync/logs/macwinsync.log"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

impl FileLogger {
    fn new() -> Self {
        let path = match log_file_path() {
            Some(p) => p,
            None => {
                return Self {
                    path: PathBuf::new(),
                    file: Mutex::new(None),
                }
            }
        };
        let file = Self::open(&path);
        Self {
            path,
            file: Mutex::new(file),
        }
    }

    /// True when the log file opened successfully.
    fn is_enabled(&self) -> bool {
        self.file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Open the log file for appending, creating its directory and
    /// rotating first if it is already over the cap.
    fn open(path: &PathBuf) -> Option<std::fs::File> {
        if let Some(parent) = path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return None;
            }
        }
        if std::fs::metadata(path)
            .map(|m| m.len() > MAX_LOG_FILE_BYTES)
            .unwrap_or(false)
        {
            Self::rotate(path);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    }

    /// macwinsync.log -> .log.1, .log.1 -> .log.2, old .log.2 dropped.
    fn rotate(path: &PathBuf) {
        let log1 = path.with_extension("log.1");
        let log2 = path.with_extension("log.2");
        let _ = std::fs::remove_file(&log2);
        let _ = std::fs::rename(&log1, &log2);
        let _ = std::fs::rename(path, &log1);
    }

    /// Append one line (no trailing newline in `line`) and flush. If
    /// the file grows past the cap, rotate and reopen fresh. Every
    /// I/O error is swallowed.
    fn write_line(&self, line: &str) {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        // Review fix (v0.3.0): retry opening when the handle is
        // missing — a previous rotation may have failed, or the
        // logger started disabled. A missing path (no home dir)
        // stays disabled instead of retrying every line.
        if guard.is_none() && !self.path.as_os_str().is_empty() {
            *guard = Self::open(&self.path);
        }
        let Some(file) = guard.as_mut() else {
            return;
        };
        if file.write_all(line.as_bytes()).is_err() {
            return;
        }
        let _ = file.write_all(b"\n");
        let _ = file.flush();
        let over = file
            .metadata()
            .map(|m| m.len() > MAX_LOG_FILE_BYTES)
            .unwrap_or(false);
        if !over {
            return;
        }
        // Close the handle before rotating: Windows refuses to rename
        // an open file.
        *guard = None;
        drop(guard);
        Self::rotate(&self.path);
        *self.file.lock().unwrap_or_else(|e| e.into_inner()) = Self::open(&self.path);
    }
}

struct AppState {
    store: Store,
    identity: DeviceIdentity,
    engine: Mutex<SyncEngine>,
    /// peer id -> all known socket addresses, IPv4 first (finding 6)
    peers: Mutex<HashMap<String, Vec<SocketAddr>>>,
    pairing_code: Mutex<PairingCode>,
    /// Pairing is only accepted while `now_ms < pairing_open_until`.
    /// The user opens this window from the tray menu or status window
    /// (60 s).
    pairing_open_until: Mutex<u64>,
    /// Failed pairing attempts in the current window (finding 4).
    pairing_failures: Mutex<u32>,
    /// Channel to the sender worker thread (finding 3).
    send_tx: Mutex<Option<std::sync::mpsc::Sender<Envelope>>>,
    /// The tray "Pause sync" item, so its label can flip (nit 18).
    pause_item: Mutex<Option<MenuItem<tauri::Wry>>>,
    /// Live sync connections, for the cap (finding 7).
    sync_connections: AtomicUsize,
    /// Live pairing connections, for the cap (NEW-4).
    pairing_connections: AtomicUsize,
    /// Effective sync folder (settings override or the default).
    sync_folder: Mutex<PathBuf>,
    /// Live sync connections per peer id (inbound + outbound).
    peer_live: Mutex<HashMap<String, usize>>,
    /// Last reachability probe per peer id: (reachable, checked_at_ms).
    peer_probe: Mutex<HashMap<String, (bool, u64)>>,
    /// True while a probe pass is running (debounce).
    probing: AtomicBool,
    /// In-app log ring buffer (shown in the status window).
    logs: Mutex<VecDeque<LogEntry>>,
    /// Live sync connections per peer id (first connection wins; a
    /// second one is dropped). Shared between the sender worker and
    /// the per-connection reader threads.
    conns: Mutex<HashMap<String, SharedConn>>,
    /// Last clipboard sync overall: (ms, "sent" | "received").
    last_sync: Mutex<(u64, String)>,
    /// Last clipboard sync per peer id: (ms, "sent" | "received").
    peer_last_sync: Mutex<HashMap<String, (u64, String)>>,
    /// Envelopes waiting in the sender worker's outbox (all peers).
    outbox_depth: AtomicUsize,
    /// Clipboard envelopes dropped from a full per-peer outbox
    /// since start (Phase 3, #11): each one is a user copy lost
    /// while its peer was offline. Shown in the status window and
    /// the log, so a lost copy is never silent.
    clipboard_dropped_total: AtomicU64,
    /// File sync engine (v0.2): manifests, tombstones, transfers.
    file_engine: Mutex<FileEngine>,
    /// Sequence numbers for file envelopes (clipboard has its own).
    file_seq: AtomicU64,
    /// Outgoing file envelopes, by target peer id. Producers: the
    /// file scanner (local changes, manifests) and the reader threads
    /// (FileRequest replies, DeleteRemote). Consumer: sender worker.
    file_tx: std::sync::mpsc::Sender<(String, Envelope)>,
    /// Rotating log file on disk (C8). Shared (`Arc`) so the panic
    /// hook installed in `main()` can write to it before the state
    /// exists (Phase 0, Issue #3).
    file_logger: Arc<FileLogger>,
    /// File-sync capability per peer id, learned from Hello caps and
    /// file envelopes (A1). File traffic is gated on this.
    peer_file_caps: Mutex<HashMap<String, PeerFileCaps>>,
    /// Clipboard-image capability per peer id (v0.4), same pattern as
    /// file caps. Image traffic is gated on this.
    peer_image_caps: Mutex<HashMap<String, PeerImageCaps>>,
    /// Pong capability per peer id, learned from Hello caps and from
    /// a received Pong (Phase 1, #6). Only a peer that advertised
    /// it is expected to answer Pings; a legacy peer (v0.4.2 and
    /// earlier) never sends Pong and must never be dropped for
    /// missing one.
    peer_pong_caps: Mutex<HashMap<String, PeerHeartbeatCaps>>,
    /// Per-connection heartbeat seq tracking per peer id (Phase 1,
    /// #6): last Ping seq sent, last Pong seq received, Pings still
    /// unanswered. A Pong-capable peer is dropped after
    /// MAX_MISSED_HEARTBEATS unanswered Pings.
    peer_heartbeat: Mutex<HashMap<String, HeartbeatState>>,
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
    send_bps: Mutex<HashMap<String, u64>>,
    /// Peers that send heartbeats (Phase 1, #6): a peer proves it
    /// by advertising any caps field in its Hello (v0.3+) or by
    /// sending us a Ping. Send-side activity only counts toward
    /// `connected` for peers NOT in this set — a pre-0.3 peer never
    /// sends a heartbeat, so a successful send is the only
    /// liveness signal it has; for every newer peer, liveness is
    /// receive-only (a zombie peer's TCP still accepts our writes).
    peer_sends_heartbeat: Mutex<std::collections::HashSet<String>>,
    /// Peers already warned about a dropped clipboard image (v0.4).
    /// Lives in AppState, not the sender worker, so it clears with
    /// the caps on disconnect and on a fresh Hello — a peer that
    /// upgrades then downgrades must warn again instead of dropping
    /// images silently (review S7).
    image_drop_warned: Mutex<std::collections::HashSet<String>>,
    /// Clipboard history, newest first (v0.4). Local only, capped,
    /// persisted to history.json on every record.
    history: Mutex<VecDeque<HistoryEntry>>,
    /// Suspected-secret clips dropped from history since start
    /// (Phase 2, Issue #5): the status window shows the count, so a
    /// filtered clip is visible instead of silently missing.
    history_secret_dropped: AtomicU64,
    /// The tray "Start at login" item, so its label can flip (v0.4).
    autostart_item: Mutex<Option<MenuItem<tauri::Wry>>>,
    /// ms of the last envelope sent to or received from each peer
    /// (B4/B5). Drives the recency-based `connected` flag.
    peer_last_activity: Mutex<HashMap<String, u64>>,
    /// mDNS discovery session, kept so the wake / network-change
    /// handlers can re-register it with fresh addresses (Phase 1,
    /// #1/#2). None when discovery never started.
    discovery: Mutex<Option<Discovery>>,
    /// The address set currently advertised via mDNS (Phase 1, #2).
    /// The network watcher compares fresh enumeration against this;
    /// a mismatch means the Wi-Fi / DHCP address changed and the
    /// service must be re-registered.
    advertised_addrs: Mutex<Vec<IpAddr>>,
    /// ms until which the status window shows "Waking up…
    /// reconnecting" (Phase 1, #1). Set by the wake handler; read
    /// by `get_status`. A deadline, not a flag, so no thread ever
    /// has to remember to clear it.
    reconnecting_until_ms: AtomicU64,
    /// Set by the wake / network-change handlers; the sender worker
    /// clears its per-peer exponential backoff (`backoffs:
    /// HashMap<String, ReconnectBackoff>`) on its next iteration
    /// (Phase 1, #1/#2, #8). The backoff itself stays local to the
    /// worker — this flag is the only cross-thread signal, so no
    /// lock ordering changes.
    reset_backoff: AtomicBool,
    /// Set by the wake handler; the file scanner runs a scan
    /// immediately instead of waiting out its 2 s tick, and forces
    /// a manifest send (Phase 1, #1).
    scan_now: AtomicBool,
    /// Set by the wake handler; the clipboard watcher re-reads the
    /// clipboard into its baseline without sending, so pre-sleep
    /// content is not re-sent as if it were a fresh copy
    /// (Phase 1, #1).
    rebaseline_clipboard: AtomicBool,
}

impl AppState {
    fn is_paused(&self) -> bool {
        lock_or_recover(&self.engine, "engine", &self.file_logger).is_paused()
    }

    /// Append a line to the in-app log (oldest drops off past the cap)
    /// and to the log file on disk.
    fn push_log(&self, level: &str, message: String) {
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
    fn unmark_peer_live(&self, peer_id: &str) {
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
    fn register_conn(&self, peer_id: &str, conn: SharedConn) -> bool {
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

    fn get_conn(&self, peer_id: &str) -> Option<SharedConn> {
        lock_or_recover(&self.conns, "conns", &self.file_logger)
            .get(peer_id)
            .cloned()
    }

    /// Drop the registered connection, but only if it is still the one
    /// in the map (a newer connection may have replaced it).
    fn drop_conn(&self, peer_id: &str, conn: &SharedConn) {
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
    fn drop_all_conns(&self) {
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
    fn peer_file_capable(&self, peer_id: &str) -> bool {
        self.peer_file_caps
            .lock()
            .unwrap()
            .get(peer_id)
            .map(|c| c.capable())
            .unwrap_or(false)
    }

    /// Whether this peer advertised clipboard-image capability (v0.4).
    fn peer_image_capable(&self, peer_id: &str) -> bool {
        self.peer_image_caps
            .lock()
            .unwrap()
            .get(peer_id)
            .map(|c| c.capable())
            .unwrap_or(false)
    }

    /// Whether this peer advertised heartbeat-ACK capability
    /// (Phase 1, #6): it answers our Pings with Pongs.
    fn peer_pong_capable(&self, peer_id: &str) -> bool {
        lock_or_recover(&self.peer_pong_caps, "peer_pong_caps", &self.file_logger)
            .get(peer_id)
            .map(|c| c.capable())
            .unwrap_or(false)
    }

    /// Measured send bandwidth to this peer, bytes/s (Phase 2,
    /// #9): None when nothing has been measured yet, in which case
    /// the sender assumes the minimum (see
    /// `protocol::ASSUMED_MIN_BANDWIDTH_BPS`).
    fn peer_send_bps(&self, peer_id: &str) -> Option<u64> {
        lock_or_recover(&self.send_bps, "send_bps", &self.file_logger)
            .get(peer_id)
            .copied()
    }

    /// Blend one successful send into this peer's measured send
    /// bandwidth (Phase 2, #9). Called by the sender worker after
    /// a send that actually went out; a failed send records nothing
    /// (the connection is dropped instead).
    fn note_send_sample(&self, peer_id: &str, bytes: usize, elapsed: Duration) {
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
    fn note_ping_sent(&self, peer_id: &str, seq: u64) {
        lock_or_recover(&self.peer_heartbeat, "peer_heartbeat", &self.file_logger)
            .entry(peer_id.to_string())
            .or_default()
            .on_ping_sent(seq);
    }

    /// Record a Pong received from a peer (reader thread): learns
    /// Pong capability (a Pong proves it even if the Hello said
    /// nothing) and advances the heartbeat tracker. A Pong also
    /// proves the peer sends heartbeats.
    fn note_pong(&self, peer_id: &str, env: &Envelope) {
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
    fn missed_heartbeats(&self, peer_id: &str) -> u32 {
        lock_or_recover(&self.peer_heartbeat, "peer_heartbeat", &self.file_logger)
            .get(peer_id)
            .map(|s| s.missed())
            .unwrap_or(0)
    }

    /// Forget a peer's last-activity timestamp (Phase 1, #6): used
    /// when a peer is dropped for missed heartbeats, so the status
    /// window stops claiming Online the moment the drop happens
    /// instead of for the rest of the 10 s recency window.
    fn clear_peer_activity(&self, peer_id: &str) {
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
    fn note_peer_hello(&self, peer_id: &str, env: &Envelope) {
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
    fn record_history(&self, entry: HistoryEntry) {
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
        drop(history);
        if let Err(e) = self.store.save_history(&snapshot) {
            self.push_log("warn", format!("failed to save clipboard history: {e}"));
        }
    }

    /// Send a file envelope to a peer, but only if the peer advertised
    /// file-sync capability (A1). File traffic to a v0.1 peer is
    /// dropped — its reader cannot parse file envelopes at all.
    fn send_file_envelope(&self, peer_id: &str, env: Envelope) {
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
    fn record_activity(&self, peer_id: &str) {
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
    fn record_send_activity(&self, peer_id: &str) {
        if !self.peer_sends_heartbeat(peer_id) {
            self.record_activity(peer_id);
        }
    }

    /// Send our manifest plus a FileDelete for every tombstone to one
    /// peer. Sent when a connection to the peer opens and every 60 s
    /// by the file scanner, so deletes and missed transfers converge.
    fn send_manifest_to(&self, peer_id: &str) {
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
            (eng.local_manifest(), eng.tombstones().clone())
        };
        let now = macwinsync_core::now_ms();
        let _ = self.file_tx.send((
            peer_id.to_string(),
            Envelope::file_manifest(&self.identity.id, self.next_file_seq(), now, entries),
        ));
        for (path, deleted_ms) in &tombs {
            let _ = self.file_tx.send((
                peer_id.to_string(),
                Envelope::file_delete(
                    &self.identity.id,
                    self.next_file_seq(),
                    now,
                    path,
                    *deleted_ms,
                ),
            ));
        }
    }

    fn next_file_seq(&self) -> u64 {
        self.file_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Record a clipboard sync (status window + log), both directions.
    fn record_sync_sent(&self, peer_id: &str) {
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

    fn record_sync_received(&self, peer_id: &str) {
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
    fn paired_by_fingerprint(&self, fp: &str) -> Option<macwinsync_core::store::PairedDevice> {
        self.store
            .load_paired()
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.fingerprint == fp)
    }
}

/// First 8 chars of a device id, for display.
fn short_id(id: &str) -> String {
    if id.len() > 8 {
        format!("{}…", &id[..8])
    } else {
        id.to_string()
    }
}

/// One line of the in-app log (shown in the status window). The app is
/// a tray app, so stdout is invisible — this ring buffer is the log
/// the user can actually see. Capped at 200 entries, newest last.
#[derive(Debug, Clone, Serialize)]
struct LogEntry {
    ts_ms: u64,
    level: String,
    message: String,
}

const MAX_LOG_ENTRIES: usize = 200;

/// Addresses for display: IPv4 only. A machine usually has a pile of
/// IPv6 link-local (fe80::) addresses — one per interface — which are
/// unreadable noise in the UI, and LAN sync prefers IPv4 anyway.
/// Connectivity still uses the full address set from discovery.
fn display_ips(addrs: impl Iterator<Item = IpAddr>) -> Vec<String> {
    addrs
        .filter(|ip| ip.is_ipv4())
        .map(|ip| ip.to_string())
        .collect()
}

/// True when two IPv4 addresses share the same /24 (same LAN segment).
fn same_subnet24(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(x), IpAddr::V4(y)) => x.octets()[..3] == y.octets()[..3],
        _ => false,
    }
}

/// The status window polls this every second. Async on purpose (v0.2.1):
/// in Tauri v2 a synchronous command runs on the main thread, and on
/// Windows a slow poll could stall the WebView event loop so the IPC
/// response never reached the page (UI stuck on "Loading" with a live
/// backend). An async command runs on the runtime worker threads
/// instead; the body has no awaits, it just must not run on the main
/// thread.
///
/// Two Tauri rules for async commands (v0.2.1 fix, CI #57): the return
/// type must be a `Result` (plain values do not implement
/// `IntoResponse` for async commands), and the command must NOT take
/// `State<'_, _>` — the future has to be `'static`, but `State`
/// borrows from the invoke message. Take the owned `AppHandle` and
/// clone the `Arc` out of it instead.
#[tauri::command]
async fn get_status(app: AppHandle) -> Result<Status, String> {
    let state: Arc<AppState> = app.state::<Arc<AppState>>().inner().clone();
    let now = macwinsync_core::now_ms();
    let seconds_left = lock_or_recover(
        &state.pairing_open_until,
        "pairing_open_until",
        &state.file_logger,
    )
    .saturating_sub(now)
        / 1000;
    let peers = lock_or_recover(&state.peers, "peers", &state.file_logger).clone();
    let live = lock_or_recover(&state.peer_live, "peer_live", &state.file_logger).clone();
    let probes = lock_or_recover(&state.peer_probe, "peer_probe", &state.file_logger).clone();
    let peer_syncs =
        lock_or_recover(&state.peer_last_sync, "peer_last_sync", &state.file_logger).clone();
    let (last_sync_ms, last_sync_kind) =
        lock_or_recover(&state.last_sync, "last_sync", &state.file_logger).clone();
    let activity = lock_or_recover(
        &state.peer_last_activity,
        "peer_last_activity",
        &state.file_logger,
    )
    .clone();
    // The one real LAN address (default-route interface), if known.
    let primary = macwinsync_core::discovery::primary_local_ip();
    // Hoist every MutexGuard-derived value into a plain local BEFORE
    // building the return value (CI #63): a guard created inside the
    // tail expression lives until the end of the statement, still
    // borrowing `state` when the async future drops it — E0597. A
    // `let` drops the guard at the end of its own statement, so the
    // struct below only holds owned values.
    let files_synced =
        lock_or_recover(&state.file_engine, "file_engine", &state.file_logger).files_synced;
    // File conflicts (Phase 2, #4): hoisted like files_synced so
    // the guard drops before the return expression (CI #63).
    let (conflict_count, latest_conflict) = {
        let engine = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger);
        (engine.conflicts, engine.latest_conflict.clone())
    };
    let file_count = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .local_manifest()
        .len();
    // App version from the Tauri config (tauri.conf.json), the single
    // source of truth for releases — NOT the Cargo workspace version
    // (0.1.0) and NOT a hardcoded string in the frontend.
    let version = app
        .config()
        .version
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    let sync_folder = state
        .sync_folder
        .lock()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    // Auto-start (v0.4): the preference in settings.json, synced from
    // the OS mechanism on startup and by the toggle. Best-effort: a
    // corrupt settings file reads as off.
    let auto_start = state
        .store
        .load_settings()
        .map(|s| s.auto_start)
        .unwrap_or(false);
    // History privacy (Phase 2, Issue #5): the settings behind the
    // history card, plus the secret-drop count since start. A
    // corrupt settings file reads as the safe defaults (filter on,
    // recording on, no expiry).
    let history_settings = state.store.load_settings().unwrap_or_default();
    let history_secret_dropped = state.history_secret_dropped.load(Ordering::Relaxed);
    Ok(Status {
        device_id: state.identity.id.clone(),
        device_name: state.identity.name.clone(),
        version,
        paused: state.is_paused(),
        paired: state
            .store
            .load_paired()
            .unwrap_or_default()
            .into_iter()
            .map(|d| {
                let (reachable, checked_at_ms) = probes.get(&d.id).copied().unwrap_or((false, 0));
                let (last_sync_ms, last_sync_kind) =
                    peer_syncs.get(&d.id).cloned().unwrap_or((0, String::new()));
                PairedDeviceInfo {
                    addresses: {
                        // IPv4 only, same-LAN-segment addresses first.
                        let mut ips: Vec<IpAddr> = peers
                            .get(&d.id)
                            .map(|addrs| {
                                addrs
                                    .iter()
                                    .map(|a| a.ip())
                                    .filter(|ip| ip.is_ipv4())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Some(p) = primary {
                            ips.sort_by_key(|ip| !same_subnet24(*ip, p));
                        }
                        ips.iter().map(|ip| ip.to_string()).collect()
                    },
                    connected: is_recently_active(activity.get(&d.id).copied().unwrap_or(0), now),
                    live_sockets: live.get(&d.id).copied().unwrap_or(0),
                    reachable,
                    checked_at_ms,
                    last_sync_ms,
                    last_sync_kind,
                    name: d.name,
                    id: d.id,
                    last_seen_ms: d.last_seen_ms,
                }
            })
            .collect(),
        pairing_seconds_left: seconds_left,
        // Show only the real LAN IP when we can tell which one it is
        // (default-route interface); otherwise fall back to the list.
        local_addresses: match primary {
            Some(ip) => vec![ip.to_string()],
            None => display_ips(macwinsync_core::discovery::local_addresses().into_iter()),
        },
        last_sync_ms,
        last_sync_kind,
        queued: state.outbox_depth.load(Ordering::Relaxed),
        clipboard_dropped: state.clipboard_dropped_total.load(Ordering::Relaxed),
        files_synced,
        conflict_count,
        latest_conflict,
        file_count,
        connections: state.sync_connections.load(Ordering::SeqCst),
        sync_folder,
        auto_start,
        log_file_enabled: state.file_logger.is_enabled(),
        // Phase 1, #1: a wake recovery is in progress until the
        // reconnecting window set by the wake handler expires.
        reconnecting: now < state.reconnecting_until_ms.load(Ordering::SeqCst),
        // Phase 2, Issue #5: history privacy state for the history card.
        history_paused: history_settings.history_paused,
        history_filter_secrets: history_settings.history_filter_secrets,
        history_retention_hours: history_settings.history_retention_hours,
        history_secret_dropped,
    })
}

/// The in-app log, oldest first. The status window polls this.
/// Async for the same reason as `get_status` (v0.2.1): never run a
/// polled command on the main thread. Same two rules apply: owned
/// `AppHandle` (no borrowed `State`), `Result` return type.
#[tauri::command]
async fn get_logs(app: AppHandle) -> Result<Vec<LogEntry>, String> {
    let state: Arc<AppState> = app.state::<Arc<AppState>>().inner().clone();
    // Same hoisting as get_status (CI #63): the guard must be dropped
    // before the return expression, not inside it.
    let logs = lock_or_recover(&state.logs, "logs", &state.file_logger)
        .iter()
        .cloned()
        .collect();
    Ok(logs)
}

/// Clear the in-app log. This clears ONLY the in-memory ring buffer,
/// never the log file on disk — the file is the durable record.
#[tauri::command]
fn clear_logs(state: State<'_, Arc<AppState>>) {
    lock_or_recover(&state.logs, "logs", &state.file_logger).clear();
}

/// Absolute path of the durable log file ("" when logging is disabled).
#[tauri::command]
fn get_log_path(state: State<'_, Arc<AppState>>) -> String {
    state.file_logger.path.to_string_lossy().into_owned()
}

/// Reveal the durable log file in the OS file manager. The in-app list is
/// only a 200-entry ring buffer, so this is the way to the full history.
#[tauri::command]
fn open_log_file(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let path = state.file_logger.path.clone();
    if path.as_os_str().is_empty() {
        return Err("file logging is disabled".to_string());
    }
    if !path.exists() {
        return Err(format!("log file not found: {}", path.display()));
    }
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open")
        .arg("-R")
        .arg(&path)
        .spawn();
    #[cfg(target_os = "windows")]
    let spawned = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn();
    #[cfg(target_os = "linux")]
    let spawned = std::process::Command::new("xdg-open")
        .arg(path.parent().unwrap_or(&path))
        .spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    let spawned: Result<std::process::Child, std::io::Error> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported platform",
    ));
    spawned
        .map(|_| path.to_string_lossy().into_owned())
        .map_err(|e| e.to_string())
}

/// Forget a paired device completely.
///
/// Removes everything that could identify this peer: the `paired.json`
/// entry, the pinned certificate (`{id}.pem`), the discovery address,
/// the live-connection bookkeeping and the cached file-sync capability.
/// A live connection is closed first, so its reader thread exits instead
/// of continuing to apply that peer's clipboard.
///
/// Afterwards the peer is a stranger: its certificate is no longer in
/// the trust store, reconnect attempts are rejected, and pairing again
/// starts from scratch with a fresh 6-digit code. The device keeps its
/// own id, so re-pairing creates one clean entry — no ghost rows.
#[tauri::command]
fn remove_peer(app: AppHandle, id: String) -> Result<(), String> {
    let state: Arc<AppState> = app.state::<Arc<AppState>>().inner().clone();
    // Take the connection out of the map and replace its stream with a
    // dead one: dropping the original shuts the socket down.
    let live = lock_or_recover(&state.conns, "conns", &state.file_logger).remove(&id);
    if let Some(conn) = live {
        if let Ok(mut guard) = conn.lock() {
            let dead: Box<dyn ReadWrite + Send> = Box::new(ClosedStream);
            let old = std::mem::replace(&mut *guard, dead);
            drop(old);
        }
        state.unmark_peer_live(&id);
    }
    lock_or_recover(&state.peers, "peers", &state.file_logger).remove(&id);
    lock_or_recover(&state.peer_live, "peer_live", &state.file_logger).remove(&id);
    lock_or_recover(&state.peer_file_caps, "peer_file_caps", &state.file_logger).remove(&id);
    lock_or_recover(
        &state.peer_image_caps,
        "peer_image_caps",
        &state.file_logger,
    )
    .remove(&id);
    state.store.remove_paired(&id).map_err(|e| e.to_string())?;
    state.push_log("info", format!("removed paired device {}", short_id(&id)));
    Ok(())
}

/// What the status window shows for one history entry (v0.4). The
/// image payload itself is deliberately NOT sent to the frontend —
/// a 2 MiB PNG is ~2.8 MiB of base64, and the list only needs the
/// preview, size and time. `apply_history` re-reads the full entry
/// from the backend store by id.
#[derive(Debug, Clone, Serialize)]
struct HistoryEntryView {
    id: String,
    kind: String,
    source: String,
    preview: String,
    size_kb: u64,
    ts_ms: u64,
}

impl From<&HistoryEntry> for HistoryEntryView {
    fn from(e: &HistoryEntry) -> Self {
        Self {
            id: e.id.clone(),
            kind: match e.kind {
                HistoryKind::Text => "text".to_string(),
                HistoryKind::Image => "image".to_string(),
            },
            source: match e.source {
                HistorySource::Local => "local".to_string(),
                HistorySource::Remote => "remote".to_string(),
            },
            preview: e.preview(),
            size_kb: e.size_bytes / 1024,
            ts_ms: e.ts_ms,
        }
    }
}

/// The clipboard history, newest first (v0.4). Local only — history
/// is never synced between machines. Async for the same reason as
/// `get_status` (v0.2.1): never run a polled command on the main
/// thread.
#[tauri::command]
async fn get_history(app: AppHandle) -> Result<Vec<HistoryEntryView>, String> {
    let state: Arc<AppState> = app.state::<Arc<AppState>>().inner().clone();
    let history = state
        .history
        .lock()
        .unwrap()
        .iter()
        .map(HistoryEntryView::from)
        .collect();
    Ok(history)
}

/// Clear the clipboard history (v0.4): in-memory list and the
/// persisted history.json. The clipboard itself is untouched.
#[tauri::command]
fn clear_history(state: State<'_, Arc<AppState>>) {
    lock_or_recover(&state.history, "history", &state.file_logger).clear();
    let _ = state.store.save_history(&[]);
    state.push_log("info", "clipboard history cleared".to_string());
}

/// Copy a history entry back to the clipboard (v0.4). The watcher
/// sees the change and the engine replays it to the peer as a normal
/// copy — `replay_*` bypasses the seen-set, which holds this
/// content's hash precisely because it was copied before. The
/// watcher does not record it as a new history entry: the hash is
/// already known, so it is treated as an echo.
#[tauri::command]
fn apply_history(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    let state = state.inner().clone();
    let entry = state
        .history
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.id == id)
        .cloned()
        .ok_or_else(|| "history entry not found".to_string())?;
    let mut clipboard = SystemClipboard::new().map_err(|e| e.to_string())?;
    let now = macwinsync_core::now_ms();
    // Phase 3, #15: a replay can flush a still-pending user copy
    // out of the engine — send it now, or it is lost. The replay
    // itself goes out through the watcher's poll, as before.
    let flushed = match entry.kind {
        HistoryKind::Text => {
            let text = entry.text.clone().unwrap_or_default();
            clipboard.set_text(&text).map_err(|e| e.to_string())?;
            lock_or_recover(&state.engine, "engine", &state.file_logger).replay_text(&text, now)
        }
        HistoryKind::Image => {
            use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
            let b64 = entry.image_b64.clone().unwrap_or_default();
            let png = B64.decode(&b64).map_err(|e| e.to_string())?;
            let img = decode_png(&png).map_err(|e| e.to_string())?;
            clipboard.set_image(img).map_err(|e| e.to_string())?;
            lock_or_recover(&state.engine, "engine", &state.file_logger).replay_image(&png, now)
        }
    };
    if let Some(env) = flushed {
        if let Some(tx) = lock_or_recover(&state.send_tx, "send_tx", &state.file_logger).as_ref() {
            if tx.send(env).is_err() {
                state.push_log(
                    "warn",
                    "sender worker is gone; clipboard sync stopped".to_string(),
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Auto-start (v0.4)
// ---------------------------------------------------------------------------
//
// The OS mechanism is the source of truth; settings.json only mirrors
// the user's preference. macOS: a LaunchAgent plist in
// ~/Library/LaunchAgents (label = the bundle id, `com.macwinsync.app`).
// Windows: the HKCU Run key, via reg.exe (no new dependency — shelling
// out to OS tools is already the pattern here: powershell for the
// already-running dialog, explorer for "Open log file"). Linux:
// an XDG autostart .desktop file. The plist/Run value/.desktop Exec
// line always holds `std::env::current_exe()` — the path of the
// running binary — so a debug build and an installed build do not
// fight over one entry, and a moved app is re-pointed on startup.
//
// The entry is only ever written, never loaded: the app is already
// running when the user enables it, and loading a LaunchAgent for a
// running app would launch a second copy (which the single-instance
// guard would reject with a dialog).

#[cfg(target_os = "macos")]
const AUTOSTART_LABEL: &str = "com.macwinsync.app";

/// Path of the currently running binary, as the auto-start entry must
/// record it. None when it cannot be determined (then auto-start is
/// unavailable — better than recording a wrong path).
fn autostart_current_exe() -> Option<String> {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(target_os = "macos")]
fn autostart_entry_path() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{AUTOSTART_LABEL}.plist"))
    })
}

#[cfg(target_os = "macos")]
fn autostart_entry_text() -> Option<String> {
    std::fs::read_to_string(autostart_entry_path()?).ok()
}

#[cfg(target_os = "macos")]
fn autostart_os_enabled() -> bool {
    match (autostart_entry_text(), autostart_current_exe()) {
        (Some(text), Some(exe)) => text.contains(&xml_escape(&exe)),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn autostart_os_entry_exists() -> bool {
    autostart_entry_path().map(|p| p.exists()).unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn autostart_os_set(enabled: bool) -> Result<(), String> {
    let path = autostart_entry_path().ok_or("cannot find home directory")?;
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    let exe = autostart_current_exe().ok_or("cannot determine app path")?;
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  \
         <string>{AUTOSTART_LABEL}</string>\n  <key>ProgramArguments</key>\n  \
         <array>\n    <string>{}</string>\n  </array>\n  \
         <key>RunAtLoad</key>\n  <true/>\n</dict>\n</plist>\n",
        xml_escape(&exe)
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, plist).map_err(|e| e.to_string())
}

#[cfg(target_os = "windows")]
fn autostart_os_enabled() -> bool {
    let Some(exe) = autostart_current_exe() else {
        return false;
    };
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "MacWinSync",
        ])
        .output();
    let Ok(o) = out else {
        return false;
    };
    if !o.status.success() {
        return false;
    }
    if !exe.is_ascii() {
        // `reg query` renders the value in the console codepage, so
        // a non-ASCII exe path is mangled by from_utf8_lossy and
        // could never match — trust the entry's existence instead
        // (review S6). The entry is one we wrote; a stale path with
        // a non-ASCII exe is a corner the startup rewrite skips
        // rather than rewriting on every launch.
        return true;
    }
    String::from_utf8_lossy(&o.stdout).contains(&exe)
}

#[cfg(target_os = "windows")]
fn autostart_os_entry_exists() -> bool {
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "MacWinSync",
        ])
        .output();
    matches!(out, Ok(o) if o.status.success())
}

#[cfg(target_os = "windows")]
fn autostart_os_set(enabled: bool) -> Result<(), String> {
    if !enabled {
        // Deleting a missing value fails; check existence first
        // instead of parsing reg's stderr, whose wording is
        // locale-sensitive (review S6 — on a non-English Windows
        // the old "unable to find" check never matched).
        if !autostart_os_entry_exists() {
            return Ok(());
        }
        let out = std::process::Command::new("reg")
            .args([
                "delete",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "MacWinSync",
                "/f",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "reg delete failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        return Ok(());
    }
    let exe = autostart_current_exe().ok_or("cannot determine app path")?;
    // The Run value is the quoted exe path (standard for paths with
    // spaces). The binary is GUI-subsystem, so no console window
    // opens at login.
    let value = format!("\"{exe}\"");
    let out = std::process::Command::new("reg")
        .args([
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "MacWinSync",
            "/t",
            "REG_SZ",
            "/d",
            &value,
            "/f",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "reg add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn autostart_entry_path() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join(".config/autostart")
            .join("macwinsync.desktop")
    })
}

#[cfg(target_os = "linux")]
fn autostart_os_enabled() -> bool {
    let Some(exe) = autostart_current_exe() else {
        return false;
    };
    match autostart_entry_path().and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => text.contains(&format!("Exec=\"{exe}\"")),
        None => false,
    }
}

#[cfg(target_os = "linux")]
fn autostart_os_entry_exists() -> bool {
    autostart_entry_path().map(|p| p.exists()).unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn autostart_os_set(enabled: bool) -> Result<(), String> {
    let path = autostart_entry_path().ok_or("cannot find home directory")?;
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    let exe = autostart_current_exe().ok_or("cannot determine app path")?;
    // The Exec line is quoted so paths with spaces still work
    // (review S5); the .desktop file is UTF-8, so no codepage issue.
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=MacWinSync\nExec=\"{exe}\"\nX-GNOME-Autostart-enabled=true\n"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, desktop).map_err(|e| e.to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn autostart_os_enabled() -> bool {
    false
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn autostart_os_entry_exists() -> bool {
    false
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn autostart_os_set(_enabled: bool) -> Result<(), String> {
    Err("auto-start is not supported on this platform".to_string())
}

/// Label for the tray menu item, so the state is visible without
/// opening the status window.
fn autostart_menu_label(enabled: bool) -> &'static str {
    if enabled {
        "✓ Start at login"
    } else {
        "Start at login"
    }
}

/// Set auto-start and keep the tray label + settings in sync.
/// The OS write runs first: if it fails, settings are untouched, so
/// the UI never claims auto-start is on when the entry is missing.
fn apply_auto_start(
    _app: &AppHandle,
    state: &Arc<AppState>,
    enabled: bool,
) -> Result<bool, String> {
    autostart_os_set(enabled)?;
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.auto_start = enabled;
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    if let Some(item) =
        lock_or_recover(&state.autostart_item, "autostart_item", &state.file_logger).as_ref()
    {
        let _ = item.set_text(autostart_menu_label(enabled));
    }
    state.push_log(
        "info",
        if enabled {
            "auto-start enabled".to_string()
        } else {
            "auto-start disabled".to_string()
        },
    );
    Ok(enabled)
}

#[tauri::command]
fn set_auto_start(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<bool, String> {
    apply_auto_start(&app, &state, enabled)
}

/// History privacy settings (Phase 2, Issue #5): one command per
/// option, following the `set_auto_start` pattern — load the
/// existing settings first (never construct a fresh `SyncSettings`,
/// which would reset every other setting), mutate one field, save.
#[tauri::command]
fn set_history_paused(state: State<'_, Arc<AppState>>, paused: bool) -> Result<bool, String> {
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.history_paused = paused;
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    state.push_log(
        "info",
        if paused {
            "clipboard history recording paused".to_string()
        } else {
            "clipboard history recording resumed".to_string()
        },
    );
    Ok(paused)
}

#[tauri::command]
fn set_history_filter_secrets(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<bool, String> {
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.history_filter_secrets = enabled;
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    state.push_log(
        "info",
        if enabled {
            "history secret filter enabled: suspected passwords/tokens will not be recorded"
                .to_string()
        } else {
            "history secret filter disabled: suspected passwords/tokens will be recorded"
                .to_string()
        },
    );
    Ok(enabled)
}

#[tauri::command]
fn set_history_retention_hours(state: State<'_, Arc<AppState>>, hours: u64) -> Result<u64, String> {
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.history_retention_hours = hours;
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    state.push_log(
        "info",
        if hours == 0 {
            "history retention: never expire".to_string()
        } else {
            format!("history retention: entries older than {hours}h will expire")
        },
    );
    // Take effect at once: prune now instead of waiting for the
    // next copy or restart.
    if let Some(max_age) = settings.history_max_age_ms() {
        let mut history = lock_or_recover(&state.history, "history", &state.file_logger);
        let pruned = prune_expired(&mut history, macwinsync_core::now_ms(), Some(max_age));
        if pruned > 0 {
            let snapshot: Vec<HistoryEntry> = history.iter().cloned().collect();
            drop(history);
            let _ = state.store.save_history(&snapshot);
            state.push_log(
                "info",
                format!("pruned {pruned} expired clipboard history entries"),
            );
        }
    }
    Ok(hours)
}

/// Reconcile the auto-start preference with the OS entry on startup
/// (v0.4). The OS entry is the truth: if the user removed it by hand
/// (System Settings, regedit, deleting the plist), the preference
/// turns off instead of being silently recreated. If the entry exists
/// but points at a different path (the app moved), it is rewritten
/// with the current path — the user asked for auto-start, only the
/// location is stale. Never fails startup.
fn sync_autostart_on_startup(state: &Arc<AppState>) {
    let mut enabled = autostart_os_enabled();
    if !enabled && autostart_os_entry_exists() && autostart_os_set(true).is_ok() {
        enabled = true;
        state.push_log(
            "info",
            "auto-start entry updated to the current app location".to_string(),
        );
    }
    let mut settings = state.store.load_settings().unwrap_or_default();
    if settings.auto_start != enabled {
        settings.auto_start = enabled;
        let _ = state.store.save_settings(&settings);
    }
}

/// Change the sync folder: validate the path, create it, persist the
/// override in settings, and update the running state. Existing files
/// are NOT moved — v0.2 folder sync will use the new location.
#[tauri::command]
fn set_sync_folder(state: State<'_, Arc<AppState>>, path: String) -> Result<String, String> {
    let path = PathBuf::from(path.trim());
    if path.as_os_str().is_empty() {
        return Err("folder path is empty".to_string());
    }
    if !path.is_absolute() {
        return Err("folder path must be absolute".to_string());
    }
    apply_sync_folder(&state, path)
}

/// Pick the sync folder with the OS native folder dialog (Browse
/// button). Cancelling leaves the folder unchanged. The blocking
/// dialog call is fine here: Tauri commands do not run on the main
/// thread.
#[tauri::command]
fn pick_sync_folder(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<String, String> {
    use tauri_plugin_dialog::{DialogExt, FilePath};
    match app.dialog().file().blocking_pick_folder() {
        Some(FilePath::Path(path)) => apply_sync_folder(&state, path),
        Some(FilePath::Url(url)) => Err(format!("unsupported folder URL: {url}")),
        None => Err("no folder selected".to_string()),
    }
}

/// Shared by `set_sync_folder` and `pick_sync_folder`: create the
/// folder, persist the override, update the running state, log it.
/// Loads the existing settings first (v0.4 fix): constructing a fresh
/// `SyncSettings` here used to reset every other setting (auto-start)
/// to its default whenever the folder changed.
fn apply_sync_folder(state: &Arc<AppState>, path: PathBuf) -> Result<String, String> {
    macwinsync_core::syncfolder::ensure_sync_folder_at(&path).map_err(|e| e.to_string())?;
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.sync_folder = Some(path.clone());
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    *lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger) = path.clone();
    // The file engine follows the folder: manifests and transfers
    // reset, the next scan rebuilds from the new location.
    lock_or_recover(&state.file_engine, "file_engine", &state.file_logger).set_root(path.clone());
    state.push_log("info", format!("sync folder changed to {}", path.display()));
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
fn set_paused(app: AppHandle, state: State<'_, Arc<AppState>>, paused: bool) {
    apply_paused(&app, &state, paused);
}

/// Set the paused state and keep the tray menu/tooltip in sync, whether
/// the pause came from the tray menu or the status window (NEW-6).
fn apply_paused(app: &AppHandle, state: &Arc<AppState>, paused: bool) {
    {
        let mut engine = lock_or_recover(&state.engine, "engine", &state.file_logger);
        if paused {
            engine.pause();
        } else {
            engine.resume();
        }
    }
    state.push_log(
        "info",
        if paused {
            "sync paused".to_string()
        } else {
            "sync resumed".to_string()
        },
    );
    if let Some(item) =
        lock_or_recover(&state.pause_item, "pause_item", &state.file_logger).as_ref()
    {
        let _ = item.set_text(if paused { "Resume sync" } else { "Pause sync" });
    }
    if let Some(t) = app.tray_by_id("main") {
        let _ = t.set_tooltip(if paused {
            Some("MacWinSync (paused)")
        } else {
            Some("MacWinSync")
        });
    }
}

/// Open the 60 s pairing window and rotate the code (finding 4: the code
/// is fresh for every window, so a code seen once cannot be reused later).
#[tauri::command]
fn allow_pairing(state: State<'_, Arc<AppState>>) -> String {
    let code = PairingCode::generate();
    let code_str = code.as_str().to_string();
    *lock_or_recover(&state.pairing_code, "pairing_code", &state.file_logger) = code;
    *lock_or_recover(
        &state.pairing_open_until,
        "pairing_open_until",
        &state.file_logger,
    ) = macwinsync_core::now_ms() + 60_000;
    *lock_or_recover(
        &state.pairing_failures,
        "pairing_failures",
        &state.file_logger,
    ) = 0;
    state.push_log("info", "pairing window opened (60s)".to_string());
    code_str
}

/// The current pairing code, or "" when no pairing window is open
/// (NEW-5: never display a dead code as if it were valid).
#[tauri::command]
fn show_pairing_code(state: State<'_, Arc<AppState>>) -> String {
    if macwinsync_core::now_ms()
        >= *lock_or_recover(
            &state.pairing_open_until,
            "pairing_open_until",
            &state.file_logger,
        )
    {
        return String::new();
    }
    lock_or_recover(&state.pairing_code, "pairing_code", &state.file_logger)
        .as_str()
        .to_string()
}

/// Initiate pairing with a peer: send the code shown on the peer's
/// status window to its pairing port over TOFU-TLS (finding 5). On
/// accept, the peer is pinned using the fingerprint and certificate
/// authenticated by the TLS handshake.
#[tauri::command]
fn request_pairing(
    state: State<'_, Arc<AppState>>,
    ip: String,
    code: String,
) -> Result<bool, String> {
    let code = PairingCode::parse(&code).ok_or("code must be 6 digits")?;
    // IPv6-safe: "ip:port" parsing fails for bare IPv6 (nit 20).
    let ip_addr: IpAddr = ip.parse().map_err(|e| format!("bad IP address: {e}"))?;
    let addr = SocketAddr::new(ip_addr, PAIRING_PORT);
    let req = PairingRequest::new(&state.identity, &code);
    let (resp, fingerprint, der) =
        send_pair_request_tls(&addr, &state.identity, &req).map_err(|e| {
            state.push_log("warn", format!("pairing to {ip} failed: {e}"));
            e.to_string()
        })?;
    if !resp.accepted {
        state.push_log("warn", format!("pairing rejected by {ip}"));
        return Ok(false);
    }
    pin_peer_from_response(&state.store, &resp, &fingerprint, &der).map_err(|e| e.to_string())?;
    // v0.4.2: the address the user typed is known-good — seed the
    // address table and persist it. Previously pairing only pinned
    // the certificate, so the new peer stayed unreachable until mDNS
    // happened to discover it. That is precisely the case a manual
    // "Peer IP" field exists for, and it silently did nothing.
    let sync_addr = SocketAddr::new(ip_addr, SYNC_PORT);
    state
        .peers
        .lock()
        .unwrap()
        .insert(resp.device_id.clone(), vec![sync_addr]);
    remember_peer_addr(state.inner(), &resp.device_id, &sync_addr);
    state.push_log(
        "info",
        format!("paired with {} ({})", resp.name, short_id(&resp.device_id)),
    );
    Ok(true)
}

/// Trigger an immediate reachability probe (Refresh button). The probe
/// runs in the background; results flow through the next `get_status`
/// poll. A probe already in progress is not duplicated.
#[tauri::command]
fn refresh_peer_status(state: State<'_, Arc<AppState>>) {
    let state = state.inner().clone();
    std::thread::spawn(move || probe_all(&state));
}

/// Probe every paired peer once: TLS-connect + hello, then close.
/// A peer with a live connection already counts as reachable.
/// Records (reachable, checked_at_ms) per peer in `peer_probe`.
fn probe_all(state: &Arc<AppState>) {
    if state.probing.swap(true, Ordering::SeqCst) {
        return;
    }
    let peers = state.store.load_paired().unwrap_or_default();
    for peer in &peers {
        let live = lock_or_recover(&state.peer_live, "peer_live", &state.file_logger)
            .contains_key(&peer.id);
        let reachable = live || probe_peer(state, &peer.id);
        let prev = state
            .peer_probe
            .lock()
            .unwrap()
            .insert(peer.id.clone(), (reachable, macwinsync_core::now_ms()));
        // Log only on change, so a steady state does not spam the log
        // every 30 s.
        if prev.map(|(r, _)| r) != Some(reachable) {
            state.push_log(
                if reachable { "info" } else { "warn" },
                format!(
                    "probe {}: {}",
                    peer.name,
                    if reachable { "reachable" } else { "offline" }
                ),
            );
        }
    }
    state.probing.store(false, Ordering::SeqCst);
}

/// Reachability check for one peer: connect with TOFU-TLS, send a
/// hello, close. Uses the same connect path as the sender worker, so
/// a success here means a real sync would work.
fn probe_peer(state: &Arc<AppState>, peer_id: &str) -> bool {
    // Reasons are logged at debug level: the probe loop runs every
    // 30 s, and probe_all already logs the reachable/offline
    // transition once (warn) — a warn per attempt would re-spam the
    // 200-entry ring. The reason is still in the file log and the
    // log viewer when diagnosing an offline peer.
    let addrs = match lock_or_recover(&state.peers, "peers", &state.file_logger).get(peer_id) {
        Some(a) if !a.is_empty() => a.clone(),
        _ => {
            // v0.4.2: discovery is only the primary source. It can be
            // permanently unavailable — a Windows host with an empty
            // inbound firewall rule set silently drops every mDNS
            // reply, so the peer never appears no matter how long we
            // wait. Fall back to the address it was last reached at.
            let remembered = state.store.peer_addrs(peer_id);
            if remembered.is_empty() {
                state.push_log(
                    "debug",
                    format!(
                        "probe {peer_id}: no addresses known (not discovered, none remembered)"
                    ),
                );
                return false;
            }
            state.push_log(
                "debug",
                format!(
                    "probe {peer_id}: discovery empty, trying {} remembered address(es)",
                    remembered.len()
                ),
            );
            remembered
        }
    };
    let pems = state.store.peer_cert_pems().unwrap_or_default();
    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
    let config = match build_client_config(&state.identity, &pem_refs) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            state.push_log(
                "debug",
                format!("probe {peer_id}: client config failed: {e}"),
            );
            return false;
        }
    };
    let Some((mut stream, ok_addr)) = connect_to_peer(state, &config, &addrs) else {
        // Per-address failures are already logged by connect_to_peer.
        state.push_log("debug", format!("probe {peer_id}: connect failed"));
        return false;
    };
    // Reachability only: a plain Hello with no caps, so the probed
    // peer does not treat this probe as a file-capable connection
    // and send a manifest into a socket about to close (review fix).
    let hello = Envelope::hello(&state.identity.id, 0, macwinsync_core::now_ms());
    let ok = send_envelope(&mut stream, &hello).is_ok();
    if !ok {
        state.push_log("debug", format!("probe {peer_id}: hello send failed"));
    } else {
        // The peer answered here — record exactly this address as
        // proven (Phase 1, #2), so the next dial tries it first.
        remember_peer_addr(state, peer_id, &ok_addr);
    }
    ok
}

/// Background probe loop: re-check every paired peer every 30 s, so
/// the status window shows fresh connection state without the user
/// having to press Refresh.
fn spawn_probe_loop(state: Arc<AppState>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(30));
        probe_all(&state);
    });
}

/// Show the "already running" dialog (best-effort; errors ignored).
/// macOS/Windows get a native dialog; Linux and anything else fall
/// back to stderr.
fn show_already_running_dialog() {
    const MSG: &str = "MacWinSync is already running (or another app is using ports 53318/53319). Only one copy can run at a time. Quit the running copy (tray menu -> Quit MacWinSync) and try again.";
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(format!(
                "display dialog \"{MSG}\" buttons {{\"OK\"}} default button \"OK\" with title \"MacWinSync\""
            ))
            .status();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("powershell")
            .arg("-Command")
            .arg(format!(
                "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.MessageBox]::Show('{MSG}', 'MacWinSync')"
            ))
            .status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        diag(format!("MacWinSync: {MSG}"));
    }
}

/// Bind a port with retries: 53318/53319 sit inside macOS's ephemeral
/// range (49152-65535), so an unrelated outbound connection can hold
/// one briefly and a single failed bind does not prove another
/// instance is running. Retry 10x at 300 ms (~3 s window), then show
/// the already-running dialog and exit. The retry is logged to stderr
/// and to the file log (same `[{ts_ms}] [warn]` format as push_log).
fn bind_with_retry(port: u16, logger: &FileLogger) -> TcpListener {
    for attempt in 0..10 {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => return l,
            Err(e) if attempt < 9 => {
                let line = format!(
                    "[{}] [warn] bind {port} failed ({e}), retrying",
                    macwinsync_core::now_ms()
                );
                diag(&line);
                logger.write_line(&line);
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(_) => {
                show_already_running_dialog();
                std::process::exit(1);
            }
        }
    }
    unreachable!()
}

/// App Nap exemption (macOS only).
///
/// The clipboard watcher checks the pasteboard every 100 ms (150 ms
/// without a generation counter). When the window is not focused,
/// App Nap coalesces that timer: measured on macOS 27 with the app
/// in the background, `sample` showed the watcher completing **4
/// polls in 30 s** (~7.5 s per pass) while 99.9 % of its samples sat
/// in `nanosleep`. The result was clipboard sync that arrived
/// "whenever it felt like it" (2 s to 26 s) and silently dropped
/// every copy made between two polls.
///
/// Holding a user-initiated activity assertion for the lifetime of the
/// process opts out of App Nap. Use the typed constant
/// `NSActivityOptions::UserInitiatedAllowingIdleSystemSleep`
/// (0x00EFFFFF): it still lets the display and the system idle-sleep
/// — only the timer coalescing is disabled. (Review fix, v0.3.4: the
/// hand-written literal 0x00FF_FFFF is plain `NSActivityUserInitiated`,
/// which *includes* `IdleSystemSleepDisabled` — the Mac would never
/// idle-sleep while the app runs.)
#[cfg(target_os = "macos")]
fn prevent_app_nap() {
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

    // Typed objc2 API: processInfo, beginActivityWithOptions:reason:
    // and NSString::from_str are all safe functions, so no unsafe
    // block is needed (an unnecessary one would fail CI's -D warnings).
    let info = NSProcessInfo::processInfo();
    let reason = NSString::from_str("MacWinSync clipboard and file sync");
    let token = info.beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        &reason,
    );
    // The returned token is an owning reference: dropping it would
    // end the assertion, so leak it for the lifetime of the process.
    std::mem::forget(token);
}

#[cfg(not(target_os = "macos"))]
fn prevent_app_nap() {}

fn main() {
    // Must run before the background threads start: App Nap would
    // throttle the clipboard poll (see `prevent_app_nap`).
    prevent_app_nap();
    // File logger (C8): initialise before the single-instance guard
    // so a bind retry is recorded in the file log too.
    let file_logger = Arc::new(FileLogger::new());
    // Panic hook (Phase 0, Issue #3): install before any thread
    // spawns, so a background thread dying is recorded in the file
    // log instead of vanishing silently.
    install_panic_hook(file_logger.clone());
    if !file_logger.is_enabled() {
        diag("MacWinSync: file logging disabled (could not open log file)");
    }
    // Single-instance guard (C7): bind both ports up front. If
    // either stays taken after retries, another copy is already
    // running — show a dialog and exit instead of starting a second
    // tray app whose listeners silently fail to bind.
    let sync_listener = bind_with_retry(SYNC_PORT, &file_logger);
    let pairing_listener = bind_with_retry(PAIRING_PORT, &file_logger);
    let name = default_device_name();
    let store = Store::new(macwinsync_core::device::data_dir());
    // Startup failures (Phase 0, Issue #3): the old `.expect(...)`
    // panicked with no explanation a GUI user could see. Fail
    // gracefully instead: log it, show a dialog, exit cleanly.
    let identity = match store.identity_or_create(&name) {
        Ok(id) => id,
        Err(e) => fail_startup(
            &file_logger,
            &format!("Could not load or create the device identity ({e}). Check the app data folder and try again."),
        ),
    };
    let sync_folder = match ensure_sync_folder_for(&store) {
        Ok(folder) => folder,
        Err(e) => fail_startup(
            &file_logger,
            &format!(
                "Could not create the sync folder ({e}). Check the folder setting and try again."
            ),
        ),
    };
    // No console any more: record the startup banner in the durable log.
    file_logger.write_line(&format!(
        "[{}] [info] sync folder {}",
        macwinsync_core::now_ms(),
        sync_folder.display()
    ));
    // File sync channel (v0.2): the scanner and the reader threads
    // produce file envelopes; the sender worker consumes them.
    let (file_tx, file_rx) = std::sync::mpsc::channel::<(String, Envelope)>();

    // Keep a logger handle for the run-error path below: the
    // state's copy moves into the Tauri builder.
    let startup_logger = file_logger.clone();
    // Conflict file names carry the local device name (Phase 2,
    // #4): `name (conflict, <device>, <time>).ext`.
    let mut file_engine = FileEngine::new(sync_folder.clone());
    file_engine.set_device_name(identity.name.clone());
    let state = Arc::new(AppState {
        store: store.clone(),
        identity: identity.clone(),
        engine: Mutex::new(SyncEngine::new(&identity.id)),
        peers: Mutex::new(HashMap::new()),
        pairing_code: Mutex::new(PairingCode::generate()),
        pairing_open_until: Mutex::new(0),
        pairing_failures: Mutex::new(0),
        send_tx: Mutex::new(None),
        pause_item: Mutex::new(None),
        sync_connections: AtomicUsize::new(0),
        pairing_connections: AtomicUsize::new(0),
        sync_folder: Mutex::new(sync_folder.clone()),
        peer_live: Mutex::new(HashMap::new()),
        peer_probe: Mutex::new(HashMap::new()),
        probing: AtomicBool::new(false),
        logs: Mutex::new(VecDeque::new()),
        conns: Mutex::new(HashMap::new()),
        last_sync: Mutex::new((0, String::new())),
        peer_last_sync: Mutex::new(HashMap::new()),
        outbox_depth: AtomicUsize::new(0),
        clipboard_dropped_total: AtomicU64::new(0),
        file_engine: Mutex::new(file_engine),
        file_seq: AtomicU64::new(0),
        file_tx,
        file_logger,
        peer_file_caps: Mutex::new(HashMap::new()),
        peer_image_caps: Mutex::new(HashMap::new()),
        peer_pong_caps: Mutex::new(HashMap::new()),
        peer_heartbeat: Mutex::new(HashMap::new()),
        send_bps: Mutex::new(HashMap::new()),
        peer_sends_heartbeat: Mutex::new(std::collections::HashSet::new()),
        image_drop_warned: Mutex::new(std::collections::HashSet::new()),
        peer_last_activity: Mutex::new(HashMap::new()),
        discovery: Mutex::new(None),
        // Seeded with the current addresses; spawn_discovery refreshes
        // it once the session is up (Phase 1, #2).
        advertised_addrs: Mutex::new(advertise_addresses()),
        reconnecting_until_ms: AtomicU64::new(0),
        reset_backoff: AtomicBool::new(false),
        scan_now: AtomicBool::new(false),
        rebaseline_clipboard: AtomicBool::new(false),
        // Clipboard history (v0.4): restore the previous run's list.
        // A corrupt history.json loads as empty (see Store).
        history: Mutex::new(
            store
                .load_history()
                .into_iter()
                .collect::<VecDeque<HistoryEntry>>(),
        ),
        history_secret_dropped: AtomicU64::new(0),
        autostart_item: Mutex::new(None),
    });
    // History retention (Phase 2, Issue #5): prune entries older
    // than the retention setting on load, so an upgrade to a 24 h
    // retention does not keep last week's clips until the next copy.
    // A parse error in history.json already loads as empty (see
    // Store) — pruning never deletes the whole file on a guess, and
    // with no retention configured (0 = never expire) nothing is
    // pruned at all.
    {
        let settings = store.load_settings().unwrap_or_default();
        if let Some(max_age) = settings.history_max_age_ms() {
            let mut history = lock_or_recover(&state.history, "history", &state.file_logger);
            let pruned = prune_expired(&mut history, macwinsync_core::now_ms(), Some(max_age));
            if pruned > 0 {
                let snapshot: Vec<HistoryEntry> = history.iter().cloned().collect();
                drop(history);
                if store.save_history(&snapshot).is_ok() {
                    state.push_log(
                        "info",
                        format!("pruned {pruned} expired clipboard history entries on startup"),
                    );
                }
            }
        }
    }
    // Auto-start (v0.4): reconcile the preference with the OS entry
    // before the tray menu is built, so its label starts correct.
    sync_autostart_on_startup(&state);
    // Restore delete tombstones from the previous run.
    let mut tombstone_count = 0usize;
    if let Ok(tombs) = store.load_tombstones() {
        tombstone_count = tombs.len();
        lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
            .set_tombstones(tombs);
    }
    // Crash-residue cleanup (Phase 0, Issue #3): orphaned `.part`
    // files are unrenamed incoming transfers with no persistent
    // index, so they are safe to delete — but only here, at startup,
    // before any transfer thread runs. Tombstones are pruned only
    // by the safe rule in `prune_stale_tombstones` (file exists
    // again under the sync root); anything else is kept and only
    // counted, never deleted on a guess.
    let parts_removed = cleanup_stale_parts(&sync_folder);
    let stale_tombstones = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .prune_stale_tombstones();
    if stale_tombstones > 0 {
        let tombs = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
            .tombstones()
            .clone();
        let _ = store.save_tombstones(&tombs);
    }
    state.push_log(
        "info",
        format!(
            "startup cleanup: restored {tombstone_count} delete tombstone(s), removed {parts_removed} orphaned transfer file(s), pruned {stale_tombstones} stale tombstone(s)"
        ),
    );
    state.push_log(
        "info",
        format!(
            "MacWinSync started on {} ({}), sync folder {}",
            identity.name,
            short_id(&identity.id),
            sync_folder.display()
        ),
    );

    // v0.4.2: seed the address table with the address each paired peer
    // was last reached at. Discovery overwrites this when it works, but
    // mDNS is not always available — a Windows host with an empty
    // inbound firewall rule set drops every reply, and then this is the
    // only way the dialer ever learns where the peer is.
    {
        let paired = store.load_paired().unwrap_or_default();
        let mut table = lock_or_recover(&state.peers, "peers", &state.file_logger);
        let mut seeded = 0usize;
        for peer in &paired {
            let addrs: Vec<SocketAddr> = peer
                .last_addrs
                .iter()
                .filter_map(|r| r.addr.parse::<SocketAddr>().ok())
                .collect();
            if !addrs.is_empty() {
                table.entry(peer.id.clone()).or_insert(addrs);
                seeded += 1;
            }
        }
        drop(table);
        if seeded > 0 {
            state.push_log(
                "info",
                format!("restored address for {seeded} paired peer(s) from the last run"),
            );
        }
    }

    // Background: clipboard watcher -> sender worker -> TLS clients.
    spawn_sync_loop(state.clone(), file_rx, sync_listener);
    // Background: file scanner -> sender worker (v0.2).
    spawn_file_scanner(state.clone());
    // Background: mDNS discovery (results land in state.peers).
    spawn_discovery(state.clone(), identity.clone());
    // Background: TLS pairing listener (accepts only inside the 60 s window).
    spawn_pairing_listener(state.clone(), pairing_listener);
    // Background: reachability probe every 30 s (connection status).
    spawn_probe_loop(state.clone());
    // Background: wake + network-change recovery (Phase 1, #1/#2).
    spawn_network_watcher(state.clone());
    // First probe soon after startup, so device states resolve in
    // ~2 s instead of waiting for the first 30 s tick.
    {
        let probe_state = state.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            probe_all(&probe_state);
        });
    }

    let run_result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_status,
            set_paused,
            allow_pairing,
            show_pairing_code,
            request_pairing,
            set_sync_folder,
            pick_sync_folder,
            refresh_peer_status,
            get_logs,
            clear_logs,
            get_log_path,
            open_log_file,
            remove_peer,
            get_history,
            clear_history,
            apply_history,
            set_history_paused,
            set_history_filter_secrets,
            set_history_retention_hours,
            set_auto_start
        ])
        .setup(move |app| {
            // Status window (finding 1): hosts the pairing form and shows
            // this device's pairing code. Visible at startup (v0.2.1):
            // a window created hidden and shown later from the tray did
            // not reliably appear or wake its WebView on Windows, and a
            // hidden WebView2 is a prime suspect for the stuck "Loading"
            // IPC freeze. The tray menu can still hide/show it.
            let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))?;
            let _window =
                WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("index.html".into()))
                    .title("MacWinSync")
                    .icon(icon.clone())?
                    .inner_size(480.0, 640.0)
                    .build()?;

            let show_item = MenuItem::with_id(app, "show", "Show status", true, None::<&str>)?;
            let pause_item = MenuItem::with_id(app, "pause", "Pause sync", true, None::<&str>)?;
            let code_item =
                MenuItem::with_id(app, "code", "Show pairing code", true, None::<&str>)?;
            let folder_item =
                MenuItem::with_id(app, "folder", "Open sync folder", true, None::<&str>)?;
            // Auto-start (v0.4): a plain MenuItem whose label flips,
            // like the pause item — no CheckMenuItem API surface. The
            // label is set from the synced preference at the end of
            // setup, once the state is in hand.
            let autostart_item =
                MenuItem::with_id(app, "autostart", "Start at login", true, None::<&str>)?;
            let allow_item = MenuItem::with_id(
                app,
                "allow_pairing",
                "Allow pairing for 60s",
                true,
                None::<&str>,
            )?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit MacWinSync", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &show_item,
                    &pause_item,
                    &code_item,
                    &allow_item,
                    &folder_item,
                    &autostart_item,
                    &PredefinedMenuItem::separator(app)?,
                    &quit_item,
                ],
            )?;
            let _tray = TrayIconBuilder::with_id("main")
                .icon(icon)
                .tooltip("MacWinSync")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .build(app)?;

            // Keep the pause item so its label can flip to "Resume sync".
            let state: State<'_, Arc<AppState>> = app.state();
            *lock_or_recover(&state.pause_item, "pause_item", &state.file_logger) =
                Some(pause_item);
            // Same for auto-start: label reflects the synced preference.
            let _ = autostart_item.set_text(autostart_menu_label(
                state
                    .store
                    .load_settings()
                    .map(|s| s.auto_start)
                    .unwrap_or(false),
            ));
            *lock_or_recover(&state.autostart_item, "autostart_item", &state.file_logger) =
                Some(autostart_item);
            Ok(())
        })
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "show" | "code" => {
                // Both open the status window, where the pairing code is
                // displayed (finding 1: println is invisible in a GUI app).
                // unminimize first: on Windows a minimized window can
                // ignore show()+focus, so summon it in all three steps.
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.unminimize();
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "pause" => {
                let state: State<'_, Arc<AppState>> = app.state();
                let paused = !state.is_paused();
                apply_paused(app, &state, paused);
            }
            "autostart" => {
                // Toggle auto-start (v0.4): the current state comes
                // from settings.json, which the startup sync keeps in
                // step with the OS entry.
                let state: State<'_, Arc<AppState>> = app.state();
                let enabled = state
                    .store
                    .load_settings()
                    .map(|s| s.auto_start)
                    .unwrap_or(false);
                if let Err(e) = apply_auto_start(app, &state, !enabled) {
                    state.push_log("warn", format!("auto-start failed: {e}"));
                }
            }
            "allow_pairing" => {
                let state: State<'_, Arc<AppState>> = app.state();
                let _code = allow_pairing(app.state());
                // NEW-5: do not log the live pairing code.
                state.push_log("info", "pairing allowed for 60s".to_string());
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.unminimize();
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "folder" => {
                let state: State<'_, Arc<AppState>> = app.state();
                let path =
                    lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger).clone();
                #[cfg(target_os = "macos")]
                let _ = std::process::Command::new("open").arg(&path).spawn();
                #[cfg(target_os = "windows")]
                let _ = std::process::Command::new("explorer").arg(&path).spawn();
                #[cfg(target_os = "linux")]
                let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .run(tauri::generate_context!());
    // Startup failure (Phase 0, Issue #3): the old `.expect(...)`
    // panicked with no explanation a GUI user could see.
    if let Err(e) = run_result {
        fail_startup(&startup_logger, &format!("MacWinSync failed to start: {e}"));
    }
}

/// Clipboard watcher: watches the OS clipboard and feeds the engine; emitted
/// envelopes go to the sender worker thread (finding 3 — the watcher
/// never blocks on a network connect).
///
/// Phase 3, #15: on macOS/Windows the watcher reads a cheap
/// generation counter (`NSPasteboard.changeCount` /
/// `GetClipboardSequenceNumber`) every 100 ms and only opens the
/// clipboard when the counter moved — no double open, no image
/// memcmp per tick. Linux has no such counter and reads the
/// clipboard every 150 ms instead. A counter jump of more than one
/// means copies happened between ticks that are gone for good
/// (the clipboard holds only the latest); the watcher logs how
/// many. A superseded-but-observed copy is flushed by the engine
/// instead of dropped, so rapid successive copies both get sent.
fn spawn_sync_loop(
    state: Arc<AppState>,
    file_rx: std::sync::mpsc::Receiver<(String, Envelope)>,
    sync_listener: TcpListener,
) {
    let (tx, rx) = std::sync::mpsc::channel::<Envelope>();
    *lock_or_recover(&state.send_tx, "send_tx", &state.file_logger) = Some(tx.clone());
    spawn_sender_worker(state.clone(), rx, file_rx);
    // Phase 3, #11: resend the last clipboard item that was queued
    // when a previous run ended (an offline queue used to vanish on
    // restart). Queued before the watcher starts, so it goes out
    // ahead of any fresh copy. The peer dedups it by hash /
    // last-write-wins if it already received it, and the worker
    // clears the file once no outbox still holds it.
    if let Some(env) = state.store.load_pending_clipboard() {
        if matches!(
            env.msg_type,
            MessageType::ClipboardText | MessageType::ClipboardImage
        ) {
            state.push_log(
                "info",
                "resending last undelivered clipboard item from previous run".to_string(),
            );
            let _ = tx.send(env);
        }
    }
    // The watcher thread gets its own Arc clone: the closure moves
    // what it captures, and `state` is still needed below for the
    // TLS server (clippy E0382 in CI #39 otherwise).
    let watcher_state = state.clone();
    std::thread::spawn(move || {
        let mut clipboard = match SystemClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                watcher_state.push_log("warn", format!("clipboard unavailable: {e}"));
                return;
            }
        };
        let mut last_text: Option<String> = None;
        // Last image seen, raw RGBA (v0.4). Change detection compares
        // the raw pixels (a memcmp, ~1 ms for a 1080p image) — PNG
        // encoding every tick just to detect "no change" would burn
        // a CPU core. Only a changed image is PNG-encoded, and only
        // once per copy.
        let mut last_image: Option<arboard::ImageData<'static>> = None;
        // Wake detector (Phase 1, #1): this loop sleeps ~100 ms per
        // pass, so a gap far past that means the machine slept —
        // the wake recovery runs on the spot. See `wake.rs` for why
        // this is a clock jump and not a `RunEvent`.
        let mut wake_detector = WakeDetector::new(WAKE_JUMP_THRESHOLD);
        // Phase 3, #15: probe once for a cheap generation counter.
        // With one (macOS/Windows) the tick is 100 ms and the
        // clipboard is only opened when the counter moved; without
        // one (Linux) the tick is 150 ms and the clipboard is read
        // every tick, as before.
        let mut last_count = clipboard.change_count().ok().flatten();
        let tick_ms = if last_count.is_some() { 100 } else { 150 };
        // The first tick always reads the clipboard, like the old
        // 300 ms poll did: the baseline starts empty, so content
        // already on the clipboard at startup is sent as a fresh
        // copy. Without this the counter skip would silently drop
        // the startup sync (a copy made while the app was down).
        let mut first_tick = true;
        // Send one envelope to the sender worker. False when the
        // worker is gone — the caller then stops the watcher.
        let send_envelope = |env: Envelope| -> bool {
            if tx.send(env).is_err() {
                watcher_state.push_log(
                    "warn",
                    "sender worker is gone; clipboard sync stopped".to_string(),
                );
                return false;
            }
            true
        };
        loop {
            std::thread::sleep(std::time::Duration::from_millis(tick_ms));
            if let Some(slept) = wake_detector.tick() {
                handle_wake(&watcher_state, slept);
            }
            // Consume the wake re-baseline flag and the pause state
            // up front: both need a clipboard read when set, even
            // on a tick where the counter did not move.
            let rebaseline = watcher_state
                .rebaseline_clipboard
                .swap(false, Ordering::SeqCst);
            let paused = watcher_state.is_paused();
            // Counter check (Phase 3, #15): when the platform
            // counter has not moved, nothing on the clipboard
            // changed — skip both reads entirely. When it moved by
            // more than one, the copies in between are gone (the
            // clipboard holds only the latest); count them so the
            // loss is visible in the log below. The check runs on
            // the first tick too, so a copy made between the probe
            // above and the first read is still counted — only the
            // skip is disabled there (see `first_tick`).
            let mut missed: u64 = 0;
            let mut counter_changed = true;
            if let Some(prev) = last_count {
                match clipboard.change_count() {
                    Ok(Some(cur)) if cur == prev && !first_tick => counter_changed = false,
                    Ok(Some(cur)) => {
                        missed = missed_clipboard_changes(prev, cur);
                        last_count = Some(cur);
                    }
                    Ok(None) => {
                        // Counter unsupported after all: read every tick.
                        last_count = None;
                    }
                    Err(_) => {
                        // Transient failure: read the clipboard this tick.
                    }
                }
            }
            first_tick = false;
            if !counter_changed && !rebaseline && !paused {
                // No change — but a pending envelope's debounce may
                // have expired, so still poll the engine.
                let env = {
                    let now = macwinsync_core::now_ms();
                    lock_or_recover(&watcher_state.engine, "engine", &watcher_state.file_logger)
                        .poll(now)
                };
                if let Some(env) = env {
                    if !send_envelope(env) {
                        return;
                    }
                }
                continue;
            }
            let current_text = clipboard.get_text().ok().flatten();
            let current_image = clipboard.get_image().ok().flatten();
            if rebaseline {
                // Phase 1, #1: just woke — take the post-wake
                // clipboard as the baseline without sending it, so
                // pre-sleep content is not re-sent as a fresh copy.
                last_text = current_text;
                last_image = current_image;
                continue;
            }
            if paused {
                // While paused, track the clipboard so a copy made during
                // the pause is not retroactively sent on resume.
                last_text = current_text;
                last_image = current_image;
                continue;
            }
            // Which half of the clipboard changed? A copy can carry
            // both text and an image (e.g. an image copied from a web
            // page brings its alt text / URL as text). The image is
            // what the user copied, so when both changed in the same
            // poll the image wins and the text is only baselined —
            // sending both would make the peer apply one and then the
            // other, ending with whichever arrived last.
            let image_changed = match (&current_image, &last_image) {
                (None, None) => false,
                (Some(_), None) | (None, Some(_)) => true,
                (Some(a), Some(b)) => {
                    a.width != b.width
                        || a.height != b.height
                        || a.bytes.as_ref() != b.bytes.as_ref()
                }
            };
            let text_changed = current_text != last_text;
            let image_arrived = image_changed && current_image.is_some();
            let now = macwinsync_core::now_ms();
            // True when a genuine new local copy was fed to the
            // engine this tick (Phase 3, #15): gates the
            // missed-copies warning below, so a counter jump caused
            // by our own remote apply (an echo) is not reported as
            // a lost copy.
            let mut fed_new = false;
            // True once the image copy is actually queued for sync
            // (or is an echo the peer already has). Only then is the
            // text that came with the copy baselined — when the image
            // is oversize or fails to encode, the text falls through
            // to the text branch below and still syncs (review S4).
            let mut image_queued = false;
            if image_arrived {
                // Safe: image_arrived implies current_image is Some.
                let img = current_image.as_ref().unwrap();
                let (width, height) = (img.width as u32, img.height as u32);
                match encode_png(img) {
                    Ok(png) => {
                        if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                            // Log once per oversized copy (the hash only
                            // changes on a new copy, so this does not
                            // spam every tick while it sits there).
                            watcher_state.push_log(
                                "warn",
                                format!(
                                    "image too large to sync ({} KB, max {} KB); stays local, text still syncs",
                                    png.len() / 1024,
                                    MAX_CLIPBOARD_IMAGE_BYTES / 1024
                                ),
                            );
                        } else {
                            let hash = hash_bytes(&png);
                            if !lock_or_recover(
                                &watcher_state.engine,
                                "engine",
                                &watcher_state.file_logger,
                            )
                            .is_known(&hash, now)
                            {
                                // Phase 3, #15: a superseded pending
                                // copy comes back here — send it now,
                                // before the newer copy's envelope
                                // below, so both reach the peer.
                                let flushed = watcher_state
                                    .engine
                                    .lock()
                                    .unwrap()
                                    .on_local_image(&png, now);
                                if let Some(env) = flushed {
                                    if !send_envelope(env) {
                                        return;
                                    }
                                }
                                fed_new = true;
                                watcher_state.record_history(HistoryEntry::image(
                                    &png,
                                    width,
                                    height,
                                    HistorySource::Local,
                                    now,
                                ));
                            }
                            image_queued = true;
                        }
                    }
                    Err(e) => {
                        watcher_state.push_log("warn", format!("PNG encode failed: {e}"));
                    }
                }
                if image_queued {
                    // The text that came with this image copy is part
                    // of the same copy — baseline it, do not send it.
                    last_text = current_text.clone();
                }
            }
            if text_changed && !image_queued {
                if let Some(text) = &current_text {
                    let hash = hash_text(text);
                    if !lock_or_recover(&watcher_state.engine, "engine", &watcher_state.file_logger)
                        .is_known(&hash, now)
                    {
                        // Phase 3, #15: send a superseded pending
                        // copy now (see the image branch above).
                        let flushed = watcher_state
                            .engine
                            .lock()
                            .unwrap()
                            .on_local_clipboard(text, now);
                        if let Some(env) = flushed {
                            if !send_envelope(env) {
                                return;
                            }
                        }
                        fed_new = true;
                        watcher_state.record_history(HistoryEntry::text(
                            text,
                            HistorySource::Local,
                            now,
                        ));
                    }
                }
                last_text = current_text.clone();
            }
            if image_changed {
                last_image = current_image;
            }
            // Phase 3, #15: the counter moved more than once between
            // ticks, and the latest change was a genuine new local
            // copy — so intermediate copies were never seen. The
            // clipboard holds only the latest; the loss is logged,
            // not silent.
            if fed_new && missed > 0 {
                watcher_state.push_log(
                    "warn",
                    format!(
                        "clipboard changed {} times since last check; only the latest could be synced ({} intermediate {} missed)",
                        missed + 1,
                        missed,
                        if missed == 1 { "copy was" } else { "copies were" }
                    ),
                );
            }
            let env = {
                let now = macwinsync_core::now_ms();
                lock_or_recover(&watcher_state.engine, "engine", &watcher_state.file_logger)
                    .poll(now)
            };
            if let Some(env) = env {
                if !send_envelope(env) {
                    return;
                }
            }
        }
    });
    spawn_tls_server(state, sync_listener);
}

/// Write one envelope to a locked connection with a per-envelope
/// adaptive write timeout (Phase 2, #9), and report the frame size
/// and write duration so the caller can feed its per-peer bandwidth
/// measurement. The timeout scales with the frame size and the
/// peer's measured bandwidth (`protocol::write_timeout_for`): a
/// small frame keeps the 1500 ms floor, a 64 KiB chunk on a slow
/// link gets up to 30 s, and a dead peer still cannot hold the
/// connection lock longer than that. The timeout is set on the
/// socket under the same connection lock that guards the write, so
/// no other writer can interleave a different timeout in between.
/// Returns the send result, the frame's estimated byte size, and
/// how long the write took.
fn send_envelope_timed(
    stream: &mut Box<dyn ReadWrite + Send>,
    env: &Envelope,
    measured_bps: Option<u64>,
) -> (macwinsync_core::Result<()>, usize, Duration) {
    let frame_bytes = envelope_frame_bytes(env);
    let timeout = write_timeout_for(frame_bytes, measured_bps);
    let _ = stream.set_write_timeout(Some(timeout));
    let started = std::time::Instant::now();
    let result = send_envelope(stream, env);
    (result, frame_bytes, started.elapsed())
}

/// Sender worker (finding 3 / NEW-3): one shared TLS connection per
/// paired peer, `hello` on a fresh connect, and **per-peer** outbox
/// queues retried independently. A stuck or offline peer stalls only
/// its own queue — it can no longer wedge the whole worker
/// (head-of-line blocking) or block delivery to healthy peers, and a
/// retry never re-sends to peers that already received it.
///
/// Two queues per peer (v0.2): priority (clipboard) drains first and
/// fully, bulk (file envelopes) drains up to 256 KiB per tick — a big
/// file transfer can never starve a clipboard paste behind it.
///
/// The connection lives in the shared map (`state.conns`), so the
/// sender writes on the same stream the reader thread reads from —
/// one connection carries traffic both ways.
fn spawn_sender_worker(
    state: Arc<AppState>,
    rx: std::sync::mpsc::Receiver<Envelope>,
    file_rx: std::sync::mpsc::Receiver<(String, Envelope)>,
) {
    std::thread::spawn(move || {
        let mut prio: HashMap<String, VecDeque<Envelope>> = HashMap::new();
        let mut bulk: HashMap<String, VecDeque<Envelope>> = HashMap::new();
        // Per-peer exponential backoff (Phase 1, #8): consecutive
        // failures and the earliest ms at which the next attempt to
        // that peer may run. Recorded at attempt END (NEW-3):
        // recording it at attempt start let a black-hole peer (10 s
        // stall per attempt) retry immediately and monopolise the
        // single worker thread, starving healthy peers. One state
        // per peer — a global backoff would let one dead peer delay
        // redials to every other peer. A wake / network change
        // clears the whole map (see `reset_backoff` below).
        let mut backoffs: HashMap<String, ReconnectBackoff> = HashMap::new();
        // ms of the last heartbeat Ping sent per peer (B4).
        let mut last_ping_ms: HashMap<String, u64> = HashMap::new();
        // Next heartbeat Ping seq per peer (Phase 1, #6): 1-based,
        // monotonic across reconnects. The peer echoes it in its
        // Pong, so the sender can tell which Pings are unanswered.
        let mut ping_seq: HashMap<String, u64> = HashMap::new();
        // Peers already warned about for dropped file envelopes (A1):
        // log once per peer, not once per envelope.
        let mut bulk_drop_warned: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Per-peer dial results (Issue #12): dialer threads report
        // back here; the worker never blocks on a dial.
        let (dial_tx, dial_rx) = std::sync::mpsc::channel::<(String, DialOutcome)>();
        // Hash of the clipboard envelope persisted as the pending
        // item (Phase 3, #11), if any. Cleared once no peer outbox
        // still holds it — delivered, dropped, or pruned with an
        // unpaired peer — so a later restart does not re-send a
        // copy every peer already has.
        let mut persisted_clipboard: Option<String> = None;
        // Peers with a dial in flight — the worker skips them until
        // the dialer thread reports back. Worker-local: only this
        // thread touches it, so no lock is involved.
        let mut dial_in_flight: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Set when the previous iteration pushed file bytes, so the next
        // one does not wait out `IDLE_WAIT` before draining again.
        let mut bulk_pending = false;
        // Set when the previous iteration could not take the connection
        // mutex because the reader thread held it: retry quickly instead
        // of sleeping a full `IDLE_WAIT` with a clipboard paste queued.
        let mut conn_busy = false;
        // ms of the last unpaired-peer prune. The prune also runs on
        // the tick path (below), throttled to once a second, so a
        // removed device's queues are cleaned even when no new
        // envelope arrives afterwards.
        let mut last_prune_ms: u64 = 0;
        loop {
            let wait = if bulk_pending || conn_busy {
                BULK_BUSY_WAIT
            } else {
                IDLE_WAIT
            };
            conn_busy = false;
            let mut prune_now = false;
            match rx.recv_timeout(wait) {
                Ok(env) => {
                    // Queue the envelope for every paired peer, even one
                    // not discovered yet — it gets it when it appears.
                    let paired = state.store.load_paired().unwrap_or_default();
                    let is_clipboard = matches!(
                        env.msg_type,
                        MessageType::ClipboardText | MessageType::ClipboardImage
                    );
                    for peer in &paired {
                        let q = prio.entry(peer.id.clone()).or_default();
                        if q.len() >= OUTBOX_CAP {
                            // Drop the oldest; net outbox depth unchanged.
                            // Phase 3, #11: a dropped clipboard envelope
                            // is a lost user copy — count it and say so
                            // in the log + status window instead of
                            // dropping it silently. Pings share this
                            // queue, so only clipboard envelopes count.
                            if let Some(old) = q.pop_front() {
                                if matches!(
                                    old.msg_type,
                                    MessageType::ClipboardText | MessageType::ClipboardImage
                                ) {
                                    let total = state
                                        .clipboard_dropped_total
                                        .fetch_add(1, Ordering::SeqCst)
                                        + 1;
                                    state.push_log(
                                        "warn",
                                        format!(
                                            "clipboard outbox full for peer {}: dropped oldest queued clipboard item (outbox holds {} per peer, {} dropped since start)",
                                            short_id(&peer.id),
                                            OUTBOX_CAP,
                                            total
                                        ),
                                    );
                                }
                            }
                        } else {
                            state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                        }
                        q.push_back(env.clone());
                    }
                    // Phase 3, #11: persist the latest queued
                    // clipboard envelope (one item, "latest wins")
                    // so a restart re-sends it instead of losing
                    // the whole offline queue. Only when at least
                    // one peer was queued for, and only when the
                    // envelope carries its hash (clipboard
                    // envelopes always do — the hash is how the
                    // worker recognises it again below). With no
                    // paired peers there is nobody to send to: drop
                    // the persisted copy too, so a restart does not
                    // keep re-queueing an undeliverable item.
                    if is_clipboard && paired.is_empty() {
                        state.store.clear_pending_clipboard();
                        persisted_clipboard = None;
                    } else if is_clipboard {
                        if let Some(hash) = env.hash.clone() {
                            if let Err(e) = state.store.save_pending_clipboard(&env) {
                                state.push_log(
                                    "warn",
                                    format!("failed to persist pending clipboard: {e}"),
                                );
                            } else {
                                persisted_clipboard = Some(hash);
                            }
                        }
                    }
                    prune_now = true;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if macwinsync_core::now_ms().saturating_sub(last_prune_ms) >= 1000 {
                        prune_now = true;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            if prune_now {
                // Prune state for peers that are no longer paired.
                let paired = state.store.load_paired().unwrap_or_default();
                let ids: std::collections::HashSet<&str> =
                    paired.iter().map(|d| d.id.as_str()).collect();
                let mut dropped = 0usize;
                prio.retain(|id, q| {
                    if ids.contains(id.as_str()) {
                        true
                    } else {
                        dropped += q.len();
                        false
                    }
                });
                bulk.retain(|id, q| {
                    if ids.contains(id.as_str()) {
                        true
                    } else {
                        dropped += q.len();
                        false
                    }
                });
                if dropped > 0 {
                    state.outbox_depth.fetch_sub(dropped, Ordering::SeqCst);
                }
                backoffs.retain(|id, _| ids.contains(id.as_str()));
                // Per-peer bandwidth measurements go with the peer
                // (Phase 2, #9): an unpaired peer must not keep a
                // stale measurement that would size a future
                // peer's chunks or timeouts.
                lock_or_recover(&state.send_bps, "send_bps", &state.file_logger)
                    .retain(|id, _| ids.contains(id.as_str()));
                // Heartbeat state is per-connection and cleared by
                // drop_conn, but an unpaired peer with no live
                // connection could still hold an entry — prune it
                // with the rest (Phase 1, #6).
                lock_or_recover(&state.peer_pong_caps, "peer_pong_caps", &state.file_logger)
                    .retain(|id, _| ids.contains(id.as_str()));
                lock_or_recover(&state.peer_heartbeat, "peer_heartbeat", &state.file_logger)
                    .retain(|id, _| ids.contains(id.as_str()));
                lock_or_recover(
                    &state.peer_sends_heartbeat,
                    "peer_sends_heartbeat",
                    &state.file_logger,
                )
                .retain(|id| ids.contains(id.as_str()));
                bulk_drop_warned.retain(|id| ids.contains(id.as_str()));
                // The image warn-once flag lives in AppState and is
                // pruned here alongside the local one (review S7).
                state
                    .image_drop_warned
                    .lock()
                    .unwrap()
                    .retain(|id| ids.contains(id.as_str()));
                let conn_ids: Vec<String> =
                    lock_or_recover(&state.conns, "conns", &state.file_logger)
                        .keys()
                        .cloned()
                        .collect();
                for id in conn_ids {
                    if !ids.contains(id.as_str()) {
                        if let Some(c) = state.get_conn(&id) {
                            state.drop_conn(&id, &c);
                        }
                    }
                }
                last_prune_ms = macwinsync_core::now_ms();
            }
            // Drain file envelopes into the per-peer bulk queues
            // (bounded per tick so clipboard keeps its turn).
            for _ in 0..64 {
                match file_rx.try_recv() {
                    Ok((peer_id, env)) => {
                        let q = bulk.entry(peer_id).or_default();
                        if q.len() >= BULK_CAP {
                            q.pop_front();
                        } else {
                            state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                        }
                        q.push_back(env);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            let now = macwinsync_core::now_ms();
            // Phase 1, #1/#2/#8: a wake or network change resets the
            // per-peer exponential backoff — the next attempt runs
            // now, not after the backed-off delay. This is the same
            // flag the Phase 1a wake handler sets; the backoff state
            // it clears is now the `backoffs` map, not a fixed 5 s.
            if state.reset_backoff.swap(false, Ordering::SeqCst) {
                backoffs.clear();
            }
            let peers = lock_or_recover(&state.peers, "peers", &state.file_logger).clone();
            // Drain per-peer dial results (Issue #12) before the
            // per-peer send loop: only Failed records backoff and
            // evicts the discovered peer (stale address — same as
            // the old synchronous path). The backoff gate in the
            // loop below stops the same peer being re-dialled in
            // this very iteration. A successful dial leaves the
            // connection in the map for the send loop, and
            // NotDialer is not a failure at all.
            while let Ok((peer_id, outcome)) = dial_rx.try_recv() {
                dial_in_flight.remove(&peer_id);
                if matches!(outcome, DialOutcome::Failed) {
                    lock_or_recover(&state.peers, "peers", &state.file_logger).remove(&peer_id);
                    backoffs
                        .entry(peer_id)
                        .or_default()
                        .record_failure(macwinsync_core::now_ms());
                }
            }
            // Heartbeat (B4): keep idle connections alive and prove
            // both directions still work. One Ping per peer every
            // HEARTBEAT_INTERVAL_MS, only when no Ping is already
            // queued for that peer.
            let live_peers: Vec<String> =
                lock_or_recover(&state.conns, "conns", &state.file_logger)
                    .keys()
                    .cloned()
                    .collect();
            for peer_id in live_peers {
                // Missed-Pong drop (Phase 1, #6): a Pong-capable peer
                // that left MAX_MISSED_HEARTBEATS Pings unanswered
                // is presumed wedged — drop it so the sender redials
                // (with backoff, below), and clear its activity so
                // the status stops claiming Online at once instead
                // of for the rest of the 10 s recency window.
                // Legacy peers never reach this branch: they never
                // advertise the capability, so they are never
                // counted, never dropped, and keep working exactly
                // as before.
                if state.peer_pong_capable(&peer_id)
                    && state.missed_heartbeats(&peer_id) >= MAX_MISSED_HEARTBEATS
                {
                    state.push_log(
                        "warn",
                        format!(
                            "peer {} missed {} heartbeats; dropping connection",
                            short_id(&peer_id),
                            MAX_MISSED_HEARTBEATS
                        ),
                    );
                    if let Some(c) = state.get_conn(&peer_id) {
                        state.drop_conn(&peer_id, &c);
                    }
                    state.clear_peer_activity(&peer_id);
                    backoffs
                        .entry(peer_id.clone())
                        .or_default()
                        .record_failure(now);
                    last_ping_ms.remove(&peer_id);
                    continue;
                }
                let last_ping = last_ping_ms.get(&peer_id).copied().unwrap_or(0);
                if now.saturating_sub(last_ping) < HEARTBEAT_INTERVAL_MS {
                    continue;
                }
                let has_ping = prio
                    .get(&peer_id)
                    .map(|q| q.iter().any(|e| e.msg_type == MessageType::Ping))
                    .unwrap_or(false);
                if has_ping {
                    continue;
                }
                // Real seq (Phase 1, #6): the peer echoes it in its
                // Pong. 1-based and monotonic per peer; the
                // heartbeat tracker copes with reconnects and
                // re-sends, so the counter is never reset here.
                let seq = ping_seq.entry(peer_id.clone()).or_insert(0);
                *seq += 1;
                prio.entry(peer_id.clone())
                    .or_default()
                    .push_back(Envelope::ping(&state.identity.id, *seq, now));
                state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                last_ping_ms.insert(peer_id, now);
            }
            // Collect the peer ids first: sending borrows the queues.
            let mut peer_ids: Vec<String> = prio
                .keys()
                .chain(bulk.keys())
                .cloned()
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            peer_ids.sort();
            bulk_pending = false;
            for peer_id in peer_ids {
                let has_prio = prio.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false);
                let has_bulk = bulk.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false);
                if !has_prio && !has_bulk {
                    continue;
                }
                if now
                    < backoffs
                        .get(&peer_id)
                        .map(|b| b.next_attempt_ms())
                        .unwrap_or(0)
                {
                    continue;
                }
                let addrs = match peers.get(&peer_id) {
                    Some(a) if !a.is_empty() => a.clone(),
                    // v0.4.2: discovery may never deliver this peer
                    // (blocked mDNS). The address it was last reached
                    // at still works, so keep the queue alive instead
                    // of dropping it silently.
                    _ => {
                        let remembered = state.store.peer_addrs(&peer_id);
                        if remembered.is_empty() {
                            continue; // never reached yet; keep queued
                        }
                        remembered
                    }
                };
                let conn = match state.get_conn(&peer_id) {
                    Some(c) => c,
                    None => {
                        // Issue #12: dial on a per-peer thread, never
                        // on this worker. One peer's 3 s-per-address
                        // dial used to block every other peer's
                        // clipboard; now the envelopes stay queued
                        // and the worker moves on to the next peer.
                        if dial_in_flight.contains(&peer_id) {
                            continue;
                        }
                        // Tie-break: only the larger device id dials;
                        // the smaller side waits for the inbound
                        // connection instead of racing it.
                        if !macwinsync_core::transport::is_designated_dialer(
                            &state.identity.id,
                            &peer_id,
                        ) {
                            continue;
                        }
                        dial_in_flight.insert(peer_id.clone());
                        let dial_state = state.clone();
                        let dial_addrs = addrs.clone();
                        let dial_peer = peer_id.clone();
                        let dial_tx = dial_tx.clone();
                        std::thread::spawn(move || {
                            // A panic must not leak the in-flight
                            // entry (that peer would never be dialled
                            // again): report it as Failed, so the
                            // worker backs off and retries like any
                            // other failed dial.
                            let outcome =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    connect_and_register(&dial_state, &dial_peer, &dial_addrs)
                                }))
                                .unwrap_or(DialOutcome::Failed);
                            let _ = dial_tx.send((dial_peer, outcome));
                        });
                        continue;
                    }
                };
                // Priority first: clipboard drains fully (bounded).
                let mut sent_any = false;
                for _ in 0..10 {
                    let Some(env) = prio.get(&peer_id).and_then(|q| q.front()).cloned() else {
                        break;
                    };
                    // Capability gating (v0.4): never send a clipboard
                    // image to a peer that has not advertised image
                    // support — a v0.3.4 peer parses it as Unknown and
                    // drops it, but the sender would keep it queued
                    // and retry forever. Drop it and warn once per
                    // peer; the user can still copy text to that peer.
                    if env.is_image_type() && !state.peer_image_capable(&peer_id) {
                        prio.get_mut(&peer_id).unwrap().pop_front();
                        state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                        if state
                            .image_drop_warned
                            .lock()
                            .unwrap()
                            .insert(peer_id.clone())
                        {
                            state.push_log(
                                "warn",
                                format!(
                                    "dropping clipboard image for peer {} (no image support)",
                                    short_id(&peer_id)
                                ),
                            );
                        }
                        continue;
                    }
                    let is_clipboard = matches!(
                        env.msg_type,
                        MessageType::ClipboardText | MessageType::ClipboardImage
                    );
                    // Never block on the connection mutex: the reader
                    // holds it for `READ_POLL_TIMEOUT` at a time and
                    // would otherwise starve this worker — measured
                    // 14.4 s between "clipboard queued" and "sent" on
                    // macOS before this change. Leaving the envelope at
                    // the queue head and retrying in `BULK_BUSY_WAIT`
                    // keeps the worker responsive.
                    let measured_bps = state.peer_send_bps(&peer_id);
                    let (sent, frame_bytes, elapsed) = match conn.try_lock() {
                        Ok(mut guard) => send_envelope_timed(&mut guard, &env, measured_bps),
                        Err(_) => {
                            conn_busy = true;
                            break;
                        }
                    };
                    match sent {
                        Ok(()) => {
                            prio.get_mut(&peer_id).unwrap().pop_front();
                            state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                            backoffs.remove(&peer_id);
                            sent_any = true;
                            // Bandwidth measurement (Phase 2, #9):
                            // a successful send feeds the per-peer
                            // EWMA the adaptive timeout and chunk
                            // sizing read.
                            state.note_send_sample(&peer_id, frame_bytes, elapsed);
                            // Heartbeat bookkeeping (Phase 1, #6): a
                            // Ping that actually went out starts the
                            // wait for its Pong.
                            if env.msg_type == MessageType::Ping {
                                state.note_ping_sent(&peer_id, env.seq);
                            }
                            state.record_send_activity(&peer_id);
                            if is_clipboard {
                                state.record_sync_sent(&peer_id);
                            }
                        }
                        Err(_) => {
                            state.drop_conn(&peer_id, &conn);
                            backoffs
                                .entry(peer_id.clone())
                                .or_default()
                                .record_failure(macwinsync_core::now_ms());
                            break;
                        }
                    }
                }
                if state.get_conn(&peer_id).is_none() {
                    continue; // connection dropped above; retry later
                }
                // Bulk next, up to 256 KiB per tick per peer.
                let mut budget: usize = 256 * 1024;
                while let Some(env) = bulk.get(&peer_id).and_then(|q| q.front()).cloned() {
                    // Review fix (v0.3.0): paused means no file sync
                    // at all — leave file envelopes queued; they go
                    // out after resume.
                    if state.is_paused() {
                        break;
                    }
                    // Capability gating (A1): never send a file
                    // envelope to a peer that has not advertised
                    // file-sync capability. Drop it and warn once
                    // per peer — the 60 s manifest cycle re-drives
                    // the transfer if the peer later becomes capable.
                    if env.is_file_type() && !state.peer_file_capable(&peer_id) {
                        bulk.get_mut(&peer_id).unwrap().pop_front();
                        state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                        if bulk_drop_warned.insert(peer_id.clone()) {
                            state.push_log(
                                "warn",
                                format!(
                                    "dropping file envelopes for peer {} (no file-sync capability)",
                                    short_id(&peer_id)
                                ),
                            );
                        }
                        continue;
                    }
                    let cost = env.data.as_ref().map(|d| d.len() * 3 / 4).unwrap_or(1024);
                    if cost > budget && sent_any {
                        break;
                    }
                    let measured_bps = state.peer_send_bps(&peer_id);
                    let (sent, frame_bytes, elapsed) = match conn.try_lock() {
                        Ok(mut guard) => send_envelope_timed(&mut guard, &env, measured_bps),
                        Err(_) => {
                            // Reader holds the connection; keep the file
                            // chunk queued and come back in `BULK_BUSY_WAIT`.
                            conn_busy = true;
                            break;
                        }
                    };
                    match sent {
                        Ok(()) => {
                            let done_path = if env.msg_type == MessageType::FileDone {
                                env.path.clone()
                            } else {
                                None
                            };
                            bulk.get_mut(&peer_id).unwrap().pop_front();
                            state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                            backoffs.remove(&peer_id);
                            sent_any = true;
                            bulk_pending = true;
                            // Bandwidth measurement (Phase 2, #9):
                            // every delivered chunk refines the
                            // per-peer EWMA, so the next chunk's
                            // timeout and size track the real link.
                            state.note_send_sample(&peer_id, frame_bytes, elapsed);
                            state.record_send_activity(&peer_id);
                            budget = budget.saturating_sub(cost);
                            if let Some(path) = done_path {
                                state.push_log(
                                    "info",
                                    format!("sent file {} to peer {}", path, short_id(&peer_id)),
                                );
                            }
                        }
                        Err(_) => {
                            state.drop_conn(&peer_id, &conn);
                            backoffs
                                .entry(peer_id.clone())
                                .or_default()
                                .record_failure(macwinsync_core::now_ms());
                            break;
                        }
                    }
                }
            }
            // Phase 3, #11: the persisted pending clipboard item is
            // done once no peer outbox still holds it — delivered,
            // dropped as undeliverable (e.g. an image for a peer
            // without image support), or pruned with an unpaired
            // peer. Clear the file so a later restart does not
            // re-send a copy every peer already has. Runs every
            // loop pass (at least every IDLE_WAIT), so the file
            // never lingers long after delivery.
            if let Some(hash) = &persisted_clipboard {
                let still_queued = prio
                    .values()
                    .any(|q| q.iter().any(|e| e.hash.as_deref() == Some(hash.as_str())));
                if !still_queued {
                    state.store.clear_pending_clipboard();
                    persisted_clipboard = None;
                }
            }
        }
    });
}

/// Try each address in turn (IPv4 first, already sorted by discovery).
/// NEW-3: read/write timeouts bound the TLS handshake and every send —
/// a peer that accepts TCP but never handshakes cannot wedge the
/// worker (the old code only bounded the TCP connect).
/// Dial a peer's addresses in order, returning the first stream that
/// connects — plus the address it answered at, so the caller can
/// record exactly that address as proven (Phase 1, #2: the old code
/// remembered the whole tried list, including dead addresses).
/// Failures go to the in-app/file log (v0.3.2): eprintln is
/// invisible for a GUI-launched app, so a connect failure used to
/// leave no trace at all.
fn connect_to_peer(
    state: &Arc<AppState>,
    config: &Arc<rustls::ClientConfig>,
    addrs: &[SocketAddr],
) -> Option<(macwinsync_core::transport::TlsClientStream, SocketAddr)> {
    for addr in addrs {
        match connect_tls_timeout(addr, config.clone(), CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream
                    .get_ref()
                    .set_write_timeout(Some(Duration::from_secs(10)));
                return Some((stream, *addr));
            }
            Err(e) => state.push_log("warn", format!("connect to {addr} failed: {e}")),
        }
    }
    None
}

/// TLS server: accepts pinned peers and applies their clipboard text.
/// The listener is bound in main() by the single-instance guard (C7)
/// and passed in here — this function never binds its own port.
fn spawn_tls_server(state: Arc<AppState>, listener: TcpListener) {
    std::thread::spawn(move || {
        loop {
            let config = match server_config_for(&state) {
                Ok(c) => Arc::new(c),
                Err(e) => {
                    // No peers paired yet: the client verifier cannot
                    // be built with an empty root store, and that is
                    // the expected state before the first pairing —
                    // wait quietly instead of logging the same error
                    // every 5 s (v0.3.2). A failure WITH peers is a
                    // real problem and is still logged every time.
                    let has_peers = state
                        .store
                        .load_paired()
                        .map(|p| !p.is_empty())
                        .unwrap_or(true);
                    if has_peers {
                        state.push_log("warn", format!("TLS config failed: {e}"));
                    }
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    continue;
                }
            };
            match accept_tls(&listener, config) {
                Ok(stream) => {
                    let state = state.clone();
                    // Finding 7: cap concurrent connections, and bound
                    // how long a half-open connection can hold a thread.
                    if state.sync_connections.fetch_add(1, Ordering::SeqCst) >= MAX_SYNC_CONNECTIONS
                    {
                        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
                        continue;
                    }
                    let _ = stream.get_ref().set_read_timeout(Some(SYNC_READ_TIMEOUT));
                    std::thread::spawn(move || {
                        // The reader thread owns the cap decrement when
                        // it spawns; otherwise the count drops here.
                        if !handle_sync_connection(&state, stream) {
                            state.sync_connections.fetch_sub(1, Ordering::SeqCst);
                        }
                    });
                }
                Err(e) => {
                    // Finding 7: don't spin hot on a persistent error
                    // such as EMFILE.
                    state.push_log("warn", format!("TLS accept failed: {e}"));
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    });
}

/// One accepted sync connection. The peer is identified by the
/// certificate fingerprint from the TLS handshake (finding 11), and
/// every envelope's `origin` must match that peer — a paired peer cannot
/// spoof another peer's origin.
///
/// The first envelope is read BEFORE fingerprinting. The TLS
/// handshake only runs on first I/O, so `peer_certificates()` is `None`
/// until then; fingerprinting first dropped every connection.
///
/// Returns true when a reader thread was spawned for this connection.
/// The caller must then NOT decrement the connection cap — the reader
/// does it when the connection ends.
fn handle_sync_connection(
    state: &Arc<AppState>,
    mut stream: macwinsync_core::transport::TlsServerStream,
) -> bool {
    // First envelope drives the TLS handshake.
    let first = match recv_envelope(&mut stream) {
        Ok(Some(env)) => env,
        Ok(None) => return false,
        Err(e) => {
            state.push_log(
                "warn",
                format!("failed to read Hello on sync connection: {e}"),
            );
            return false;
        }
    };
    let peer_fp = match peer_fingerprint(stream.conn.peer_certificates()) {
        Some(fp) => fp,
        None => return false,
    };
    let peer = match state.paired_by_fingerprint(&peer_fp) {
        Some(p) => p,
        None => {
            state.push_log(
                "warn",
                "sync connection from unpaired fingerprint; dropping".to_string(),
            );
            return false;
        }
    };
    // The first envelope must be Hello from this peer.
    if first.msg_type != MessageType::Hello || first.origin != peer.id {
        state.push_log("warn", format!("bad Hello from {}; dropping", peer.id));
        return false;
    }
    // Capability gating (A1) + activity (B4): learn the peer's
    // file-sync capability from its Hello BEFORE register_conn sends
    // our manifest, and record that the peer is alive right now.
    state.note_peer_hello(&peer.id, &first);
    state.record_activity(&peer.id);
    // Short read timeout before handing the stream to the reader
    // thread (same poll interval as outbound connections, so the
    // sender worker never waits long to write).
    let _ = stream.get_ref().set_read_timeout(Some(READ_POLL_TIMEOUT));
    let _ = stream.get_ref().set_write_timeout(Some(WRITE_TIMEOUT));
    // Move the stream into the shared connection map (first wins) and
    // let the reader thread own all further reads. The sender worker
    // writes to the same connection — one connection, both directions.
    let shared: SharedConn = Arc::new(Mutex::new(Box::new(stream)));
    if !state.register_conn(&peer.id, shared.clone()) {
        // We already have a connection to this peer (usually our own
        // outbound one) — drop the duplicate.
        return false;
    }
    // Hello reply (v0.4, review B1): the dialling side never gets a
    // Hello back otherwise — its reader only learns caps from file
    // or image envelopes, and images have no proactive signal like
    // the manifest. Without this reply, an outbound connection never
    // learns the peer's image capability and images in that
    // direction are dropped by the sender gate until the peer
    // happens to send an image first. A v0.3.4 peer ignores the
    // reply (`_ => {}` in its reader) and masks only the 0x01 bit,
    // so it is safe to send to old peers. Sent directly here (not
    // via the sender worker) so it is the first envelope the
    // dialler's reader sees; the manifest from register_conn
    // follows through the worker.
    {
        let hello = Envelope::hello_caps(
            &state.identity.id,
            0,
            macwinsync_core::now_ms(),
            CAP_FILE_SYNC | CAP_CLIPBOARD_IMAGE | CAP_HEARTBEAT_ACK,
        );
        if let Ok(mut guard) = shared.lock() {
            // Timed write (Phase 2, #9): a Hello is a tiny frame, so
            // the adaptive timeout is the 1500 ms floor — the same
            // as the socket timeout set at accept.
            let _ = send_envelope_timed(&mut guard, &hello, None).0;
        }
    }
    spawn_conn_reader(state.clone(), peer.id, shared);
    true
}

/// Send one local file to one peer: FileMeta, then chunks, then
/// FileDone. The envelopes go through the file channel to the
/// sender worker's bulk queue (never the priority clipboard queue).
/// A file that vanished or became unreadable mid-send is skipped;
/// the next scan retries it.
///
/// Resume (Phase 2, #10): `resume_from` is the byte offset the
/// receiver already holds (from its FileRequest, clamped to the file
/// size here) — chunks start there instead of at 0, so an
/// interrupted transfer continues instead of restarting. 0 is a
/// fresh send. Chunks are sized to the peer's measured bandwidth
/// (Phase 2, #9): full 64 KiB on a fast or unmeasured link, smaller
/// on a slow one, so one frame fits inside the adaptive write
/// timeout.
fn send_file_to_peer(state: &Arc<AppState>, peer_id: &str, entry: &FileEntry, resume_from: u64) {
    // Capability gating (A1): never send file envelopes to a peer
    // that has not advertised file-sync capability.
    if !state.peer_file_capable(peer_id) {
        return;
    }
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    let now = macwinsync_core::now_ms();
    let root = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .root()
        .to_path_buf();
    let tx = &state.file_tx;
    if tx
        .send((
            peer_id.to_string(),
            Envelope::file_meta(&state.identity.id, state.next_file_seq(), now, entry),
        ))
        .is_err()
    {
        return;
    }
    let chunk_bytes = chunk_bytes_for(state.peer_send_bps(peer_id), entry.size);
    let mut offset = resume_from.min(entry.size);
    if offset > 0 {
        state.push_log(
            "info",
            format!(
                "resuming file {} to peer {} from {} bytes",
                entry.path,
                short_id(peer_id),
                offset
            ),
        );
    }
    while offset < entry.size {
        let chunk = match read_chunk_sized(&root, &entry.path, offset, chunk_bytes) {
            Ok(c) if !c.is_empty() => c,
            _ => return,
        };
        if tx
            .send((
                peer_id.to_string(),
                Envelope::file_chunk(
                    &state.identity.id,
                    state.next_file_seq(),
                    now,
                    &entry.path,
                    offset,
                    &B64.encode(&chunk),
                ),
            ))
            .is_err()
        {
            return;
        }
        offset += chunk.len() as u64;
    }
    let _ = tx.send((
        peer_id.to_string(),
        Envelope::file_done(&state.identity.id, state.next_file_seq(), now, entry),
    ));
}

/// File scanner thread (v0.2): every 2 s, scan the sync folder and
/// push local changes to every paired peer; every 60 s, re-send the
/// manifest to every paired peer so missed transfers and deletes
/// converge. A file whose mtime is under 1 s old is still being
/// written — it is left for the next scan. Tombstones are persisted
/// whenever they change.
fn spawn_file_scanner(state: Arc<AppState>) {
    std::thread::spawn(move || {
        let mut last_manifest: BTreeMap<String, FileEntry> = BTreeMap::new();
        let mut last_manifest_sent = 0u64;
        let mut last_tombstones: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        loop {
            // Phase 1, #1: a wake sets `scan_now`, so the scan runs
            // immediately instead of waiting out the 2 s tick — and
            // forces a manifest send below, so the peer learns what
            // changed while we slept without waiting 60 s.
            let wake_scan = state.scan_now.swap(false, Ordering::SeqCst);
            if !wake_scan {
                std::thread::sleep(Duration::from_secs(2));
            }
            if state.is_paused() {
                continue;
            }
            let now = macwinsync_core::now_ms();
            let root =
                lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger).clone();
            let (manifest, skipped) = match scan_dir(&root, Some(&last_manifest)) {
                Ok(m) => m,
                Err(e) => {
                    state.push_log("warn", format!("file scan failed: {e}"));
                    continue;
                }
            };
            for s in &skipped {
                state.push_log("info", format!("skipped file {} ({})", s.path, s.reason));
            }
            // A file whose mtime is under 1 s old is still being
            // written. Hide its change from the engine this round
            // (keep the old entry) so the next scan re-detects it
            // once settled — feeding it now would send a stale hash
            // and the receiver would reject the transfer.
            let old_local: BTreeMap<String, FileEntry> = state
                .file_engine
                .lock()
                .unwrap()
                .local_manifest()
                .into_iter()
                .map(|e| (e.path.clone(), e))
                .collect();
            let mut filtered = manifest.clone();
            for (path, entry) in &manifest {
                if old_local.get(path) != Some(entry) && now.saturating_sub(entry.mtime_ms) < 1000 {
                    match old_local.get(path) {
                        Some(old) => {
                            filtered.insert(path.clone(), old.clone());
                        }
                        None => {
                            filtered.remove(path);
                        }
                    }
                }
            }
            let changes = state
                .file_engine
                .lock()
                .unwrap()
                .on_local_scan(filtered, now);
            last_manifest = manifest;
            let paired = state.store.load_paired().unwrap_or_default();
            for change in changes {
                match change {
                    LocalChange::Upsert(entry) => {
                        for peer in &paired {
                            send_file_to_peer(&state, &peer.id, &entry, 0);
                        }
                    }
                    LocalChange::Delete { path, deleted_ms } => {
                        for peer in &paired {
                            state.send_file_envelope(
                                &peer.id,
                                Envelope::file_delete(
                                    &state.identity.id,
                                    state.next_file_seq(),
                                    now,
                                    &path,
                                    deleted_ms,
                                ),
                            );
                        }
                        state.push_log("info", format!("deleted file {path}"));
                    }
                }
            }
            // Persist tombstones when they changed.
            let tombs = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
                .tombstones()
                .clone();
            if tombs != last_tombstones && state.store.save_tombstones(&tombs).is_ok() {
                last_tombstones = tombs;
            }
            // Convergence: re-send the manifest every 60 s — or
            // immediately after a wake (Phase 1, #1).
            if now - last_manifest_sent >= 60_000 || wake_scan {
                last_manifest_sent = now;
                for peer in &paired {
                    state.send_manifest_to(&peer.id);
                }
            }
        }
    });
}
/// Applies every envelope the peer sends on this connection — this is
/// what makes a single connection bidirectional: the dialling side no
/// longer has to wait for the peer to dial back. Reuses the same
/// `recv_envelope` + engine logic the old inbound handler used.
/// Every registered connection — inbound or outbound — has exactly
/// one reader thread, and that thread owns one `sync_connections`
/// decrement when it exits (v0.2.1: the count covers both directions,
/// so the `accepted` flag is gone).
fn spawn_conn_reader(state: Arc<AppState>, peer_id: String, conn: SharedConn) {
    std::thread::spawn(move || {
        // Whether the once-per-connection Unknown-type warning fired.
        let mut unknown_warned = false;
        let mut clipboard = match SystemClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                state.push_log("warn", format!("clipboard unavailable: {e}"));
                state.drop_conn(&peer_id, &conn);
                state.sync_connections.fetch_sub(1, Ordering::SeqCst);
                return;
            }
        };
        loop {
            let env = {
                let mut guard = lock_or_recover(&conn, "connection", &state.file_logger);
                recv_envelope(&mut *guard)
            };
            match env {
                Ok(Some(env)) => {
                    if env.origin != peer_id {
                        state.push_log("warn", "envelope origin mismatch; dropping".to_string());
                        continue;
                    }
                    // Activity (B4): any envelope proves the peer is
                    // alive right now.
                    state.record_activity(&peer_id);
                    // Capability tracking (A1): a file-type envelope
                    // from a peer that has not advertised caps yet
                    // still proves it speaks file sync. On the
                    // false -> true transition, answer with our
                    // manifest — this is how a v0.2 peer that sent
                    // its manifest first gets ours back.
                    let became_capable = if env.is_file_type() {
                        let mut caps = lock_or_recover(
                            &state.peer_file_caps,
                            "peer_file_caps",
                            &state.file_logger,
                        );
                        let entry = caps.entry(peer_id.clone()).or_default();
                        let before = entry.capable();
                        entry.on_envelope(&env);
                        !before && entry.capable()
                    } else {
                        false
                    };
                    // Image capability (v0.4): an image envelope from
                    // a peer proves it speaks clipboard images even
                    // if its Hello advertised no caps. No manifest
                    // answer is needed for images.
                    if env.is_image_type() {
                        state
                            .peer_image_caps
                            .lock()
                            .unwrap()
                            .entry(peer_id.clone())
                            .or_default()
                            .on_envelope(&env);
                    }
                    // The send happens after the caps lock is released
                    // (never hold two mutexes across a send).
                    if became_capable {
                        state.send_manifest_to(&peer_id);
                    }
                    let now = macwinsync_core::now_ms();
                    match env.msg_type {
                        MessageType::Hello => {
                            // The peer's Hello reply on a connection we
                            // dialled (v0.4, review B1): this is how
                            // an outbound connection learns the peer's
                            // image capability — the inbound side
                            // answers our Hello with its own caps right
                            // after registering the connection. A probe
                            // Hello carries caps=0, which is a no-op.
                            state.note_peer_hello(&peer_id, &env);
                        }
                        MessageType::ClipboardText | MessageType::ClipboardImage => {
                            let applied =
                                lock_or_recover(&state.engine, "engine", &state.file_logger)
                                    .on_remote(&env, now);
                            if let Some(applied) = applied {
                                match applied {
                                    AppliedClipboard::Text(text) => {
                                        if let Err(e) = clipboard.set_text(&text) {
                                            state.push_log(
                                                "warn",
                                                format!("failed to write received clipboard: {e}"),
                                            );
                                        } else {
                                            state.record_history(HistoryEntry::text(
                                                &text,
                                                HistorySource::Remote,
                                                now,
                                            ));
                                        }
                                        state.record_sync_received(&peer_id);
                                    }
                                    AppliedClipboard::Image(png) => {
                                        // The engine already verified
                                        // base64, size and hash; a
                                        // decode failure here means the
                                        // peer sent non-PNG bytes with
                                        // a correct hash — ignore it.
                                        match decode_png(&png) {
                                            Ok(img) => {
                                                let (width, height) =
                                                    (img.width as u32, img.height as u32);
                                                if let Err(e) = clipboard.set_image(img) {
                                                    state.push_log(
                                                        "warn",
                                                        format!(
                                                            "failed to write received image: {e}"
                                                        ),
                                                    );
                                                } else {
                                                    state.record_history(HistoryEntry::image(
                                                        &png,
                                                        width,
                                                        height,
                                                        HistorySource::Remote,
                                                        now,
                                                    ));
                                                }
                                                state.record_sync_received(&peer_id);
                                            }
                                            Err(e) => {
                                                state.push_log(
                                                    "warn",
                                                    format!(
                                                        "received image is not a valid PNG: {e}"
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // File sync (v0.2). While paused, file
                        // envelopes are ignored — the 60 s manifest
                        // cycle re-drives them after resume.
                        MessageType::FileManifest if !state.is_paused() => {
                            let files = env.files.clone().unwrap_or_default();
                            let actions = state
                                .file_engine
                                .lock()
                                .unwrap()
                                .on_remote_manifest(&peer_id, files);
                            for action in actions {
                                match action {
                                    RemoteAction::Download(path) => {
                                        // Resume (Phase 2, #10): ask
                                        // from the retained offset
                                        // when a transfer of this
                                        // version was interrupted,
                                        // else from 0.
                                        let resume_from = lock_or_recover(
                                            &state.file_engine,
                                            "file_engine",
                                            &state.file_logger,
                                        )
                                        .resume_offset(&peer_id, &path);
                                        state.send_file_envelope(
                                            &peer_id,
                                            Envelope::file_request(
                                                &state.identity.id,
                                                state.next_file_seq(),
                                                now,
                                                &path,
                                                resume_from,
                                            ),
                                        );
                                    }
                                    RemoteAction::DeleteRemote { path, deleted_ms } => {
                                        state.send_file_envelope(
                                            &peer_id,
                                            Envelope::file_delete(
                                                &state.identity.id,
                                                state.next_file_seq(),
                                                now,
                                                &path,
                                                deleted_ms,
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        MessageType::FileRequest if !state.is_paused() => {
                            // Resume (Phase 2, #10): the requester
                            // carries its already-received offset;
                            // an old peer sends None (0), and
                            // send_file_to_peer clamps it to the
                            // file size on its side.
                            let resume_from = env.offset.unwrap_or(0);
                            if let Some(path) = &env.path {
                                let entry = lock_or_recover(
                                    &state.file_engine,
                                    "file_engine",
                                    &state.file_logger,
                                )
                                .on_file_request(path);
                                if let Some(entry) = entry {
                                    send_file_to_peer(&state, &peer_id, &entry, resume_from);
                                }
                            }
                        }
                        MessageType::FileMeta if !state.is_paused() => {
                            if let (Some(path), Some(size), Some(hash), Some(mtime)) =
                                (env.path.clone(), env.size, env.hash.clone(), env.mtime_ms)
                            {
                                let entry = FileEntry {
                                    path,
                                    size,
                                    hash,
                                    mtime_ms: mtime,
                                };
                                match lock_or_recover(
                                    &state.file_engine,
                                    "file_engine",
                                    &state.file_logger,
                                )
                                .on_remote_meta(&peer_id, &entry)
                                {
                                    MetaDecision::Start { resume_from } if resume_from > 0 => {
                                        state.push_log(
                                            "info",
                                            format!(
                                                "resuming file {} from {} bytes",
                                                entry.path, resume_from
                                            ),
                                        );
                                    }
                                    MetaDecision::Start { .. } => {
                                        state.push_log(
                                            "info",
                                            format!("receiving file {}", entry.path),
                                        );
                                    }
                                    MetaDecision::Ignore => {}
                                }
                            }
                        }
                        MessageType::FileChunk if !state.is_paused() => {
                            use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
                            if let (Some(path), Some(offset), Some(data)) =
                                (env.path.clone(), env.offset, env.data.clone())
                            {
                                if let Ok(bytes) = B64.decode(&data) {
                                    if state
                                        .file_engine
                                        .lock()
                                        .unwrap()
                                        .on_remote_chunk(&peer_id, &path, offset, &bytes)
                                        == ChunkDecision::Aborted
                                    {
                                        state.push_log(
                                            "info",
                                            format!("file transfer aborted: {path}"),
                                        );
                                    }
                                }
                            }
                        }
                        MessageType::FileDone if !state.is_paused() => {
                            if let (Some(path), Some(size), Some(hash), Some(mtime)) =
                                (env.path.clone(), env.size, env.hash.clone(), env.mtime_ms)
                            {
                                let entry = FileEntry {
                                    path,
                                    size,
                                    hash,
                                    mtime_ms: mtime,
                                };
                                match state
                                    .file_engine
                                    .lock()
                                    .unwrap()
                                    .on_remote_done(&peer_id, &entry)
                                {
                                    DoneDecision::Committed => {
                                        state.push_log(
                                            "info",
                                            format!(
                                                "received file {} from peer {}",
                                                entry.path,
                                                short_id(&peer_id)
                                            ),
                                        );
                                    }
                                    DoneDecision::CommittedWithConflict { conflict_path } => {
                                        // Phase 2, #4: both sides edited
                                        // the file — the remote version
                                        // was applied, ours is kept as
                                        // the conflict file. Warn, not
                                        // info: the user must notice.
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "file conflict on {}: both sides edited it; local version preserved as {}",
                                                entry.path, conflict_path
                                            ),
                                        );
                                    }
                                    DoneDecision::Mismatch => {
                                        state.push_log(
                                            "info",
                                            format!(
                                                "file transfer failed hash check: {}",
                                                entry.path
                                            ),
                                        );
                                    }
                                    DoneDecision::Unknown => {}
                                }
                            }
                        }
                        MessageType::FileDelete if !state.is_paused() => {
                            if let (Some(path), Some(deleted_ms)) = (env.path.clone(), env.mtime_ms)
                            {
                                match state
                                    .file_engine
                                    .lock()
                                    .unwrap()
                                    .on_remote_delete(&path, deleted_ms)
                                {
                                    DeleteOutcome::Deleted => {
                                        state.push_log("info", format!("deleted file {path}"));
                                    }
                                    DeleteOutcome::ConflictDeleted { conflict_path } => {
                                        // Phase 2, #4: the peer deleted
                                        // a file we had edited — our
                                        // version is kept as the
                                        // conflict file, the delete
                                        // was applied.
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "file conflict on {path}: peer deleted it but we had edited it; local version preserved as {conflict_path}"
                                            ),
                                        );
                                    }
                                    DeleteOutcome::PreserveFailed => {
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "file conflict on {path}: could not preserve our edited version (disk error), file kept, delete deferred"
                                            ),
                                        );
                                    }
                                    DeleteOutcome::NotFound => {}
                                }
                            }
                        }
                        MessageType::Ping => {
                            // The peer sends heartbeats (Phase 1,
                            // #6): from here on, send-side activity
                            // stops counting toward `connected` for
                            // it — its own Pings are the liveness
                            // signal now.
                            lock_or_recover(
                                &state.peer_sends_heartbeat,
                                "peer_sends_heartbeat",
                                &state.file_logger,
                            )
                            .insert(peer_id.clone());
                            // Answer with a Pong echoing the Ping's
                            // seq — but only when the peer negotiated
                            // heartbeat ACK. A legacy peer parses a
                            // Pong as Unknown and warns once per
                            // connection, and it never expects one.
                            // The write takes the connection lock
                            // (blocking, like the reader's own read
                            // path): the sender worker holds it for
                            // at most WRITE_TIMEOUT per envelope, and
                            // a skipped Pong would count against us
                            // on the peer's missed-heartbeat count.
                            if state.peer_pong_capable(&peer_id) {
                                let pong = Envelope::pong(
                                    &state.identity.id,
                                    env.seq,
                                    macwinsync_core::now_ms(),
                                );
                                let mut guard =
                                    lock_or_recover(&conn, "connection", &state.file_logger);
                                // Timed write (Phase 2, #9): a Pong is
                                // a tiny frame, so the adaptive
                                // timeout is the 1500 ms floor — the
                                // same as before, with no measurement
                                // to feed (the reader has no EWMA).
                                if let Err(e) = send_envelope_timed(&mut guard, &pong, None).0 {
                                    state.push_log(
                                        "warn",
                                        format!(
                                            "failed to send Pong to peer {}: {e}",
                                            short_id(&peer_id)
                                        ),
                                    );
                                    break;
                                }
                            }
                        }
                        MessageType::Pong => {
                            // Heartbeat ACK (Phase 1, #6): learn the
                            // capability and clear the Pings this
                            // Pong answers.
                            state.note_pong(&peer_id, &env);
                        }
                        MessageType::Unknown => {
                            // A newer peer may send types we do not
                            // know yet (A2): ignore, and warn once per
                            // connection so the log is not spammed.
                            if !unknown_warned {
                                unknown_warned = true;
                                state.push_log(
                                    "warn",
                                    format!(
                                        "ignoring unknown envelope type from peer {}",
                                        short_id(&peer_id)
                                    ),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Ok(None) => break, // clean EOF: peer closed the connection
                Err(e) if macwinsync_core::transport::is_read_timeout(&e) => {
                    // Yield the connection mutex to the sender worker
                    // (see `READ_YIELD`). Without this the reader
                    // re-locks before the woken sender can run and
                    // clipboard writes stall for seconds at a time.
                    std::thread::sleep(READ_YIELD);
                    continue;
                }
                Err(e) => {
                    // Reset / TLS failure: log why, then drop the
                    // connection (the disconnect itself is already
                    // logged by drop_conn via unmark_peer_live).
                    state.push_log(
                        "warn",
                        format!("sync connection to peer {} closed: {e}", short_id(&peer_id)),
                    );
                    break;
                }
            }
        }
        state.drop_conn(&peer_id, &conn);
        // One decrement per reader thread, both directions (v0.2.1).
        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Result of one outbound dial attempt (Issue #12). The dialer
/// thread reports this back to the sender worker over the dial
/// channel; the worker never blocks on a dial.
enum DialOutcome {
    /// A connection was dialled, registered, and its reader started.
    Connected,
    /// A connection to this peer already exists (ours, or an inbound
    /// one won the race) — nothing to retry.
    AlreadyConnected,
    /// Tie-break: the peer has the larger device id, so it dials and
    /// we only listen — not a failure, no backoff, no peer eviction.
    NotDialer,
    /// Dial, Hello, or the connection cap failed — back off and
    /// retry after re-discovery.
    Failed,
}

/// Hint appended to a Hello-send failure when the peer's TLS
/// handshake failed on the protocol version (Issue #17): a peer that
/// only speaks TLS 1.2 cannot connect to this build, and rustls
/// reports the rejection as a `ProtocolVersion` alert, so match that
/// name. Anything else gets no hint — the raw error is already in
/// the log line.
fn tls_version_hint(err: &str) -> &'static str {
    if err.contains("ProtocolVersion") || err.contains("protocol version") {
        " (peer may only support TLS 1.2; this build requires TLS 1.3)"
    } else {
        ""
    }
}

/// Dial a peer, say hello, and register the connection.
/// Returns how the attempt ended (see `DialOutcome`).
///
/// Outbound connections count in `sync_connections` exactly like
/// accepted ones (v0.2.1): the cap check runs before dialling, the
/// count goes up once registration wins, and the reader thread owns
/// the decrement when the connection ends — same as the inbound path.
/// The reservation itself is atomic (Issue #12): the old
/// load-then-add could overshoot the cap when several per-peer
/// dialer threads raced; `fetch_add` first and release on the spot
/// when the slot is not ours, mirroring `spawn_tls_server`.
fn connect_and_register(state: &Arc<AppState>, peer_id: &str, addrs: &[SocketAddr]) -> DialOutcome {
    if state.get_conn(peer_id).is_some() {
        return DialOutcome::AlreadyConnected;
    }
    // Deterministic tie-break (Issue #12): only the larger device id
    // dials. The smaller side waits for the inbound connection — it
    // must not record a failure for a dial it deliberately skipped.
    if !macwinsync_core::transport::is_designated_dialer(&state.identity.id, peer_id) {
        return DialOutcome::NotDialer;
    }
    if state.sync_connections.load(Ordering::SeqCst) >= MAX_SYNC_CONNECTIONS {
        return DialOutcome::Failed;
    }
    // The trust store is read only when actually connecting, not on
    // every 200 ms loop iteration.
    let pems = state.store.peer_cert_pems().unwrap_or_default();
    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
    let config = match build_client_config(&state.identity, &pem_refs) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            state.push_log("warn", format!("client TLS config failed: {e}"));
            return DialOutcome::Failed;
        }
    };
    let (mut stream, ok_addr) = match connect_to_peer(state, &config, addrs) {
        Some(t) => t,
        None => return DialOutcome::Failed,
    };
    // Short read timeout: the reader thread polls under the connection
    // lock, and the sender worker must never wait long to write.
    let _ = stream.get_ref().set_read_timeout(Some(READ_POLL_TIMEOUT));
    let _ = stream.get_ref().set_write_timeout(Some(WRITE_TIMEOUT));
    // Hello with our file-sync, clipboard-image, and heartbeat-ACK
    // capability (A1, v0.4, Phase 1 #6), so the peer can gate its
    // manifest, its images, and its Pong expectations to us.
    let hello = Envelope::hello_caps(
        &state.identity.id,
        0,
        macwinsync_core::now_ms(),
        CAP_FILE_SYNC | CAP_CLIPBOARD_IMAGE | CAP_HEARTBEAT_ACK,
    );
    if let Err(e) = send_envelope(&mut stream, &hello) {
        // Issue #17: a TLS handshake failure lands here — the TCP
        // connect already succeeded, so the handshake only runs on
        // this first write. Before this fix the failure was silent
        // (None, backoff, no trace at all); now it is logged, with
        // a version hint when the peer only speaks TLS 1.2.
        state.push_log(
            "warn",
            format!(
                "hello to {} failed: {e}{}",
                short_id(peer_id),
                tls_version_hint(&e.to_string())
            ),
        );
        return DialOutcome::Failed;
    }
    // Activity (B4): the Hello went out, the peer is alive.
    // Send-side, so it only counts until the peer proves it sends
    // heartbeats (Phase 1, #6: its Hello reply carries a caps
    // field, which marks it in `peer_sends_heartbeat`).
    state.record_send_activity(peer_id);
    let shared: SharedConn = Arc::new(Mutex::new(Box::new(stream)));
    // Atomic cap reservation (see the fn docs): release immediately
    // when the slot is not ours or registration loses the race.
    if state.sync_connections.fetch_add(1, Ordering::SeqCst) >= MAX_SYNC_CONNECTIONS {
        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
        return DialOutcome::Failed;
    }
    if !state.register_conn(peer_id, shared.clone()) {
        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
        return DialOutcome::AlreadyConnected; // another connection won the race; drop ours
    }
    // v0.4.2: this peer just answered here — remember exactly this
    // address (Phase 1, #2: the old code stored the whole tried
    // list, dead addresses included) so a future start can dial it
    // without mDNS.
    remember_peer_addr(state, peer_id, &ok_addr);
    spawn_conn_reader(state.clone(), peer_id.to_string(), shared.clone());
    DialOutcome::Connected
}

/// Persist the address a peer was just reached at (v0.4.2, Phase 1 #2).
///
/// Best-effort: a write failure only costs the fallback, never the
/// live connection. `note_peer_addr_ok` is a no-op when the list is
/// unchanged (same front address inside the quiet window), so
/// calling this on every reconnect and every successful probe is
/// cheap.
fn remember_peer_addr(state: &Arc<AppState>, peer_id: &str, addr: &SocketAddr) {
    let _ = state.store.note_peer_addr_ok(peer_id, addr);
}

/// Build a TLS server config from the currently paired peers' certs
/// (persisted as `<peer-id>.pem` by the pairing flow in core).
fn server_config_for(state: &AppState) -> macwinsync_core::Result<rustls::ServerConfig> {
    let pems = state.store.peer_cert_pems()?;
    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
    build_server_config(&state.identity, &pem_refs)
}

fn spawn_discovery(state: Arc<AppState>, identity: DeviceIdentity) {
    std::thread::spawn(move || {
        let fingerprint = match identity.fingerprint() {
            Ok(f) => f,
            Err(e) => {
                // v0.3.2: was a silent return — discovery never
                // started and nothing said why.
                state.push_log(
                    "warn",
                    format!("discovery failed: cannot fingerprint identity: {e}"),
                );
                return;
            }
        };
        let (discovery, rx) =
            match Discovery::start(&identity.id, &identity.name, &fingerprint, SYNC_PORT) {
                Ok(d) => d,
                Err(e) => {
                    state.push_log("warn", format!("discovery failed: {e}"));
                    return;
                }
            };
        // Keep the session in AppState so the wake / network-change
        // handlers can re-register it (Phase 1, #1/#2).
        *lock_or_recover(
            &state.advertised_addrs,
            "advertised_addrs",
            &state.file_logger,
        ) = advertise_addresses();
        *lock_or_recover(&state.discovery, "discovery", &state.file_logger) = Some(discovery);
        run_discovery_events(&state, &identity, rx);
    });
}

/// The discovery event loop: fills `state.peers` from mDNS and
/// evicts peers that leave. Shared by startup (`spawn_discovery`)
/// and by the restart path (`restart_discovery`), which runs it on
/// its own thread.
fn run_discovery_events(
    state: &Arc<AppState>,
    identity: &DeviceIdentity,
    rx: std::sync::mpsc::Receiver<DiscoveryEvent>,
) {
    for event in rx.iter() {
        match event {
            DiscoveryEvent::Found(peer) => {
                // Never list ourselves (nit 19).
                if peer.id == identity.id {
                    continue;
                }
                let addrs: Vec<SocketAddr> = peer
                    .addresses
                    .iter()
                    .map(|a| SocketAddr::new(*a, peer.port))
                    .collect();
                // v0.3.2: record what discovery actually
                // delivered — id + addresses — so an empty peer
                // table is diagnosable instead of silent.
                let addr_list = peer
                    .addresses
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                state.push_log(
                    "debug",
                    format!(
                        "discovered peer {} ({}) at {}",
                        peer.id, peer.name, addr_list
                    ),
                );
                lock_or_recover(&state.peers, "peers", &state.file_logger).insert(peer.id, addrs);
            }
            DiscoveryEvent::Removed(peer_id) => {
                lock_or_recover(&state.peers, "peers", &state.file_logger).remove(&peer_id);
            }
        }
    }
}

/// (Re)start discovery from scratch when the session is gone
/// (Phase 1, #1): discovery never started at launch, or a previous
/// re-register failed hard. Runs the event loop on its own thread,
/// like `spawn_discovery`.
///
/// The check-and-store runs under the discovery lock, so two
/// racing restarts (wake vs. the startup thread still bringing
/// discovery up) cannot create two sessions: the loser sees
/// `Some` and returns.
fn restart_discovery(state: &Arc<AppState>) {
    let identity = state.identity.clone();
    let fingerprint = match identity.fingerprint() {
        Ok(f) => f,
        Err(e) => {
            state.push_log(
                "warn",
                format!("discovery restart failed: cannot fingerprint identity: {e}"),
            );
            return;
        }
    };
    let started = {
        let mut slot = lock_or_recover(&state.discovery, "discovery", &state.file_logger);
        if slot.is_some() {
            return;
        }
        match Discovery::start(&identity.id, &identity.name, &fingerprint, SYNC_PORT) {
            Ok((discovery, rx)) => {
                *slot = Some(discovery);
                Ok(rx)
            }
            Err(e) => Err(e.to_string()),
        }
    };
    match started {
        Ok(rx) => {
            *lock_or_recover(
                &state.advertised_addrs,
                "advertised_addrs",
                &state.file_logger,
            ) = advertise_addresses();
            let s = state.clone();
            std::thread::spawn(move || run_discovery_events(&s, &identity, rx));
            state.push_log("info", "discovery restarted".to_string());
        }
        Err(e) => {
            state.push_log("warn", format!("discovery restart failed: {e}"));
        }
    }
}

/// Re-announce this device with the current local addresses
/// (Phase 1, #1/#2). When no session exists, restart discovery
/// from scratch — but only when `restart_if_missing` is set: the
/// network watcher runs every 5 s and must not race the startup
/// thread that is still bringing discovery up; the wake handler
/// runs minutes after startup, so it may restart safely.
fn re_register_discovery(state: &Arc<AppState>, restart_if_missing: bool) {
    let result = {
        let guard = lock_or_recover(&state.discovery, "discovery", &state.file_logger);
        guard.as_ref().map(|d| d.re_register())
    };
    match result {
        Some(Ok(addrs)) => {
            *lock_or_recover(
                &state.advertised_addrs,
                "advertised_addrs",
                &state.file_logger,
            ) = addrs.clone();
            state.push_log(
                "info",
                format!(
                    "mDNS re-registered ({})",
                    addrs
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
        Some(Err(e)) => {
            state.push_log("warn", format!("mDNS re-register failed: {e}"));
        }
        None => {
            if restart_if_missing {
                restart_discovery(state);
            } else {
                state.push_log(
                    "debug",
                    "network changed but discovery never started; skipping re-register".to_string(),
                );
            }
        }
    }
}

/// Wake recovery (Phase 1, #1). Called when a polling loop's
/// monotonic clock jumps — the machine slept and woke — and runs
/// the four recovery steps immediately instead of waiting out the
/// passive timeouts:
///
/// 1. Drop all connections (no 60 s read timeout) and clear
///    `peer_last_activity`, so the status stops claiming a stale
///    "Online".
/// 2. Re-enumerate local addresses and re-register mDNS (the
///    DHCP lease may have changed while asleep).
/// 3. Probe all peers immediately and reset the sender's retry
///    backoff, so the redial happens now, not at the next 30 s
///    probe tick / 5 s backoff.
/// 4. Run a file scan immediately + send the manifest, and
///    re-baseline the clipboard watcher (via the `scan_now` /
///    `rebaseline_clipboard` flags the scanner and watcher poll).
///
/// The status window shows "Waking up… reconnecting" for
/// `RECONNECTING_WINDOW_MS` from now. The probe runs on its own
/// thread: a probe pass can take seconds per peer and must not
/// stall the loop that detected the wake.
fn handle_wake(state: &Arc<AppState>, slept: std::time::Duration) {
    state.push_log(
        "info",
        format!("woke after ~{}s asleep; reconnecting", slept.as_secs()),
    );
    state.reconnecting_until_ms.store(
        macwinsync_core::now_ms() + RECONNECTING_WINDOW_MS,
        Ordering::SeqCst,
    );
    state.drop_all_conns();
    lock_or_recover(
        &state.peer_last_activity,
        "peer_last_activity",
        &state.file_logger,
    )
    .clear();
    re_register_discovery(state, true);
    state.reset_backoff.store(true, Ordering::SeqCst);
    state.scan_now.store(true, Ordering::SeqCst);
    state.rebaseline_clipboard.store(true, Ordering::SeqCst);
    let probe_state = state.clone();
    std::thread::spawn(move || probe_all(&probe_state));
}

/// Network-change recovery (Phase 1, #2). The advertised address
/// set changed (new Wi-Fi, DHCP renewal, VPN up/down): re-register
/// mDNS so peers learn the new addresses, reset the sender's
/// retry backoff, and probe immediately.
///
/// Deliberately lighter than `handle_wake`: no connection drop —
/// our own address change does not break outbound connections
/// (the peer's address is unchanged), and a dead inbound socket
/// fails its next write within 1.5 s and redials on its own. No
/// clipboard re-baseline or file scan either: nothing slept, so
/// neither baseline moved.
fn handle_network_change(state: &Arc<AppState>) {
    re_register_discovery(state, false);
    state.reset_backoff.store(true, Ordering::SeqCst);
    let probe_state = state.clone();
    std::thread::spawn(move || probe_all(&probe_state));
}

/// Network watcher (Phase 1, #1/#2): every 5 s, re-enumerate the
/// addresses mDNS would advertise and compare them with the
/// advertised set. A mismatch means the Wi-Fi / DHCP address
/// changed — re-register without waiting for a restart. The same
/// loop doubles as a wake detector: a sleep freezes this thread,
/// so a gap far past the 5 s interval is a wake, and the wake
/// recovery runs (the clipboard watcher is the primary detector
/// at ~100 ms; this one covers it when the clipboard is
/// unavailable).
///
/// Throttled: a failed re-register is retried at most every 30 s,
/// so a persistently broken mDNS does not spam the log every 5 s.
fn spawn_network_watcher(state: Arc<AppState>) {
    std::thread::spawn(move || {
        let mut detector = WakeDetector::new(WAKE_JUMP_THRESHOLD);
        let mut last_action_ms = 0u64;
        loop {
            std::thread::sleep(Duration::from_secs(5));
            if let Some(slept) = detector.tick() {
                handle_wake(&state, slept);
                continue;
            }
            let current = advertise_addresses();
            let advertised = lock_or_recover(
                &state.advertised_addrs,
                "advertised_addrs",
                &state.file_logger,
            )
            .clone();
            if !addresses_changed(&advertised, &current) {
                continue;
            }
            let now = macwinsync_core::now_ms();
            if now.saturating_sub(last_action_ms) < 30_000 {
                continue;
            }
            last_action_ms = now;
            state.push_log(
                "info",
                format!(
                    "local addresses changed ({} -> {}); re-registering discovery",
                    advertised
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    current
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            );
            handle_network_change(&state);
        }
    });
}

/// Pairing listener: TOFU-TLS on PAIRING_PORT (finding 5 — the code
/// never travels in plaintext). A request is accepted only while the
/// user-opened 60 s window is active AND the code matches. Failed
/// attempts are rate-limited (finding 4); the code is rotated after a
/// successful pairing so it cannot be reused.
///
/// The listener is bound in main() by the single-instance guard (C7)
/// and passed in here — this function never binds its own port.
fn spawn_pairing_listener(state: Arc<AppState>, listener: TcpListener) {
    std::thread::spawn(move || {
        let config = match build_tofu_server_config(&state.identity) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                state.push_log("warn", format!("pairing TLS config failed: {e}"));
                return;
            }
        };
        loop {
            let stream = match accept_tls(&listener, config.clone()) {
                Ok(s) => s,
                Err(e) => {
                    state.push_log("warn", format!("pairing accept failed: {e}"));
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            // NEW-4: cap pairing connections like the sync server —
            // an unbounded thread per connection is a LAN DoS vector.
            if state.pairing_connections.fetch_add(1, Ordering::SeqCst) >= MAX_SYNC_CONNECTIONS {
                state.pairing_connections.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let state = state.clone();
            std::thread::spawn(move || {
                handle_pairing_connection(&state, stream);
                state.pairing_connections.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
}

fn handle_pairing_connection(
    state: &Arc<AppState>,
    mut stream: macwinsync_core::transport::TlsServerStream,
) {
    let _ = stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(30)));
    // Finding 4: cap the request at 64 KiB so an unauthenticated LAN
    // host cannot grow memory with an unbounded line.
    let mut limited = (&mut stream).take(64 * 1024);
    let mut reader = BufReader::new(&mut limited);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    drop(reader);
    let req: PairingRequest = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(_) => return,
    };
    // The TLS handshake has completed by now, so the peer certificate
    // is available.
    let (peer_fp, peer_der) = match stream.conn.peer_certificates() {
        Some(certs) if !certs.is_empty() => {
            (peer_fingerprint(Some(certs)), certs[0].as_ref().to_vec())
        }
        _ => return,
    };
    let accept = {
        let code_ok = req.code
            == lock_or_recover(&state.pairing_code, "pairing_code", &state.file_logger).as_str();
        let window_open = macwinsync_core::now_ms()
            < *lock_or_recover(
                &state.pairing_open_until,
                "pairing_open_until",
                &state.file_logger,
            );
        window_open && code_ok
    };
    if !accept {
        let mut failures = lock_or_recover(
            &state.pairing_failures,
            "pairing_failures",
            &state.file_logger,
        );
        *failures += 1;
        if *failures >= MAX_PAIRING_FAILURES {
            // Too many guesses: close the window (finding 4).
            *lock_or_recover(
                &state.pairing_open_until,
                "pairing_open_until",
                &state.file_logger,
            ) = 0;
        }
    }
    let resp = match handle_pair_request(
        &state.store,
        &state.identity,
        &req,
        peer_fp.as_deref().unwrap_or(""),
        &peer_der,
        accept,
    ) {
        Ok(r) => r,
        Err(e) => {
            state.push_log("warn", format!("pairing request failed: {e}"));
            return;
        }
    };
    if accept {
        // Rotate the code after a successful pairing (finding 4) and
        // close the window.
        *lock_or_recover(&state.pairing_code, "pairing_code", &state.file_logger) =
            PairingCode::generate();
        *lock_or_recover(
            &state.pairing_open_until,
            "pairing_open_until",
            &state.file_logger,
        ) = 0;
        *lock_or_recover(
            &state.pairing_failures,
            "pairing_failures",
            &state.file_logger,
        ) = 0;
        // v0.3.2: a successful pairing used to leave no log line at
        // all, so a completed pairing was indistinguishable from
        // "nothing ever connected".
        state.push_log(
            "info",
            format!("paired with {} ({})", req.name, req.device_id),
        );
    }
    let _ = stream.write_all((serde_json::to_string(&resp).unwrap() + "\n").as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disabled file logger for tests: no path, no file handle,
    /// so `write_line` is a no-op and nothing touches the disk.
    fn disabled_logger() -> FileLogger {
        FileLogger {
            path: PathBuf::new(),
            file: Mutex::new(None),
        }
    }

    /// Issue #3 acceptance, at the helper level: a thread that
    /// panics while holding the lock must not take the app down
    /// with it — the next holder recovers the guarded value and a
    /// warn lands in the file log (here a no-op logger, so only
    /// the recovery is asserted).
    #[test]
    fn lock_or_recover_survives_poisoning() {
        let logger = disabled_logger();
        let mutex = Arc::new(Mutex::new(41u32));
        let holder = mutex.clone();
        let handle = std::thread::spawn(move || {
            let mut guard = holder.lock().unwrap();
            *guard = 42;
            panic!("simulated holder panic");
        });
        assert!(handle.join().is_err());
        let guard = lock_or_recover(&mutex, "test", &logger);
        assert_eq!(*guard, 42);
    }

    #[test]
    fn lock_or_recover_returns_value_when_unpoisoned() {
        let logger = disabled_logger();
        let mutex = Mutex::new("hello".to_string());
        let guard = lock_or_recover(&mutex, "test", &logger);
        assert_eq!(*guard, "hello");
    }

    #[test]
    fn tls_version_hint_names_tls12_only() {
        // Issue #17: the rustls alert text carries the
        // `ProtocolVersion` name; anything else gets no hint.
        assert!(tls_version_hint("received fatal alert: ProtocolVersion").contains("TLS 1.2"));
        assert!(tls_version_hint("received fatal alert: ProtocolVersion").contains("TLS 1.3"));
        assert_eq!(
            tls_version_hint("Connection reset by peer (os error 104)"),
            ""
        );
        assert_eq!(tls_version_hint(""), "");
    }
}
