//! Encrypted transport (TLS 1.3, mutual TLS) + pairing handshake.
//!
//! Trust model (see DESIGN.md):
//! - Every device has a self-signed cert. Its SHA-256 fingerprint is its
//!   identity.
//! - Pairing runs over TLS with trust-on-first-use verifiers (finding 5):
//!   the 6-digit code travels inside the encrypted channel, never in
//!   plaintext. The receiver accepts only if the code matches its own
//!   displayed code AND the user opened the 60 s pairing window. On
//!   accept, both sides pin each other's certificate fingerprint (taken
//!   from the TLS peer certificate, not from the JSON payload).
//! - The sync channel is TLS with the pinned certs as trust anchors
//!   (standard rustls/webpki verification, no custom verifier). A peer
//!   whose cert is not pinned cannot connect at all.

use crate::crypto::PairingCode;
use crate::device::CERT_DNS_NAME;
use crate::device::{fingerprint_of_der, pem_to_der, private_key_from_pem};
use crate::protocol::{decode, encode, Envelope};
use crate::store::{PairedDevice, Store};
use crate::{err, Error, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// Default ports (IANA-unassigned, in the LocalSend neighbourhood).
pub const SYNC_PORT: u16 = 53318;
pub const PAIRING_PORT: u16 = 53319;

/// TCP keepalive for sync sockets (Phase 1, Issue #7): start probing
/// after 10 s idle, one probe every 5 s, drop the socket after 3
/// unanswered probes. Together that bounds half-open detection to
/// ~25 s (10 + 3×5), well under the 60 s app-layer read timeout that
/// used to be the only defence. This is the kernel layer under the
/// app-layer heartbeat ACK: keepalive notices a peer whose machine
/// died or whose NAT mapping expired even when our Ping writes
/// would still land in the local TCP send buffer. std's
/// `TcpStream::set_keepalive` only takes a bool, so the values come
/// from socket2 (`with_retries` needs the `all` feature, which is
/// an empty flag — it adds no dependencies and works on Linux,
/// macOS and Windows alike).
pub const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
pub const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
pub const TCP_KEEPALIVE_RETRIES: u32 = 3;

/// Enable TCP keepalive on a connected stream with the values
/// above. Returns the OS error so tests can assert on it; the
/// connect/accept paths use `enable_keepalive` instead, which logs
/// and continues — a socket that refuses keepalive is still usable.
pub fn set_tcp_keepalive(stream: &TcpStream) -> std::io::Result<()> {
    use socket2::{SockRef, TcpKeepalive};
    let params = TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_IDLE)
        .with_interval(TCP_KEEPALIVE_INTERVAL)
        .with_retries(TCP_KEEPALIVE_RETRIES);
    SockRef::from(stream).set_tcp_keepalive(&params)
}

/// Enable keepalive on a just-connected socket; a failure is logged
/// (via `diag`, never panicking) and the connection proceeds — the
/// app-layer heartbeat still watches the peer.
fn enable_keepalive(stream: &TcpStream) {
    if let Err(e) = set_tcp_keepalive(stream) {
        crate::diag(format!("MacWinSync: TCP keepalive failed: {e}"));
    }
}

/// TLS versions offered on every config in this module (Issue
/// #17): TLS 1.3 only. The `tls12` rustls feature is off, so a peer
/// that offers only TLS 1.2 cannot complete a handshake with this
/// build at all — the rejection surfaces as a `ProtocolVersion`
/// alert, which the dialer logs with a TLS 1.3 hint (see
/// `connect_to_peer` / `connect_and_register` in the desktop app).
/// No released MacWinSync build speaks TLS 1.2 only (v0.4.2 already
/// negotiates TLS 1.3), so this only breaks interop with a peer
/// that was built TLS-1.2-only.
pub const TLS_VERSIONS: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// Deterministic dial tie-break (Issue #12): when two peers discover
/// each other at the same moment, exactly one of them dials — the one
/// with the larger device id. Device ids are UUID strings, so a plain
/// lexicographic comparison is deterministic on both sides with no
/// clock or randomness involved. The smaller peer only listens.
/// Equal ids (a duplicated identity) never dial: the same device
/// must not connect to itself.
pub fn is_designated_dialer(local_id: &str, peer_id: &str) -> bool {
    local_id > peer_id
}

// ---------------------------------------------------------------------------
// TOFU verifiers (pairing only): accept any parseable certificate, but
// still verify its handshake signature with webpki, so the peer must hold
// the corresponding private key. Trust is established by the pairing code
// + explicit accept, and afterwards by pinning the fingerprint.
// ---------------------------------------------------------------------------

fn verify_peer_signature(
    cert: &CertificateDer<'_>,
    message: &[u8],
    dss: &DigitallySignedStruct,
) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    let alg: &dyn rustls::pki_types::SignatureVerificationAlgorithm = match dss.scheme {
        SignatureScheme::ECDSA_NISTP256_SHA256 => webpki::ring::ECDSA_P256_SHA256,
        SignatureScheme::ECDSA_NISTP384_SHA384 => webpki::ring::ECDSA_P384_SHA384,
        SignatureScheme::ED25519 => webpki::ring::ED25519,
        // RSA peers are not supported by TOFU pairing in v0.1: all
        // MacWinSync identities are ECDSA P-256 (see device.rs).
        _ => {
            return Err(rustls::Error::General(
                "unsupported signature scheme".into(),
            ))
        }
    };
    let end_entity = webpki::EndEntityCert::try_from(cert)
        .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
    end_entity
        .verify_signature(alg, message, dss.signature())
        .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature))?;
    Ok(HandshakeSignatureValid::assertion())
}

const TOFU_SCHEMES: &[SignatureScheme] = &[
    SignatureScheme::ECDSA_NISTP256_SHA256,
    SignatureScheme::ECDSA_NISTP384_SHA384,
    SignatureScheme::ED25519,
];

#[derive(Debug)]
struct AcceptAnyServerVerifier;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        // Parseable cert required; trust is decided by the pairing code.
        webpki::EndEntityCert::try_from(end_entity).map_err(|_| {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        })?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_peer_signature(cert, message, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_peer_signature(cert, message, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        TOFU_SCHEMES.to_vec()
    }
}

#[derive(Debug)]
struct AcceptAnyClientVerifier;

impl ClientCertVerifier for AcceptAnyClientVerifier {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        webpki::EndEntityCert::try_from(end_entity).map_err(|_| {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        })?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_peer_signature(cert, message, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_peer_signature(cert, message, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        TOFU_SCHEMES.to_vec()
    }
}

/// TOFU server config for the pairing port: any parseable client cert.
pub fn build_tofu_server_config(
    identity: &crate::device::DeviceIdentity,
) -> Result<rustls::ServerConfig> {
    let cfg = rustls::ServerConfig::builder_with_protocol_versions(TLS_VERSIONS)
        .with_client_cert_verifier(Arc::new(AcceptAnyClientVerifier))
        .with_single_cert(
            vec![cert_der(&identity.cert_pem)?],
            private_key_from_pem(&identity.key_pem)?,
        )
        .map_err(|e| err(format!("TOFU server config failed: {e}")))?;
    Ok(cfg)
}

/// TOFU client config for pairing: any parseable server cert.
pub fn build_tofu_client_config(
    identity: &crate::device::DeviceIdentity,
) -> Result<rustls::ClientConfig> {
    let cfg = rustls::ClientConfig::builder_with_protocol_versions(TLS_VERSIONS)
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerVerifier))
        .with_client_auth_cert(
            vec![cert_der(&identity.cert_pem)?],
            private_key_from_pem(&identity.key_pem)?,
        )
        .map_err(|e| err(format!("TOFU client config failed: {e}")))?;
    Ok(cfg)
}

// ---------------------------------------------------------------------------
// TLS config from pinned certificates (sync channel)
// ---------------------------------------------------------------------------

fn root_store_from_pems(pems: &[&str]) -> Result<rustls::RootCertStore> {
    let mut store = rustls::RootCertStore::empty();
    for pem in pems {
        // Finding 10: one corrupt PEM must not kill the trust store for
        // every other peer — skip it with a loud warning.
        match pem_to_der(pem) {
            Ok(der) => {
                if let Err(e) = store.add(CertificateDer::from(der)) {
                    crate::diag(format!("MacWinSync: trust store add failed: {e}"));
                }
            }
            Err(e) => crate::diag(format!("MacWinSync: skipping unparseable peer cert: {e}")),
        }
    }
    Ok(store)
}

