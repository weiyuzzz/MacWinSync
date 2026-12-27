//! Local persistence: device id + paired devices, stored as JSON with
//! atomic writes (temp file + rename).

use crate::filesync::FileSyncState;
use crate::{err, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
}

/// One remembered address for a peer (Phase 1, #2): the socket
/// address plus the wall-clock ms it last answered at. The list is
/// kept most-recent-success first, so after a DHCP change the new
/// address is tried before the stale one — the old code remembered
/// only the last dial's full address list, in dial order, with no
/// recency at all.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RememberedAddr {
    pub addr: String,
    /// ms the peer last answered at this address, 0 when unknown
    /// (legacy entries written before timestamps existed).
    #[serde(default)]
    pub last_ok_ms: u64,
}

/// Cap on remembered addresses per peer: bounds `paired.json`
/// growth when a peer roams across many networks.
pub const MAX_REMEMBERED_ADDRS: usize = 8;

/// Quiet window for re-recording the same address (ms): a probe
/// success every 30 s must not rewrite `paired.json` every 30 s —
/// the file is rewritten atomically (temp + rename + fsync), so a
/// write per probe would be silly.
const REMEMBER_QUIET_MS: u64 = 60_000;

/// Merge a newly proven address into the remembered list (pure,
/// Phase 1 #2): the proven address moves to the front with the
/// current timestamp, every other entry keeps its own timestamp,
/// the list stays most-recent-first and is capped. When the same
/// address is already front and was proven within the quiet
/// window, the list is returned unchanged — the caller then skips
/// the disk write.
pub fn merge_remembered(
    existing: &[RememberedAddr],
    addr: &str,
    now_ms: u64,
) -> Vec<RememberedAddr> {
    if let Some(front) = existing.first() {
        if front.addr == addr && now_ms.saturating_sub(front.last_ok_ms) < REMEMBER_QUIET_MS {
            return existing.to_vec();
        }
    }
    let mut merged = vec![RememberedAddr {
        addr: addr.to_string(),
        last_ok_ms: now_ms,
    }];
    for e in existing {
        if e.addr != addr {
            merged.push(e.clone());
        }
    }
    merged.truncate(MAX_REMEMBERED_ADDRS);
    merged
}

/// Accept a legacy `last_addrs` written as plain `"ip:port"`
/// strings (pre-Phase-1 builds) as well as the new stamped
/// objects. Legacy entries load with `last_ok_ms = 0`, so they
/// sort last until the peer answers at them again.
fn de_last_addrs<'de, D>(deserializer: D) -> std::result::Result<Vec<RememberedAddr>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Legacy(String),
        Stamped(RememberedAddr),
    }
    let entries = Vec::<Entry>::deserialize(deserializer)?;
    Ok(entries
        .into_iter()
        .map(|e| match e {
            Entry::Legacy(addr) => RememberedAddr {
                addr,
                last_ok_ms: 0,
            },
            Entry::Stamped(r) => r,
        })
        .collect())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    /// SHA-256 fingerprint of the peer's certificate (hex).
    pub fingerprint: String,
    pub last_seen_ms: u64,
    /// Socket addresses this peer was last reached at (v0.4.2,
    /// timestamped + recency-sorted in Phase 1, #2), as
    /// `RememberedAddr` values. mDNS is the primary way to find a peer,
    /// but it is not always available: Windows machines with a
    /// restrictive/absent inbound firewall rule set drop mDNS replies
    /// entirely, and then a paired device becomes permanently
    /// unreachable even though it is up and its ports are open.
    /// Remembering the last known address gives the dialer a fallback
    /// that does not depend on discovery.
    #[serde(default, deserialize_with = "de_last_addrs")]
    pub last_addrs: Vec<RememberedAddr>,
}

/// User settings: sync folder override + auto-start preference.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncSettings {
    /// Custom sync folder; None means the default `~/Documents/MacWinSync`.
    #[serde(default)]
    pub sync_folder: Option<PathBuf>,
    /// Start at login (v0.4). This is the user's preference; the OS
    /// mechanism (LaunchAgent plist / Run key / .desktop file) is the
    /// source of truth — the app syncs this field from it on startup,
    /// so a plist deleted by hand turns the preference off instead of
    /// being silently recreated.
    #[serde(default)]
    pub auto_start: bool,
    /// Pause clipboard-history recording (Phase 2, Issue #5).
    /// Default false: recording on, as before.
    #[serde(default)]
    pub history_paused: bool,
    /// Do not record text that looks like a secret (password, token,
    /// private key — see `history::looks_like_secret`) (Phase 2,
    /// Issue #5). Default true: this is the one intentional
    /// behaviour change in #5 — a clip that looks like a credential
    /// no longer lands in history.json. Ordinary clips are
    /// unaffected, the drop is counted in the status window, and the
    /// filter can be turned off in settings.
    #[serde(default = "default_true")]
    pub history_filter_secrets: bool,
    /// Auto-expire history entries older than this many hours
    /// (Phase 2, Issue #5). 0 means "never expire" — the pre-#5
    /// behaviour, so retention is opt-in; set 24 for a day.
    #[serde(default)]
    pub history_retention_hours: u64,
    /// Persist the offline clipboard item for re-send after a restart
    /// (Phase 3, #11) — Round 2, #39 splits this off from history:
    /// turning it off means a copy made while no peer is reachable is
    /// simply lost on restart, and any stored pending item is
    /// discarded. Default true: the pre-#39 behaviour.
    #[serde(default = "default_true")]
    pub offline_clipboard_recovery: bool,
    /// Apply the secret filter to the offline pending item too
    /// (Round 2, #39): a clip that looks like a password/token is
    /// not persisted for re-send. History had this filter since #5;
    /// the pending path did not — a secret copied while offline was
    /// written to disk unfiltered. Default true.
    #[serde(default = "default_true")]
    pub pending_filter_secrets: bool,
}

