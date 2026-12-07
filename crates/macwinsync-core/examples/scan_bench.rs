//! Scan benchmark (Round 2, Issue #43).
//!
//! Builds a deterministic tree (200 dirs x 10 files, 1 KiB each),
//! then measures the four scan shapes the scanner uses:
//!
//! * cold full scan — first scan, every file hashed;
//! * warm full scan — the 2 s tick as it was before #43: whole tree
//!   re-walked, hashes reused from the (size, mtime) cache;
//! * incremental scan — `scan_changed` on 5 changed paths (3 edits,
//!   1 delete, 1 add), the event-driven fast path, including the
//!   engine diff (`on_local_scan`) that turns a report into changes;
//! * forced-rehash full scan — the periodic reconciliation that
//!   re-hashes everything to catch same-size/same-mtime edits.
//!
//! The "sync latency" column is scan + engine diff: the time from a
//! change landing on disk to the engine knowing about it (network
//! transfer excluded — that needs two machines).
//!
//! Run: `cargo run --release -p macwinsync-core --example scan_bench`
//! The numbers are machine-dependent; `docs/PERF_BASELINE.md`
//! records the reference run so a later change can be compared
//! against it on the same machine.

use macwinsync_core::filesync::{scan_changed, scan_dir, scan_dir_with, FileEngine};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DIRS: usize = 200;
const FILES_PER_DIR: usize = 10;
const FILE_BYTES: usize = 1024;

fn build_tree(root: &Path) {
    for d in 0..DIRS {
        let dir = root.join(format!("dir{d:03}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..FILES_PER_DIR {
            // Deterministic content: the file's own path, repeated.
            let name = format!("dir{d:03}/f{f:02}.txt");
            let mut content = Vec::with_capacity(FILE_BYTES);
            while content.len() < FILE_BYTES {
                content.extend_from_slice(name.as_bytes());
            }
            content.truncate(FILE_BYTES);
            std::fs::write(root.join(&name), content).unwrap();
        }
    }
}

/// Peak RSS (Linux only, VmHWM from /proc/self/status): the scan's
/// memory footprint, such as it is — the manifest is the only
/// per-file state, so this should stay flat as the tree grows.
#[cfg(target_os = "linux")]
fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn peak_rss_kib() -> u64 {
    0
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn main() {
    let dir = tempfile::tempdir().unwrap();
    let root: PathBuf = dir.path().to_path_buf();
    build_tree(&root);
    let total_files = DIRS * FILES_PER_DIR;
    println!(
        "tree: {total_files} files in {DIRS} dirs, 1 KiB each, under {}",
        root.display()
    );

    // 1. Cold full scan: every file hashed.
    let t = Instant::now();
    let cold = scan_dir(&root, None).unwrap();
    let cold_d = t.elapsed();
    assert_eq!(cold.manifest.len(), total_files);
    println!("cold full scan:       {:8.1} ms", ms(cold_d));

    // 2. Warm full scan: the pre-#43 2 s tick (whole tree re-walked,
    // hashes reused).
    let t = Instant::now();
    let warm = scan_dir(&root, Some(&cold.manifest)).unwrap();
    let warm_d = t.elapsed();
    assert_eq!(warm.manifest, cold.manifest);
    println!("warm full scan:       {:8.1} ms", ms(warm_d));

    // 3. Incremental scan: 3 edits, 1 delete, 1 add (+ engine diff).
    let mut eng = FileEngine::new(root.clone());
    eng.on_local_scan(
        macwinsync_core::filesync::ScanReport {
            manifest: cold.manifest.clone(),
            ..Default::default()
        },
        1000,
    );
    std::fs::write(root.join("dir000/f00.txt"), vec![b'x'; FILE_BYTES]).unwrap();
    std::fs::write(root.join("dir001/f01.txt"), vec![b'y'; FILE_BYTES]).unwrap();
    std::fs::write(root.join("dir002/f02.txt"), vec![b'z'; FILE_BYTES]).unwrap();
    std::fs::remove_file(root.join("dir003/f03.txt")).unwrap();
    std::fs::write(root.join("dir004/new.txt"), vec![b'n'; FILE_BYTES]).unwrap();
    let changed = vec![
        "dir000/f00.txt".to_string(),
        "dir001/f01.txt".to_string(),
        "dir002/f02.txt".to_string(),
        "dir003/f03.txt".to_string(),
        "dir004/new.txt".to_string(),
    ];
    let t = Instant::now();
    let inc = scan_changed(&root, &cold.manifest, &changed).unwrap();
    let scan_d = t.elapsed();
    let t = Instant::now();
    let changes = eng.on_local_scan(inc, 2000);
    let diff_d = t.elapsed();
    assert_eq!(changes.len(), 5);
    println!(
        "incremental (5 paths): {:8.1} ms scan + {:6.1} ms engine diff = {:6.1} ms sync latency",
        ms(scan_d),
        ms(diff_d),
        ms(scan_d + diff_d)
    );

    // Warm full scan of the same changed tree, for comparison: the
    // work the incremental path avoided.
    let t = Instant::now();
    let warm2 = scan_dir(&root, Some(&cold.manifest)).unwrap();
    let warm2_d = t.elapsed();
    assert_eq!(warm2.manifest.len(), total_files);
    println!("warm full scan (same): {:8.1} ms", ms(warm2_d));

    // 4. Forced-rehash full scan: the periodic reconciliation.
    let t = Instant::now();
    let forced = scan_dir_with(&root, Some(&cold.manifest), true).unwrap();
    let forced_d = t.elapsed();
    assert_eq!(forced.manifest.len(), total_files);
    println!("forced-rehash scan:   {:8.1} ms", ms(forced_d));

    let rss = peak_rss_kib();
    if rss > 0 {
        println!("peak RSS: {rss} KiB");
    }
    println!(
        "incremental vs warm full scan: {:.1}x faster",
        ms(warm2_d) / ms(scan_d).max(0.001)
    );
}
