//! Tauri commands: the status window's view of the app.
//!
//! Every `#[tauri::command]` the frontend can invoke lives here,
//! plus the view types they return (`Status`, `PairedDeviceInfo`,
//! `HistoryEntryView`). The async commands take an owned `AppHandle`
//! and return a `Result` (see `get_status`).

use crate::discovery::probe_all;
use crate::logger::lock_or_recover;
use crate::state::AppState;
use crate::state::ClosedStream;
use crate::state::LogEntry;
use crate::state::ReadWrite;
use crate::util::display_ips;
use crate::util::same_subnet24;
use crate::util::short_id;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use macwinsync_core::clipboard::{decode_png, encode_png, Clipboard, SystemClipboard};
use macwinsync_core::filesync::ConflictRecord;
use macwinsync_core::history::{prune_expired, HistoryEntry, HistoryKind, HistorySource};
use macwinsync_core::protocol::is_recently_active;
use serde::Serialize;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PairedDeviceInfo {
    handoff_capable: bool,
    name: String,
    /// Full device id; the UI shows the first 8 chars.
    id: String,
    /// SHA-256 fingerprint of the peer's certificate (hex, Round 2,
    /// #35): the UI shows the first 16 chars next to each paired
    /// device, so a changed identity is visible at a glance.
    fingerprint: String,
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
    /// Last clipboard queue wait for this peer, ms (Round 2, #36):
    /// how long a paste sat in the sender worker's outbox behind
    /// file traffic before it was written. 0 when nothing was ever
    /// sent to this peer.
    clipboard_wait_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct NearbyDevice {
    id: String,
    name: String,
    addresses: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Status {
    cli_enabled: bool,
    handoff: crate::handoff::View,
    folder_progress: Vec<crate::progress::Transfer>,
    platform: &'static str,
    discovery_available: bool,
    discovered: Vec<NearbyDevice>,
    device_id: String,
    device_name: String,
    /// App version from tauri.conf.json (v0.3.3): the status window
    /// header used to hardcode "v0.2" in index.html and was never
    /// bumped, so every build displayed v0.2. The frontend sets the
    /// header from this field on each poll instead.
    version: String,
    paused: bool,
    clipboard_paused: bool,
    files_paused: bool,
    oversized_image_ms: u64,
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
    /// Files sent (FileDone written) / saved by the peer (FileAck)
    /// since start (Round 2, #36): "sent" is not "saved" until the
    /// peer acks the commit, so the two numbers distinguish a file
    /// that only left this machine from one the peer confirmed.
    files_sent: u64,
    files_saved: u64,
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
    /// Offline clipboard recovery (Round 2, #39): whether a copy
    /// made while no peer is reachable is persisted for re-send
    /// after a restart, and whether the secret filter applies to
    /// that persisted item. Separate from the history settings:
    /// turning history off never silently changed offline
    /// behaviour, and vice versa.
    offline_clipboard_recovery: bool,
    pending_filter_secrets: bool,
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
pub(crate) async fn get_status(app: AppHandle) -> Result<Status, String> {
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
    let paired = state
        .store
        .load_paired()
        .map_err(|error| error.to_string())?;
    let discovery_available =
        lock_or_recover(&state.discovery, "discovery", &state.file_logger).is_some();
    let mut discovered: Vec<NearbyDevice> = if discovery_available {
        lock_or_recover(
            &state.discovered_devices,
            "discovered devices",
            &state.file_logger,
        )
        .values()
        .filter(|peer| {
            !peer.addresses.is_empty() && !paired.iter().any(|device| device.id == peer.id)
        })
        .map(|peer| NearbyDevice {
            id: peer.id.clone(),
            name: peer.name.clone(),
            addresses: peer.addresses.iter().map(ToString::to_string).collect(),
        })
        .collect()
    } else {
        Vec::new()
    };
    discovered.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    let pauses = state.pauses();
    let handoff = state.handoff.lock().unwrap().snapshot();
    let folder_progress = state.progress.lock().unwrap().snapshot();
    let cli_enabled = state.cli.lock().unwrap().is_some();
    Ok(Status {
        cli_enabled,
        folder_progress,
        handoff,
        platform: std::env::consts::OS,
        discovery_available,
        discovered,
        device_id: state.identity.id.clone(),
        device_name: state.identity.name.clone(),
        version,
        paused: pauses.all,
        clipboard_paused: pauses.clipboard,
        files_paused: pauses.files,
        oversized_image_ms: state.oversized_image_ms.load(Ordering::Relaxed),
        paired: paired
            .into_iter()
            .map(|d| {
                let (reachable, checked_at_ms) = probes.get(&d.id).copied().unwrap_or((false, 0));
                let (last_sync_ms, last_sync_kind) =
                    peer_syncs.get(&d.id).cloned().unwrap_or((0, String::new()));
                // Clipboard queue wait (Round 2, #36): last observed
                // wait behind file traffic, for the status window.
                let (clipboard_wait_ms, _) = state.clipboard_wait_for(&d.id);
                PairedDeviceInfo {
                    handoff_capable: state.handoff.lock().unwrap().supports(&d.id),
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
                    clipboard_wait_ms,
                    name: d.name,
                    id: d.id,
                    fingerprint: d.fingerprint,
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
        // Sent vs saved by the peer (Round 2, #36).
        files_sent: state.files_sent_total.load(Ordering::Relaxed),
        files_saved: state.files_saved_total.load(Ordering::Relaxed),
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
        // Round 2, #39: offline-recovery settings for the history card.
        offline_clipboard_recovery: history_settings.offline_clipboard_recovery,
        pending_filter_secrets: history_settings.pending_filter_secrets,
    })
}

/// The in-app log, oldest first. The status window polls this.
/// Async for the same reason as `get_status` (v0.2.1): never run a
/// polled command on the main thread. Same two rules apply: owned
/// `AppHandle` (no borrowed `State`), `Result` return type.
#[tauri::command]
pub(crate) async fn get_logs(app: AppHandle) -> Result<Vec<LogEntry>, String> {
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
pub(crate) fn clear_logs(state: State<'_, Arc<AppState>>) {
    lock_or_recover(&state.logs, "logs", &state.file_logger).clear();
}

/// Absolute path of the durable log file ("" when logging is disabled).
#[tauri::command]
pub(crate) fn get_log_path(state: State<'_, Arc<AppState>>) -> String {
    state.file_logger.path.to_string_lossy().into_owned()
}

/// Open a user-known location in the desktop shell. IPC callers cannot supply a target.
pub(crate) fn open_desktop_target(target: &std::ffi::OsStr) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = std::process::Command::new("explorer");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub(crate) async fn get_sync_folder_health(app: AppHandle) -> Result<&'static str, String> {
    let state = app.state::<Arc<AppState>>();
    let path = lock_or_recover(&state.sync_folder, "sync folder", &state.file_logger).clone();
    Ok(match std::fs::read_dir(path) {
        Ok(_) => "readable",
        Err(error) => match error.kind() {
            std::io::ErrorKind::PermissionDenied => "permission",
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => "missing",
            _ => "unavailable",
        },
    })
}

#[tauri::command]
pub(crate) async fn open_sync_folder(app: AppHandle) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>();
    let path = lock_or_recover(&state.sync_folder, "sync folder", &state.file_logger).clone();
    std::fs::read_dir(&path).map_err(|error| error.to_string())?;
    open_desktop_target(path.as_os_str())
}

#[tauri::command]
pub(crate) fn copy_technical_text(text: String) -> Result<(), String> {
    let mut clipboard = SystemClipboard::new().map_err(|error| error.to_string())?;
    clipboard.set_text(&text).map_err(|error| error.to_string())
}

#[tauri::command]
pub(crate) fn open_project_site() -> Result<(), String> {
    open_desktop_target(std::ffi::OsStr::new(
        "https://github.com/weiyuzzz/MacWinSync",
    ))
}

#[tauri::command]
pub(crate) fn open_log_contents(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let path = &state.file_logger.path;
    if !state.file_logger.is_enabled() || !path.is_file() {
        return Err("log file is unavailable".to_string());
    }
    open_desktop_target(path.as_os_str())
}

/// Reveal the durable log file in the OS file manager. The in-app list is
/// only a 200-entry ring buffer, so this is the way to the full history.
#[tauri::command]
pub(crate) fn open_log_file(state: State<'_, Arc<AppState>>) -> Result<String, String> {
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
pub(crate) fn remove_peer(app: AppHandle, id: String) -> Result<(), String> {
    let state: Arc<AppState> = app.state::<Arc<AppState>>().inner().clone();
    // Take the connection out of the map and replace its stream with a
    // dead one: dropping the original shuts the socket down.
    state.handoff.lock().unwrap().forget(&id);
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
pub(crate) struct HistoryEntryView {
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
pub(crate) async fn get_history(app: AppHandle) -> Result<Vec<HistoryEntryView>, String> {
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
///
/// Round 2, #39: returns an error when the clear did not persist
/// (the store verifies the file reads back empty), so the UI can say
/// so instead of reporting success while the entries come back on
/// the next start. The history lock is held across the clear + the
/// disk write, serialising against `record_history`: a record that
/// snapshots before the clear cannot save after it and resurrect
/// entries.
#[tauri::command]
pub(crate) fn clear_history(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let mut history = lock_or_recover(&state.history, "history", &state.file_logger);
    history.clear();
    state.store.clear_history().map_err(|e| e.to_string())?;
    drop(history);
    state.push_log("info", "clipboard history cleared".to_string());
    Ok(())
}

/// Read a single local PNG. A list thumbnail uses the clipboard decoder's
/// dimension limit and sends only the small resized image over IPC.
#[tauri::command]
pub(crate) async fn get_history_image(
    app: AppHandle,
    id: String,
    thumbnail: Option<bool>,
) -> Result<String, String> {
    let state = app.state::<Arc<AppState>>();
    let image = lock_or_recover(&state.history, "history", &state.file_logger)
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| entry.image_b64.clone())
        .ok_or_else(|| "clipboard image is no longer available".to_string())?;
    if !thumbnail.unwrap_or(false) {
        return Ok(image);
    }
    tauri::async_runtime::spawn_blocking(move || {
        let bytes = STANDARD.decode(image).map_err(|error| error.to_string())?;
        make_thumbnail(&bytes).map(|bytes| STANDARD.encode(bytes))
    })
    .await
    .map_err(|error| error.to_string())?
}

fn make_thumbnail(png: &[u8]) -> Result<Vec<u8>, String> {
    const EDGE: usize = 64;
    let source = decode_png(png).map_err(|error| error.to_string())?;
    let longest = source.width.max(source.height);
    if longest <= EDGE {
        return Ok(png.to_vec());
    }
    let width = (source.width * EDGE / longest).max(1);
    let height = (source.height * EDGE / longest).max(1);
    let mut pixels = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        for column in 0..width {
            let x = column * source.width / width;
            let y = row * source.height / height;
            let offset = (y * source.width + x) * 4;
            pixels.extend_from_slice(&source.bytes[offset..offset + 4]);
        }
    }
    encode_png(&arboard::ImageData {
        width,
        height,
        bytes: pixels.into(),
    })
    .map_err(|error| error.to_string())
}

/// Copy a history entry back to the clipboard (v0.4). The watcher
/// sees the change and the engine replays it to the peer as a normal
/// copy — `replay_*` bypasses the seen-set, which holds this
/// content's hash precisely because it was copied before. The
/// watcher does not record it as a new history entry: the hash is
/// already known, so it is treated as an echo.
#[tauri::command]
pub(crate) fn apply_history(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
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

/// History privacy settings (Phase 2, Issue #5): one command per
/// option, following the `set_auto_start` pattern — load the
/// existing settings first (never construct a fresh `SyncSettings`,
/// which would reset every other setting), mutate one field, save.
#[tauri::command]
pub(crate) fn set_history_paused(
    state: State<'_, Arc<AppState>>,
    paused: bool,
) -> Result<bool, String> {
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
pub(crate) fn set_history_filter_secrets(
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
pub(crate) fn set_history_retention_hours(
    state: State<'_, Arc<AppState>>,
    hours: u64,
) -> Result<u64, String> {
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
            // Round 2, #39: hold the lock across the save (same
            // serialisation as record_history / clear_history).
            let saved = state.store.save_history(&snapshot);
            drop(history);
            match saved {
                Ok(()) => state.push_log(
                    "info",
                    format!("pruned {pruned} expired clipboard history entries"),
                ),
                Err(e) => state.push_log(
                    "warn",
                    format!("failed to save pruned clipboard history: {e}"),
                ),
            }
        }
    }
    Ok(hours)
}

/// Offline-recovery setting (Round 2, Issue #39): whether a copy
/// made while no peer is reachable is persisted for re-send after a
/// restart. Separate from history: pausing history never silently
/// changed offline behaviour, and vice versa. Defaults on (the
/// pre-#39 behaviour); turning it off takes effect at once — any
/// stored pending item is discarded, so a restart cannot resurrect
/// it.
#[tauri::command]
pub(crate) fn set_offline_clipboard_recovery(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<bool, String> {
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.offline_clipboard_recovery = enabled;
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    state.push_log(
        "info",
        if enabled {
            "offline clipboard recovery enabled: copies made with no peer \
             reachable will be re-sent after a restart"
                .to_string()
        } else {
            "offline clipboard recovery disabled: copies made with no peer \
             reachable will be lost on restart"
                .to_string()
        },
    );
    if !enabled {
        if let Err(e) = state.store.clear_pending_clipboard() {
            state.push_log("warn", format!("failed to discard pending clipboard: {e}"));
        }
    }
    Ok(enabled)
}

/// Secret-filter setting for the pending item (Round 2, Issue #39):
/// whether a clipboard text that looks like a password/token is
/// kept out of the offline-recovery file. History has had this
/// filter since #5; the pending path did not — a secret copied while
/// offline was written to disk unfiltered. Defaults on. Applies to
/// the next persist, not to an item already stored.
#[tauri::command]
pub(crate) fn set_pending_filter_secrets(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<bool, String> {
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.pending_filter_secrets = enabled;
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    state.push_log(
        "info",
        if enabled {
            "pending clipboard secret filter on: suspected passwords/tokens \
             will not be saved for offline recovery"
                .to_string()
        } else {
            "pending clipboard secret filter off: suspected passwords/tokens \
             will be saved for offline recovery"
                .to_string()
        },
    );
    Ok(enabled)
}

/// Change the sync folder: validate the path, create it, persist the
/// override in settings, and update the running state. Existing files
/// are NOT moved — v0.2 folder sync will use the new location.
#[tauri::command]
pub(crate) fn set_sync_folder(
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<String, String> {
    let path = PathBuf::from(path.trim());
    if path.as_os_str().is_empty() {
        return Err("folder path is empty".to_string());
    }
    if !path.is_absolute() {
        return Err("folder path must be absolute".to_string());
    }
    apply_sync_folder(&state, path)
}

/// Pick the sync folder with the OS dialog away from the webview thread.
#[tauri::command]
pub(crate) async fn pick_sync_folder(app: AppHandle) -> Result<String, String> {
    use tauri_plugin_dialog::{DialogExt, FilePath};

    let state = app.state::<Arc<AppState>>().inner().clone();
    tauri::async_runtime::spawn_blocking(move || match app.dialog().file().blocking_pick_folder() {
        Some(FilePath::Path(path)) => apply_sync_folder(&state, path),
        Some(FilePath::Url(url)) => Err(format!("unsupported folder URL: {url}")),
        None => Err("no folder selected".to_string()),
    })
    .await
    .map_err(|error| error.to_string())?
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
    // Round 2, #38: the old folder's baseline goes to disk BEFORE
    // the switch — `set_root` drops the old folder's tombstones,
    // agreement history, and transfers from memory, and the saved
    // baseline is what restores them if the user switches back.
    let old_root = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .root()
        .to_path_buf();
    let snap = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger).snapshot();
    if let Err(e) = state.store.save_filesync_state(&old_root, &snap) {
        state.push_log(
            "warn",
            format!(
                "failed to save file-sync state for {}: {e}; the old folder's deletes and resume checkpoints are lost for this switch",
                old_root.display()
            ),
        );
    }
    // Bump the generation BEFORE `set_root`: the scanner and the
    // sender worker watch it, and any tick after this point resets
    // its caches before it can scan the new folder — a scan of the
    // new folder against the old folder's hash-reuse baseline would
    // stamp the new files with the old files' hashes and stick them
    // in a mismatch loop. A tick that started before the bump still
    // sees the old folder against the old engine, which is
    // consistent.
    state.sync_root_gen.fetch_add(1, Ordering::SeqCst);
    // The file engine follows the folder: manifests and transfers
    // reset, the next scan rebuilds from the new location.
    lock_or_recover(&state.file_engine, "file_engine", &state.file_logger).set_root(path.clone());
    // Restore the NEW folder's baseline. The load uses the canonical
    // root — `set_root` canonicalised it — so the stored key matches
    // even when the user picked a symlinked or `~`-spelled path.
    let new_root = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .root()
        .to_path_buf();
    match state.store.load_filesync_state(&new_root) {
        Ok(Some(saved)) => {
            match lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
                .restore(saved)
            {
                Some(report) => {
                    state.push_log(
                        "info",
                        format!(
                            "restored file-sync state for {}: {} delete tombstone(s), {} resumed transfer(s) from checkpoint",
                            new_root.display(),
                            report.tombstones,
                            report.resumed
                        ),
                    );
                }
                None => {
                    state.push_log(
                        "warn",
                        "ignoring saved file-sync state for the new folder: unsupported version or a different folder"
                            .to_string(),
                    );
                }
            }
        }
        Ok(None) => {
            // No baseline for this folder yet: it starts empty. The
            // legacy `tombstones.json` is deliberately NOT migrated
            // here — it was already migrated once, at startup, into
            // the folder that was current after the upgrade, and
            // those deletes belong to that folder, not this one.
        }
        Err(e) => {
            state.push_log(
                "warn",
                format!("could not load file-sync state for the new folder: {e}"),
            );
        }
    }
    state.push_log("info", format!("sync folder changed to {}", path.display()));
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
pub(crate) fn set_paused(app: AppHandle, state: State<'_, Arc<AppState>>, paused: bool) {
    apply_paused(&app, &state, paused);
}

fn update_pauses(state: &AppState, update: impl FnOnce(&mut crate::session::Pauses)) {
    let mut pauses = lock_or_recover(&state.pauses, "pauses", &state.file_logger);
    let previous = pauses.clipboard_paused();
    update(&mut pauses);
    if previous != pauses.clipboard_paused() {
        let mut engine = lock_or_recover(&state.engine, "engine", &state.file_logger);
        if previous {
            state.rebaseline_clipboard.store(true, Ordering::SeqCst);
            engine.resume();
        } else {
            engine.pause();
        }
    }
}

#[tauri::command]
pub(crate) fn set_channel_paused(
    state: State<'_, Arc<AppState>>,
    channel: String,
    paused: bool,
) -> Result<(), String> {
    match channel.as_str() {
        "clipboard" => update_pauses(&state, |p| p.clipboard = paused),
        "files" => update_pauses(&state, |p| p.files = paused),
        _ => return Err("Unknown sync channel".into()),
    }
    Ok(())
}

/// Set the paused state and keep the tray menu/tooltip in sync, whether
/// the pause came from the tray menu or the status window (NEW-6).
pub(crate) fn apply_paused(app: &AppHandle, state: &Arc<AppState>, paused: bool) {
    update_pauses(state, |p| p.all = paused);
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

/// Trigger an immediate reachability probe (Refresh button). The probe
/// runs in the background; results flow through the next `get_status`
/// poll. A probe already in progress is not duplicated.
#[tauri::command]
pub(crate) fn refresh_peer_status(state: State<'_, Arc<AppState>>) {
    let state = state.inner().clone();
    std::thread::spawn(move || probe_all(&state));
}

#[cfg(test)]
mod ui_tests {
    use super::*;

    #[test]
    fn history_thumbnail_keeps_aspect_ratio_and_rejects_invalid_data() {
        let source = arboard::ImageData {
            width: 128,
            height: 80,
            bytes: vec![84; 128 * 80 * 4].into(),
        };
        let png = encode_png(&source).unwrap();
        let thumb = make_thumbnail(&png).unwrap();
        let decoded = decode_png(&thumb).unwrap();
        assert_eq!((decoded.width, decoded.height), (64, 40));
        assert_eq!(decoded.bytes[0], 84);
        assert!(make_thumbnail(b"not an image").is_err());
    }
}
