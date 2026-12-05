//! Sync folder: `~/MacWinSync` on macOS, `~/Documents/MacWinSync` on
//! Windows.
//!
//! v0.4.1 moved the macOS default out of `~/Documents`: that tree is
//! TCC-guarded, so scanning it (or renaming files inside it) stalled
//! whenever the privacy grant was missing or partial, and the stalled
//! reader piled up sync connections. Startup now migrates an existing
//! pre-v0.4.1 folder — see [`migrate_legacy_default`].
//!
//! The folder is changeable from the status window: the override is
//! stored in settings and resolved here.

use crate::store::Store;
use crate::Result;
use std::path::{Path, PathBuf};

/// Resolve the effective sync folder: the user's override from
/// settings, or the platform default.
pub fn resolve_sync_folder(store: &Store) -> PathBuf {
    store
        .load_settings()
        .ok()
        .and_then(|s| s.sync_folder)
        .unwrap_or_else(crate::device::default_sync_folder)
}

/// Ensure the effective sync folder exists; return its path. Migrates
/// the pre-v0.4.1 macOS default first when applicable.
pub fn ensure_sync_folder_for(store: &Store) -> Result<PathBuf> {
    migrate_legacy_default(store);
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

/// Move the pre-v0.4.1 macOS default (`~/Documents/MacWinSync`) to the
/// new one (`~/MacWinSync`).
///
/// Only the exact legacy default is moved — a folder the user picked
/// themselves is never touched — and only when the target does not
/// exist yet, so nothing is merged or overwritten. `fs::rename` inside
/// the home volume is a metadata operation: it does not read the tree,
/// so it cannot hang the way a recursive copy over a TCC-guarded
/// directory would. A failure is logged and non-fatal: the app then
/// simply uses the new (empty) default.
fn migrate_legacy_default(store: &Store) {
    #[cfg(target_os = "macos")]
    {
        let legacy = crate::device::legacy_sync_folder();
        let target = crate::device::default_sync_folder();
        if legacy == target || !legacy.is_dir() || target.exists() {
            return;
        }
        let settings = store.load_settings().unwrap_or_default();
        let uses_legacy_default = match &settings.sync_folder {
            None => true,
            Some(chosen) => *chosen == legacy,
        };
        if !uses_legacy_default {
            return;
        }
        match move_folder(&legacy, &target) {
            Ok(()) => {
                // Drop the override so the new default takes effect.
                let _ = store.save_settings(&crate::store::SyncSettings {
                    sync_folder: None,
                    ..settings
                });
                crate::diag(format!(
                    "migrated sync folder {} -> {}",
                    legacy.display(),
                    target.display()
                ));
            }
            Err(e) => crate::diag(format!(
                "sync folder migration {} -> {} failed: {e}",
                legacy.display(),
                target.display()
            )),
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = store;
}

/// Rename `from` to `to`, refusing to merge into an existing path.
///
/// Only the macOS migration calls this; the tests exercise it on every
/// platform, hence the cfg-gated allow.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn move_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    std::fs::rename(from, to)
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

    /// The migration is a plain rename: contents come along, the old
    /// path is gone afterwards.
    #[test]
    fn move_folder_renames_the_whole_tree() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("Documents");
        let to = dir.path().join("Home");
        std::fs::create_dir_all(from.join("sub")).unwrap();
        std::fs::write(from.join("sub").join("a.txt"), b"hello").unwrap();

        move_folder(&from, &to).unwrap();

        assert!(!from.exists());
        assert_eq!(
            std::fs::read(to.join("sub").join("a.txt")).unwrap(),
            b"hello"
        );
    }

    /// Never merge into a target that already exists: that would mix
    /// two folder histories without the user asking.
    #[test]
    fn move_folder_refuses_to_overwrite_an_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("Documents");
        let to = dir.path().join("Home");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();

        let err = move_folder(&from, &to).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(from.exists());
    }
}
