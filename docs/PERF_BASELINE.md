# Scan performance baseline (Round 2, Issue #43)

Reference numbers for the file scanner, so a later change can be
compared against them on the same machine. Re-run with:

```sh
cargo run --release -p macwinsync-core --example scan_bench
```

The harness builds a deterministic tree (200 dirs × 10 files, 1 KiB
each = 2000 files), then measures the four scan shapes the scanner
uses. "Sync latency" is scan + engine diff (`on_local_scan`): the
time from a change landing on disk to the engine knowing about it.
Network transfer is excluded — that needs two machines.

## Reference run

Machine: this Linux VM (1.5 shared CPUs), 2026-12-07. Three runs;
the table shows the range.

| Scenario | Run 1 | Run 2 | Run 3 |
| -------- | ----- | ----- | ----- |
| Cold full scan (first scan, every file hashed) | 39.7 ms | 29.1 ms | 27.9 ms |
| Warm full scan (pre-#43 2 s tick: whole tree re-walked, hashes reused) | 11.1 ms | 9.1 ms | 7.7 ms |
| Incremental scan, 5 changed paths (3 edits, 1 delete, 1 add) | 2.0 ms | 2.9 ms | 1.8 ms |
| Engine diff for the incremental report | 1.0 ms | 1.1 ms | 1.0 ms |
| **Sync latency (incremental scan + diff)** | **3.0 ms** | **4.0 ms** | **2.8 ms** |
| Warm full scan of the same changed tree | 7.2 ms | 7.8 ms | 7.1 ms |
| Forced-rehash full scan (periodic reconciliation) | 29.0 ms | 30.1 ms | 26.6 ms |
| Peak RSS | 6096 KiB | 6104 KiB | 5952 KiB |

Incremental vs warm full scan: **2.7–3.9× faster** at 2000 files.
The win grows with file count: the warm full scan re-walks and
re-stats the whole tree every tick (its cost is O(files)), while the
incremental scan only touches the changed paths (O(changed)). The
forced-rehash scan costs about as much as a cold scan — that is why
it runs on a 10-minute cycle, not every tick.

## What the numbers do NOT cover

- **CPU:** the scan is single-threaded; wall time is the CPU time
  here. No separate CPU measurement is recorded.
- **Sync latency end-to-end:** the table stops at the engine diff.
  Transfer time over LAN / tailnet depends on file size and link
  speed and needs two real machines (see `docs/ACCEPTANCE.md`).
- **Large files:** 1 KiB files understate the hash cost. A folder
  with multi-MB files re-hashes slower on the cold / forced-rehash
  scans; the incremental path only re-hashes the files that
  actually changed, so the gap widens there too.
- **macOS / Windows:** the reference run is Linux (inotify). The
  watcher backends differ (FSEvents / ReadDirectoryChanges), but
  the scan code is the same; re-run the harness on each platform
  before quoting numbers for it.

## How the scanner uses these shapes

- Filesystem event → `scan_changed` (incremental, re-hashes only
  the changed paths).
- Every 60 s, after a wake, on resume after pause, or when the
  watcher is unavailable → full scan (`scan_dir_with`, hash reuse).
- Every 10 minutes → full scan with `force_rehash` (catches a
  same-size/same-mtime edit whose event was lost).
- More than 200 changed paths in one burst → full scan instead of
  200 subtree walks.
