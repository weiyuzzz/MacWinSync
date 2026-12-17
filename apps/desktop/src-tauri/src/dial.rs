//! Outbound dialling: try a peer's addresses in turn, say Hello,
//! and register the connection (Issue #12). Each dial runs on its
//! own thread and reports back to the sender worker over the dial
//! channel; the worker never blocks on a dial.

use crate::consts::CONNECT_TIMEOUT;
use crate::consts::MAX_SYNC_CONNECTIONS;
use crate::consts::READ_POLL_TIMEOUT;
use crate::consts::WRITE_TIMEOUT;
use crate::reader::spawn_conn_reader;
use crate::state::AppState;
use crate::state::SharedConn;
use crate::util::short_id;
use macwinsync_core::protocol::{Envelope, CAP_CLIPBOARD_IMAGE, CAP_FILE_SYNC, CAP_HEARTBEAT_ACK};
use macwinsync_core::transport::{build_client_config, connect_tls_timeout, send_envelope};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// Result of one outbound dial attempt (Issue #12). The dialer
/// thread reports this back to the sender worker over the dial
/// channel; the worker never blocks on a dial.
pub(crate) enum DialOutcome {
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
pub(crate) fn connect_and_register(
    state: &Arc<AppState>,
    peer_id: &str,
    addrs: &[SocketAddr],
) -> DialOutcome {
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
        CAP_FILE_SYNC
            | CAP_CLIPBOARD_IMAGE
            | CAP_HEARTBEAT_ACK
            | macwinsync_core::protocol::CAP_HANDOFF,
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

#[cfg(test)]
mod tests {
    use super::*;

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
