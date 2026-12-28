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
mod auxiliary;
mod commands;
mod consts;
mod dial;
mod discovery;
mod handoff;
mod input;
mod logger;
mod pairing;
mod reader;
mod scanner;
mod sender;
mod state;
mod streamed;
mod updates;
mod util;
mod watcher;

use crate::autostart::apply_auto_start;
use crate::autostart::autostart_menu_label;
use crate::autostart::set_auto_start;
use crate::autostart::sync_autostart_on_startup;
use crate::commands::apply_history;
use crate::commands::apply_paused;
use crate::commands::clear_history;
use crate::commands::get_log_path;
use crate::commands::get_logs;
use crate::commands::pick_sync_folder;
use crate::commands::refresh_peer_status;
use crate::commands::remove_peer;
use crate::commands::set_history_filter_secrets;
use crate::commands::set_history_paused;
use crate::commands::set_history_retention_hours;
use crate::commands::set_offline_clipboard_recovery;
use crate::commands::set_paused;
use crate::commands::set_pending_filter_secrets;
use crate::commands::set_sync_folder;
use crate::commands::{clear_logs, copy_technical_text};
use crate::commands::{get_history, get_history_image};
use crate::commands::{get_status, get_sync_folder_health};
use crate::commands::{
    open_desktop_target, open_log_contents, open_log_file, open_project_site, open_sync_folder,
};
use crate::discovery::probe_all;
use crate::discovery::spawn_discovery;
use crate::discovery::spawn_network_watcher;
use crate::discovery::spawn_probe_loop;
use crate::logger::diag;
use crate::logger::fail_startup;
use crate::logger::install_panic_hook;
use crate::logger::lock_or_recover;
use crate::logger::FileLogger;
use crate::pairing::get_own_fingerprint;
use crate::pairing::request_pairing;
use crate::pairing::show_pairing_code;
use crate::pairing::spawn_pairing_listener;
use crate::pairing::{allow_pairing, cancel_pairing};
use crate::scanner::spawn_file_scanner;
use crate::state::AppState;
use crate::util::short_id;
use crate::watcher::spawn_sync_loop;
use macwinsync_core::crypto::PairingCode;
use macwinsync_core::device::default_device_name;
use macwinsync_core::discovery::advertise_addresses;
use macwinsync_core::filesync::{cleanup_stale_parts, FileEngine};
use macwinsync_core::history::{prune_expired, HistoryEntry};
use macwinsync_core::protocol::Envelope;
use macwinsync_core::store::Store;
use macwinsync_core::sync::SyncEngine;
use macwinsync_core::syncfolder::ensure_sync_folder_for;
use macwinsync_core::transport::{PAIRING_PORT, SYNC_PORT};
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager, State, WebviewWindowBuilder};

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
    // File-transfer task channel (Round 2, #36): one task per file,
    // worked by the sender worker on demand instead of one envelope
    // per chunk.
    let (file_task_tx, file_task_rx) =
        std::sync::mpsc::channel::<crate::sender::FileTransferRequest>();

    // Keep a logger handle for the run-error path below: the
    // state's copy moves into the Tauri builder.
    let startup_logger = file_logger.clone();
    // Conflict file names carry the local device name (Phase 2,
    // #4): `name (conflict, <device>, <time>).ext`.
    let mut file_engine = FileEngine::new(sync_folder.clone());
    file_engine.set_device_name(identity.name.clone());
    let state = Arc::new(AppState {
        input: input::Gate::default(),
        streamed: Default::default(),
        store: store.clone(),
        identity: identity.clone(),
        engine: Mutex::new(SyncEngine::new(&identity.id)),
        peers: Mutex::new(HashMap::new()),
        discovered_devices: Mutex::new(HashMap::new()),
        pairing_code: Mutex::new(PairingCode::generate()),
        pairing_open_until: Mutex::new(0),
        pairing_failures: Mutex::new(0),
        pairing_gate: Mutex::new(()),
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
        file_task_tx,
        files_awaiting_save: Mutex::new(std::collections::HashSet::new()),
        files_sent_total: AtomicU64::new(0),
        files_saved_total: AtomicU64::new(0),
        clipboard_wait_ms: Mutex::new(HashMap::new()),
        // Sync-folder generation (Round 2, #38): starts at 0, bumped
        // on every folder change.
        sync_root_gen: AtomicU64::new(0),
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
        wake_detector: Mutex::new(macwinsync_core::wake::WakeDetector::new(
            macwinsync_core::wake::WAKE_JUMP_THRESHOLD,
        )),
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
                // Round 2, #39: hold the lock across the save — the
                // watcher thread is not running yet at startup, but
                // the same rule applies everywhere a snapshot is saved.
                let saved = store.save_history(&snapshot);
                drop(history);
                if saved.is_ok() {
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
    // Restore the per-directory file-sync baseline (Round 2, #38):
    // delete confirmations, agreement history, and the resume index
    // for THIS sync folder. A baseline from another folder never
    // applies here; when no baseline exists yet, a legacy
    // `tombstones.json` is migrated into this folder's baseline.
    let root = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .root()
        .to_path_buf();
    let mut tombstone_count = 0usize;
    let mut resumed = 0usize;
    let mut skipped_resume = 0usize;
    let mut keep_parts: std::collections::HashSet<String> = std::collections::HashSet::new();
    match store.load_filesync_state(&root) {
        Ok(Some(saved)) => {
            match lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
                .restore(saved)
            {
                Some(report) => {
                    tombstone_count = report.tombstones;
                    resumed = report.resumed;
                    skipped_resume = report.skipped;
                    keep_parts = report.tmp_names;
                }
                None => {
                    state.push_log(
                        "warn",
                        "ignoring saved file-sync state: unsupported version or a different folder"
                            .to_string(),
                    );
                }
            }
        }
        Ok(None) => {
            // Legacy migration: the pre-#38 `tombstones.json` holds
            // deletes with no folder attached — they belong to the
            // folder this install last used, which is the current one
            // on a first run after the upgrade. Migrate them into
            // this folder's baseline and leave the legacy file in
            // place (a downgrade still reads it).
            if let Ok(tombs) = store.load_tombstones() {
                if !tombs.is_empty() {
                    tombstone_count = tombs.len();
                    lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
                        .set_tombstones(tombs);
                    let snap =
                        lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
                            .snapshot();
                    if store.save_filesync_state(&root, &snap).is_ok() {
                        state.push_log(
                            "info",
                            format!(
                                "migrated {tombstone_count} delete tombstone(s) from tombstones.json into this folder's file-sync baseline"
                            ),
                        );
                    }
                }
            }
        }
        Err(e) => {
            state.push_log(
                "warn",
                format!("could not load file-sync state: {e}; starting with an empty baseline"),
            );
        }
    }
    // Crash-residue cleanup (Phase 0, Issue #3): orphaned `.part`
    // files are unrenamed incoming transfers with no persistent
    // index, so they are safe to delete — but only here, at startup,
    // before any transfer thread runs. `.part` files named in the
    // restored resume index are checkpoints, not orphans (Round 2,
    // #38), and are kept. Tombstones are pruned only by the safe rule
    // in `prune_stale_tombstones` (file exists again under the sync
    // root); anything else is kept and only counted, never deleted on
    // a guess.
    let parts_removed = cleanup_stale_parts(&sync_folder, &keep_parts);
    let stale_tombstones = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .prune_stale_tombstones();
    if stale_tombstones > 0 {
        let snap =
            lock_or_recover(&state.file_engine, "file_engine", &state.file_logger).snapshot();
        let _ = store.save_filesync_state(&root, &snap);
    }
    state.push_log(
        "info",
        format!(
            "startup cleanup: restored {tombstone_count} delete tombstone(s), resumed {resumed} transfer(s) from checkpoint ({skipped_resume} skipped), removed {parts_removed} orphaned transfer file(s), pruned {stale_tombstones} stale tombstone(s)"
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
    spawn_sync_loop(state.clone(), file_rx, file_task_rx, sync_listener);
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
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updates::Pending::default())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            updates::check_update,
            updates::install_update,
            get_status,
            input::start_input,
            input::configure_sharing,
            handoff::drop_target,
            handoff::cancel_handoff,
            input::stop_input,
            set_paused,
            allow_pairing,
            cancel_pairing,
            show_pairing_code,
            request_pairing,
            get_own_fingerprint,
            set_sync_folder,
            pick_sync_folder,
            refresh_peer_status,
            get_logs,
            clear_logs,
            get_log_path,
            open_log_file,
            open_log_contents,
            open_sync_folder,
            get_sync_folder_health,
            open_project_site,
            copy_technical_text,
            remove_peer,
            get_history,
            get_history_image,
            clear_history,
            apply_history,
            set_history_paused,
            set_history_filter_secrets,
            set_history_retention_hours,
            set_offline_clipboard_recovery,
            set_pending_filter_secrets,
            set_auto_start
        ])
        .setup(move |app| {
            #[cfg(any(windows, target_os = "macos"))]
            input::startup(app.state::<Arc<AppState>>().inner().clone());
            let _ = input::APP.set(app.handle().clone());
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
                    .inner_size(900.0, 620.0)
                    .min_inner_size(600.0, 500.0)
                    .build()?;

            handoff::bind(&_window);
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
            let stop_input_item = MenuItem::with_id(
                app,
                "stop_input",
                "Stop mouse and keyboard sharing",
                true,
                None::<&str>,
            )?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit MacWinSync", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &show_item,
                    &pause_item,
                    &stop_input_item,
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
                // Restore minimized WebView2 windows before trying to focus them.
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.unminimize();
                    let _ = w.show();
                    let _ = w.set_focus();
                    if event.id.as_ref() == "code" {
                        let _ = w.emit("macwinsync:pairing-code", ());
                    }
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
                    let _ = w.emit("macwinsync:pairing-code", ());
                }
            }
            "folder" => {
                let state: State<'_, Arc<AppState>> = app.state();
                let path =
                    lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger).clone();
                if let Err(error) = open_desktop_target(path.as_os_str()) {
                    state.push_log("warn", format!("could not open sync folder: {error}"));
                }
            }
            "stop_input" => input::stop_input(app.clone()),
            "quit" => {
                let state: State<'_, Arc<AppState>> = app.state();
                state.input.stop(None);
                app.exit(0);
            }
            _ => {}
        })
        .run(tauri::generate_context!());
    // Startup failure (Phase 0, Issue #3): the old `.expect(...)`
    // panicked with no explanation a GUI user could see.
    if let Err(e) = run_result {
        fail_startup(&startup_logger, &format!("MacWinSync failed to start: {e}"));
    }
}
