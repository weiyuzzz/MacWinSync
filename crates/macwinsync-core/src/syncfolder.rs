//! Sync folder (v0.1): create `~/Documents/MacWinSync` on first run.
//! Folder *sync* itself is v0.2 — this module deliberately does no
//! watching and no transfer.

use crate::Result;
use std::path::PathBuf;

/// Ensure the sync folder exists; return its path.
pub fn ensure_sync_folder() -> Result<PathBuf> {
    ensure_sync_folder_at(&crate::device::default_sync_folder())
}

pub fn ensure_sync_folder_at(path: &PathBuf) -> Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    Ok(path.clone())
}
