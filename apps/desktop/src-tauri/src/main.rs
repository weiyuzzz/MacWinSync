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

mod autostart;
mod commands;
mod consts;
mod discovery;
mod logger;
mod pairing;
mod scanner;
mod state;
mod util;

use crate::autostart::apply_auto_start;
use crate::autostart::autostart_menu_label;
use crate::autostart::set_auto_start;
use crate::autostart::sync_autostart_on_startup;
use crate::commands::apply_history;
use crate::commands::apply_paused;
use crate::commands::clear_history;
use crate::commands::clear_logs;
use crate::commands::get_history;
use crate::commands::get_log_path;
use crate::commands::get_logs;
use crate::commands::get_status;
use crate::commands::open_log_file;
use crate::commands::pick_sync_folder;
use crate::commands::refresh_peer_status;
use crate::commands::remove_peer;
use crate::commands::set_history_filter_secrets;
use crate::commands::set_history_paused;
use crate::commands::set_history_retention_hours;
use crate::commands::set_paused;
use crate::commands::set_sync_folder;
use crate::consts::BULK_BUSY_WAIT;
use crate::consts::BULK_CAP;
use crate::consts::CONNECT_TIMEOUT;
use crate::consts::IDLE_WAIT;
use crate::consts::MAX_SYNC_CONNECTIONS;
use crate::consts::OUTBOX_CAP;
use crate::consts::READ_POLL_TIMEOUT;
use crate::consts::READ_YIELD;
use crate::consts::SYNC_READ_TIMEOUT;
use crate::consts::WRITE_TIMEOUT;
use crate::discovery::handle_wake;
use crate::discovery::probe_all;
use crate::discovery::spawn_discovery;
use crate::discovery::spawn_network_watcher;
use crate::discovery::spawn_probe_loop;
use crate::logger::diag;
use crate::logger::fail_startup;
use crate::logger::install_panic_hook;
use crate::logger::lock_or_recover;
use crate::logger::FileLogger;
use crate::pairing::allow_pairing;
use crate::pairing::request_pairing;
use crate::pairing::show_pairing_code;
use crate::pairing::spawn_pairing_listener;
use crate::scanner::spawn_file_scanner;
use crate::state::AppState;
use crate::state::ReadWrite;
use crate::state::SharedConn;
use crate::util::short_id;
use macwinsync_core::backoff::ReconnectBackoff;
use macwinsync_core::clipboard::{
    decode_png, encode_png, missed_clipboard_changes, Clipboard, SystemClipboard,
};
use macwinsync_core::crypto::PairingCode;
use macwinsync_core::device::default_device_name;
use macwinsync_core::discovery::advertise_addresses;
use macwinsync_core::filesync::{
    cleanup_stale_parts, read_chunk_sized, ChunkDecision, DeleteOutcome, DoneDecision, FileEngine,
    MetaDecision, RemoteAction,
};
use macwinsync_core::history::{prune_expired, HistoryEntry, HistorySource};
use macwinsync_core::protocol::{
    chunk_bytes_for, envelope_frame_bytes, write_timeout_for, Envelope, FileEntry, MessageType,
    CAP_CLIPBOARD_IMAGE, CAP_FILE_SYNC, CAP_HEARTBEAT_ACK, HEARTBEAT_INTERVAL_MS,
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_MISSED_HEARTBEATS,
};
use macwinsync_core::store::Store;
use macwinsync_core::sync::{hash_bytes, hash_text, AppliedClipboard, SyncEngine};
use macwinsync_core::syncfolder::ensure_sync_folder_for;
use macwinsync_core::transport::{
    accept_tls, build_client_config, build_server_config, connect_tls_timeout, peer_fingerprint,
    recv_envelope, send_envelope, PAIRING_PORT, SYNC_PORT,
};
use macwinsync_core::wake::{WakeDetector, WAKE_JUMP_THRESHOLD};
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, State, WebviewWindowBuilder};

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
pub(crate) fn connect_to_peer(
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
pub(crate) fn send_file_to_peer(
    state: &Arc<AppState>,
    peer_id: &str,
    entry: &FileEntry,
    resume_from: u64,
) {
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
pub(crate) fn remember_peer_addr(state: &Arc<AppState>, peer_id: &str, addr: &SocketAddr) {
    let _ = state.store.note_peer_addr_ok(peer_id, addr);
}

/// Build a TLS server config from the currently paired peers' certs
/// (persisted as `<peer-id>.pem` by the pairing flow in core).
fn server_config_for(state: &AppState) -> macwinsync_core::Result<rustls::ServerConfig> {
    let pems = state.store.peer_cert_pems()?;
    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
    build_server_config(&state.identity, &pem_refs)
}