/// Serde default for a field whose default is true: `#[serde(default)]`
/// would give false (bool's Default), which would disagree with
/// `SyncSettings::default()` for settings.json files written before
/// the field existed.
fn default_true() -> bool {
    true
}

impl Default for SyncSettings {
    fn default() -> Self {
        Self {
            sync_folder: None,
            auto_start: false,
            history_paused: false,
            history_filter_secrets: true,
            history_retention_hours: 0,
            offline_clipboard_recovery: true,
            pending_filter_secrets: true,
        }
    }
}

impl SyncSettings {
    /// Auto-expiry for history entries, in ms. `None` means "never
    /// expire" (the pre-#5 behaviour): retention is opt-in.
    pub fn history_max_age_ms(&self) -> Option<u64> {
        if self.history_retention_hours == 0 {
            None
        } else {
            Some(self.history_retention_hours.saturating_mul(3_600_000))
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        let store = Self { dir };
        // Best-effort cleanup of stale atomic-write temp files from
        // crashed runs (NEW-7).
        if let Ok(entries) = fs::read_dir(&store.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') && name.ends_with(".tmp") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        store
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        Ok(())
    }

    fn atomic_write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        self.atomic_write_mode(name, bytes, None, false)
    }

    /// Atomic write for private files (identity key, history):
    /// Unix mode 0600 + a Windows current-user-only ACL (Phase 2,
    /// Issue #5). See `atomic_write_mode` for where the restriction
    /// is applied.
    pub(crate) fn atomic_write_private(&self, name: &str, bytes: &[u8]) -> Result<()> {
        self.atomic_write_mode(name, bytes, Some(0o600), true)
    }

    /// Atomic write (temp file + rename), with fsync for durability and
    /// an optional Unix mode applied to the temp file *before* the rename
    /// (so a private key is never briefly world-readable).
    /// Named `_mode` because on non-Unix targets the value is never read
    /// (the `#[cfg(unix)]` use below is compiled out) — plain `mode`
    /// trips clippy's unused-variable lint on the Windows job.
    /// `_private` is the same story in reverse: on Windows it applies
    /// the current-user-only ACL to the temp file before any secret
    /// bytes are written (the rename preserves the file's own security
    /// descriptor, so the destination inherits the restriction); on
    /// Unix the mode above already covers it and the flag is unused.
    fn atomic_write_mode(
        &self,
        name: &str,
        bytes: &[u8],
        _mode: Option<u32>,
        _private: bool,
    ) -> Result<()> {
        use std::io::Write as _;
        self.ensure_dir()?;
        // Uniqueness: pid + ms + random + a process-wide counter.
        // pid+ms alone can collide between two threads in one process.
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = format!(
            ".{name}.{}.{}.{}.{}.tmp",
            std::process::id(),
            crate::now_ms(),
            rand::random::<u64>(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let tmp = self.dir.join(unique);
        let dst = self.dir.join(name);
        {
            let mut f = fs::File::create(&tmp)?;
            #[cfg(unix)]
            if let Some(m) = _mode {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(m))?;
            }
            #[cfg(windows)]
            if _private {
                // Apply the ACL to the temp file BEFORE any secret
                // bytes are written (Phase 2, #5): the rename
                // preserves the file's own security descriptor, so
                // the destination inherits the restriction and the
                // secret is never briefly world-readable. A failure
                // is logged loudly and the write continues — losing
                // the identity key or the history over an ACL quirk
                // (e.g. a data dir on a FAT volume, which has no
                // ACLs) would be worse than a loose ACL, but it must
                // never fail silently.
                if let Err(e) = crate::acl::restrict_to_current_user(&tmp) {
                    crate::diag(format!(
                        "MacWinSync: WARNING failed to restrict {name} to the current user: {e}"
                    ));
                }
            }
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &dst)?;
        // Fsync the directory so the rename itself is crash-durable:
        // without this, the file fsync above only covers the contents.
        #[cfg(unix)]
        {
            if let Ok(dir) = fs::File::open(&self.dir) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let p = self.dir.join(name);
        match fs::read(&p) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Read a protected file (Round 2, #39) and return its plaintext
    /// plus whether it was a legacy plaintext file (needs migration).
    /// Missing file → None. An encrypted blob that fails to decrypt,
    /// or bytes that are neither encrypted nor (for the caller's JSON
    /// parse) usable, also give None — callers treat that as "no
    /// data", exactly like a corrupt file today.
    fn load_protected_bytes(&self, name: &str) -> Option<(Vec<u8>, bool)> {
        let bytes = match self.read(name) {
            Ok(Some(b)) => b,
            _ => return None,
        };
        if crate::protected::is_encrypted(&bytes) {
            match crate::protected::decrypt(self, &bytes) {
                Ok(plain) => Some((plain, false)),
                Err(e) => {
                    crate::diag(format!(
                        "MacWinSync: cannot decrypt {name} ({e}); treating as empty"
                    ));
                    None
                }
            }
        } else {
            // Legacy plaintext (pre-#39): still readable, migrated
            // by the caller on the next save.
            Some((bytes, true))
        }
    }

    /// Load the clipboard history (v0.4); missing or corrupt file
    /// means an empty history, never a startup failure — history is
    /// a convenience, not state the app depends on. A legacy
    /// plaintext file is migrated to protected storage on load
    /// (Round 2, #39).
    pub fn load_history(&self) -> Vec<crate::history::HistoryEntry> {
        match self.load_protected_bytes("history.json") {
            Some((plain, was_legacy)) => {
                let entries: Vec<crate::history::HistoryEntry> =
                    serde_json::from_slice(&plain).unwrap_or_default();
                if was_legacy {
                    // Best-effort: a failed re-save leaves the
                    // plaintext file, which still loads next time.
                    if self.save_history(&entries).is_ok() {
                        crate::diag(
                            "MacWinSync: migrated legacy plaintext history.json \
                             to protected storage",
                        );
                    }
                }
                entries
            }
            None => Vec::new(),
        }
    }

    /// Save the clipboard history (Phase 2, Issue #5: a private
    /// write — 0600 on Unix, current-user-only ACL on Windows —
    /// because history holds clipboard contents, passwords included).
    /// Round 2, #39: the bytes are encrypted first (see
    /// `protected`), so a stolen data dir no longer yields plaintext
    /// clips. An encryption failure is an error, never a silent
    /// plaintext write.
    pub fn save_history(&self, entries: &[crate::history::HistoryEntry]) -> Result<()> {
        let plain = serde_json::to_vec(entries)?;
        let bytes = crate::protected::encrypt(self, &plain)?;
        self.atomic_write_private("history.json", &bytes)
    }

    /// Clear the clipboard history (Round 2, #39): write an empty
    /// history and verify it reads back empty, so the caller gets
    /// reliable feedback instead of the old fire-and-forget `let _ =`.
    /// The in-memory list is the caller's job — it holds the history
    /// lock across the clear + this write, so a concurrent record
    /// cannot resurrect entries (see `clear_history` in commands).
    pub fn clear_history(&self) -> Result<()> {
        self.save_history(&[])?;
        if !self.load_history().is_empty() {
            return Err(err(
                "history clear did not persist: history.json still reads back non-empty",
            ));
        }
        Ok(())
    }

    /// Load the last clipboard envelope that was queued for sending
    /// but not yet known delivered (Phase 3, #11). Missing or
    /// corrupt file means nothing pending — never a startup
    /// failure. Only ever one envelope: the latest queued copy
    /// ("latest wins" — the outbox is not an unbounded queue).
    /// Bounded by the wire caps (text <= 1 MiB, image <= 2 MiB
    /// PNG); images are kept as-is, one at most, never accumulated.
    /// A legacy plaintext file is migrated to protected storage on
    /// load (Round 2, #39).
    pub fn load_pending_clipboard(&self) -> Option<crate::protocol::Envelope> {
        let (plain, was_legacy) = self.load_protected_bytes("pending-clipboard.json")?;
        let env: crate::protocol::Envelope = serde_json::from_slice(&plain).ok()?;
        if was_legacy {
            let _ = self.save_pending_clipboard(&env);
        }
        Some(env)
    }

    /// Persist the latest queued clipboard envelope (Phase 3, #11),
    /// overwriting any earlier one. A private write, like history:
    /// the envelope can hold a password or token the user copied.
    /// Round 2, #39: the bytes are encrypted first (see
    /// `protected`); an encryption failure is an error, never a
    /// silent plaintext write.
    pub fn save_pending_clipboard(&self, env: &crate::protocol::Envelope) -> Result<()> {
        let plain = serde_json::to_vec(env)?;
        let bytes = crate::protected::encrypt(self, &plain)?;
        self.atomic_write_private("pending-clipboard.json", &bytes)
    }

    /// Forget the persisted pending clipboard item, once no peer
    /// outbox still holds it (delivered, dropped, or pruned).
    /// Returns Err when the file could not be removed or is still
    /// there afterwards (Round 2, #39) — the sender logs it instead
    /// of assuming the item is gone. A missing file is already
    /// forgotten, not an error.
    pub fn clear_pending_clipboard(&self) -> Result<()> {
        match fs::remove_file(self.dir.join("pending-clipboard.json")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if self.dir.join("pending-clipboard.json").exists() {
            return Err(err("pending clipboard file is still present after clear"));
        }
        Ok(())
    }

    /// Load the device record, or create + persist a fresh one.
    /// The name is sanitized like everywhere else (v0.3.2): a future
    /// caller must not be able to store a dotted hostname again, and
    /// a legacy stored name is normalized on load, mirroring the
    /// migration in `identity_from_pems`.
    pub fn device_or_create(&self, name: &str) -> Result<DeviceRecord> {
        if let Some(bytes) = self.read("device.json")? {
            let mut rec: DeviceRecord = serde_json::from_slice(&bytes)?;
            let clean_name = crate::device::sanitize_device_name(&rec.name);
            if clean_name != rec.name {
                rec.name = clean_name;
                let _ = self.save_device(&rec);
            }
            return Ok(rec);
        }
        let rec = DeviceRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name: crate::device::sanitize_device_name(name),
        };
        self.save_device(&rec)?;
        Ok(rec)
    }

    pub fn save_device(&self, rec: &DeviceRecord) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(rec)?;
        self.atomic_write("device.json", &bytes)
    }

    /// Load user settings; missing file means defaults.
    pub fn load_settings(&self) -> Result<SyncSettings> {
        match self.read("settings.json")? {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
            None => Ok(SyncSettings::default()),
        }
    }

    pub fn save_settings(&self, settings: &SyncSettings) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(settings)?;
        self.atomic_write("settings.json", &bytes)
    }

    pub fn load_paired(&self) -> Result<Vec<PairedDevice>> {
        match self.read("paired.json")? {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
            None => Ok(Vec::new()),
        }
    }

    pub fn save_paired(&self, devices: &[PairedDevice]) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(devices)?;
        self.atomic_write("paired.json", &bytes)
    }

    /// Add or replace a paired device (matched by id).
    pub fn upsert_paired(&self, device: PairedDevice) -> Result<Vec<PairedDevice>> {
        let mut list = self.load_paired()?;
        if let Some(existing) = list.iter_mut().find(|d| d.id == device.id) {
            *existing = device;
        } else {
            list.push(device);
        }
        self.save_paired(&list)?;
        Ok(list)
    }

    pub fn remove_paired(&self, id: &str) -> Result<Vec<PairedDevice>> {
        let mut list = self.load_paired()?;
        list.retain(|d| d.id != id);
        self.save_paired(&list)?;
        // Do not leave a stale cert behind for a removed peer.
        let _ = fs::remove_file(self.dir.join(format!("{id}.pem")));
        Ok(list)
    }

    /// Record that a peer just answered at `addr` (Phase 1, #2).
    ///
    /// The proven address moves to the front of the remembered
    /// list with a fresh timestamp; the rest keep theirs, so the
    /// list is most-recent-success first instead of "the last
    /// dial's full address list in dial order". Returns false (and
    /// writes nothing) when the list is unchanged — e.g. a probe
    /// re-proving the same front address inside the quiet window —
    /// or when the id is unknown: an unpaired peer has no record
    /// to carry addresses, and inventing one would be a phantom
    /// device.
    pub fn note_peer_addr_ok(&self, id: &str, addr: &std::net::SocketAddr) -> Result<bool> {
        let mut list = self.load_paired()?;
        let Some(peer) = list.iter_mut().find(|d| d.id == id) else {
            return Ok(false);
        };
        let merged = merge_remembered(&peer.last_addrs, &addr.to_string(), crate::now_ms());
        if merged == peer.last_addrs {
            return Ok(false);
        }
        peer.last_addrs = merged;
        self.save_paired(&list)?;
        Ok(true)
    }

    /// Addresses remembered for a peer, as socket addresses, in
    /// stored order — most recently proven first. Used when
    /// discovery has nothing (firewall blocking mDNS, peer on another
    /// subnet, mDNS cache expired).
    pub fn peer_addrs(&self, id: &str) -> Vec<std::net::SocketAddr> {
        self.load_paired()
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.id == id)
            .map(|d| {
                d.last_addrs
                    .iter()
                    .filter_map(|r| r.addr.parse::<std::net::SocketAddr>().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Load the identity PEMs, or generate + persist a fresh identity.
    /// Both files are written atomically (finding 8); on load the key is
    /// validated against the cert — a corrupt or mismatched pair is
    /// regenerated loudly instead of silently breaking every pairing.
    /// The key is a private write (Phase 2, Issue #5): 0600 on Unix,
    /// current-user-only ACL on Windows. The cert is public by
    /// design and keeps the plain write.
    pub fn identity_or_create(&self, name: &str) -> Result<crate::device::DeviceIdentity> {
        let cert_path = self.dir.join("identity.pem");
        let key_path = self.dir.join("identity_key.pem");
        if cert_path.exists() && key_path.exists() {
            let cert_pem = fs::read_to_string(&cert_path)?;
            let key_pem = fs::read_to_string(&key_path)?;
            if let Ok(identity) = self.identity_from_pems(name, &cert_pem, &key_pem) {
                return Ok(identity);
            }
            crate::diag("MacWinSync: stored identity is corrupt/mismatched; regenerating");
        }
        let identity = crate::device::DeviceIdentity::generate(name)?;
        self.atomic_write_mode("identity.pem", identity.cert_pem.as_bytes(), None, false)?;
        self.atomic_write_private("identity_key.pem", identity.key_pem.as_bytes())?;
        // Keep device.json id in sync with the identity id.
        let rec = DeviceRecord {
            id: identity.id.clone(),
            name: name.to_string(),
        };
        self.save_device(&rec)?;
        Ok(identity)
    }

    /// Validate stored PEMs: cert must parse, key must parse, and the key
    /// must match the cert (checked by building a TLS server config,
    /// which fails on mismatch). A no-client-auth config is used here —
    /// the pinned-client verifier would need a non-empty root store
    /// just to construct, which is unrelated to key/cert validity.
    fn identity_from_pems(
        &self,
        name: &str,
        cert_pem: &str,
        key_pem: &str,
    ) -> Result<crate::device::DeviceIdentity> {
        crate::device::fingerprint_of_pem(cert_pem)?;
        // The id must come from the stored device record, not a fresh
        // one: a regenerated id would no longer match the cert's CN or
        // the id peers paired with. If device.json is gone, the whole
        // identity is regenerated by the caller.
        let mut rec: DeviceRecord = match self.read("device.json")? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => return Err(crate::err("device record missing; regenerate identity")),
        };
        // v0.3.2 migration: a stored name from a macOS hostname
        // (`MacBook-Air.local`) is not a valid DNS-SD instance name.
        // Normalize it and write it back so the stale dotted name
        // does not linger in device.json. Pairing is keyed by id +
        // cert fingerprint, so a display-name change cannot break it.
        // Best-effort: the in-memory identity already uses the
        // sanitized name passed in by the caller, so a failed write
        // must not fail startup.
        let clean_name = crate::device::sanitize_device_name(&rec.name);
        if clean_name != rec.name {
            rec.name = clean_name;
            let _ = self.save_device(&rec);
        }
        let identity = crate::device::DeviceIdentity {
            id: rec.id,
            name: name.to_string(),
            cert_pem: cert_pem.to_string(),
            key_pem: key_pem.to_string(),
        };
        crate::transport::build_validation_server_config(&identity)?;
        Ok(identity)
    }

    /// Look up a paired device's fingerprint by id.
    pub fn fingerprint_for(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .load_paired()?
            .into_iter()
            .find(|d| d.id == id)
            .map(|d| d.fingerprint))
    }

    /// Persist a peer's full certificate PEM (needed to build the TLS
    /// trust store later). Fingerprints alone cannot verify a cert.
    /// The PEM is validated before it is persisted (finding 10).
    pub fn save_peer_cert(&self, id: &str, cert_pem: &str) -> Result<()> {
        crate::device::fingerprint_of_pem(cert_pem)?;
        self.atomic_write(&format!("{id}.pem"), cert_pem.as_bytes())
    }

    pub fn load_peer_cert(&self, id: &str) -> Option<String> {
        fs::read_to_string(self.dir.join(format!("{id}.pem"))).ok()
    }

    /// Delete tombstones (v0.2 file sync): path -> deletion ms.
    /// Legacy (Round 2, #38): tombstones now live inside the
    /// per-directory `FileSyncState` (`save_filesync_state`), and
    /// `tombstones.json` is only read once, to migrate an old
    /// install's deletes into the current root's baseline. There is
    /// deliberately no `save_tombstones` anymore — a second writer
    /// for the same data would split the source of truth.
    pub fn load_tombstones(&self) -> Result<HashMap<String, u64>> {
        match self.read("tombstones.json")? {
            Some(b) => serde_json::from_slice(&b).map_err(|e| err(e.to_string())),
            None => Ok(HashMap::new()),
        }
    }

    /// The per-directory file-sync baselines (Round 2, #38), one
    /// `FileSyncState` per sync folder, keyed by the canonical root
    /// path string in a single `filesync-state.json`. Each folder
    /// keeps its own tombstones, agreement history, and resume index,
    /// so a root switch can never apply the old folder's deletes to
    /// the new one.
    pub fn save_filesync_state(&self, root: &Path, state: &FileSyncState) -> Result<()> {
        let mut all = self.load_all_filesync_states()?;
        all.insert(Self::filesync_state_key(root), state.clone());
        let bytes = serde_json::to_vec(&all).map_err(|e| err(e.to_string()))?;
        self.atomic_write("filesync-state.json", &bytes)
    }

    /// Load the baseline for one sync folder (Round 2, #38). None
    /// when no baseline was ever saved for this root — the caller
    /// falls back to the legacy `tombstones.json` migration. A
    /// corrupt `filesync-state.json` is an error, never a silent
    /// empty baseline: the caller logs it and treats the folder as
    /// having no baseline.
    pub fn load_filesync_state(&self, root: &Path) -> Result<Option<FileSyncState>> {
        Ok(self
            .load_all_filesync_states()?
            .remove(&Self::filesync_state_key(root)))
    }

    fn load_all_filesync_states(&self) -> Result<HashMap<String, FileSyncState>> {
        match self.read("filesync-state.json")? {
            Some(b) => serde_json::from_slice(&b).map_err(|e| err(e.to_string())),
            None => Ok(HashMap::new()),
        }
    }

    /// The map key for one root: its canonical path when the folder
    /// exists, the path as given otherwise. Canonicalising keeps one
    /// folder from accumulating two baselines under different
    /// spellings (`~/MacWinSync` vs `/Users/x/MacWinSync`).
    fn filesync_state_key(root: &Path) -> String {
        std::fs::canonicalize(root)
            .unwrap_or_else(|_| root.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    /// All pinned peer cert PEMs, for building TLS configs. A paired peer
    /// whose cert is missing/unparseable is skipped with a loud warning
    /// (finding 9/10) instead of silently dropping the peer or killing
    /// the whole trust store.
    pub fn peer_cert_pems(&self) -> Result<Vec<String>> {
        let mut pems = Vec::new();
        for peer in self.load_paired()? {
            match self.load_peer_cert(&peer.id) {
                Some(pem) => match crate::device::fingerprint_of_pem(&pem) {
                    Ok(fp) if fp == peer.fingerprint => pems.push(pem),
                    Ok(_) => crate::diag(format!(
                        "MacWinSync: peer {} cert does not match pinned fingerprint; skipping",
                        peer.id
                    )),
                    Err(_) => crate::diag(format!(
                        "MacWinSync: peer {} cert is unparseable; skipping",
                        peer.id
                    )),
                },
                None => crate::diag(format!(
                    "MacWinSync: paired peer {} has no stored certificate; skipping",
                    peer.id
                )),
            }
        }
        Ok(pems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        (dir, store)
    }

    #[test]
    fn device_record_survives_reload() {
        let (_d, s) = tmp_store();
        let rec = s.device_or_create("TestMac").unwrap();
        let again = s.device_or_create("TestMac").unwrap();
        assert_eq!(rec, again);
    }

    #[test]
    fn pending_clipboard_round_trip_and_clear() {
        // Phase 3, #11: the latest queued clipboard envelope
        // survives a restart and is forgotten once delivered.
        let (_d, s) = tmp_store();
        assert!(s.load_pending_clipboard().is_none());
        let env = crate::protocol::Envelope::clipboard_text("device-a", 1, 1000, "unsent copy");
        s.save_pending_clipboard(&env).unwrap();
        assert_eq!(s.load_pending_clipboard().as_ref(), Some(&env));
        // A newer copy overwrites the older one (latest wins).
        let newer = crate::protocol::Envelope::clipboard_text("device-a", 2, 2000, "newer copy");
        s.save_pending_clipboard(&newer).unwrap();
        assert_eq!(s.load_pending_clipboard().as_ref(), Some(&newer));
        s.clear_pending_clipboard().unwrap();
        assert!(s.load_pending_clipboard().is_none());
        // Clearing twice is fine.
        s.clear_pending_clipboard().unwrap();
    }

    #[test]
    fn pending_clipboard_image_round_trip() {
        // Images persist too, but only the one latest envelope —
        // never an unbounded pile of payloads.
        let (_d, s) = tmp_store();
        let png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        let env = crate::protocol::Envelope::clipboard_image("device-a", 1, 1000, &png);
        s.save_pending_clipboard(&env).unwrap();
        assert_eq!(s.load_pending_clipboard().as_ref(), Some(&env));
    }

    #[test]
    fn pending_clipboard_corrupt_file_loads_as_none() {
        // A corrupt pending file must not fail startup: it loads
        // as "nothing pending", like a corrupt history file.
        let (_d, s) = tmp_store();
        std::fs::write(s.dir.join("pending-clipboard.json"), b"{not json").unwrap();
        assert!(s.load_pending_clipboard().is_none());
    }

    #[test]
    fn paired_upsert_replaces_by_id() {
        let (_d, s) = tmp_store();
        let dev = PairedDevice {
            id: "peer-1".into(),
            name: "Win".into(),
            fingerprint: "aa".into(),
            last_seen_ms: 1,
            last_addrs: Vec::new(),
        };
        s.upsert_paired(dev.clone()).unwrap();
        let updated = PairedDevice {
            fingerprint: "bb".into(),
            ..dev
        };
        let list = s.upsert_paired(updated).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].fingerprint, "bb");
        assert_eq!(s.remove_paired("peer-1").unwrap().len(), 0);
    }

    #[test]
    fn legacy_paired_json_without_addrs_still_loads() {
        // v0.4.2 added `last_addrs`. A paired.json written by an older
        // build has no such field; it must load, not fail.
        let (dir, s) = tmp_store();
        std::fs::write(
            dir.path().join("paired.json"),
            r#"[{"id":"p1","name":"Mac","fingerprint":"aa","last_seen_ms":5}]"#,
        )
        .unwrap();
        let list = s.load_paired().unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].last_addrs.is_empty());
    }

    #[test]
    fn peer_addrs_round_trip_and_skip_unknown() {
        let (_d, s) = tmp_store();
        s.upsert_paired(PairedDevice {
            id: "peer-1".into(),
            name: "Mac".into(),
            fingerprint: "aa".into(),
            last_seen_ms: 1,
            last_addrs: Vec::new(),
        })
        .unwrap();

        let addr: std::net::SocketAddr = "192.168.31.166:53318".parse().unwrap();
        assert!(s.note_peer_addr_ok("peer-1", &addr).unwrap());
        // Re-proving the same front address inside the quiet window:
        // no rewrite, no error.
        assert!(!s.note_peer_addr_ok("peer-1", &addr).unwrap());

        let parsed = s.peer_addrs("peer-1");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].port(), 53318);

        // Unknown id: no phantom record is invented.
        assert!(!s.note_peer_addr_ok("nope", &addr).unwrap());
        assert_eq!(s.load_paired().unwrap().len(), 1);
        assert!(s.peer_addrs("nope").is_empty());
    }

