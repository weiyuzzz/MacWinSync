//! Protected storage for clipboard history + the offline pending item
//! (Round 2, #39).
//!
//! `history.json` and `pending-clipboard.json` hold clipboard
//! contents — passwords and tokens included — so since Phase 2 (#5)
//! they were private files (0600 on Unix, current-user-only ACL on
//! Windows). This module adds the layer #39 asked for: the bytes are
//! now **encrypted at rest** (AES-256-GCM, `ring`, already in the
//! tree via rustls) under a per-installation 32-byte data key, and
//! the key itself lives in OS-supported protected storage where one
//! exists:
//!
//! - macOS: the login Keychain, via `security-framework`
//!   (`MacWinSync` / `history-data-key` generic password);
//! - Windows: DPAPI (`CryptProtectData`, user scope), the blob stored
//!   in `history.key.dpapi` — useless without the user account;
//! - anywhere else (Linux): no OS store, so the key lives in a 0600
//!   / ACL-private file `history.key`, with a loud warning at
//!   creation time.
//!
//! Key precedence (the rules that keep this stable across runs):
//!
//! 1. A valid fallback key file already exists → it is authoritative,
//!    whatever the OS store says. It was created when the OS store was
//!    unavailable at first-run time; switching keys later would orphan
//!    data encrypted with the first one.
//! 2. Else the OS store: a stored key is used; no stored key means a
//!    fresh key is generated and saved to the OS store.
//! 3. An OS store that is present but *unavailable* (locked Keychain,
//!    undecryptable DPAPI blob) fails closed: no fallback key is
//!    created, so a later run with the store recovered reads the same
//!    key again instead of churning keys. History saves fail loudly
//!    until it recovers; loads behave like a corrupt file (empty).
//! 4. Only when the OS store has no key *and* saving one fails does
//!    the fallback file get written — and from then on rule 1 keeps
//!    it stable.
//!
//! File format: `MWS1` magic + 12-byte random nonce + ciphertext +
//! 16-byte GCM tag. Files without the magic are legacy plaintext
//! (pre-#39): `Store` still reads them and re-saves encrypted
//! (best-effort migration). A blob that fails to decrypt loads as
//! empty / absent, exactly like a corrupt file today — history and
//! the pending item are conveniences, never startup failures.
//!
//! The data key is loaded on every encrypt/decrypt call (a Keychain /
//! DPAPI read per clipboard copy is cheap, and it keeps the code free
//! of cached-secret state). Key load-or-create is serialised by a
//! process-wide mutex, so two threads racing the first save cannot
//! create two different keys.

use crate::store::Store;
use crate::{err, Result};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};

/// Keychain service / account for the data key (macOS).
pub const KEY_SERVICE: &str = "MacWinSync";
pub const KEY_ACCOUNT: &str = "history-data-key";
/// Fallback key file (raw 32 bytes), written privately (0600 / ACL).
pub(crate) const FALLBACK_KEY_FILE: &str = "history.key";
/// DPAPI-encrypted key blob file (Windows). Windows-only: on other
/// platforms the blob file does not exist.
#[cfg(windows)]
pub(crate) const DPAPI_KEY_FILE: &str = "history.key.dpapi";
/// Magic prefix of an encrypted history/pending file.
const MAGIC: &[u8; 4] = b"MWS1";
const NONCE_LEN: usize = 12;

/// Where the data key lives, for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStorage {
    /// Key lives in the OS protected store (Keychain / DPAPI).
    OsProtected,
    /// Key lives in a 0600 file because the OS store was unavailable.
    FileFallback,
}

/// Process-wide serialisation for key load-or-create (see module docs).
static KEY_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// True when `bytes` look like an encrypted blob (Round 2, #39).
pub fn is_encrypted(bytes: &[u8]) -> bool {
    bytes.len() >= MAGIC.len() && &bytes[..MAGIC.len()] == MAGIC
}

/// Load the existing data key, or create + persist a fresh one.
/// See the module docs for the precedence rules.
pub fn data_key(store: &Store) -> Result<([u8; 32], KeyStorage)> {
    let _guard = KEY_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    // Rule 1: a valid fallback key file is authoritative.
    let fallback = store.dir().join(FALLBACK_KEY_FILE);
    if let Ok(bytes) = std::fs::read(&fallback) {
        if let Ok(key) = <[u8; 32]>::try_from(bytes) {
            return Ok((key, KeyStorage::FileFallback));
        }
        crate::diag(
            "MacWinSync: WARNING fallback clipboard-history key is corrupt; \
             generating a fresh key (old encrypted history will not decrypt)",
        );
    }
    // Rule 2/3: the OS store — a stored key is used, absence means
    // create; a present-but-unavailable store fails closed (the `?`).
    match os_load_key(store)? {
        Some(key) => Ok((key, KeyStorage::OsProtected)),
        None => {
            let key: [u8; 32] = rand::random();
            match os_save_key(store, &key) {
                Ok(()) => Ok((key, KeyStorage::OsProtected)),
                // Rule 4: no OS key could be stored — fall back to
                // the private file (and rule 1 keeps it stable after).
                Err(e) => {
                    crate::diag(format!(
                        "MacWinSync: WARNING protected storage unavailable ({e}); \
                         storing the clipboard-history key in a 0600 file instead — \
                         anyone who can read the data dir can decrypt history"
                    ));
                    store.atomic_write_private(FALLBACK_KEY_FILE, &key)?;
                    Ok((key, KeyStorage::FileFallback))
                }
            }
        }
    }
}

