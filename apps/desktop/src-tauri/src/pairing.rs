//! Pairing: the tray/status-window commands that open the 60 s
//! pairing window and the TLS pairing listener that accepts a new
//! peer inside it.

use crate::consts::MAX_PAIRING_FAILURES;
use crate::consts::MAX_SYNC_CONNECTIONS;
use crate::dial::remember_peer_addr;
use crate::logger::lock_or_recover;
use crate::state::AppState;
use crate::util::short_id;
use macwinsync_core::crypto::PairingCode;
use macwinsync_core::transport::{
    accept_tls, build_tofu_server_config, handle_pair_request, peer_fingerprint,
    pin_peer_from_response, send_pair_request_tls, PairingRequest, PairingResponse, PAIRING_PORT,
    SYNC_PORT,
};
use serde::Serialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Manager, State};

/// Open the 60 s pairing window and rotate the code (finding 4: the code
/// is fresh for every window, so a code seen once cannot be reused later).
#[tauri::command]
pub(crate) fn allow_pairing(state: State<'_, Arc<AppState>>) -> String {
    let _gate = lock_or_recover(&state.pairing_gate, "pairing_gate", &state.file_logger);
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

/// Close the user-opened window under the same gate as code consumption.
#[tauri::command]
pub(crate) fn cancel_pairing(state: State<'_, Arc<AppState>>) {
    let _gate = lock_or_recover(&state.pairing_gate, "pairing_gate", &state.file_logger);
    *lock_or_recover(
        &state.pairing_open_until,
        "pairing_open_until",
        &state.file_logger,
    ) = 0;
}

/// The current pairing code, or "" when no pairing window is open
/// (NEW-5: never display a dead code as if it were valid).
#[tauri::command]
pub(crate) fn show_pairing_code(state: State<'_, Arc<AppState>>) -> String {
    let _gate = lock_or_recover(&state.pairing_gate, "pairing_gate", &state.file_logger);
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

/// This device's own certificate fingerprint (Round 2, #35): the
/// status window shows it next to the pairing code, so the *other*
/// device can compare it with the fingerprint its pairing attempt
/// reports. The fingerprint is public by design — it is already
/// advertised in the mDNS TXT record — so displaying it leaks
/// nothing new.
#[tauri::command]
pub(crate) fn get_own_fingerprint(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    state.identity.fingerprint().map_err(|e| e.to_string())
}

/// What a pairing attempt reports back (Round 2, #35): whether the
/// peer accepted, the peer's certificate fingerprint authenticated
/// by the TLS handshake, and the peer's rejection reason when it
/// refused (e.g. a fingerprint change). The user compares the
/// fingerprint with the one shown on the target device's screen
/// before trusting the pairing — TOFU with a human check.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PairingResult {
    accepted: bool,
    fingerprint: String,
    reason: Option<String>,
}

/// Initiate pairing with a peer: send the code shown on the peer's
/// status window to its pairing port over TOFU-TLS (finding 5). On
/// accept, the peer is pinned using the fingerprint and certificate
/// authenticated by the TLS handshake.
#[tauri::command]
pub(crate) async fn request_pairing(
    app: AppHandle,
    ip: String,
    code: String,
) -> Result<PairingResult, String> {
    let state = app.state::<Arc<AppState>>().inner().clone();
    tauri::async_runtime::spawn_blocking(move || pair_with(&state, ip, code))
        .await
        .map_err(|error| error.to_string())?
}

fn pair_with(state: &Arc<AppState>, ip: String, code: String) -> Result<PairingResult, String> {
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
        state.push_log(
            "warn",
            format!(
                "pairing rejected by {ip}{}",
                resp.reason
                    .as_ref()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ),
        );
        return Ok(PairingResult {
            accepted: false,
            fingerprint,
            reason: resp.reason,
        });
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
    remember_peer_addr(state, &resp.device_id, &sync_addr);
    state.push_log(
        "info",
        format!("paired with {} ({})", resp.name, short_id(&resp.device_id)),
    );
    Ok(PairingResult {
        accepted: true,
        fingerprint,
        reason: None,
    })
}

/// Pairing listener: TOFU-TLS on PAIRING_PORT (finding 5 — the code
/// never travels in plaintext). A request is accepted only while the
/// user-opened 60 s window is active AND the code matches. Failed
/// attempts are rate-limited (finding 4); the code is rotated after a
/// successful pairing so it cannot be reused.
///
/// The listener is bound in main() by the single-instance guard (C7)
/// and passed in here — this function never binds its own port.
pub(crate) fn spawn_pairing_listener(state: Arc<AppState>, listener: TcpListener) {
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
    // Round 2, #35: the accept decision and its consumption are one
    // atomic step under `pairing_gate` — the code/window check, the
    // pinning, and the code rotation/close. Without the gate, two
    // simultaneous requests with the same code could both pass the
    // check before either consumed it, and the window would
    // authorise two pairings. The gate is dropped before the reply
    // is written: a peer that never reads must not wedge the window
    // for everyone else.
    let resp = {
        let _gate = lock_or_recover(&state.pairing_gate, "pairing_gate", &state.file_logger);
        let accept = {
            let code_ok = req.code
                == lock_or_recover(&state.pairing_code, "pairing_code", &state.file_logger)
                    .as_str();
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
        match handle_pair_request(
            &state.store,
            &state.identity,
            &req,
            peer_fp.as_deref().unwrap_or(""),
            &peer_der,
            accept,
        ) {
            Ok(r) => {
                if accept {
                    // Rotate the code after a successful pairing
                    // (finding 4) and close the window.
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
                    // v0.3.2: a successful pairing used to leave no
                    // log line at all, so a completed pairing was
                    // indistinguishable from "nothing ever connected".
                    state.push_log(
                        "info",
                        format!("paired with {} ({})", req.name, req.device_id),
                    );
                }
                r
            }
            Err(e) => {
                state.push_log("warn", format!("pairing request failed: {e}"));
                // Reply with an explicit rejection carrying the
                // reason, instead of closing the connection bare:
                // the initiator then reports "rejected" with the
                // cause (e.g. a fingerprint change) instead of a
                // bare connection error.
                PairingResponse {
                    accepted: false,
                    device_id: state.identity.id.clone(),
                    name: state.identity.name.clone(),
                    reason: Some(e.to_string()),
                }
            }
        }
    };
    let _ = stream.write_all((serde_json::to_string(&resp).unwrap() + "\n").as_bytes());
    let _ = stream.flush();
}