    #[test]
    fn legacy_last_addrs_strings_load_with_zero_timestamp() {
        // Pre-Phase-1 builds wrote `last_addrs` as plain strings.
        // They must load (timestamp unknown -> 0, sorts last) and
        // `peer_addrs` must still return them.
        let (dir, s) = tmp_store();
        std::fs::write(
            dir.path().join("paired.json"),
            r#"[{"id":"p1","name":"Mac","fingerprint":"aa","last_seen_ms":5,"last_addrs":["192.168.1.9:53318","bad-addr"]}]"#,
        )
        .unwrap();
        let list = s.load_paired().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].last_addrs.len(), 2);
        assert_eq!(list[0].last_addrs[0].addr, "192.168.1.9:53318");
        assert_eq!(list[0].last_addrs[0].last_ok_ms, 0);
        // Unparseable entries are dropped by peer_addrs.
        assert_eq!(s.peer_addrs("p1").len(), 1);
        // A new success at the legacy address stamps it and keeps it.
        let addr: std::net::SocketAddr = "192.168.1.9:53318".parse().unwrap();
        assert!(s.note_peer_addr_ok("p1", &addr).unwrap());
        assert!(s.load_paired().unwrap()[0].last_addrs[0].last_ok_ms > 0);
    }

    #[test]
    fn merge_remembered_puts_new_success_first_and_caps() {
        let old = vec![
            RememberedAddr {
                addr: "192.168.1.2:53318".into(),
                last_ok_ms: 100,
            },
            RememberedAddr {
                addr: "192.168.1.3:53318".into(),
                last_ok_ms: 50,
            },
        ];
        // A success at a new address jumps to the front; the rest
        // keep their timestamps and order.
        let merged = merge_remembered(&old, "192.168.1.9:53318", 1000);
        assert_eq!(merged[0].addr, "192.168.1.9:53318");
        assert_eq!(merged[0].last_ok_ms, 1000);
        assert_eq!(merged[1].addr, "192.168.1.2:53318");
        assert_eq!(merged[1].last_ok_ms, 100);
        // Re-proving an old address moves it to the front with a
        // fresh timestamp instead of duplicating it.
        let merged = merge_remembered(&merged, "192.168.1.3:53318", 2000);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].addr, "192.168.1.3:53318");
        assert_eq!(merged[0].last_ok_ms, 2000);
        // Same front address inside the quiet window: unchanged.
        let same = merge_remembered(&merged, "192.168.1.3:53318", 2050);
        assert_eq!(same, merged);
        // Cap: a long roaming history is truncated, freshest kept.
        let mut many: Vec<RememberedAddr> = (0..12)
            .map(|i| RememberedAddr {
                addr: format!("192.168.1.{i}:53318"),
                last_ok_ms: i as u64,
            })
            .collect();
        many.reverse(); // front is freshest
        let capped = merge_remembered(&many, "10.0.0.1:53318", 9999);
        assert_eq!(capped.len(), MAX_REMEMBERED_ADDRS);
        assert_eq!(capped[0].addr, "10.0.0.1:53318");
    }

    #[test]
    fn identity_generated_once_and_reused() {
        let (_d, s) = tmp_store();
        let a = s.identity_or_create("TestMac").unwrap();
        let b = s.identity_or_create("TestMac").unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(a.cert_pem, b.cert_pem);
        // The private key bytes must be preserved across loads: any
        // key migration that regenerated the key would break every
        // pairing (Phase 2, #5 — the keychain follow-up must pass
        // this same property).
        assert_eq!(a.key_pem, b.key_pem);
        assert!(!a.fingerprint().unwrap().is_empty());
    }

    #[test]
    fn history_settings_defaults_do_not_change_behaviour_except_filter() {
        // Fresh defaults: recording on, no expiry — the pre-#5
        // behaviour. The one intentional change is the secret filter,
        // on by default (documented in the struct docs + PR).
        let s = SyncSettings::default();
        assert!(!s.history_paused);
        assert!(s.history_filter_secrets);
        assert_eq!(s.history_retention_hours, 0);
        assert_eq!(s.history_max_age_ms(), None);
        // 24 h retention is 86_400_000 ms.
        let day = SyncSettings {
            history_retention_hours: 24,
            ..SyncSettings::default()
        };
        assert_eq!(day.history_max_age_ms(), Some(24 * 3_600_000));
    }

    #[test]
    fn history_settings_old_json_without_new_fields_loads() {
        // A settings.json written before #5 has none of the history
        // fields: it must load, and the secret filter must come out
        // ON (the serde default), matching SyncSettings::default() —
        // not false, which is what `#[serde(default)]` on a bool
        // would give.
        let (dir, s) = tmp_store();
        std::fs::write(dir.path().join("settings.json"), r#"{"auto_start":true}"#).unwrap();
        let loaded = s.load_settings().unwrap();
        assert!(loaded.auto_start);
        assert!(!loaded.history_paused);
        assert!(loaded.history_filter_secrets);
        assert_eq!(loaded.history_retention_hours, 0);
        // A bare `{}` (no settings at all) behaves the same.
        std::fs::write(dir.path().join("settings.json"), r#"{}"#).unwrap();
        assert_eq!(s.load_settings().unwrap(), SyncSettings::default());
    }

    #[test]
    fn history_settings_explicit_values_round_trip() {
        let (_d, s) = tmp_store();
        let want = SyncSettings {
            sync_folder: None,
            auto_start: false,
            history_paused: true,
            history_filter_secrets: false,
            history_retention_hours: 24,
            offline_clipboard_recovery: false,
            pending_filter_secrets: false,
        };
        s.save_settings(&want).unwrap();
        assert_eq!(s.load_settings().unwrap(), want);
    }

    #[test]
    fn clipboard_privacy_settings_default_on_and_old_json_loads_them_on() {
        // Round 2, #39: both new settings default to true (the
        // pre-#39 behaviour), and a settings.json written before
        // them loads them as true — not false, which is what
        // `#[serde(default)]` on a bool would give.
        let s = SyncSettings::default();
        assert!(s.offline_clipboard_recovery);
        assert!(s.pending_filter_secrets);
        let (dir, s) = tmp_store();
        std::fs::write(dir.path().join("settings.json"), r#"{"auto_start":true}"#).unwrap();
        let loaded = s.load_settings().unwrap();
        assert!(loaded.offline_clipboard_recovery);
        assert!(loaded.pending_filter_secrets);
    }

    #[test]
    fn history_is_encrypted_at_rest_and_migrates_legacy_plaintext() {
        // Round 2, #39: history.json on disk is ciphertext, never
        // the plaintext clips — and a pre-#39 plaintext file still
        // loads, then migrates to ciphertext on the spot.
        let (dir, s) = tmp_store();
        let entries = vec![crate::history::HistoryEntry::text(
            "my password is hunter2, do not steal",
            crate::history::HistorySource::Local,
            1000,
        )];
        s.save_history(&entries).unwrap();
        let raw = std::fs::read(dir.path().join("history.json")).unwrap();
        assert!(crate::protected::is_encrypted(&raw));
        assert!(!String::from_utf8_lossy(&raw).contains("hunter2"));
        assert_eq!(s.load_history(), entries);

        // Legacy plaintext file: loads fine, and the file is
        // rewritten encrypted by the load itself.
        std::fs::write(
            dir.path().join("history.json"),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();
        assert_eq!(s.load_history(), entries);
        let raw = std::fs::read(dir.path().join("history.json")).unwrap();
        assert!(crate::protected::is_encrypted(&raw));
        assert_eq!(s.load_history(), entries);
    }

    #[test]
    fn history_with_lost_key_loads_as_empty() {
        // Round 2, #39: a blob whose key is gone (fresh install, or
        // a wiped data dir) loads as empty history — never as
        // garbage, never a startup failure.
        let (dir, s) = tmp_store();
        let entries = vec![crate::history::HistoryEntry::text(
            "hello",
            crate::history::HistorySource::Local,
            1000,
        )];
        s.save_history(&entries).unwrap();
        assert_eq!(s.load_history(), entries);
        let key_file = match crate::protected::data_key(&s).unwrap().1 {
            crate::protected::KeyStorage::FileFallback => crate::protected::FALLBACK_KEY_FILE,
            #[cfg(windows)]
            crate::protected::KeyStorage::OsProtected => crate::protected::DPAPI_KEY_FILE,
            #[cfg(not(windows))]
            crate::protected::KeyStorage::OsProtected => panic!("unexpected system key in test"),
        };
        std::fs::remove_file(dir.path().join(key_file)).unwrap();
        assert!(s.load_history().is_empty());
    }

    #[test]
    fn pending_is_encrypted_at_rest_and_migrates_legacy_plaintext() {
        // Round 2, #39: same story as history, for the pending item.
        let (dir, s) = tmp_store();
        let env = crate::protocol::Envelope::clipboard_text("device-a", 1, 1000, "unsent copy");
        s.save_pending_clipboard(&env).unwrap();
        let raw = std::fs::read(dir.path().join("pending-clipboard.json")).unwrap();
        assert!(crate::protected::is_encrypted(&raw));
        assert!(!String::from_utf8_lossy(&raw).contains("unsent copy"));
        assert_eq!(s.load_pending_clipboard().as_ref(), Some(&env));

        std::fs::write(
            dir.path().join("pending-clipboard.json"),
            serde_json::to_vec(&env).unwrap(),
        )
        .unwrap();
        assert_eq!(s.load_pending_clipboard().as_ref(), Some(&env));
        let raw = std::fs::read(dir.path().join("pending-clipboard.json")).unwrap();
        assert!(crate::protected::is_encrypted(&raw));
    }

    #[test]
    fn history_clear_verifies_on_disk_and_pending_clear_removes_file() {
        // Round 2, #39: clearing reports success only when the file
        // really is empty / gone — and clearing twice is fine.
        let (_d, s) = tmp_store();
        let entries = vec![crate::history::HistoryEntry::text(
            "hello",
            crate::history::HistorySource::Local,
            1000,
        )];
        s.save_history(&entries).unwrap();
        assert_eq!(s.load_history(), entries);
        s.clear_history().unwrap();
        assert!(s.load_history().is_empty());
        s.clear_history().unwrap();

        let env = crate::protocol::Envelope::clipboard_text("device-a", 1, 1000, "unsent copy");
        s.save_pending_clipboard(&env).unwrap();
        assert!(s.load_pending_clipboard().is_some());
        s.clear_pending_clipboard().unwrap();
        assert!(s.load_pending_clipboard().is_none());
        s.clear_pending_clipboard().unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn private_files_are_0600_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, s) = tmp_store();
        // The identity key: 0600, and the cert stays world-readable
        // (it is public by design).
        let _id = s.identity_or_create("TestMac").unwrap();
        let key_mode = std::fs::metadata(s.dir().join("identity_key.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(key_mode, 0o600);
        let cert_mode = std::fs::metadata(s.dir().join("identity.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_ne!(cert_mode, 0o600);
        // History: 0600 too (Phase 2, #5 — it holds clipboard
        // contents). The mode survives a rewrite: the restriction
        // is applied to the temp file before the rename, every time.
        let entries = vec![crate::history::HistoryEntry::text(
            "hello",
            crate::history::HistorySource::Local,
            1000,
        )];
        s.save_history(&entries).unwrap();
        s.save_history(&entries).unwrap();
        let hist_mode = std::fs::metadata(s.dir().join("history.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(hist_mode, 0o600);
    }

    #[test]
    fn identity_load_normalizes_dotted_stored_name() {
        // v0.3.2 migration: a legacy device.json holding a macOS
        // hostname (`MacBook-Air.local`) is normalized on load, while
        // the id — the pairing identity — stays untouched.
        let (_d, s) = tmp_store();
        let a = s.identity_or_create("MacBook-Air").unwrap();
        s.save_device(&DeviceRecord {
            id: a.id.clone(),
            name: "MacBook-Air.local".to_string(),
        })
        .unwrap();
        let b = s.identity_or_create("MacBook-Air").unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(a.cert_pem, b.cert_pem);
        assert_eq!(b.name, "MacBook-Air");
        let stored: DeviceRecord =
            serde_json::from_slice(&std::fs::read(s.dir().join("device.json")).unwrap()).unwrap();
        assert_eq!(stored.id, a.id);
        assert_eq!(stored.name, "MacBook-Air");
    }

    #[test]
    fn filesync_state_round_trips_per_root() {
        // Round 2, #38: two folders keep independent baselines in
        // one file, keyed by root; an unknown root loads as None.
        use crate::filesync::{FileSyncState, FILESYNC_STATE_VERSION};
        let (_d, s) = tmp_store();
        let dir = _d.path();
        let root_a = dir.join("a");
        let root_b = dir.join("b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let state_a = FileSyncState {
            version: FILESYNC_STATE_VERSION,
            root: root_a.to_string_lossy().into_owned(),
            tombstones: [("gone.txt".to_string(), 1000u64)].into_iter().collect(),
            agreed: HashMap::new(),
            resume: Vec::new(),
        };
        let state_b = FileSyncState {
            version: FILESYNC_STATE_VERSION,
            root: root_b.to_string_lossy().into_owned(),
            tombstones: HashMap::new(),
            agreed: HashMap::new(),
            resume: Vec::new(),
        };
        assert_eq!(s.load_filesync_state(&root_a).unwrap(), None);
        s.save_filesync_state(&root_a, &state_a).unwrap();
        s.save_filesync_state(&root_b, &state_b).unwrap();
        assert_eq!(s.load_filesync_state(&root_a).unwrap(), Some(state_a));
        assert_eq!(
            s.load_filesync_state(&root_b).unwrap(),
            Some(state_b.clone())
        );
        assert_eq!(s.load_filesync_state(&dir.join("c")).unwrap(), None);
        // Overwriting one root leaves the other intact.
        let mut state_a2 = s.load_filesync_state(&root_a).unwrap().unwrap();
        state_a2
            .tombstones
            .insert("also-gone.txt".to_string(), 2000);
        s.save_filesync_state(&root_a, &state_a2).unwrap();
        assert_eq!(s.load_filesync_state(&root_a).unwrap().unwrap(), state_a2);
        assert_eq!(s.load_filesync_state(&root_b).unwrap(), Some(state_b));
    }
}

/// Separate opt-in grants, pinned to a single pairing. No path or secret is
/// accepted from a peer. Removing a pairing also deletes these permissions.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Sharing {
    pub id: String,
    pub fingerprint: String,
    pub allow: bool,
    pub connect: bool,
    pub files: bool,
    pub clipboard_files: bool,
    pub swap: bool,
    pub side: u8,
    pub dwell: u16,
    pub speed: u16,
}
impl Default for Sharing {
    fn default() -> Self {
        Self {
            id: String::new(),
            fingerprint: String::new(),
            allow: false,
            connect: false,
            files: false,
            clipboard_files: false,
            swap: true,
            side: 0,
            dwell: 100,
            speed: 100,
        }
    }
}
impl Sharing {
    pub fn matches(&self, id: &str, fp: &str) -> bool {
        !id.is_empty() && !fp.is_empty() && self.id == id && self.fingerprint == fp
    }
}
impl Store {
    pub fn sharing(&self) -> Sharing {
        std::fs::read(self.dir().join("sharing.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    pub fn save_sharing(&self, s: &Sharing) -> Result<()> {
        self.atomic_write_private("sharing.json", &serde_json::to_vec(s)?)
    }
}

#[cfg(test)]
mod sharing_tests {
    use super::*;
    #[test]
    fn separate_consent_is_pinned_and_revocable() {
        let dir = tempfile::tempdir().unwrap();
        let db = Store::new(dir.path().into());
        assert!(!db.sharing().allow);
        let s = Sharing {
            id: "pc".into(),
            fingerprint: "abc".into(),
            allow: true,
            ..Default::default()
        };
        db.save_sharing(&s).unwrap();
        assert!(db.sharing().matches("pc", "abc"));
        assert!(!db.sharing().matches("pc", "changed"));
        assert!(!db.sharing().files);
        db.save_sharing(&Sharing::default()).unwrap();
        assert!(!db.sharing().matches("pc", "abc"));
    }
}