fn cert_der(pem: &str) -> Result<CertificateDer<'static>> {
    Ok(CertificateDer::from(pem_to_der(pem)?))
}

/// Server config used only to validate that a stored cert and key match
/// (fails on mismatch). No client auth is required for this check.
pub fn build_validation_server_config(
    identity: &crate::device::DeviceIdentity,
) -> Result<rustls::ServerConfig> {
    let cfg = rustls::ServerConfig::builder_with_protocol_versions(TLS_VERSIONS)
        .with_no_client_auth()
        .with_single_cert(
            vec![cert_der(&identity.cert_pem)?],
            private_key_from_pem(&identity.key_pem)?,
        )
        .map_err(|e| err(format!("validation server config failed: {e}")))?;
    Ok(cfg)
}

/// Server config: requires a client cert whose cert is in `pinned_pems`.
pub fn build_server_config(
    identity: &crate::device::DeviceIdentity,
    pinned_pems: &[&str],
) -> Result<rustls::ServerConfig> {
    let store = root_store_from_pems(pinned_pems)?;
    let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(store))
        .build()
        .map_err(|e| err(format!("client verifier build failed: {e}")))?;
    let cfg = rustls::ServerConfig::builder_with_protocol_versions(TLS_VERSIONS)
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![cert_der(&identity.cert_pem)?],
            private_key_from_pem(&identity.key_pem)?,
        )
        .map_err(|e| err(format!("server config failed: {e}")))?;
    Ok(cfg)
}

/// Client config: trusts only certs in `pinned_pems`, presents our cert.
pub fn build_client_config(
    identity: &crate::device::DeviceIdentity,
    pinned_pems: &[&str],
) -> Result<rustls::ClientConfig> {
    let store = root_store_from_pems(pinned_pems)?;
    let cfg = rustls::ClientConfig::builder_with_protocol_versions(TLS_VERSIONS)
        .with_root_certificates(store)
        .with_client_auth_cert(
            vec![cert_der(&identity.cert_pem)?],
            private_key_from_pem(&identity.key_pem)?,
        )
        .map_err(|e| err(format!("client config failed: {e}")))?;
    Ok(cfg)
}

// ---------------------------------------------------------------------------
// Framed envelopes over a TLS stream
// ---------------------------------------------------------------------------

pub type TlsServerStream = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;
pub type TlsClientStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

pub fn accept_tls(
    listener: &TcpListener,
    config: Arc<rustls::ServerConfig>,
) -> Result<TlsServerStream> {
    let (stream, _addr) = listener.accept()?;
    // Keepalive on the inbound side too (Phase 1, Issue #7): a peer
    // that dies without FIN must not hold this socket open silently.
    enable_keepalive(&stream);
    let conn = rustls::ServerConnection::new(config)
        .map_err(|e| err(format!("TLS server connection failed: {e}")))?;
    Ok(rustls::StreamOwned::new(conn, stream))
}

pub fn connect_tls(
    addr: &std::net::SocketAddr,
    config: Arc<rustls::ClientConfig>,
) -> Result<TlsClientStream> {
    connect_tls_timeout(addr, config, Duration::from_secs(10))
}

/// TLS connect with an explicit timeout (finding 3): plain
/// `TcpStream::connect` can block for the OS TCP timeout.
pub fn connect_tls_timeout(
    addr: &std::net::SocketAddr,
    config: Arc<rustls::ClientConfig>,
    timeout: Duration,
) -> Result<TlsClientStream> {
    let stream = TcpStream::connect_timeout(addr, timeout)?;
    // Keepalive right after connect (Phase 1, Issue #7), before the
    // TLS handshake: a half-open peer is the kernel's problem to
    // notice, not the 60 s read timeout's.
    enable_keepalive(&stream);
    let server_name = ServerName::try_from(CERT_DNS_NAME)
        .map_err(|e| err(format!("invalid server name: {e}")))?;
    let conn = rustls::ClientConnection::new(config, server_name)
        .map_err(|e| err(format!("TLS client connection failed: {e}")))?;
    Ok(rustls::StreamOwned::new(conn, stream))
}