/// Load the existing data key without creating one (for decrypt).
/// Err when no key exists yet — decrypting without a key cannot work,
/// and creating one here would leave a useless key file behind.
fn load_key(store: &Store) -> Result<[u8; 32]> {
    let _guard = KEY_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let fallback = store.dir().join(FALLBACK_KEY_FILE);
    if let Ok(bytes) = std::fs::read(&fallback) {
        if let Ok(key) = <[u8; 32]>::try_from(bytes) {
            return Ok(key);
        }
    }
    match os_load_key(store)? {
        Some(key) => Ok(key),
        None => Err(err("no clipboard-history key stored yet")),
    }
}

/// Encrypt `plaintext` for storage in history.json /
/// pending-clipboard.json: `MWS1` + nonce + ciphertext + tag.
pub fn encrypt(store: &Store, plaintext: &[u8]) -> Result<Vec<u8>> {
    let (key, _storage) = data_key(store)?;
    let nonce_bytes: [u8; NONCE_LEN] = rand::random();
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let less_key =
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).map_err(|e| err(e.to_string()))?);
    let mut data = plaintext.to_vec();
    less_key
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut data)
        .map_err(|e| err(e.to_string()))?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + data.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&data);
    Ok(out)
}

/// Decrypt a blob produced by `encrypt`.
pub fn decrypt(store: &Store, bytes: &[u8]) -> Result<Vec<u8>> {
    if !is_encrypted(bytes) || bytes.len() < MAGIC.len() + NONCE_LEN {
        return Err(err("not an encrypted clipboard-history blob"));
    }
    let key = load_key(store)?;
    let nonce_bytes: [u8; NONCE_LEN] = bytes[MAGIC.len()..MAGIC.len() + NONCE_LEN]
        .try_into()
        .map_err(|_| err("short encrypted clipboard-history blob"))?;
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let less_key =
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).map_err(|e| err(e.to_string()))?);
    let mut data = bytes[MAGIC.len() + NONCE_LEN..].to_vec();
    let plain = less_key
        .open_in_place(nonce, Aad::empty(), &mut data)
        .map_err(|_| err("cannot decrypt clipboard history (wrong key or tampered data)"))?;
    Ok(plain.to_vec())
}

// ---------------------------------------------------------------------------
// OS protected stores
// ---------------------------------------------------------------------------

/// Load the key from the OS protected store.
/// `Ok(None)` = no key stored yet. `Err` = the store is present but
/// unavailable — the caller fails closed instead of creating a second
/// key (see the module docs, rule 3).
#[cfg(all(target_os = "macos", not(test)))]
fn os_load_key(_store: &Store) -> Result<Option<[u8; 32]>> {
    use security_framework::passwords::get_generic_password;
    // errSecItemNotFound (-25300): no key stored yet, not an error.
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    match get_generic_password(KEY_SERVICE, KEY_ACCOUNT) {
        Ok(bytes) => {
            let key: [u8; 32] = bytes
                .try_into()
                .map_err(|_| err("keychain history key has the wrong length"))?;
            Ok(Some(key))
        }
        Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(e) => Err(err(format!("keychain unavailable: {e}"))),
    }
}

#[cfg(all(target_os = "macos", not(test)))]
fn os_save_key(_store: &Store, key: &[u8; 32]) -> Result<()> {
    use security_framework::passwords::set_generic_password;
    set_generic_password(KEY_SERVICE, KEY_ACCOUNT, key)
        .map_err(|e| err(format!("keychain save failed: {e}")))
}

#[cfg(windows)]
fn os_load_key(store: &Store) -> Result<Option<[u8; 32]>> {
    let blob = match std::fs::read(store.dir().join(DPAPI_KEY_FILE)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(err(format!("cannot read DPAPI key file: {e}"))),
    };
    let plain = dpapi_unprotect(&blob)?;
    let key: [u8; 32] = plain
        .try_into()
        .map_err(|_| err("DPAPI history key has the wrong length"))?;
    Ok(Some(key))
}

