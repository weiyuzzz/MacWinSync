//! Peer discovery and liveness: mDNS advertisement and browsing,
//! the reachability probe loop, and wake / network-change recovery
//! (Phase 1, #1/#2).

use crate::consts::RECONNECTING_WINDOW_MS;
use crate::dial::connect_to_peer;
use crate::dial::remember_peer_addr;
use crate::logger::lock_or_recover;
use crate::state::AppState;
use macwinsync_core::device::DeviceIdentity;
use macwinsync_core::discovery::{
    addresses_changed, advertise_addresses, Discovery, DiscoveryEvent,
};
use macwinsync_core::protocol::Envelope;
use macwinsync_core::transport::{build_client_config, send_envelope, SYNC_PORT};
use macwinsync_core::wake::{WakeDetector, WAKE_JUMP_THRESHOLD};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// Probe every paired peer once: TLS-connect + hello, then close.
/// A peer with a live connection already counts as reachable.
/// Records (reachable, checked_at_ms) per peer in `peer_probe`.
pub(crate) fn probe_all(state: &Arc<AppState>) {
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
pub(crate) fn spawn_probe_loop(state: Arc<AppState>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(30));
        probe_all(&state);
    });
}

pub(crate) fn spawn_discovery(state: Arc<AppState>, identity: DeviceIdentity) {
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
                lock_or_recover(&state.peers, "peers", &state.file_logger)
                    .insert(peer.id.clone(), addrs);
                lock_or_recover(
                    &state.discovered_devices,
                    "discovered devices",
                    &state.file_logger,
                )
                .insert(peer.id.clone(), peer);
            }
            DiscoveryEvent::Removed(peer_id) => {
                lock_or_recover(&state.peers, "peers", &state.file_logger).remove(&peer_id);
                lock_or_recover(
                    &state.discovered_devices,
                    "discovered devices",
                    &state.file_logger,
                )
                .remove(&peer_id);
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
pub(crate) fn handle_wake(state: &Arc<AppState>, slept: std::time::Duration) {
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
pub(crate) fn spawn_network_watcher(state: Arc<AppState>) {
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
