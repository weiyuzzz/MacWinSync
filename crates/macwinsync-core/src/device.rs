//! Device identity: a stable per-device id, a human name, and a self-signed
//! TLS identity (certificate + private key). The certificate is the device's
//! identity; its SHA-256 fingerprint is what pairing pins.

use crate::{err, Result};
use rcgen::{CertificateParams, KeyPair};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// DNS name placed in every device certificate's SAN. TLS verification uses
/// this name on both ends, so the cert never needs to match a real hostname.
pub const CERT_DNS_NAME: &str = "macwinsync.local";

/// A device identity: stable id + self-signed cert/key (PEM).
#[derive(Debug, Clone)]
pub struct DeviceIdentity {
    pub id: String,
    pub name: String,
    pub cert_pem: String,
    pub key_pem: String,
}

impl DeviceIdentity {
    /// Generate a fresh identity. `name` is the human-readable device name
    /// shown in the tray (e.g. the computer name).
    pub fn generate(name: &str) -> Result<Self> {
        let id = uuid::Uuid::new_v4().to_string();
        let mut params = CertificateParams::new(vec![CERT_DNS_NAME.to_string()])
            .map_err(|e| err(format!("cert params failed: {e}")))?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, id.clone());
        // Self-signed: the cert is its own trust anchor. Note (review
        // finding 14b): rcgen's default params do NOT mark the cert as a
        // CA cert (IsCa::NoCa). That is fine here — webpki accepts a
        // self-signed cert that is byte-identical to a trust anchor in the
        // pinned root store, which is exactly how pairing pins it. Do not
        // "fix" this by adding a CA constraint; the TLS loopback test
        // proves the current shape validates.
        // Key type note (finding 14c): KeyPair::generate() defaults to
        // ECDSA P-256, not Ed25519. DigitalSignature is the usage that
        // matters for TLS; KeyEncipherment/KeyAgreement are harmless
        // extras for this key type.
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::DigitalSignature,
            rcgen::KeyUsagePurpose::KeyEncipherment,
            rcgen::KeyUsagePurpose::KeyAgreement,
        ];
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let key_pair =
            KeyPair::generate().map_err(|e| err(format!("key generation failed: {e}")))?;
        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| err(format!("self-signed cert failed: {e}")))?;
        Ok(Self {
            id,
            name: name.to_string(),
            cert_pem: cert.pem(),
            key_pem: key_pair.serialize_pem(),
        })
    }

    /// SHA-256 fingerprint of the DER certificate, lowercase hex.
    pub fn fingerprint(&self) -> Result<String> {
        fingerprint_of_pem(&self.cert_pem)
    }
}

/// SHA-256 fingerprint (hex) of a PEM certificate.
pub fn fingerprint_of_pem(cert_pem: &str) -> Result<String> {
    let der = pem_to_der(cert_pem)?;
    Ok(fingerprint_of_der(&der))
}

/// SHA-256 fingerprint (hex) of DER certificate bytes.
pub fn fingerprint_of_der(der: &[u8]) -> String {
    hex_encode(&Sha256::digest(der))
}

/// Extract the DER bytes of the first CERTIFICATE block in a PEM string.
pub fn pem_to_der(cert_pem: &str) -> Result<Vec<u8>> {
    let mut reader = std::io::Cursor::new(cert_pem.as_bytes());
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| err(format!("PEM parse failed: {e}")))?;
    certs
        .into_iter()
        .next()
        .map(|c| c.to_vec())
        .ok_or_else(|| err("no certificate found in PEM"))
}

/// Encode DER certificate bytes as a PEM block (64-char lines).
pub fn der_to_pem(der: &[u8]) -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Make a device name safe as a DNS-SD instance name: a DNS-SD
/// instance is a single DNS label, so an embedded dot is invalid.
/// macOS hostnames carry a trailing `.local` (`MacBook-Air.local`),
/// which used to be passed through unchanged and produced the
/// unresolvable service name `MacBook-Air.local._macwinsync._tcp.local.`
/// — the Mac never appeared in mDNS browsing (v0.3.2). Take the first
/// label; fall back to `MacWinSync` when nothing is left.
pub fn sanitize_device_name(raw: &str) -> String {
    let first = raw.split('.').next().unwrap_or("").trim();
    if first.is_empty() {
        "MacWinSync".to_string()
    } else {
        first.to_string()
    }
}

