//! MacWinSync tray app (Tauri v2).
//!
//! The app lives in the system tray and syncs in the background. A small
//! status window (tray -> "Show status") hosts the pairing form and shows
//! this device's pairing code — pairing cannot be done from the tray
//! menu alone (review finding 1). The heavy lifting is in
//! `macwinsync-core`; this file wires the tray menu, the status window,
//! the clipboard watcher, discovery, and the TLS server/client to it.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use macwinsync_core::clipboard::{Clipboard, SystemClipboard};
use macwinsync_core::crypto::PairingCode;
use macwinsync_core::device::{default_device_name, DeviceIdentity};
use macwinsync_core::discovery::{Discovery, DiscoveryEvent};
use macwinsync_core::filesync::{
    scan_dir, ChunkDecision, DeleteOutcome, DoneDecision, FileEngine, LocalChange, MetaDecision,
    RemoteAction,
};
use macwinsync_core::protocol::{Envelope, FileEntry, MessageType};
use macwinsync_core::store::Store;
use macwinsync_core::sync::SyncEngine;
use macwinsync_core::syncfolder::ensure_sync_folder_for;
use macwinsync_core::transport::{
    accept_tls, build_client_config, build_server_config, build_tofu_server_config,
    connect_tls_timeout, handle_pair_request, peer_fingerprint, pin_peer_from_response,
    recv_envelope, send_envelope, send_pair_request_tls, PairingRequest, PAIRING_PORT, SYNC_PORT,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, State, WebviewWindowBuilder};

/// Cap on simultaneous sync connections (finding 7).
const MAX_SYNC_CONNECTIONS: usize = 16;
/// Connect timeout for a peer (finding 3).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Idle timeout on a sync connection (finding 7).
const SYNC_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Failed pairing attempts before the window is force-closed (finding 4).
const MAX_PAIRING_FAILURES: u32 = 5;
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
    /// A sync connection to this peer is open right now.
    connected: bool,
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
    paused: bool,
    paired: Vec<PairedDeviceInfo>,
    sync_folder: String,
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
    /// Files fully synced (either direction) since start (v0.2).
    files_synced: u64,
    /// Files currently in the local sync folder (v0.2).
    file_count: usize,
    /// Live sync connections right now, inbound + outbound (v0.2.1):
    /// the single number the status text is decided by. The sender
    /// worker's outbound dials count here too, not just accepted ones.
    connections: usize,
}

/// Read + Write as a single trait: a trait object allows only one
/// non-auto trait, so `dyn Read + Write` does not compile. This erases
/// the client/server stream types into one shared connection type.
trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// One live sync connection, shared between the sender worker (writes)
/// and its reader thread (reads). Both directions run on the same TLS
/// stream — a peer no longer has to dial back for its data to arrive.
/// The boxed `dyn ReadWrite` erases the client/server stream types
/// so inbound and outbound connections share one map.
type SharedConn = Arc<Mutex<Box<dyn ReadWrite + Send>>>;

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
    /// File sync engine (v0.2): manifests, tombstones, transfers.
    file_engine: Mutex<FileEngine>,
    /// Sequence numbers for file envelopes (clipboard has its own).
    file_seq: AtomicU64,
    /// Outgoing file envelopes, by target peer id. Producers: the
    /// file scanner (local changes, manifests) and the reader threads
    /// (FileRequest replies, DeleteRemote). Consumer: sender worker.
    file_tx: std::sync::mpsc::Sender<(String, Envelope)>,
}

impl AppState {
    fn is_paused(&self) -> bool {
        self.engine.lock().unwrap().is_paused()
    }

    /// Append a line to the in-app log (oldest drops off past the cap).
    fn push_log(&self, level: &str, message: String) {
        let mut logs = self.logs.lock().unwrap();
        logs.push_back(LogEntry {
            ts_ms: macwinsync_core::now_ms(),
            level: level.to_string(),
            message,
        });
        while logs.len() > MAX_LOG_ENTRIES {
            logs.pop_front();
        }
    }