#[cfg(windows)]
fn os_save_key(store: &Store, key: &[u8; 32]) -> Result<()> {
    let blob = dpapi_protect(key)?;
    // The blob is already encrypted, but it is still written
    // privately — defence in depth, same helper as history.json.
    store.atomic_write_private(DPAPI_KEY_FILE, &blob)
}

/// DPAPI-protect `plain` for the current user (no UI prompt).
/// The returned blob is only unprotectable under this user account.
#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(err("DPAPI CryptProtectData failed"));
    }
    let blob =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(output.pbData as _);
    }
    Ok(blob)
}

#[cfg(windows)]
fn dpapi_unprotect(blob: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: blob.len() as u32,
        pbData: blob.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // CryptUnprotectData may allocate a description string; it must
    // be freed with LocalFree too.
    let mut descr: windows_sys::core::PWSTR = std::ptr::null_mut();
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            &mut descr,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(err("DPAPI CryptUnprotectData failed"));
    }
    if !descr.is_null() {
        unsafe {
            LocalFree(descr as _);
        }
    }
    let plain =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(output.pbData as _);
    }
    Ok(plain)
}

/// No OS protected store on this platform: the fallback file is the
/// only key storage (see the module docs). `os_load_key` reports
/// "no key yet" so creation falls through to the file; `os_save_key`
/// always fails for the same reason.
#[cfg(all(not(windows), any(test, not(target_os = "macos"))))]
fn os_load_key(_store: &Store) -> Result<Option<[u8; 32]>> {
    Ok(None)
}

#[cfg(all(not(windows), any(test, not(target_os = "macos"))))]
fn os_save_key(_store: &Store, _key: &[u8; 32]) -> Result<()> {
    Err(err("no OS protected storage on this platform"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn tmp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        (dir, store)
    }

    #[test]
    fn encrypt_decrypt_round_trip() {
        let (_d, s) = tmp_store();
        let plain = b"clipboard contents: a password the user copied";
        let blob = encrypt(&s, plain).unwrap();
        assert!(is_encrypted(&blob));
        assert_ne!(blob, plain.to_vec());
        // Two encryptions differ (random nonce) but both decrypt.
        let blob2 = encrypt(&s, plain).unwrap();
        assert_ne!(blob, blob2);
        assert_eq!(decrypt(&s, &blob).unwrap(), plain.to_vec());
        assert_eq!(decrypt(&s, &blob2).unwrap(), plain.to_vec());
    }

    #[test]
    fn decrypt_rejects_tampered_or_plain_blobs() {
        let (_d, s) = tmp_store();
        let blob = encrypt(&s, b"secret").unwrap();
        // Flip a ciphertext byte: the GCM tag no longer verifies.
        let mut tampered = blob.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(decrypt(&s, &tampered).is_err());
        // Flip a nonce byte: decryption fails too.
        let mut tampered = blob.clone();
        tampered[MAGIC.len()] ^= 0x01;
        assert!(decrypt(&s, &tampered).is_err());
        // Plaintext (or a blob with a broken magic) is not a blob.
        assert!(decrypt(&s, b"plaintext, no magic").is_err());
        assert!(!is_encrypted(b"plaintext, no magic"));
        assert!(!is_encrypted(b"MWS"));
    }

    #[test]
    fn fallback_key_is_stable_and_wrong_key_cannot_decrypt() {
        // Seed the fallback only where a fresh store would choose DPAPI.
        let (_d, s) = tmp_store();
        #[cfg(windows)]
        s.atomic_write_private(FALLBACK_KEY_FILE, &[1; 32]).unwrap();
        let (k1, storage1) = data_key(&s).unwrap();
        let (k2, storage2) = data_key(&s).unwrap();
        assert_eq!(k1, k2);
        assert_eq!(storage1, KeyStorage::FileFallback);
        assert_eq!(storage2, KeyStorage::FileFallback);
        let blob = encrypt(&s, b"keep me").unwrap();
        assert_eq!(decrypt(&s, &blob).unwrap(), b"keep me");
        // Lose the key (fresh install): the old blob no longer
        // decrypts — it loads as "no data", never as garbage.
        s.atomic_write_private(FALLBACK_KEY_FILE, &[2; 32]).unwrap();
        let (k3, _) = data_key(&s).unwrap();
        assert_ne!(k1, k3);
        assert!(decrypt(&s, &blob).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn fallback_key_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, s) = tmp_store();
        let (_key, storage) = data_key(&s).unwrap();
        assert_eq!(storage, KeyStorage::FileFallback);
        let mode = std::fs::metadata(s.dir().join(FALLBACK_KEY_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