/// Fingerprint of the peer certificate presented in the TLS handshake, if
/// any. Used to bind the app-layer origin to the authenticated peer
/// (finding 11).
pub fn peer_fingerprint(certs: Option<&[CertificateDer<'_>]>) -> Option<String> {
    certs
        .and_then(|c| c.first())
        .map(|der| fingerprint_of_der(der.as_ref()))
}

pub fn send_envelope<S: Read + Write>(stream: &mut S, env: &Envelope) -> Result<()> {
    let frame = encode(env)?;
    stream.write_all(&frame)?;
    stream.flush()?;
    Ok(())
}

/// Wait for the authenticated peer to consume our probe before closing.
/// A successful write alone can race TLS session tickets and reset the
/// connection before the server has read the Hello on Windows.
pub fn probe_round_trip(
    stream: &mut TlsClientStream,
    local_id: &str,
    peer_id: &str,
    fingerprint: &str,
) -> Result<()> {
    let hello = Envelope::hello_caps(
        local_id,
        0,
        crate::now_ms(),
        crate::protocol::CAP_PROBE_ONLY,
    );
    send_envelope(stream, &hello)?;
    let reply = recv_envelope(stream)?.ok_or_else(|| err("probe closed before reply"))?;
    // Older desktop releases reply with their regular capabilities.
    if reply.msg_type != crate::protocol::MessageType::Hello
        || reply.origin != peer_id
        || peer_fingerprint(stream.conn.peer_certificates()).as_deref() != Some(fingerprint)
    {
        return Err(err("unexpected probe response or peer identity"));
    }
    Ok(())
}

/// Read one envelope, blocking. Returns None on clean EOF.
///
/// A frame whose JSON does not decode (e.g. a file-sync frame sent to
/// an old build, or a garbled frame) is skipped with a warning and the
/// next frame is read instead — the bad frame was fully consumed, so
/// the stream stays in sync. After MAX_SKIPPED_FRAMES consecutive
/// skipped frames the reader gives up, so a peer spamming garbage
/// cannot spin it forever. Oversize frames and unsupported versions
/// are still hard errors.
pub fn recv_envelope<S: Read + Write>(stream: &mut S) -> Result<Option<Envelope>> {
    use crate::protocol::{DecodeError, MAX_SKIPPED_FRAMES};
    let mut skipped = 0usize;
    loop {
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > crate::protocol::MAX_FRAME_BYTES {
            return Err(Error(format!("frame too large: {len}")));
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf)?;
        let mut full = len_buf.to_vec();
        full.extend_from_slice(&buf);
        match decode(&full) {
            Ok(Some((env, _))) => return Ok(Some(env)),
            Ok(None) => return Err(err("incomplete frame from peer")),
            Err(DecodeError::InvalidJson(msg)) => {
                crate::diag(format!("MacWinSync: skipping undecodable frame: {msg}"));
                skipped += 1;
                if skipped > MAX_SKIPPED_FRAMES {
                    return Err(err(format!(
                        "too many undecodable frames ({skipped} consecutive)"
                    )));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// How long one frame may take from its first byte to completion
/// (Round 2, #37): a frame that cannot complete inside this window
/// is a wedged peer, not a slow one — the connection is dropped and
/// the partial bytes discarded. 60 s matches SYNC_READ_TIMEOUT (the
/// desktop's idle timeout on a sync connection) and is far above
/// what a 64 KiB chunk frame needs even on the slowest link the
/// adaptive write timeout still serves (~30 s per frame).
pub const FRAME_RECV_TIMEOUT: Duration = Duration::from_secs(60);

/// Outcome of one buffered receive poll (Round 2, #37). The four
/// cases are deliberately distinct: idle polling, a frame still
/// arriving, and a closed connection are all normal, while a frame
/// that never completes (`Err`, whole-frame timeout) and a protocol
/// violation (`Err`) are fatal to the connection.
///
/// The `Envelope` variant makes this enum 240 bytes; boxing it
/// would buy nothing — the caller needs the envelope by value
/// anyway (the old `recv_envelope` returned `Option<Envelope>` by
/// value too), and one return per poll is not a hot path.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum RecvStatus {
    /// A complete envelope was decoded.
    Envelope(Envelope),
    /// Nothing arrived before the read timeout and no partial frame
    /// is buffered: pure idle polling — the caller should yield and
    /// retry.
    Idle,
    /// Some bytes arrived but the frame is not complete yet; the
    /// partial bytes are retained in the receiver, so the next poll
    /// resumes the same frame instead of losing the boundary.
    Incomplete,
    /// Clean EOF with nothing buffered: the peer closed the
    /// connection.
    Closed,
}

/// Incremental frame receiver (Round 2, #37): one per connection,
/// held by the reader thread. It owns the partially-read bytes of
/// the frame in progress, so a read timeout mid-frame no longer
/// discards them — the next poll continues the same frame and the
/// stream never loses its boundary.
///
/// The old `recv_envelope` read the length prefix and the body with
/// `read_exact`, whose local buffers vanished on a timeout error:
/// after a timeout the next call started a fresh frame at the wrong
/// offset, and a frame that arrived in segments could be misread as
/// garbage (or silently dropped) instead of restored.
#[derive(Debug, Default)]
pub struct FrameReceiver {
    /// Bytes of the frame in progress (header + partial body).
    buf: Vec<u8>,
    /// When the first byte of the current frame arrived; None while
    /// no frame is in progress. Bounds the whole-frame wait (see
    /// `frame_timed_out`).
    frame_started: Option<std::time::Instant>,
}

impl FrameReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes held for an incomplete frame (0 when idle).
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len()
    }

    /// True when a partial frame is held.
    pub fn has_partial_frame(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Length of the frame being buffered, once its 4-byte header
    /// arrived; None while the header is still incomplete.
    fn frame_len(&self) -> Option<usize> {
        if self.buf.len() < 4 {
            return None;
        }
        Some(u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize)
    }

    /// Drop the partial frame (protocol error, whole-frame timeout,
    /// or EOF mid-frame): the connection is being dropped anyway, so
    /// the bytes must not survive into a later connection.
    fn discard(&mut self) {
        self.buf.clear();
        self.frame_started = None;
    }

    /// Drop `consumed` leading bytes after a frame was decoded or
    /// skipped. When bytes of the next frame remain, its whole-frame
    /// clock restarts now: those bytes arrived with this read, so
    /// their age is measured from here, not from the previous
    /// frame's first byte.
    fn drain(&mut self, consumed: usize) {
        self.buf.drain(..consumed);
        self.frame_started = if self.buf.is_empty() {
            None
        } else {
            Some(std::time::Instant::now())
        };
    }
}

/// Pure predicate behind the whole-frame timeout (#37): a frame is
/// timed out once `FRAME_RECV_TIMEOUT` passed since its first byte.
/// Split out so tests can use fake instants instead of waiting 60 s.
fn frame_timed_out(started: std::time::Instant, now: std::time::Instant) -> bool {
    now.duration_since(started) >= FRAME_RECV_TIMEOUT
}

/// Read one envelope through a `FrameReceiver`, polling once. The
/// receiver keeps any partial frame across calls, so a frame that
/// arrives in segments — or that is interrupted by a read timeout —
/// is restored instead of lost. Returns `Idle` when nothing arrived
/// and nothing is buffered, `Incomplete` when bytes arrived but the
/// frame is not whole yet, and `Closed` on clean EOF. Errors are
/// fatal to the connection: oversize frames, unsupported versions,
/// too many undecodable frames, EOF mid-frame, and a frame that
/// makes no progress inside `FRAME_RECV_TIMEOUT` (whole-frame
/// timeout — the partial bytes are discarded with the error).
///
/// A bad-JSON frame is skipped exactly like `recv_envelope` does
/// (up to `MAX_SKIPPED_FRAMES` consecutive), and a frame already
/// fully buffered is decoded without touching the socket — so a
/// second frame that arrived with the first is returned on the next
/// poll. `Interrupted` reads are retried inside the call; a
/// `WouldBlock`/`TimedOut` read ends the poll as `Idle` or
/// `Incomplete`.
pub fn recv_envelope_buffered<S: Read + Write>(
    stream: &mut S,
    rx: &mut FrameReceiver,
) -> Result<RecvStatus> {
    use crate::protocol::{DecodeError, MAX_SKIPPED_FRAMES};
    let mut skipped = 0usize;
    loop {
        // A complete frame already buffered decodes without touching
        // the socket — this is how a second frame that arrived with
        // the first is returned on the next poll.
        if let Some(len) = rx.frame_len() {
            if len > crate::protocol::MAX_FRAME_BYTES {
                rx.discard();
                return Err(Error(format!("frame too large: {len}")));
            }
            if rx.buf.len() >= 4 + len {
                match decode(&rx.buf[..4 + len]) {
                    Ok(Some((env, consumed))) => {
                        debug_assert_eq!(consumed, 4 + len);
                        rx.drain(consumed);
                        return Ok(RecvStatus::Envelope(env));
                    }
                    // Unreachable: `decode` returns None only for a
                    // short buffer, and the frame is whole here.
                    // Fall through to read more rather than spin.
                    Ok(None) => {}
                    Err(DecodeError::InvalidJson(msg)) => {
                        crate::diag(format!("MacWinSync: skipping undecodable frame: {msg}"));
                        rx.drain(4 + len);
                        skipped += 1;
                        if skipped > MAX_SKIPPED_FRAMES {
                            rx.discard();
                            return Err(err(format!(
                                "too many undecodable frames ({skipped} consecutive)"
                            )));
                        }
                        continue;
                    }
                    Err(e) => {
                        rx.discard();
                        return Err(e.into());
                    }
                }
            }
        }
        // Need more bytes. The read asks for a full chunk, not just
        // the bytes this frame still lacks: a peer usually sends
        // frames back to back, and the extra bytes of the next frame
        // stay buffered for the next poll instead of costing another
        // syscall — and, with the 50 ms poll timeout, a read returns
        // as soon as any data arrives, so asking for more never
        // waits longer.
        let mut chunk = [0u8; 8192];
        match stream.read(&mut chunk) {
            Ok(0) => {
                if rx.buf.is_empty() {
                    return Ok(RecvStatus::Closed);
                }
                let held = rx.buf.len();
                rx.discard();
                return Err(err(format!(
                    "connection closed mid-frame ({held} bytes buffered)"
                )));
            }
            Ok(m) => {
                if rx.frame_started.is_none() {
                    rx.frame_started = Some(std::time::Instant::now());
                }
                rx.buf.extend_from_slice(&chunk[..m]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if rx.buf.is_empty() {
                    return Ok(RecvStatus::Idle);
                }
                if rx
                    .frame_started
                    .is_some_and(|started| frame_timed_out(started, std::time::Instant::now()))
                {
                    let held = rx.buf.len();
                    rx.discard();
                    return Err(err(format!(
                        "frame receive timed out ({} bytes buffered, no complete frame in {}s)",
                        held,
                        FRAME_RECV_TIMEOUT.as_secs()
                    )));
                }
                return Ok(RecvStatus::Incomplete);
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// True when a transport error is just a socket read timeout (no data
/// yet), not a real failure. `Error` erases `io::ErrorKind`, so this
/// matches the `(os error N)` suffix: EAGAIN is 11 on Linux, 35 on
/// macOS, WSAEWOULDBLOCK 10035 on Windows; a read that hits
/// `SO_RCVTIMEO` reports ETIMEDOUT — 110 on Linux, 60 on macOS and
/// WSAETIMEDOUT 10060 on Windows. Reader threads poll with a short
/// read timeout and must not drop the connection on idle.
///
/// The code is parsed and compared exactly. A substring match on
/// "os error 11" would also swallow "os error 110" and "os error 111"
/// (ECONNREFUSED), and a plain "timed out" match misses Windows
/// entirely because the OS localises that message.
pub fn is_read_timeout(e: &Error) -> bool {
    is_socket_timeout(e)
}

/// Same predicate, named for the write side: a blocking write that hit
/// `SO_SNDTIMEO` reports the identical OS codes, and it means the peer
/// is slow, not gone.
pub fn is_socket_timeout(e: &Error) -> bool {
    if let Some(code) = os_error_code(&e.0) {
        return matches!(
            code,
            11      // EAGAIN, Linux
                | 35    // EAGAIN, macOS
                | 110   // ETIMEDOUT, Linux
                | 60    // ETIMEDOUT, macOS
                | 10035 // WSAEWOULDBLOCK, Windows
                | 10060 // WSAETIMEDOUT, Windows: SO_RCVTIMEO fired
        );
    }
    let m = e.0.as_str();
    m.contains("Resource temporarily unavailable") || m.contains("timed out")
}

/// Extract N from the trailing `(os error N)` that std appends to
/// `io::Error` messages. `None` when the message carries no code.
fn os_error_code(msg: &str) -> Option<i32> {
    let idx = msg.rfind("os error ")?;
    let rest = &msg[idx + "os error ".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

// ---------------------------------------------------------------------------
// Pairing handshake (TLS-TOFU, pairing port)
// ---------------------------------------------------------------------------

fn validate_device_id(id: &str) -> Result<()> {
    uuid::Uuid::parse_str(id)
        .map(|_| ())
        .map_err(|_| err(format!("device id is not a UUID: {id}")))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingRequest {
    pub device_id: String,
    pub name: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingResponse {
    pub accepted: bool,
    pub device_id: String,
    pub name: String,
    /// Why the request was rejected, when the listener knows (Round
    /// 2, #35: a fingerprint change). Additive optional field: old
    /// peers ignore it, old responses load as None — the same compat
    /// rule as the heartbeat-ACK capability and the #32 delete hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl PairingRequest {
    pub fn new(identity: &crate::device::DeviceIdentity, code: &PairingCode) -> Self {
        Self {
            device_id: identity.id.clone(),
            name: identity.name.clone(),
            code: code.as_str().to_string(),
        }
    }
}

/// Send a pairing request over a TOFU-TLS connection to `addr` and wait
/// for the response. Returns the response, the peer's certificate
/// fingerprint, and the peer's certificate DER — all authenticated by
/// the TLS handshake. The code never travels in plaintext (finding 5).
pub fn send_pair_request_tls(
    addr: &std::net::SocketAddr,
    identity: &crate::device::DeviceIdentity,
    req: &PairingRequest,
) -> Result<(PairingResponse, String, Vec<u8>)> {
    let config = Arc::new(build_tofu_client_config(identity)?);
    let mut stream = connect_tls_timeout(addr, config, Duration::from_secs(10))?;
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(120)))?;
    let line = serde_json::to_string(req)? + "\n";
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                buf.push(byte[0]);
                if buf.len() > 64 * 1024 {
                    return Err(err("pairing response too large"));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    let resp: PairingResponse = serde_json::from_slice(&buf)?;
    let certs = stream
        .conn
        .peer_certificates()
        .ok_or_else(|| err("pairing peer presented no certificate"))?;
    let der = certs
        .first()
        .ok_or_else(|| err("pairing peer presented no certificate"))?;
    let fingerprint = fingerprint_of_der(der.as_ref());
    Ok((resp, fingerprint, der.as_ref().to_vec()))
}

/// Reject re-pairing a known device id under a different certificate
/// fingerprint (Round 2, #35): a changed fingerprint means the
/// device's identity changed (its identity was regenerated, or an
/// impostor is presenting the same id) — silently re-pinning would
/// defeat the pinning entirely. The user must unpair first, which is
/// an explicit decision. A first pairing, and a re-pairing with the
/// same fingerprint (e.g. the user re-entered the code), pass through
/// unchanged — already-paired devices keep working without re-pairing.
fn reject_fingerprint_change(store: &Store, id: &str, fingerprint: &str) -> Result<()> {
    if let Some(existing) = store.load_paired()?.into_iter().find(|d| d.id == id) {
        if existing.fingerprint != fingerprint {
            return Err(err(format!(
                "paired device {id} presented a different certificate fingerprint; unpair it first if this device was reinstalled"
            )));
        }
    }
    Ok(())
}

/// Handle an incoming pairing request. `peer_fingerprint` and
/// `peer_cert_der` come from the TLS handshake, not from the JSON
/// payload. `accept` is the receiving user's explicit decision. On
/// accept, the requester is pinned in the store (cert written *before*
/// the paired record, finding 9).
pub fn handle_pair_request(
    store: &Store,
    identity: &crate::device::DeviceIdentity,
    req: &PairingRequest,
    peer_fingerprint: &str,
    peer_cert_der: &[u8],
    accept: bool,
) -> Result<PairingResponse> {
    validate_device_id(&req.device_id)?;
    if !accept {
        return Ok(PairingResponse {
            accepted: false,
            device_id: identity.id.clone(),
            name: identity.name.clone(),
            reason: None,
        });
    }
    // Round 2, #35: check BEFORE writing anything — a changed
    // fingerprint must not overwrite the pinned cert or record.
    reject_fingerprint_change(store, &req.device_id, peer_fingerprint)?;
    let cert_pem = crate::device::der_to_pem(peer_cert_der);
    store.save_peer_cert(&req.device_id, &cert_pem)?;
    store.upsert_paired(PairedDevice {
        id: req.device_id.clone(),
        name: req.name.clone(),
        fingerprint: peer_fingerprint.to_string(),
        last_seen_ms: crate::now_ms(),
        // The accepting side learns the peer's address on the next
        // dial or discovery round; it never typed it in.
        last_addrs: Vec::new(),
    })?;
    Ok(PairingResponse {
        accepted: true,
        device_id: identity.id.clone(),
        name: identity.name.clone(),
        reason: None,
    })
}

/// After receiving an accepted pairing response, pin the peer using the
/// fingerprint and cert authenticated by the TLS handshake.
pub fn pin_peer_from_response(
    store: &Store,
    resp: &PairingResponse,
    peer_fingerprint: &str,
    peer_cert_der: &[u8],
) -> Result<()> {
    if !resp.accepted {
        return Err(err("pairing was rejected by the other device"));
    }
    validate_device_id(&resp.device_id)?;
    // Round 2, #35: same rule as `handle_pair_request` — a changed
    // fingerprint must not silently re-pin the peer. Checked BEFORE
    // writing the cert, so the pinned record survives untouched.
    reject_fingerprint_change(store, &resp.device_id, peer_fingerprint)?;
    let cert_pem = crate::device::der_to_pem(peer_cert_der);
    store.save_peer_cert(&resp.device_id, &cert_pem)?;
    // Re-pairing must not wipe the address fallback: `upsert_paired`
    // replaces the record wholesale, and a peer that is already
    // reachable would then only be findable again via mDNS.
    let previous_addrs = store
        .load_paired()
        .unwrap_or_default()
        .into_iter()
        .find(|d| d.id == resp.device_id)
        .map(|d| d.last_addrs)
        .unwrap_or_default();
    store.upsert_paired(PairedDevice {
        id: resp.device_id.clone(),
        name: resp.name.clone(),
        fingerprint: peer_fingerprint.to_string(),
        last_seen_ms: crate::now_ms(),
        last_addrs: previous_addrs,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DeviceIdentity;
    use crate::protocol::MessageType;

    fn identities() -> (DeviceIdentity, DeviceIdentity) {
        (
            DeviceIdentity::generate("MacA").unwrap(),
            DeviceIdentity::generate("WinB").unwrap(),
        )
    }

    #[test]
    fn designated_dialer_is_the_larger_device_id() {
        // Issue #12: the larger id dials, the smaller only listens.
        // UUID strings compare lexicographically — deterministic on
        // both sides with no clock or randomness involved.
        let a = "11111111-1111-1111-1111-111111111111";
        let b = "22222222-2222-2222-2222-222222222222";
        assert!(is_designated_dialer(b, a));
        assert!(!is_designated_dialer(a, b));
        // Equal ids (a duplicated identity) never dial: the same
        // device must not connect to itself.
        assert!(!is_designated_dialer(a, a));
    }

    /// A minimal TLS 1.2 ClientHello, hand-built: legacy_version
    /// 0x0303 with no supported_versions extension (a TLS 1.2-only
    /// client never sends one). It carries the signature_algorithms
    /// + supported_groups extensions a real client sends, so the
    /// server gets far enough to judge the version itself instead of
    /// rejecting the hello for a missing extension.
    fn tls12_client_hello_bytes() -> Vec<u8> {
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]); // legacy_version: TLS 1.2
        body.extend_from_slice(&[0xAB; 32]); // random
        body.push(0x00); // session id length
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]); // TLS_AES_128_GCM_SHA256
        body.extend_from_slice(&[0x01, 0x00]); // compression: null
        let mut exts: Vec<u8> = Vec::new();
        // signature_algorithms (13): ecdsa_secp256r1_sha256 + ed25519.
        exts.extend_from_slice(&[0x00, 0x0d, 0x00, 0x06, 0x00, 0x04, 0x04, 0x03, 0x08, 0x07]);
        // supported_groups (10): secp256r1 + x25519.
        exts.extend_from_slice(&[0x00, 0x0a, 0x00, 0x06, 0x00, 0x04, 0x00, 0x17, 0x00, 0x1d]);
        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(&exts);
        let mut msg: Vec<u8> = Vec::new();
        msg.push(0x01); // ClientHello
        let len = body.len() as u32;
        msg.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
        msg.extend_from_slice(&body);
        let mut rec: Vec<u8> = Vec::new();
        rec.extend_from_slice(&[0x16, 0x03, 0x01]); // handshake record
        rec.extend_from_slice(&(msg.len() as u16).to_be_bytes());
        rec.extend_from_slice(&msg);
        rec
    }

    #[test]
    fn tls12_client_hello_is_rejected() {
        // Issue #17: a peer offering only TLS 1.2 must fail the
        // handshake. The `tls12` feature is off, so the TLS12
        // version constant does not even exist to build a TLS 1.2
        // client config with — the rejection is tested on the wire
        // bytes instead.
        let (a, b) = identities();
        let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).expect("server config"));
        let mut conn = rustls::ServerConnection::new(server_cfg).unwrap();
        let hello = tls12_client_hello_bytes();
        conn.read_tls(&mut std::io::Cursor::new(hello)).unwrap();
        let result = conn.process_new_packets();
        // rustls demands the supported_versions extension, which
        // only a TLS 1.3-capable client sends — a TLS 1.2-only hello
        // fails here, on the version, not on some other detail.
        let err = result.expect_err("TLS 1.2 ClientHello must be rejected");
        assert!(
            format!("{err:?}").contains("SupportedVersionsExtensionRequired"),
            "TLS 1.2 hello must fail on the version, not something else: {err:?}"
        );
    }

    #[test]
    fn tls13_is_the_negotiated_version() {
        // Issue #17: a real handshake over the loopback path
        // negotiates TLS 1.3, not 1.2.
        let (a, b) = identities();
        let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).expect("server config"));
        let client_cfg = Arc::new(build_client_config(&a, &[&b.cert_pem]).expect("client config"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = accept_tls(&listener, server_cfg).unwrap();
            let env = recv_envelope(&mut stream).unwrap().unwrap();
            assert_eq!(env.msg_type, MessageType::Ping);
            assert_eq!(
                stream.conn.protocol_version(),
                Some(rustls::version::TLS13.version),
                "server side must negotiate TLS 1.3"
            );
        });
        let mut client = connect_tls(&addr, client_cfg).unwrap();
        let ping = Envelope::ping(&a.id, 1, crate::now_ms());
        send_envelope(&mut client, &ping).unwrap();
        assert_eq!(
            client.conn.protocol_version(),
            Some(rustls::version::TLS13.version),
            "client side must negotiate TLS 1.3"
        );
        // Keep the client alive until the server has consumed the frame.
        // Closing during its TLS 1.3 handshake can reset the socket on Windows.
        server.join().unwrap();
    }

    #[test]
    fn tcp_keepalive_values() {
        // Issue #7: idle 10 s, probe every 5 s, 3 probes — a dead
        // peer is noticed in ~25 s, well under the 60 s read timeout.
        assert_eq!(TCP_KEEPALIVE_IDLE, Duration::from_secs(10));
        assert_eq!(TCP_KEEPALIVE_INTERVAL, Duration::from_secs(5));
        assert_eq!(TCP_KEEPALIVE_RETRIES, 3);
    }

    #[test]
    fn tcp_keepalive_applies_to_a_connected_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || listener.accept().unwrap());
        let stream = TcpStream::connect(addr).unwrap();
        assert!(set_tcp_keepalive(&stream).is_ok());
        server.join().unwrap();
    }

    /// Read the values back from the kernel: setting keepalive must
    /// actually land the configured idle/interval/retries, not just
    /// return Ok. Linux-only: the socket2 getters are OS-gated
    /// (notably `tcp_keepalive_time` does not exist on Windows).
    #[test]
    #[cfg(target_os = "linux")]
    fn tcp_keepalive_values_read_back_from_kernel() {
        use socket2::SockRef;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || listener.accept().unwrap());
        let stream = TcpStream::connect(addr).unwrap();
        set_tcp_keepalive(&stream).unwrap();
        let sock = SockRef::from(&stream);
        assert_eq!(sock.tcp_keepalive_time().unwrap(), TCP_KEEPALIVE_IDLE);
        assert_eq!(
            sock.tcp_keepalive_interval().unwrap(),
            TCP_KEEPALIVE_INTERVAL
        );
        assert_eq!(sock.tcp_keepalive_retries().unwrap(), TCP_KEEPALIVE_RETRIES);
        server.join().unwrap();
    }

    #[test]
    fn ping_pong_round_trip_over_tls() {
        // Phase 1, Issue #6: a Ping with a real seq gets a Pong
        // echoing that seq, over the same TLS path the app uses.
        // Keepalive is applied by connect_tls/accept_tls on the way
        // (no assertion on it here — it only must not break the
        // handshake).
        let (a, b) = identities();
        let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).expect("server config"));
        let client_cfg = Arc::new(build_client_config(&a, &[&b.cert_pem]).expect("client config"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let b_id = b.id.clone();
        let server = std::thread::spawn(move || {
            let mut stream = accept_tls(&listener, server_cfg).unwrap();
            let env = recv_envelope(&mut stream).unwrap().unwrap();
            assert_eq!(env.msg_type, MessageType::Ping);
            assert_eq!(env.seq, 7);
            let pong = Envelope::pong(&b_id, env.seq, crate::now_ms());
            send_envelope(&mut stream, &pong).unwrap();
        });
        let mut client = connect_tls(&addr, client_cfg).unwrap();
        let ping = Envelope::ping(&a.id, 7, crate::now_ms());
        send_envelope(&mut client, &ping).unwrap();
        let pong = recv_envelope(&mut client).unwrap().unwrap();
        assert_eq!(pong.msg_type, MessageType::Pong);
        assert_eq!(pong.seq, 7);
        server.join().unwrap();
    }

    #[test]
    fn is_read_timeout_matches_egain_on_all_desktop_oses() {
        // Linux EAGAIN (11), macOS EAGAIN (35), Windows WSAEWOULDBLOCK (10035).
        assert!(is_read_timeout(&Error(
            "Resource temporarily unavailable (os error 11)".to_string()
        )));
        assert!(is_read_timeout(&Error(
            "Resource temporarily unavailable (os error 35)".to_string()
        )));
        assert!(is_read_timeout(&Error(
            "A non-blocking socket operation could not be completed immediately. (os error 10035)"
                .to_string()
        )));
        // Real failures must not be mistaken for timeouts.
        assert!(!is_read_timeout(&Error(
            "Connection reset by peer (os error 104)".to_string()
        )));
        assert!(!is_read_timeout(&Error(
            "frame too large: 99999999".to_string()
        )));
    }

    /// Regression (v0.3.2 Windows): an idle read on a socket with
    /// `SO_RCVTIMEO` set reports WSAETIMEDOUT — 10060 — and Windows
    /// localises the message, so only the numeric code identifies it.
    /// Before this fix every idle connection died 500 ms after it
    /// opened: connect, read timeout, "fatal" error, drop, redial.
    #[test]
    fn is_read_timeout_matches_socket_recv_timeout_on_windows() {
        // Localised text is irrelevant: the code carries the meaning.
        assert!(is_read_timeout(&Error(
            "由于连接方在一段时间后没有正确答复或连接的主机没有反应，连接尝试失败。 (os error 10060)"
                .to_string()
        )));
        assert!(is_read_timeout(&Error(
            "A connection attempt failed because the connected party did not properly respond (os error 10060)"
                .to_string()
        )));
        // ETIMEDOUT on the unix side of the same case.
        assert!(is_read_timeout(&Error(
            "Connection timed out (os error 110)".to_string()
        )));
        assert!(is_read_timeout(&Error(
            "Operation timed out (os error 60)".to_string()
        )));
        // Exact match: 111 (ECONNREFUSED) and 1103 must stay fatal.
        // A substring match on "os error 11" used to swallow these.
        assert!(!is_read_timeout(&Error(
            "Connection refused (os error 111)".to_string()
        )));
        assert!(!is_read_timeout(&Error(
            "Some other failure (os error 1103)".to_string()
        )));
    }

    #[test]
    fn pairing_accept_pins_both_sides() {
        let (a, b) = identities();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let store_a = Store::new(dir_a.path().to_path_buf());
        let store_b = Store::new(dir_b.path().to_path_buf());
        let code = PairingCode::generate();
        let req = PairingRequest::new(&a, &code);
        let a_der = pem_to_der(&a.cert_pem).unwrap();
        let b_der = pem_to_der(&b.cert_pem).unwrap();
        // B accepts.
        let resp = handle_pair_request(&store_b, &b, &req, &a.fingerprint().unwrap(), &a_der, true)
            .unwrap();
        assert!(resp.accepted);
        // A pins B from the response (fingerprint from the TLS handshake).
        pin_peer_from_response(&store_a, &resp, &b.fingerprint().unwrap(), &b_der).unwrap();
        assert_eq!(store_a.load_paired().unwrap().len(), 1);
        assert_eq!(store_b.load_paired().unwrap().len(), 1);
        assert_eq!(
            store_a.load_paired().unwrap()[0].fingerprint,
            b.fingerprint().unwrap()
        );
        assert_eq!(
            store_b.load_paired().unwrap()[0].fingerprint,
            a.fingerprint().unwrap()
        );
        // And the cert PEMs were persisted (needed for the TLS store).
        assert!(store_a.load_peer_cert(&b.id).is_some());
        assert!(store_b.load_peer_cert(&a.id).is_some());
    }

    #[test]
    fn pairing_reject_pins_nothing() {
        let (a, b) = identities();
        let dir_b = tempfile::tempdir().unwrap();
        let store_b = Store::new(dir_b.path().to_path_buf());
        let req = PairingRequest::new(&a, &PairingCode::generate());
        let a_der = pem_to_der(&a.cert_pem).unwrap();
        let resp =
            handle_pair_request(&store_b, &b, &req, &a.fingerprint().unwrap(), &a_der, false)
                .unwrap();
        assert!(!resp.accepted);
        assert!(store_b.load_paired().unwrap().is_empty());
        assert!(store_b.load_peer_cert(&a.id).is_none());
    }

    #[test]
    fn pairing_rejects_non_uuid_device_id() {
        let (a, b) = identities();
        let dir_b = tempfile::tempdir().unwrap();
        let store_b = Store::new(dir_b.path().to_path_buf());
        let mut req = PairingRequest::new(&a, &PairingCode::generate());
        req.device_id = "../../evil".to_string();
        let a_der = pem_to_der(&a.cert_pem).unwrap();
        let result =
            handle_pair_request(&store_b, &b, &req, &a.fingerprint().unwrap(), &a_der, true);
        assert!(result.is_err());
        assert!(store_b.load_paired().unwrap().is_empty());
    }

    #[test]
    fn pairing_rejects_fingerprint_change_and_keeps_pinned_record() {
        // Round 2, #35: a known device id presenting a DIFFERENT
        // certificate fingerprint must not silently re-pin — on
        // either side of the handshake. The pinned record and cert
        // survive untouched, so the old (still valid) pairing keeps
        // working and the user must explicitly unpair first.
        let (a, b) = identities();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let store_a = Store::new(dir_a.path().to_path_buf());
        let store_b = Store::new(dir_b.path().to_path_buf());
        let code = PairingCode::generate();
        let req = PairingRequest::new(&a, &code);
        let a_der = pem_to_der(&a.cert_pem).unwrap();
        let b_der = pem_to_der(&b.cert_pem).unwrap();
        let resp = handle_pair_request(&store_b, &b, &req, &a.fingerprint().unwrap(), &a_der, true)
            .unwrap();
        pin_peer_from_response(&store_a, &resp, &b.fingerprint().unwrap(), &b_der).unwrap();

        // A "reinstalled" A: same device id, fresh identity (and a
        // different fingerprint). Both directions must refuse it.
        let a2 = crate::device::DeviceIdentity {
            id: a.id.clone(),
            ..DeviceIdentity::generate("MacA-reinstalled").unwrap()
        };
        assert_ne!(a2.fingerprint().unwrap(), a.fingerprint().unwrap());
        let a2_der = pem_to_der(&a2.cert_pem).unwrap();
        let req2 = PairingRequest::new(&a2, &code);
        let err = handle_pair_request(
            &store_b,
            &b,
            &req2,
            &a2.fingerprint().unwrap(),
            &a2_der,
            true,
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("different certificate fingerprint"));
        // B's pinned record and cert are untouched.
        assert_eq!(
            store_b.load_paired().unwrap()[0].fingerprint,
            a.fingerprint().unwrap()
        );
        assert_eq!(
            pem_to_der(&store_b.load_peer_cert(&a.id).unwrap()).unwrap(),
            a_der
        );
        // The initiator side refuses the same way: a response naming
        // B's id with a different fingerprint does not re-pin.
        let b2 = DeviceIdentity::generate("WinB-reinstalled").unwrap();
        let b2_der = pem_to_der(&b2.cert_pem).unwrap();
        let resp2 = PairingResponse {
            accepted: true,
            device_id: b.id.clone(),
            name: b.name.clone(),
            reason: None,
        };
        let err = pin_peer_from_response(&store_a, &resp2, &b2.fingerprint().unwrap(), &b2_der)
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("different certificate fingerprint"));
        assert_eq!(
            store_a.load_paired().unwrap()[0].fingerprint,
            b.fingerprint().unwrap()
        );
        assert_eq!(
            pem_to_der(&store_a.load_peer_cert(&b.id).unwrap()).unwrap(),
            b_der
        );
    }

    #[test]
    fn re_pairing_same_fingerprint_updates_name_and_keeps_addrs() {
        // Round 2, #35: re-pairing with the SAME fingerprint is
        // still allowed (the user re-entered the code) — it updates
        // the display name but keeps the remembered addresses, so an
        // already-paired device keeps working without re-pairing.
        let (_a, b) = identities();
        let dir_a = tempfile::tempdir().unwrap();
        let store_a = Store::new(dir_a.path().to_path_buf());
        let b_der = pem_to_der(&b.cert_pem).unwrap();
        let resp = PairingResponse {
            accepted: true,
            device_id: b.id.clone(),
            name: b.name.clone(),
            reason: None,
        };
        pin_peer_from_response(&store_a, &resp, &b.fingerprint().unwrap(), &b_der).unwrap();
        // Seed a remembered address, then re-pair with a new name.
        let addr: std::net::SocketAddr = "192.168.1.9:53318".parse().unwrap();
        assert!(store_a.note_peer_addr_ok(&b.id, &addr).unwrap());
        let resp2 = PairingResponse {
            accepted: true,
            device_id: b.id.clone(),
            name: "WinB-renamed".to_string(),
            reason: None,
        };
        pin_peer_from_response(&store_a, &resp2, &b.fingerprint().unwrap(), &b_der).unwrap();
        let paired = store_a.load_paired().unwrap();
        assert_eq!(paired.len(), 1);
        assert_eq!(paired[0].name, "WinB-renamed");
        assert_eq!(paired[0].fingerprint, b.fingerprint().unwrap());
        assert_eq!(paired[0].last_addrs.len(), 1);
        assert_eq!(paired[0].last_addrs[0].addr, "192.168.1.9:53318");
    }

    #[test]
    fn pairing_response_reason_round_trips_and_old_responses_load() {
        // Round 2, #35: the additive optional `reason` field
        // serialises when present, and a response written by an old
        // peer (no `reason` key) loads as None — both directions of
        // the compat rule.
        let resp = PairingResponse {
            accepted: false,
            device_id: "11111111-1111-1111-1111-111111111111".to_string(),
            name: "WinB".to_string(),
            reason: Some("fingerprint changed".to_string()),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("fingerprint changed"));
        let back: PairingResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resp);
        let old: PairingResponse = serde_json::from_str(
            r#"{"accepted":true,"device_id":"11111111-1111-1111-1111-111111111111","name":"WinB"}"#,
        )
        .unwrap();
        assert_eq!(old.reason, None);
    }

    #[test]
    fn pairing_over_tofu_tls_end_to_end() {
        // Full pairing handshake over TLS: the code travels encrypted,
        // both sides pin the fingerprint taken from the TLS peer cert.
        let (a, b) = identities();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let store_a = Store::new(dir_a.path().to_path_buf());
        let store_b = Store::new(dir_b.path().to_path_buf());
        let code = PairingCode::generate();
        let req = PairingRequest::new(&a, &code);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let b_cfg = Arc::new(build_tofu_server_config(&b).expect("tofu server"));
        let b_fp = b.fingerprint().unwrap();
        let store_b = Arc::new(store_b);
        let store_b_thread = store_b.clone();
        let b_thread = b.clone();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            let conn = rustls::ServerConnection::new(b_cfg).unwrap();
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            // Read one JSON line.
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                match stream.read(&mut byte) {
                    Ok(0) => break,
                    Ok(_) => {
                        if byte[0] == b'\n' {
                            break;
                        }
                        line.push(byte[0]);
                    }
                    Err(e) => panic!("pairing server read failed: {e}"),
                }
            }
            let req: PairingRequest = serde_json::from_slice(&line).unwrap();
            assert_eq!(req.code, code.as_str());
            let fp = peer_fingerprint(stream.conn.peer_certificates()).unwrap();
            let der = stream.conn.peer_certificates().unwrap()[0]
                .as_ref()
                .to_vec();
            let resp =
                handle_pair_request(&store_b_thread, &b_thread, &req, &fp, &der, true).unwrap();
            assert!(resp.accepted);
            let out = serde_json::to_string(&resp).unwrap() + "\n";
            stream.write_all(out.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let (resp, peer_fp, peer_der) = send_pair_request_tls(&addr, &a, &req).unwrap();
        assert!(resp.accepted);
        assert_eq!(peer_fp, b_fp);
        // A pins B using the TLS-authenticated fingerprint + cert.
        pin_peer_from_response(&store_a, &resp, &peer_fp, &peer_der).unwrap();
        server.join().unwrap();
        assert_eq!(store_a.load_paired().unwrap()[0].fingerprint, peer_fp);
        assert_eq!(
            store_b.load_paired().unwrap()[0].fingerprint,
            a.fingerprint().unwrap()
        );
    }

    #[test]
    fn pairing_tls_rejects_plaintext() {
        // The pairing port speaks TLS: a plain-TCP client gets no JSON
        // response (finding 5 — the code is not observable in plaintext).
        let (_a, b) = identities();
        let b_cfg = Arc::new(build_tofu_server_config(&b).expect("tofu server"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let conn = rustls::ServerConnection::new(b_cfg).unwrap();
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 16];
            // The read must FAIL: the client sent plaintext, not a TLS
            // handshake (NEW-9: assert the handshake actually fails,
            // not just that no JSON comes back).
            stream.read(&mut buf).is_err()
        });
        let mut plain = TcpStream::connect(addr).unwrap();
        plain
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        plain.write_all(b"{\"type\":\"pair_request\"}\n").unwrap();
        let mut buf = [0u8; 64];
        let n = plain.read(&mut buf).unwrap_or(0);
        // No JSON pairing response is ever sent in plaintext.
        assert!(
            n == 0 || !buf[..n].contains(&b'{'),
            "pairing port must not answer plaintext"
        );
        assert!(
            server.join().unwrap(),
            "pairing TLS handshake must reject plaintext"
        );
    }

    #[test]
    fn recv_envelope_skips_bad_json_frame_then_reads_good_one() {
        // One undecodable frame followed by a good clipboard frame:
        // the reader skips the bad one and returns the good envelope.
        let good = Envelope::clipboard_text("dev-a", 1, crate::now_ms(), "hello");
        let mut bytes = Vec::new();
        let bad_json = b"{not json";
        bytes.extend_from_slice(&(bad_json.len() as u32).to_be_bytes());
        bytes.extend_from_slice(bad_json);
        bytes.extend_from_slice(&encode(&good).unwrap());
        let mut cursor = std::io::Cursor::new(bytes);
        let got = recv_envelope(&mut cursor).unwrap().unwrap();
        assert_eq!(got.msg_type, MessageType::ClipboardText);
        assert_eq!(got.text.as_deref(), Some("hello"));
        // Clean EOF after the last frame.
        assert!(recv_envelope(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn recv_envelope_tolerates_max_skipped_frames_then_reads_good_one() {
        // Boundary for MAX_SKIPPED_FRAMES (review fix): exactly 5 bad
        // frames are tolerated, and the good frame after them is read.
        let good = Envelope::clipboard_text("dev-a", 1, crate::now_ms(), "hello");
        let mut bytes = Vec::new();
        for _ in 0..5 {
            let bad_json = b"{not json";
            bytes.extend_from_slice(&(bad_json.len() as u32).to_be_bytes());
            bytes.extend_from_slice(bad_json);
        }
        bytes.extend_from_slice(&encode(&good).unwrap());
        let mut cursor = std::io::Cursor::new(bytes);
        let got = recv_envelope(&mut cursor).unwrap().unwrap();
        assert_eq!(got.msg_type, MessageType::ClipboardText);
        assert_eq!(got.text.as_deref(), Some("hello"));
    }

    #[test]
    fn recv_envelope_gives_up_after_max_skipped_frames() {
        let mut bytes = Vec::new();
        for _ in 0..6 {
            let bad_json = b"{not json";
            bytes.extend_from_slice(&(bad_json.len() as u32).to_be_bytes());
            bytes.extend_from_slice(bad_json);
        }
        let mut cursor = std::io::Cursor::new(bytes);
        let result = recv_envelope(&mut cursor);
        assert!(
            result.is_err(),
            "6 consecutive bad frames must return Err, got {result:?}"
        );
    }

    #[test]
    fn recv_envelope_buffered_restores_segmented_message() {
        // Round 2, #37: a frame that arrives in small pieces, with a
        // read timeout (WouldBlock) between pieces, is restored whole
        // — the partial bytes survive each timeout in the receiver
        // instead of being discarded with the failed read_exact.
        let env = Envelope::clipboard_text("dev-a", 1, crate::now_ms(), "hello-segmented");
        let frame = encode(&env).unwrap();
        let mut reader = FlakyReader {
            data: frame,
            pos: 0,
            chunk: 3,
            block_every: 2,
            reads: 0,
        };
        let mut rx = FrameReceiver::new();
        let mut incompletes = 0usize;
        let got = loop {
            match recv_envelope_buffered(&mut reader, &mut rx).unwrap() {
                RecvStatus::Envelope(env) => break env,
                RecvStatus::Incomplete => {
                    incompletes += 1;
                    // A partial frame is held across the timeout.
                    assert!(rx.has_partial_frame());
                    assert!(rx.buffered_bytes() > 0);
                }
                other => panic!("expected Incomplete or Envelope, got {other:?}"),
            }
        };
        assert!(
            incompletes >= 1,
            "the test must observe a mid-frame timeout"
        );
        assert_eq!(got.msg_type, MessageType::ClipboardText);
        assert_eq!(got.text.as_deref(), Some("hello-segmented"));
        assert!(!rx.has_partial_frame());
    }

    #[test]
    fn recv_envelope_buffered_returns_idle_when_nothing_arrives() {
        // A reader that always blocks: pure idle polling, nothing
        // buffered — the caller yields and retries.
        let mut reader = BlockingReader;
        let mut rx = FrameReceiver::new();
        assert!(matches!(
            recv_envelope_buffered(&mut reader, &mut rx).unwrap(),
            RecvStatus::Idle
        ));
        assert_eq!(rx.buffered_bytes(), 0);
    }

    #[test]
    fn recv_envelope_buffered_returns_second_buffered_frame_without_reading() {
        // Two frames arrive together: the first poll returns the
        // first envelope and keeps the second buffered; the next poll
        // returns it without touching the (now exhausted) socket.
        let first = Envelope::ping("dev-a", 1, crate::now_ms());
        let second = Envelope::clipboard_text("dev-a", 2, crate::now_ms(), "second");
        let mut bytes = encode(&first).unwrap();
        bytes.extend_from_slice(&encode(&second).unwrap());
        let mut cursor = std::io::Cursor::new(bytes);
        let mut rx = FrameReceiver::new();
        let got_first = recv_envelope_buffered(&mut cursor, &mut rx).unwrap();
        assert!(
            matches!(got_first, RecvStatus::Envelope(ref e) if e.msg_type == MessageType::Ping)
        );
        assert!(rx.has_partial_frame(), "second frame stays buffered");
        let got_second = recv_envelope_buffered(&mut cursor, &mut rx).unwrap();
        assert!(
            matches!(got_second, RecvStatus::Envelope(ref e) if e.text.as_deref() == Some("second"))
        );
        assert!(!rx.has_partial_frame());
        // Clean EOF after the last frame.
        assert!(matches!(
            recv_envelope_buffered(&mut cursor, &mut rx).unwrap(),
            RecvStatus::Closed
        ));
    }

    #[test]
    fn recv_envelope_buffered_eof_mid_frame_is_an_error() {
        // A truncated frame is a protocol error, not a clean EOF:
        // the partial bytes are discarded, not kept for a later
        // connection.
        let env = Envelope::ping("dev-a", 1, crate::now_ms());
        let frame = encode(&env).unwrap();
        let mut cursor = std::io::Cursor::new(frame[..frame.len() - 3].to_vec());
        let mut rx = FrameReceiver::new();
        let result = recv_envelope_buffered(&mut cursor, &mut rx);
        assert!(result.is_err());
        assert!(result.unwrap_err().0.contains("mid-frame"));
        assert_eq!(rx.buffered_bytes(), 0);
    }

    #[test]
    fn recv_envelope_buffered_skips_bad_json_frame_then_reads_good_one() {
        // The skip rule survives segmentation: a bad frame followed
        // by a good one, delivered in 4-byte pieces.
        let good = Envelope::clipboard_text("dev-a", 1, crate::now_ms(), "hello");
        let mut bytes = Vec::new();
        let bad_json = b"{not json";
        bytes.extend_from_slice(&(bad_json.len() as u32).to_be_bytes());
        bytes.extend_from_slice(bad_json);
        bytes.extend_from_slice(&encode(&good).unwrap());
        let mut reader = FlakyReader {
            data: bytes,
            pos: 0,
            chunk: 4,
            block_every: 0,
            reads: 0,
        };
        let mut rx = FrameReceiver::new();
        let got = loop {
            match recv_envelope_buffered(&mut reader, &mut rx).unwrap() {
                RecvStatus::Envelope(env) => break env,
                RecvStatus::Incomplete => continue,
                other => panic!("expected Incomplete or Envelope, got {other:?}"),
            }
        };
        assert_eq!(got.msg_type, MessageType::ClipboardText);
        assert_eq!(got.text.as_deref(), Some("hello"));
    }

    #[test]
    fn recv_envelope_buffered_rejects_oversize_frame_and_clears_buffer() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&((crate::protocol::MAX_FRAME_BYTES + 1) as u32).to_be_bytes());
        bytes.extend_from_slice(&[0u8; 16]);
        let mut cursor = std::io::Cursor::new(bytes);
        let mut rx = FrameReceiver::new();
        let result = recv_envelope_buffered(&mut cursor, &mut rx);
        assert!(result.is_err());
        assert!(result.unwrap_err().0.contains("frame too large"));
        assert_eq!(rx.buffered_bytes(), 0);
    }

    #[test]
    fn frame_timed_out_uses_the_whole_frame_window() {
        // Pure predicate, fake instants: inside the 60 s window the
        // frame is still alive, past it the frame is timed out.
        let started = std::time::Instant::now();
        assert!(!frame_timed_out(started, started + Duration::from_secs(59)));
        assert!(frame_timed_out(
            started,
            started + FRAME_RECV_TIMEOUT + Duration::from_secs(1)
        ));
        assert_eq!(FRAME_RECV_TIMEOUT, Duration::from_secs(60));
    }

    /// A Read that yields its bytes in small chunks and returns
    /// WouldBlock every `block_every`-th read (#37): a slow peer
    /// whose frame arrives segmented. `block_every == 0` disables
    /// the blocking.
    struct FlakyReader {
        data: Vec<u8>,
        pos: usize,
        chunk: usize,
        block_every: usize,
        reads: usize,
    }

    impl Read for FlakyReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            if self.block_every > 0 && self.reads % self.block_every == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "would block",
                ));
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - self.pos).min(buf.len()).min(self.chunk);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Write for FlakyReader {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A Read that never has data: every read times out.
    struct BlockingReader;

    impl Read for BlockingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "would block",
            ))
        }
    }

    impl Write for BlockingReader {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn recv_envelope_rejects_unsupported_version() {
        let json = br#"{"v":2,"type":"ping","origin":"dev","seq":1,"ts_ms":100}"#;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(json.len() as u32).to_be_bytes());
        bytes.extend_from_slice(json);
        let mut cursor = std::io::Cursor::new(bytes);
        let result = recv_envelope(&mut cursor);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .0
            .contains("unsupported protocol version"));
    }

    #[test]
    fn tls_peer_cert_available_only_after_first_read() {
        // NEW-1 regression: `peer_certificates()` is None until the TLS
        // handshake runs, and the handshake only runs on first I/O.
        // Any code that fingerprints the peer before reading (as the
        // desktop's sync server did) sees None and drops every peer.
        let (a, b) = identities();
        let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).expect("server config"));
        let client_cfg = Arc::new(build_client_config(&a, &[&b.cert_pem]).expect("client config"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let a_fp = a.fingerprint().unwrap();
        let a_id = a.id.clone();
        let server = std::thread::spawn(move || {
            let mut stream = accept_tls(&listener, server_cfg).unwrap();
            // Before any I/O: no peer certificate is known yet.
            assert!(stream.conn.peer_certificates().is_none());
            let env = recv_envelope(&mut stream).unwrap().unwrap();
            assert_eq!(env.msg_type, MessageType::ClipboardText);
            // After the first read the handshake has run and the peer
            // certificate is available for fingerprinting.
            let fp = peer_fingerprint(stream.conn.peer_certificates());
            assert_eq!(fp.as_deref(), Some(a_fp.as_str()));
            env
        });
        let mut client = connect_tls(&addr, client_cfg).unwrap();
        let env = Envelope::clipboard_text(&a.id, 1, crate::now_ms(), "hello-tls");
        send_envelope(&mut client, &env).unwrap();
        // Keep the client alive until the server has consumed the frame.
        // Closing during its TLS 1.3 handshake can reset the socket on Windows.
        let received = server.join().unwrap();
        assert_eq!(received.origin, a_id);
    }

    #[test]
    fn probe_requires_a_reply_from_the_expected_peer() {
        let (a, b) = identities();
        let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).unwrap());
        let client_cfg = Arc::new(build_client_config(&a, &[&b.cert_pem]).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_id = b.id.clone();
        let server = std::thread::spawn(move || {
            for reply in [true, true, false] {
                let mut stream = accept_tls(&listener, server_cfg.clone()).unwrap();
                stream
                    .sock
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                assert!(recv_envelope(&mut stream)
                    .unwrap()
                    .unwrap()
                    .is_probe_hello());
                if reply {
                    let ack = Envelope::hello_caps(
                        &server_id,
                        0,
                        crate::now_ms(),
                        crate::protocol::CAP_PROBE_ONLY,
                    );
                    send_envelope(&mut stream, &ack).unwrap();
                }
            }
        });
        let fp = b.fingerprint().unwrap();
        for (expected, success) in [
            (fp.as_str(), true),
            ("wrong fingerprint", false),
            (fp.as_str(), false),
        ] {
            let mut client = connect_tls(&addr, client_cfg.clone()).unwrap();
            client
                .sock
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            assert_eq!(
                probe_round_trip(&mut client, &a.id, &b.id, expected).is_ok(),
                success
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn tls_loopback_with_pinned_certs() {
        let (a, b) = identities();
        let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).expect("server config"));
        let client_cfg = Arc::new(build_client_config(&a, &[&b.cert_pem]).expect("client config"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = accept_tls(&listener, server_cfg).unwrap();
            let env = recv_envelope(&mut stream).unwrap().unwrap();
            assert_eq!(env.msg_type, MessageType::ClipboardText);
            assert_eq!(env.text.as_deref(), Some("hello-tls"));
            env
        });
        let mut client = connect_tls(&addr, client_cfg).unwrap();
        let env = Envelope::clipboard_text(&a.id, 1, crate::now_ms(), "hello-tls");
        send_envelope(&mut client, &env).unwrap();
        // Keep the client alive until the server has consumed the frame.
        // Closing during its TLS 1.3 handshake can reset the socket on Windows.
        let received = server.join().unwrap();
        assert_eq!(received.origin, a.id);
    }

    #[test]
    fn tls_rejects_unpinned_peer() {
        let (a, b) = identities();
        let stranger = DeviceIdentity::generate("Stranger").unwrap();
        // Server only pins A; stranger tries to connect as a client.
        let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).expect("server config"));
        let stranger_cfg =
            Arc::new(build_client_config(&stranger, &[&b.cert_pem]).expect("client config"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            // Accept must fail (or the handshake fails on first read).
            match accept_tls(&listener, server_cfg) {
                Ok(mut stream) => recv_envelope(&mut stream),
                Err(e) => Err(e),
            }
        });
        let mut client = connect_tls(&addr, stranger_cfg).unwrap();
        let env = Envelope::ping(&stranger.id, 1, crate::now_ms());
        // Either the write or the server side must fail; a clean round
        // trip must NOT happen.
        let wrote = send_envelope(&mut client, &env);
        let server_result = server.join().unwrap();
        assert!(
            wrote.is_err() || server_result.is_err(),
            "unpinned peer must not complete a TLS round trip"
        );
    }
}