    /// Record that a sync connection to this peer just opened.
    /// Logs only on the 0 -> 1 transition (one peer can hold two
    /// connections at once, inbound + outbound).
    fn mark_peer_live(&self, peer_id: &str) {
        let first = {
            let mut live = self.peer_live.lock().unwrap();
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
            let mut live = self.peer_live.lock().unwrap();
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
    fn register_conn(&self, peer_id: &str, conn: SharedConn) -> bool {
        {
            let mut conns = self.conns.lock().unwrap();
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
        self.conns.lock().unwrap().get(peer_id).cloned()
    }

    /// Drop the registered connection, but only if it is still the one
    /// in the map (a newer connection may have replaced it).
    fn drop_conn(&self, peer_id: &str, conn: &SharedConn) {
        let removed = {
            let mut conns = self.conns.lock().unwrap();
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
        }
    }

    /// Send our manifest plus a FileDelete for every tombstone to one
    /// peer. Sent when a connection to the peer opens and every 60 s
    /// by the file scanner, so deletes and missed transfers converge.
    fn send_manifest_to(&self, peer_id: &str) {
        let (entries, tombs) = {
            let eng = self.file_engine.lock().unwrap();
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
        *self.last_sync.lock().unwrap() = (now, "sent".to_string());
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
        *self.last_sync.lock().unwrap() = (now, "received".to_string());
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
    let seconds_left = state.pairing_open_until.lock().unwrap().saturating_sub(now) / 1000;
    let peers = state.peers.lock().unwrap().clone();
    let live = state.peer_live.lock().unwrap().clone();
    let probes = state.peer_probe.lock().unwrap().clone();
    let peer_syncs = state.peer_last_sync.lock().unwrap().clone();
    let (last_sync_ms, last_sync_kind) = state.last_sync.lock().unwrap().clone();
    // The one real LAN address (default-route interface), if known.
    let primary = macwinsync_core::discovery::primary_local_ip();
    // Hoist every MutexGuard-derived value into a plain local BEFORE
    // building the return value (CI #63): a guard created inside the
    // tail expression lives until the end of the statement, still
    // borrowing `state` when the async future drops it — E0597. A
    // `let` drops the guard at the end of its own statement, so the
    // struct below only holds owned values.
    let files_synced = state.file_engine.lock().unwrap().files_synced;
    let file_count = state.file_engine.lock().unwrap().local_manifest().len();
    let sync_folder = state
        .sync_folder
        .lock()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    Ok(Status {
        device_id: state.identity.id.clone(),
        device_name: state.identity.name.clone(),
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
                    connected: live.contains_key(&d.id),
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
        files_synced,
        file_count,
        connections: state.sync_connections.load(Ordering::SeqCst),
        sync_folder,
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
    let logs = state.logs.lock().unwrap().iter().cloned().collect();
    Ok(logs)
}

/// Clear the in-app log.
#[tauri::command]
fn clear_logs(state: State<'_, Arc<AppState>>) {
    state.logs.lock().unwrap().clear();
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
fn apply_sync_folder(state: &Arc<AppState>, path: PathBuf) -> Result<String, String> {
    macwinsync_core::syncfolder::ensure_sync_folder_at(&path).map_err(|e| e.to_string())?;
    let settings = macwinsync_core::store::SyncSettings {
        sync_folder: Some(path.clone()),
    };
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    *state.sync_folder.lock().unwrap() = path.clone();
    // The file engine follows the folder: manifests and transfers
    // reset, the next scan rebuilds from the new location.
    state.file_engine.lock().unwrap().set_root(path.clone());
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
        let mut engine = state.engine.lock().unwrap();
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
    if let Some(item) = state.pause_item.lock().unwrap().as_ref() {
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
    *state.pairing_code.lock().unwrap() = code;
    *state.pairing_open_until.lock().unwrap() = macwinsync_core::now_ms() + 60_000;
    *state.pairing_failures.lock().unwrap() = 0;
    state.push_log("info", "pairing window opened (60s)".to_string());
    code_str
}

/// The current pairing code, or "" when no pairing window is open
/// (NEW-5: never display a dead code as if it were valid).
#[tauri::command]
fn show_pairing_code(state: State<'_, Arc<AppState>>) -> String {
    if macwinsync_core::now_ms() >= *state.pairing_open_until.lock().unwrap() {
        return String::new();
    }
    state.pairing_code.lock().unwrap().as_str().to_string()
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
        let live = state.peer_live.lock().unwrap().contains_key(&peer.id);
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
    let addrs = match state.peers.lock().unwrap().get(peer_id) {
        Some(a) if !a.is_empty() => a.clone(),
        _ => return false,
    };
    let pems = state.store.peer_cert_pems().unwrap_or_default();
    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
    let config = match build_client_config(&state.identity, &pem_refs) {
        Ok(c) => Arc::new(c),
        Err(_) => return false,
    };
    let Some(mut stream) = connect_to_peer(&config, &addrs) else {
        return false;
    };
    let hello = Envelope::hello(&state.identity.id, 0, macwinsync_core::now_ms());
    send_envelope(&mut stream, &hello).is_ok()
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

fn main() {
    let name = default_device_name();
    let store = Store::new(macwinsync_core::device::data_dir());
    let identity = store
        .identity_or_create(&name)
        .expect("failed to load/create device identity");
    let sync_folder = ensure_sync_folder_for(&store).expect("failed to create sync folder");
    println!("MacWinSync: sync folder {}", sync_folder.display());
    // File sync channel (v0.2): the scanner and the reader threads
    // produce file envelopes; the sender worker consumes them.
    let (file_tx, file_rx) = std::sync::mpsc::channel::<(String, Envelope)>();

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
        file_engine: Mutex::new(FileEngine::new(sync_folder.clone())),
        file_seq: AtomicU64::new(0),
        file_tx,
    });
    // Restore delete tombstones from the previous run.
    if let Ok(tombs) = store.load_tombstones() {
        state.file_engine.lock().unwrap().set_tombstones(tombs);
    }
    state.push_log(
        "info",
        format!(
            "MacWinSync started on {} ({}), sync folder {}",
            identity.name,
            short_id(&identity.id),
            sync_folder.display()
        ),
    );

    // Background: clipboard watcher -> sender worker -> TLS clients.
    spawn_sync_loop(state.clone(), file_rx);
    // Background: file scanner -> sender worker (v0.2).
    spawn_file_scanner(state.clone());
    // Background: mDNS discovery (results land in state.peers).
    spawn_discovery(state.clone(), identity.clone());
    // Background: TLS pairing listener (accepts only inside the 60 s window).
    spawn_pairing_listener(state.clone());
    // Background: reachability probe every 30 s (connection status).
    spawn_probe_loop(state.clone());
    // First probe soon after startup, so device states resolve in
    // ~2 s instead of waiting for the first 30 s tick.
    {
        let probe_state = state.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            probe_all(&probe_state);
        });
    }

    tauri::Builder::default()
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
            clear_logs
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
            *state.pause_item.lock().unwrap() = Some(pause_item);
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
            "allow_pairing" => {
                let state: State<'_, Arc<AppState>> = app.state();
                let _code = allow_pairing(state);
                // NEW-5: do not log the live pairing code.
                println!("MacWinSync: pairing allowed for 60s");
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.unminimize();
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "folder" => {
                let state: State<'_, Arc<AppState>> = app.state();
                let path = state.sync_folder.lock().unwrap().clone();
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
        .run(tauri::generate_context!())
        .expect("failed to run MacWinSync");
}

/// Clipboard watcher: polls the OS clipboard and feeds the engine; emitted
/// envelopes go to the sender worker thread (finding 3 — the watcher
/// never blocks on a network connect).
fn spawn_sync_loop(state: Arc<AppState>, file_rx: std::sync::mpsc::Receiver<(String, Envelope)>) {
    let (tx, rx) = std::sync::mpsc::channel::<Envelope>();
    *state.send_tx.lock().unwrap() = Some(tx.clone());
    spawn_sender_worker(state.clone(), rx, file_rx);
    // The watcher thread gets its own Arc clone: the closure moves
    // what it captures, and `state` is still needed below for the
    // TLS server (clippy E0382 in CI #39 otherwise).
    let watcher_state = state.clone();
    std::thread::spawn(move || {
        let mut clipboard = match SystemClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("MacWinSync: clipboard unavailable: {e}");
                return;
            }
        };
        let mut last_text: Option<String> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let current = clipboard.get_text().ok().flatten();
            if watcher_state.is_paused() {
                // While paused, track the clipboard so a copy made during
                // the pause is not retroactively sent on resume.
                last_text = current;
                continue;
            }
            if current != last_text {
                if let Some(text) = &current {
                    let now = macwinsync_core::now_ms();
                    watcher_state
                        .engine
                        .lock()
                        .unwrap()
                        .on_local_clipboard(text, now);
                }
                last_text = current;
            }
            let env = {
                let now = macwinsync_core::now_ms();
                watcher_state.engine.lock().unwrap().poll(now)
            };
            if let Some(env) = env {
                if tx.send(env).is_err() {
                    eprintln!("MacWinSync: sender worker is gone; clipboard sync stopped");
                    return;
                }
            }
        }
    });
    spawn_tls_server(state);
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
        // Earliest ms at which the next attempt to a peer may run.
        // NEW-3: recorded at attempt END with a 5 s backoff on failure.
        // Recording it at attempt start let a black-hole peer (10 s
        // stall per attempt) retry immediately and monopolise the
        // single worker thread, starving healthy peers.
        let mut next_attempt: HashMap<String, u64> = HashMap::new();
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(env) => {
                    // Queue the envelope for every paired peer, even one
                    // not discovered yet — it gets it when it appears.
                    let paired = state.store.load_paired().unwrap_or_default();
                    for peer in &paired {
                        let q = prio.entry(peer.id.clone()).or_default();
                        if q.len() >= OUTBOX_CAP {
                            // Drop the oldest; net outbox depth unchanged.
                            q.pop_front();
                        } else {
                            state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                        }
                        q.push_back(env.clone());
                    }
                    // Prune state for peers that are no longer paired.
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
                    next_attempt.retain(|id, _| ids.contains(id.as_str()));
                    let conn_ids: Vec<String> =
                        state.conns.lock().unwrap().keys().cloned().collect();
                    for id in conn_ids {
                        if !ids.contains(id.as_str()) {
                            if let Some(c) = state.get_conn(&id) {
                                state.drop_conn(&id, &c);
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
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
            let peers = state.peers.lock().unwrap().clone();
            // Collect the peer ids first: sending borrows the queues.
            let mut peer_ids: Vec<String> = prio
                .keys()
                .chain(bulk.keys())
                .cloned()
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            peer_ids.sort();
            for peer_id in peer_ids {
                let has_prio = prio.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false);
                let has_bulk = bulk.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false);
                if !has_prio && !has_bulk {
                    continue;
                }
                if now < next_attempt.get(&peer_id).copied().unwrap_or(0) {
                    continue;
                }
                let addrs = match peers.get(&peer_id) {
                    Some(a) if !a.is_empty() => a.clone(),
                    _ => continue, // not discovered yet; keep queued
                };
                let conn = match state.get_conn(&peer_id) {
                    Some(c) => c,
                    None => match connect_and_register(&state, &peer_id, &addrs) {
                        Some(c) => c,
                        // Lost a registration race? The winner is live.
                        None => match state.get_conn(&peer_id) {
                            Some(c) => c,
                            None => {
                                // Stale address? Drop it so the next attempt
                                // retries after re-discovery (finding 12).
                                state.peers.lock().unwrap().remove(&peer_id);
                                next_attempt
                                    .insert(peer_id.clone(), macwinsync_core::now_ms() + 5000);
                                continue;
                            }
                        },
                    },
                };
                // Priority first: clipboard drains fully (bounded).
                let mut sent_any = false;
                for _ in 0..10 {
                    let Some(env) = prio.get(&peer_id).and_then(|q| q.front()).cloned() else {
                        break;
                    };
                    let is_clipboard = env.msg_type == MessageType::ClipboardText;
                    let sent = {
                        let mut guard = conn.lock().unwrap();
                        send_envelope(&mut *guard, &env)
                    };
                    match sent {
                        Ok(()) => {
                            prio.get_mut(&peer_id).unwrap().pop_front();
                            state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                            next_attempt.insert(peer_id.clone(), 0);
                            sent_any = true;
                            if is_clipboard {
                                state.record_sync_sent(&peer_id);
                            }
                        }
                        Err(_) => {
                            state.drop_conn(&peer_id, &conn);
                            next_attempt.insert(peer_id.clone(), macwinsync_core::now_ms() + 5000);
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
                    let cost = env.data.as_ref().map(|d| d.len() * 3 / 4).unwrap_or(1024);
                    if cost > budget && sent_any {
                        break;
                    }
                    let sent = {
                        let mut guard = conn.lock().unwrap();
                        send_envelope(&mut *guard, &env)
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
                            next_attempt.insert(peer_id.clone(), 0);
                            sent_any = true;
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
                            next_attempt.insert(peer_id.clone(), macwinsync_core::now_ms() + 5000);
                            break;
                        }
                    }
                }
            }
        }
    });
}

/// Try each address in turn (IPv4 first, already sorted by discovery).
/// NEW-3: read/write timeouts bound the TLS handshake and every send —
/// a peer that accepts TCP but never handshakes cannot wedge the
/// worker (the old code only bounded the TCP connect).
fn connect_to_peer(
    config: &Arc<rustls::ClientConfig>,
    addrs: &[SocketAddr],
) -> Option<macwinsync_core::transport::TlsClientStream> {
    for addr in addrs {
        match connect_tls_timeout(addr, config.clone(), CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream
                    .get_ref()
                    .set_write_timeout(Some(Duration::from_secs(10)));
                return Some(stream);
            }
            Err(e) => eprintln!("MacWinSync: connect to {addr} failed: {e}"),
        }
    }
    None
}

/// TLS server: accepts pinned peers and applies their clipboard text.
fn spawn_tls_server(state: Arc<AppState>) {
    std::thread::spawn(move || {
        let listener = match TcpListener::bind(("0.0.0.0", SYNC_PORT)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("MacWinSync: cannot bind sync port {SYNC_PORT}: {e}");
                return;
            }
        };
        loop {
            let config = match server_config_for(&state) {
                Ok(c) => Arc::new(c),
                Err(e) => {
                    eprintln!("MacWinSync: TLS config failed: {e}");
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
                    eprintln!("MacWinSync: TLS accept failed: {e}");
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
        _ => return false,
    };
    let peer_fp = match peer_fingerprint(stream.conn.peer_certificates()) {
        Some(fp) => fp,
        None => return false,
    };
    let peer = match state.paired_by_fingerprint(&peer_fp) {
        Some(p) => p,
        None => {
            eprintln!("MacWinSync: sync connection from unpaired fingerprint; dropping");
            return false;
        }
    };
    // The first envelope must be Hello from this peer.
    if first.msg_type != MessageType::Hello || first.origin != peer.id {
        eprintln!("MacWinSync: bad Hello from {}; dropping", peer.id);
        return false;
    }
    // Short read timeout before handing the stream to the reader
    // thread (same 500 ms bound as outbound connections, so the
    // sender worker never waits long to write).
    let _ = stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(500)));
    // Move the stream into the shared connection map (first wins) and
    // let the reader thread own all further reads. The sender worker
    // writes to the same connection — one connection, both directions.
    let shared: SharedConn = Arc::new(Mutex::new(Box::new(stream)));
    if !state.register_conn(&peer.id, shared.clone()) {
        // We already have a connection to this peer (usually our own
        // outbound one) — drop the duplicate.
        return false;
    }
    spawn_conn_reader(state.clone(), peer.id, shared);
    true
}

/// Send one local file to one peer: FileMeta, then 64 KiB chunks,
/// then FileDone. The envelopes go through the file channel to the
/// sender worker's bulk queue (never the priority clipboard queue).
/// A file that vanished or became unreadable mid-send is skipped;
/// the next scan retries it.
fn send_file_to_peer(state: &Arc<AppState>, peer_id: &str, entry: &FileEntry) {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    let now = macwinsync_core::now_ms();
    let root = state.file_engine.lock().unwrap().root().to_path_buf();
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
    let mut offset = 0u64;
    while offset < entry.size {
        let chunk = match macwinsync_core::filesync::read_chunk(&root, &entry.path, offset) {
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
            std::thread::sleep(Duration::from_secs(2));
            if state.is_paused() {
                continue;
            }
            let now = macwinsync_core::now_ms();
            let root = state.sync_folder.lock().unwrap().clone();
            let (manifest, skipped) = match scan_dir(&root, Some(&last_manifest)) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("MacWinSync: file scan failed: {e}");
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
                            send_file_to_peer(&state, &peer.id, &entry);
                        }
                    }
                    LocalChange::Delete { path, deleted_ms } => {
                        for peer in &paired {
                            let _ = state.file_tx.send((
                                peer.id.clone(),
                                Envelope::file_delete(
                                    &state.identity.id,
                                    state.next_file_seq(),
                                    now,
                                    &path,
                                    deleted_ms,
                                ),
                            ));
                        }
                        state.push_log("info", format!("deleted file {path}"));
                    }
                }
            }
            // Persist tombstones when they changed.
            let tombs = state.file_engine.lock().unwrap().tombstones().clone();
            if tombs != last_tombstones && state.store.save_tombstones(&tombs).is_ok() {
                last_tombstones = tombs;
            }
            // Convergence: re-send the manifest every 60 s.
            if now - last_manifest_sent >= 60_000 {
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
        let mut clipboard = match SystemClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("MacWinSync: clipboard unavailable: {e}");
                state.drop_conn(&peer_id, &conn);
                state.sync_connections.fetch_sub(1, Ordering::SeqCst);
                return;
            }
        };
        loop {
            let env = {
                let mut guard = conn.lock().unwrap();
                recv_envelope(&mut *guard)
            };
            match env {
                Ok(Some(env)) => {
                    if env.origin != peer_id {
                        eprintln!("MacWinSync: envelope origin mismatch; dropping");
                        continue;
                    }
                    let now = macwinsync_core::now_ms();
                    match env.msg_type {
                        MessageType::ClipboardText => {
                            let text = state.engine.lock().unwrap().on_remote(&env, now);
                            if let Some(text) = text {
                                let _ = clipboard.set_text(&text);
                                state.record_sync_received(&peer_id);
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
                                        let _ = state.file_tx.send((
                                            peer_id.clone(),
                                            Envelope::file_request(
                                                &state.identity.id,
                                                state.next_file_seq(),
                                                now,
                                                &path,
                                            ),
                                        ));
                                    }
                                    RemoteAction::DeleteRemote { path, deleted_ms } => {
                                        let _ = state.file_tx.send((
                                            peer_id.clone(),
                                            Envelope::file_delete(
                                                &state.identity.id,
                                                state.next_file_seq(),
                                                now,
                                                &path,
                                                deleted_ms,
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                        MessageType::FileRequest if !state.is_paused() => {
                            if let Some(path) = &env.path {
                                let entry = state.file_engine.lock().unwrap().on_file_request(path);
                                if let Some(entry) = entry {
                                    send_file_to_peer(&state, &peer_id, &entry);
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
                                if state
                                    .file_engine
                                    .lock()
                                    .unwrap()
                                    .on_remote_meta(&peer_id, &entry)
                                    == MetaDecision::Start
                                {
                                    state
                                        .push_log("info", format!("receiving file {}", entry.path));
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
                                if state
                                    .file_engine
                                    .lock()
                                    .unwrap()
                                    .on_remote_delete(&path, deleted_ms)
                                    == DeleteOutcome::Deleted
                                {
                                    state.push_log("info", format!("deleted file {path}"));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok(None) => break, // clean EOF: peer closed the connection
                Err(e) if macwinsync_core::transport::is_read_timeout(&e) => continue,
                Err(_) => break, // reset / TLS failure: drop the connection
            }
        }
        state.drop_conn(&peer_id, &conn);
        // One decrement per reader thread, both directions (v0.2.1).
        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Dial a peer, say hello, and register the connection (first wins).
/// Returns the registered connection, or None if the dial failed or
/// another connection to this peer already exists.
///
/// Outbound connections count in `sync_connections` exactly like
/// accepted ones (v0.2.1): the cap check runs before dialling, the
/// count goes up once registration wins, and the reader thread owns
/// the decrement when the connection ends — same as the inbound path.
fn connect_and_register(
    state: &Arc<AppState>,
    peer_id: &str,
    addrs: &[SocketAddr],
) -> Option<SharedConn> {
    if let Some(c) = state.get_conn(peer_id) {
        return Some(c);
    }
    if state.sync_connections.load(Ordering::SeqCst) >= MAX_SYNC_CONNECTIONS {
        return None;
    }
    // The trust store is read only when actually connecting, not on
    // every 200 ms loop iteration.
    let pems = state.store.peer_cert_pems().unwrap_or_default();
    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
    let config = match build_client_config(&state.identity, &pem_refs) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("MacWinSync: client TLS config failed: {e}");
            return None;
        }
    };
    let mut stream = connect_to_peer(&config, addrs)?;
    // Short read timeout: the reader thread polls under the connection
    // lock, and the sender worker must never wait long to write.
    let _ = stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(500)));
    let hello = Envelope::hello(&state.identity.id, 0, macwinsync_core::now_ms());
    if send_envelope(&mut stream, &hello).is_err() {
        return None;
    }
    let shared: SharedConn = Arc::new(Mutex::new(Box::new(stream)));
    if !state.register_conn(peer_id, shared.clone()) {
        return None; // another connection won the race; drop ours
    }
    state.sync_connections.fetch_add(1, Ordering::SeqCst);
    spawn_conn_reader(state.clone(), peer_id.to_string(), shared.clone());
    Some(shared)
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
            Err(_) => return,
        };
        let (_discovery, rx) =
            match Discovery::start(&identity.id, &identity.name, &fingerprint, SYNC_PORT) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("MacWinSync: discovery failed: {e}");
                    return;
                }
            };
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
                    state.peers.lock().unwrap().insert(peer.id, addrs);
                }
                DiscoveryEvent::Removed(peer_id) => {
                    state.peers.lock().unwrap().remove(&peer_id);
                }
            }
        }
    });
}

/// Pairing listener: TOFU-TLS on PAIRING_PORT (finding 5 — the code
/// never travels in plaintext). A request is accepted only while the
/// user-opened 60 s window is active AND the code matches. Failed
/// attempts are rate-limited (finding 4); the code is rotated after a
/// successful pairing so it cannot be reused.
fn spawn_pairing_listener(state: Arc<AppState>) {
    std::thread::spawn(move || {
        let listener = match TcpListener::bind(("0.0.0.0", PAIRING_PORT)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("MacWinSync: cannot bind pairing port {PAIRING_PORT}: {e}");
                return;
            }
        };
        let config = match build_tofu_server_config(&state.identity) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                eprintln!("MacWinSync: pairing TLS config failed: {e}");
                return;
            }
        };
        loop {
            let stream = match accept_tls(&listener, config.clone()) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("MacWinSync: pairing accept failed: {e}");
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
        let code_ok = req.code == state.pairing_code.lock().unwrap().as_str();
        let window_open = macwinsync_core::now_ms() < *state.pairing_open_until.lock().unwrap();
        window_open && code_ok
    };
    if !accept {
        let mut failures = state.pairing_failures.lock().unwrap();
        *failures += 1;
        if *failures >= MAX_PAIRING_FAILURES {
            // Too many guesses: close the window (finding 4).
            *state.pairing_open_until.lock().unwrap() = 0;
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
            eprintln!("MacWinSync: pairing request failed: {e}");
            return;
        }
    };
    if accept {
        // Rotate the code after a successful pairing (finding 4) and
        // close the window.
        *state.pairing_code.lock().unwrap() = PairingCode::generate();
        *state.pairing_open_until.lock().unwrap() = 0;
        *state.pairing_failures.lock().unwrap() = 0;
    }
    let _ = stream.write_all((serde_json::to_string(&resp).unwrap() + "\n").as_bytes());
    let _ = stream.flush();
}
