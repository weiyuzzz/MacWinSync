//! Session controls and per-version save receipts. No platform dependencies.
use std::collections::{HashMap, HashSet};

#[derive(Default, Clone, Copy)]
pub(crate) struct Pauses {
    pub all: bool,
    pub clipboard: bool,
    pub files: bool,
}

impl Pauses {
    pub fn clipboard_paused(self) -> bool {
        self.all || self.clipboard
    }
    pub fn files_paused(self) -> bool {
        self.all || self.files
    }
}

// Keep at most one outstanding version per destination path, including for
// peers that never acknowledge. A superseded version cannot clear its successor.
#[derive(Default)]
pub(crate) struct Receipts(HashMap<(String, String), String>);

impl Receipts {
    pub fn sent(&mut self, peer: &str, path: &str, hash: &str) {
        self.0.insert((peer.into(), path.into()), hash.into());
    }

    pub fn confirm(&mut self, peer: &str, path: &str, hash: &str) -> bool {
        let key = (peer.into(), path.into());
        if self.0.get(&key).map(String::as_str) != Some(hash) {
            return false;
        }
        self.0.remove(&key);
        true
    }

    pub fn prune(&mut self, peers: &HashSet<&str>) {
        self.0.retain(|(id, _), _| peers.contains(id.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_pause_preserves_each_channel() {
        for clipboard in [true, false] {
            for files in [true, false] {
                let mut p = Pauses {
                    all: true,
                    clipboard,
                    files,
                };
                assert!(p.clipboard_paused() && p.files_paused());
                p.all = false;
                assert_eq!(p.clipboard_paused(), clipboard);
                assert_eq!(p.files_paused(), files);
            }
        }
    }

    #[test]
    fn count_only_current_version_once_per_destination() {
        let mut r = Receipts::default();
        r.sent("a", "x", "old");
        r.sent("a", "x", "new");
        r.sent("b", "x", "new");
        assert!(!r.confirm("a", "x", "old"));
        assert!(!r.confirm("a", "y", "new"));
        assert!(r.confirm("a", "x", "new"));
        assert!(!r.confirm("a", "x", "new"));
        r.prune(&HashSet::from(["a"]));
        assert!(!r.confirm("b", "x", "new"));
    }
}