/// Default device name: the real hostname (not env vars — launchd/GUI
/// launches do not set HOSTNAME, so env lookup gave every Mac the same
/// fallback name; finding 13). Sanitized (v0.3.2): a macOS hostname
/// like `MacBook-Air.local` is not a valid DNS-SD instance name.
pub fn default_device_name() -> String {
    let raw = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "MacWinSync".to_string());
    sanitize_device_name(&raw)
}

/// Local data directory for this app (per OS conventions).
pub fn data_dir() -> PathBuf {
    if let Some(d) = dirs::data_dir() {
        return d.join("MacWinSync");
    }
    PathBuf::from(".macwinsync")
}

/// The pre-v0.4.1 sync folder: `~/Documents/MacWinSync`.
///
/// On macOS that tree is TCC-guarded (Documents is a privacy location):
/// the first access raises a consent prompt, and a denied or
/// half-granted answer makes renames and directory scans fail or
/// stall — which in turn piles up sync connections. v0.4.1 moved the
/// default out of there. This function stays so startup can migrate an
/// existing folder instead of orphaning the user's files.
pub fn legacy_sync_folder() -> PathBuf {
    dirs::document_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MacWinSync")
}

/// Default sync folder. macOS: `~/MacWinSync`, outside the TCC-guarded
/// `~/Documents` tree (see [`legacy_sync_folder`]). Windows keeps
/// `~/Documents/MacWinSync`: no TCC there, and existing installs must
/// not have their files move under them.
pub fn default_sync_folder() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        return dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("MacWinSync");
    }
    #[cfg(not(target_os = "macos"))]
    {
        legacy_sync_folder()
    }
}

/// Parse a PEM private key into rustls' PrivateKeyDer.
pub fn private_key_from_pem(key_pem: &str) -> Result<rustls::pki_types::PrivateKeyDer<'static>> {
    let mut reader = std::io::Cursor::new(key_pem.as_bytes());
    rustls_pemfile::private_key(&mut reader)
        .map_err(|e| err(format!("private key parse failed: {e}")))?
        .ok_or_else(|| err("no private key found in PEM"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_device_name_strips_macos_local_suffix() {
        assert_eq!(sanitize_device_name("MacBook-Air.local"), "MacBook-Air");
    }

    #[test]
    fn sanitize_device_name_leaves_plain_names_alone() {
        assert_eq!(sanitize_device_name("DESKTOP-RNBV6M6"), "DESKTOP-RNBV6M6");
    }

    #[test]
    fn sanitize_device_name_takes_first_label_only() {
        assert_eq!(sanitize_device_name("foo.bar.local"), "foo");
    }

    #[test]
    fn sanitize_device_name_falls_back_when_nothing_left() {
        assert_eq!(sanitize_device_name(""), "MacWinSync");
        assert_eq!(sanitize_device_name("..."), "MacWinSync");
        assert_eq!(sanitize_device_name(".local"), "MacWinSync");
        assert_eq!(sanitize_device_name("   "), "MacWinSync");
        assert_eq!(sanitize_device_name("  MacBook-Air.local  "), "MacBook-Air");
    }

    /// v0.4.1: the macOS default must not live under `~/Documents`,
    /// which TCC guards (scans/renames stall there).
    #[cfg(target_os = "macos")]
    #[test]
    fn default_sync_folder_on_macos_is_outside_documents() {
        let folder = default_sync_folder();
        assert_eq!(folder.file_name().unwrap(), "MacWinSync");
        let text = folder.to_string_lossy();
        assert!(
            !text.contains("/Documents/"),
            "default sync folder must not be under ~/Documents: {text}"
        );
        assert_eq!(folder, dirs::home_dir().unwrap().join("MacWinSync"));
    }

    /// Windows is unaffected: it keeps the historical Documents folder.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn default_sync_folder_on_windows_keeps_documents() {
        assert_eq!(default_sync_folder(), legacy_sync_folder());
    }
}
