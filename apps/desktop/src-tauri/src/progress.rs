//! Most recent active folder file in each direction per peer. The handoff
//! snapshot is separate because its lifetime extends through confirmation.
use macwinsync_core::protocol::FileEntry;
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Transfer {
    peer: String,
    receiving: bool,
    path: String,
    done: u64,
    total: u64,
    #[serde(skip)]
    updated: Instant,
}
#[derive(Default)]
pub(crate) struct Progress(Vec<Transfer>);
impl Progress {
    pub fn record(&mut self, peer: &str, receiving: bool, file: &FileEntry, done: u64) {
        self.0
            .retain(|x| x.peer != peer || x.receiving != receiving);
        self.0.push(Transfer {
            peer: peer.into(),
            receiving,
            path: file.path.clone(),
            done: done.min(file.size),
            total: file.size,
            updated: Instant::now(),
        });
    }
    pub fn advance(&mut self, peer: &str, path: &str, done: u64) {
        if let Some(x) = self
            .0
            .iter_mut()
            .find(|x| x.receiving && x.peer == peer && x.path == path)
        {
            x.done = done.min(x.total);
            x.updated = Instant::now();
        }
    }
    pub fn finish(&mut self, peer: &str, receiving: bool, path: &str) {
        self.0
            .retain(|x| x.peer != peer || x.receiving != receiving || x.path != path);
    }
    pub fn forget(&mut self, peer: &str) {
        self.0.retain(|x| x.peer != peer)
    }
    pub fn snapshot(&self) -> Vec<Transfer> {
        self.0
            .iter()
            .filter(|x| x.updated.elapsed() < Duration::from_secs(15))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_directions_resume_and_expire() {
        let mut p = Progress::default();
        let file = FileEntry {
            path: "demo".into(),
            size: 100,
            hash: "abc".into(),
            mtime_ms: 0,
        };
        p.record("mac", false, &file, 25);
        p.record("mac", true, &file, 50);
        p.record("win", false, &file, 32);
        p.advance("mac", "demo", 75);
        let views = p.snapshot();
        assert_eq!(views.len(), 3);
        assert_eq!(views[0].done, 25);
        assert_eq!(views[1].done, 75);
        p.finish("mac", true, "demo");
        p.forget("win");
        assert_eq!(p.snapshot().len(), 1);
        p.0[0].updated -= Duration::from_secs(20);
        assert!(p.snapshot().is_empty());
    }
}
