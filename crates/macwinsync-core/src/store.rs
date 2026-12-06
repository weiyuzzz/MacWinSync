//! Local persistence: device id + paired devices, stored as JSON with
//! atomic writes (temp file + rename).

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    /// SHA-256 fingerprint of the peer's certificate (hex).
    pub fingerprint: String,
    pub last_seen_ms: u64,
    /// Socket addresses this peer was last reached at (v0.4.2), as
    /// `"ip:port"` strings. mDNS is the primary way to find a peer,
    /// but it is not always available: Windows machines with a
    /// restrictive/absent inbound firewall rule set drop mDNS replies
    /// entirely, and then a paired device becomes permanently
    /// unreachable even though it is up and its ports are open.
    /// Remembering the last known address gives the dialer a fallback
    /// that does not depend on discovery.
    #[serde(default)]
    pub last_addrs: Vec<String>,
}

/// User settings: sync folder override + auto-start preference.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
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
        self.atomic_write_mode(name, bytes, None)
    }

    /// Atomic write (temp file + rename), with fsync for durability and
    /// an optional Unix mode applied to the temp file *before* the rename
    /// (so a private key is never briefly world-readable).
    /// Named `_mode` because on non-Unix targets the value is never read
    /// (the `#[cfg(unix)]` use below is compiled out) — plain `mode`
    /// trips clippy's unused-variable lint on the Windows job.
    fn atomic_write_mode(&self, name: &str, bytes: &[u8], _mode: Option<u32>) -> Result<()> {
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

    /// Load the clipboard history (v0.4); missing or corrupt file
    /// means an empty history, never a startup failure — history is
    /// a convenience, not state the app depends on.
    pub fn load_history(&self) -> Vec<crate::history::HistoryEntry> {
        match self.read("history.json") {
            Ok(Some(bytes)) => serde_json::from_slice(&bytes).unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    pub fn save_history(&self, entries: &[crate::history::HistoryEntry]) -> Result<()> {
        let bytes = serde_json::to_vec(entries)?;
        self.atomic_write("history.json", &bytes)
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

    /// Remember the addresses a peer was last reached at (v0.4.2).
    ///
    /// Called on every successful dial, so it must not write when
    /// nothing changed — the file is rewritten atomically and a
    /// write per 200 ms loop iteration would be silly.
    /// Unknown ids are ignored: an unpaired peer has no record to
    /// carry addresses, and inventing one would be a phantom device.
    pub fn set_peer_addrs(&self, id: &str, addrs: &[String]) -> Result<bool> {
        let mut list = self.load_paired()?;
        let Some(peer) = list.iter_mut().find(|d| d.id == id) else {
            return Ok(false);
        };
        if peer.last_addrs == addrs {
            return Ok(false);
        }
        peer.last_addrs = addrs.to_vec();
        self.save_paired(&list)?;
        Ok(true)
    }

    /// Addresses remembered for a peer, as socket addresses. Used when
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
                    .filter_map(|s| s.parse::<std::net::SocketAddr>().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Load the identity PEMs, or generate + persist a fresh identity.
    /// Both files are written atomically (finding 8); on load the key is
    /// validated against the cert — a corrupt or mismatched pair is
    /// regenerated loudly instead of silently breaking every pairing.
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
        self.atomic_write_mode("identity.pem", identity.cert_pem.as_bytes(), None)?;
        self.atomic_write_mode("identity_key.pem", identity.key_pem.as_bytes(), Some(0o600))?;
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
    /// Persisted so a delete survives restarts and the peer being
    /// offline when it happened.
    pub fn save_tombstones(&self, tombstones: &HashMap<String, u64>) -> Result<()> {
        let bytes = serde_json::to_vec(tombstones).map_err(|e| err(e.to_string()))?;
        self.atomic_write("tombstones.json", &bytes)
    }

    pub fn load_tombstones(&self) -> Result<HashMap<String, u64>> {
        match self.read("tombstones.json")? {
            Some(b) => serde_json::from_slice(&b).map_err(|e| err(e.to_string())),
            None => Ok(HashMap::new()),
        }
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

        let addrs = vec![
            "192.168.31.166:53318".to_string(),
            "not-an-address".to_string(),
        ];
        assert!(s.set_peer_addrs("peer-1", &addrs).unwrap());
        // Unchanged list: no rewrite, no error.
        assert!(!s.set_peer_addrs("peer-1", &addrs).unwrap());

        let parsed = s.peer_addrs("peer-1");
        assert_eq!(parsed.len(), 1, "unparseable entries are dropped");
        assert_eq!(parsed[0].port(), 53318);

        // Unknown id: no phantom record is invented.
        assert!(!s.set_peer_addrs("nope", &addrs).unwrap());
        assert_eq!(s.load_paired().unwrap().len(), 1);
        assert!(s.peer_addrs("nope").is_empty());
    }

    #[test]
    fn identity_generated_once_and_reused() {
        let (_d, s) = tmp_store();
        let a = s.identity_or_create("TestMac").unwrap();
        let b = s.identity_or_create("TestMac").unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(a.cert_pem, b.cert_pem);
        assert!(!a.fingerprint().unwrap().is_empty());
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
}
