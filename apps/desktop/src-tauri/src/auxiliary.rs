//! Dedicated, single-purpose TLS streams. The remote must echo the exact
//! capability before any input or clipboard payload is sent.
use crate::state::AppState;
use macwinsync_core::{
    protocol::{Envelope, MessageType},
    transport::{self, TlsClientStream},
};
use std::{io, sync::Arc, time::Duration};
pub(crate) fn open(
    state: &AppState,
    id: &str,
    fp: &str,
    caps: u32,
    valid: impl Fn() -> bool,
) -> Result<TlsClientStream, String> {
    let pem = state.store.load_peer_cert(id).ok_or("offline")?;
    let config =
        transport::build_client_config(&state.identity, &[&pem]).map_err(|e| e.to_string())?;
    let mut addrs = crate::logger::lock_or_recover(&state.peers, "peers", &state.file_logger)
        .get(id)
        .cloned()
        .unwrap_or_default();
    for addr in state.store.peer_addrs(id) {
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    let cfg = Arc::new(config);
    for addr in addrs.iter().take(6) {
        if !valid() {
            break;
        }
        if let Ok(mut stream) =
            transport::connect_tls_timeout(addr, cfg.clone(), Duration::from_secs(1))
        {
            if handshake(&mut stream, &state.identity.id, id, fp, caps).is_ok() {
                return Ok(stream);
            }
            if caps == crate::input::REQUEST {
                break;
            }
        }
    }
    Err("not_ready".into())
}

pub(crate) fn handshake(
    stream: &mut TlsClientStream,
    local: &str,
    id: &str,
    fp: &str,
    caps: u32,
) -> io::Result<()> {
    let socket = stream.get_ref();
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(Duration::from_secs(
        if caps == crate::input::REQUEST { 60 } else { 2 },
    )))?;
    socket.set_write_timeout(Some(Duration::from_secs(1)))?;
    transport::send_envelope(
        stream,
        &Envelope::hello_caps(local, 0, macwinsync_core::now_ms(), caps),
    )
    .map_err(io::Error::other)?;
    let reply = transport::recv_envelope(stream)
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    if reply.msg_type != MessageType::Hello
        || reply.caps() != caps
        || reply.origin != id
        || transport::peer_fingerprint(stream.conn.peer_certificates()).as_deref() != Some(fp)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
