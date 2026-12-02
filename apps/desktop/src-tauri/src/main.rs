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
use macwinsync_core::protocol::{Envelope, MessageType};
use macwinsync_core::store::Store;
use macwinsync_core::sync::SyncEngine;
use macwinsync_core::syncfolder::ensure_sync_folder;
use macwinsync_core::transport::{
    accept_tls, build_client_config, build_server_config, build_tofu_server_config,
    connect_tls_timeout, handle_pair_request, peer_fingerprint, pin_peer_from_response,
    recv_envelope, send_envelope, send_pair_request_tls, PairingRequest, PAIRING_PORT, SYNC_PORT,
};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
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

#[derive(Debug, Clone, Serialize)]
struct PairedDeviceInfo {
    name: String,
    /// Full device id; the UI shows the first 8 chars.
    id: String,
    /// ms since the peer was last seen (pairing or sync connect).
    last_seen_ms: u64,
    /// Socket addresses learned via discovery, IPv4 first.
    addresses: Vec<String>,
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
    /// Live sync connections right now.
    live_connections: usize,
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
}

impl AppState {
    fn is_paused(&self) -> bool {
        self.engine.lock().unwrap().is_paused()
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

#[tauri::command]
fn get_status(state: State<'_, Arc<AppState>>) -> Status {
    let now = macwinsync_core::now_ms();
    let seconds_left = state.pairing_open_until.lock().unwrap().saturating_sub(now) / 1000;
    let peers = state.peers.lock().unwrap();
    Status {
        device_id: state.identity.id.clone(),
        device_name: state.identity.name.clone(),
        paused: state.is_paused(),
        paired: state
            .store
            .load_paired()
            .unwrap_or_default()
            .into_iter()
            .map(|d| PairedDeviceInfo {
                addresses: peers
                    .get(&d.id)
                    .map(|addrs| addrs.iter().map(|a| a.ip().to_string()).collect())
                    .unwrap_or_default(),
                name: d.name,
                id: d.id,
                last_seen_ms: d.last_seen_ms,
            })
            .collect(),
        sync_folder: macwinsync_core::device::default_sync_folder()
            .to_string_lossy()
            .into_owned(),
        pairing_seconds_left: seconds_left,
        local_addresses: macwinsync_core::discovery::local_addresses()
            .iter()
            .map(|a| a.to_string())
            .collect(),
        live_connections: state.sync_connections.load(Ordering::Relaxed),
    }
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
        send_pair_request_tls(&addr, &state.identity, &req).map_err(|e| e.to_string())?;
    if !resp.accepted {
        return Ok(false);
    }
    pin_peer_from_response(&state.store, &resp, &fingerprint, &der).map_err(|e| e.to_string())?;
    Ok(true)
}

fn main() {
    let name = default_device_name();
    let store = Store::new(macwinsync_core::device::data_dir());
    let identity = store
        .identity_or_create(&name)
        .expect("failed to load/create device identity");
    let sync_folder = ensure_sync_folder().expect("failed to create sync folder");
    println!("MacWinSync: sync folder {}", sync_folder.display());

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
    });

    // Background: clipboard watcher -> sender worker -> TLS clients.
    spawn_sync_loop(state.clone());
    // Background: mDNS discovery (results land in state.peers).
    spawn_discovery(state.clone(), identity.clone());
    // Background: TLS pairing listener (accepts only inside the 60 s window).
    spawn_pairing_listener(state.clone());

    tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_status,
            set_paused,
            allow_pairing,
            show_pairing_code,
            request_pairing
        ])
        .setup(move |app| {
            // Status window (finding 1): hosts the pairing form and shows
            // this device's pairing code. Hidden at startup; opened from
            // the tray menu. The window and the tray share the app icon.
            let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))?;
            let _window =
                WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("index.html".into()))
                    .title("MacWinSync")
                    .icon(icon.clone())?
                    .inner_size(480.0, 640.0)
                    .visible(false)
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
                if let Some(w) = app.get_webview_window("main") {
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
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "folder" => {
                let path = macwinsync_core::device::default_sync_folder();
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
fn spawn_sync_loop(state: Arc<AppState>) {
    let (tx, rx) = std::sync::mpsc::channel::<Envelope>();
    *state.send_tx.lock().unwrap() = Some(tx.clone());
    spawn_sender_worker(state.clone(), rx);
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
            if state.is_paused() {
                // While paused, track the clipboard so a copy made during
                // the pause is not retroactively sent on resume.
                last_text = current;
                continue;
            }
            if current != last_text {
                if let Some(text) = &current {
                    let now = macwinsync_core::now_ms();
                    state.engine.lock().unwrap().on_local_clipboard(text, now);
                }
                last_text = current;
            }
            let env = {
                let now = macwinsync_core::now_ms();
                state.engine.lock().unwrap().poll(now)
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

/// Sender worker (finding 3 / NEW-3): one persistent TLS connection per
/// paired peer, `hello` on a fresh connect, and a **per-peer** outbox
/// queue (bounded at 10 envelopes) retried independently. A stuck or
/// offline peer stalls only its own queue — it can no longer wedge the
/// whole worker (head-of-line blocking) or block delivery to healthy
/// peers, and a retry never re-sends to peers that already received it.
fn spawn_sender_worker(state: Arc<AppState>, rx: std::sync::mpsc::Receiver<Envelope>) {
    std::thread::spawn(move || {
        let mut connections: HashMap<String, macwinsync_core::transport::TlsClientStream> =
            HashMap::new();
        let mut queues: HashMap<String, VecDeque<Envelope>> = HashMap::new();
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
                        let q = queues.entry(peer.id.clone()).or_default();
                        if q.len() >= OUTBOX_CAP {
                            q.pop_front();
                        }
                        q.push_back(env.clone());
                    }
                    // Prune state for peers that are no longer paired.
                    let ids: std::collections::HashSet<&str> =
                        paired.iter().map(|d| d.id.as_str()).collect();
                    queues.retain(|id, _| ids.contains(id.as_str()));
                    next_attempt.retain(|id, _| ids.contains(id.as_str()));
                    connections.retain(|id, _| ids.contains(id.as_str()));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            let now = macwinsync_core::now_ms();
            let peers = state.peers.lock().unwrap().clone();
            for (peer_id, queue) in queues.iter_mut() {
                if queue.is_empty() {
                    continue;
                }
                if now < next_attempt.get(peer_id).copied().unwrap_or(0) {
                    continue;
                }
                let addrs = match peers.get(peer_id) {
                    Some(a) if !a.is_empty() => a.clone(),
                    _ => continue, // not discovered yet; keep queued
                };
                if !connections.contains_key(peer_id) {
                    // The trust store is read only when actually
                    // connecting, not on every 200 ms loop iteration.
                    let pems = state.store.peer_cert_pems().unwrap_or_default();
                    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
                    let config = match build_client_config(&state.identity, &pem_refs) {
                        Ok(c) => Arc::new(c),
                        Err(e) => {
                            eprintln!("MacWinSync: client TLS config failed: {e}");
                            next_attempt.insert(peer_id.clone(), macwinsync_core::now_ms() + 5000);
                            continue;
                        }
                    };
                    match connect_to_peer(&config, &addrs) {
                        Some(mut stream) => {
                            let hello =
                                Envelope::hello(&state.identity.id, 0, macwinsync_core::now_ms());
                            if send_envelope(&mut stream, &hello).is_err() {
                                next_attempt
                                    .insert(peer_id.clone(), macwinsync_core::now_ms() + 5000);
                                continue;
                            }
                            connections.insert(peer_id.clone(), stream);
                        }
                        None => {
                            // Stale address? Drop it so the next attempt
                            // retries after re-discovery (finding 12).
                            state.peers.lock().unwrap().remove(peer_id);
                            next_attempt.insert(peer_id.clone(), macwinsync_core::now_ms() + 5000);
                            continue;
                        }
                    }
                }
                let stream = connections.get_mut(peer_id).unwrap();
                match send_envelope(stream, queue.front().unwrap()) {
                    Ok(()) => {
                        queue.pop_front();
                        next_attempt.insert(peer_id.clone(), 0);
                    }
                    Err(_) => {
                        connections.remove(peer_id);
                        next_attempt.insert(peer_id.clone(), macwinsync_core::now_ms() + 5000);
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
                Ok(mut stream) => {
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
                        handle_sync_connection(&state, &mut stream);
                        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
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
/// NEW-1: the first envelope is read BEFORE fingerprinting. The TLS
/// handshake only runs on first I/O, so `peer_certificates()` is `None`
/// until then; fingerprinting first dropped every connection.
fn handle_sync_connection(
    state: &Arc<AppState>,
    stream: &mut macwinsync_core::transport::TlsServerStream,
) {
    // First envelope drives the TLS handshake.
    let first = match recv_envelope(stream) {
        Ok(Some(env)) => env,
        _ => return,
    };
    let peer_fp = match peer_fingerprint(stream.conn.peer_certificates()) {
        Some(fp) => fp,
        None => return,
    };
    let peer = match state.paired_by_fingerprint(&peer_fp) {
        Some(p) => p,
        None => {
            eprintln!("MacWinSync: sync connection from unpaired fingerprint; dropping");
            return;
        }
    };
    // The first envelope must be Hello from this peer.
    if first.msg_type != MessageType::Hello || first.origin != peer.id {
        eprintln!("MacWinSync: bad Hello from {}; dropping", peer.id);
        return;
    }
    let mut clipboard = match SystemClipboard::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("MacWinSync: clipboard unavailable: {e}");
            return;
        }
    };
    loop {
        match recv_envelope(stream) {
            Ok(Some(env)) => {
                if env.origin != peer.id {
                    eprintln!("MacWinSync: envelope origin mismatch; dropping");
                    continue;
                }
                let now = macwinsync_core::now_ms();
                let text = state.engine.lock().unwrap().on_remote(&env, now);
                if let Some(text) = text {
                    let _ = clipboard.set_text(&text);
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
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
    drop(limited);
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
