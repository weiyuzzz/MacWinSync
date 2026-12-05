//! Sync folder (v0.1): create `~/Documents/MacWinSync` on first run.
//! Folder *sync* itself is v0.2 — this module deliberately does no
//! watching and no transfer.
//!
//! The folder is changeable from the status window: the override is
//! stored in settings and resolved here, so v0.2 folder sync will
//! pick up the chosen location without further changes.

use crate::store::Store;
use crate::Result;
use std::path::PathBuf;

/// Resolve the effective sync folder: the user's override from
/// settings, or the default `~/Documents/MacWinSync`.
pub fn resolve_sync_folder(store: &Store) -> PathBuf {
    store
        .load_settings()
        .ok()
        .and_then(|s| s.sync_folder)
        .unwrap_or_else(crate::device::default_sync_folder)
}

/// Ensure the effective sync folder exists; return its path.
pub fn ensure_sync_folder_for(store: &Store) -> Result<PathBuf> {
    ensure_sync_folder_at(&resolve_sync_folder(store))
}

/// Ensure the sync folder exists; return its path.
pub fn ensure_sync_folder() -> Result<PathBuf> {
    ensure_sync_folder_at(&crate::device::default_sync_folder())
}

pub fn ensure_sync_folder_at(path: &PathBuf) -> Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    Ok(path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SyncSettings;

    fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        (dir, store)
    }

    #[test]
    fn resolve_defaults_without_settings() {
        let (_d, store) = test_store();
        assert_eq!(
            resolve_sync_folder(&store),
            crate::device::default_sync_folder()
        );
    }

    #[test]
    fn resolve_uses_override_and_creates_it() {
        let (_d, store) = test_store();
        let custom = store.dir().join("MySync");
        store
            .save_settings(&SyncSettings {
                sync_folder: Some(custom.clone()),
                ..SyncSettings::default()
            })
            .unwrap();
        assert_eq!(resolve_sync_folder(&store), custom);
        let ensured = ensure_sync_folder_for(&store).unwrap();
        assert_eq!(ensured, custom);
        assert!(custom.is_dir());
    }
}
