//! End-to-end file sync (v0.2): two FileEngines over a loopback TLS
//! channel with real temp dirs. A writes a file -> B receives it byte
//! identical; B edits -> A receives; A deletes -> B deletes; a delete
//! made while B is offline still propagates via tombstones after a
//! reconnect (the manifest still lists the file, the peer's copy
//! still holds the deleted version, so B is told to delete instead
//! of re-sending).
//!
//! Each side runs the same driver the desktop app uses: scan the
//! folder every step, push local changes (meta + chunks + done), send
//! its manifest + tombstone deletes on connect and every 2 s, and
//! apply every envelope it receives.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use macwinsync_core::device::DeviceIdentity;
use macwinsync_core::filesync::{scan_dir, FileEngine, LocalChange, RemoteAction};
use macwinsync_core::protocol::{Envelope, FileEntry, MessageType};
use macwinsync_core::transport::{
    accept_tls, build_client_config, build_server_config, connect_tls, recv_envelope, send_envelope,
};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Wall-clock ms. File mtimes are real filesystem times, so the
/// driver's clock must be real too — a synthetic clock would stamp
/// deletes older than every file and the tombstone comparison
/// (deleted_ms > entry mtime, the fallback for tombstones with no
/// target hash) would never fire, so a deleted file would be
/// re-downloaded instead of deleted on the peer.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Read + Write as one trait (trait objects allow a single non-auto
/// trait), so client and server streams share one driver type.
trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

fn connect_pair(
    a: &DeviceIdentity,
    b: &DeviceIdentity,
) -> (Box<dyn ReadWrite + Send>, Box<dyn ReadWrite + Send>) {
    let server_cfg = Arc::new(build_server_config(b, &[&a.cert_pem]).expect("server config"));
    let client_cfg = Arc::new(build_client_config(a, &[&b.cert_pem]).expect("client config"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle =
        std::thread::spawn(move || accept_tls(&listener, server_cfg).expect("accept"));
    let client = connect_tls(&addr, client_cfg).expect("connect");
    let server = server_handle.join().expect("server accept");
    client
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    server
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    (Box::new(client), Box::new(server))
}

fn next_seq(seq: &mut u64) -> u64 {
    *seq += 1;
    *seq
}

fn send_env(stream: &mut Box<dyn ReadWrite + Send>, env: &Envelope) {
    let _ = send_envelope(stream, env);
}

fn send_file(
    stream: &mut Box<dyn ReadWrite + Send>,
    id: &str,
    seq: &mut u64,
    engine: &Arc<Mutex<FileEngine>>,
    entry: &FileEntry,
    resume_from: u64,
) {
    let now = now_ms();
    send_env(stream, &Envelope::file_meta(id, next_seq(seq), now, entry));
    let root = engine.lock().unwrap().root().to_path_buf();
    // Resume (Phase 2, #10): the receiver asked for this offset in
    // its FileRequest — start there, clamped to the file size, so an
    // interrupted transfer continues instead of restarting.
    let mut offset = resume_from.min(entry.size);
    while offset < entry.size {
        let chunk = match macwinsync_core::filesync::read_chunk(&root, &entry.path, offset) {
            Ok(c) if !c.is_empty() => c,
            _ => break,
        };
        send_env(
            stream,
            &Envelope::file_chunk(
                id,
                next_seq(seq),
                now,
                &entry.path,
                offset,
                &B64.encode(&chunk),
            ),
        );
        offset += chunk.len() as u64;
    }
    send_env(stream, &Envelope::file_done(id, next_seq(seq), now, entry));
}

/// Apply one received envelope, sending replies on the same stream.
fn handle_env(
    engine: &Arc<Mutex<FileEngine>>,
    stream: &mut Box<dyn ReadWrite + Send>,
    id: &str,
    seq: &mut u64,
    env: Envelope,
    now: u64,
) {
    let peer = env.origin.clone();
    match env.msg_type {
        MessageType::FileManifest => {
            let files = env.files.unwrap_or_default();
            let actions = engine.lock().unwrap().on_remote_manifest(&peer, files);
            for action in actions {
                match action {
                    RemoteAction::Download(path) => {
                        // Resume (Phase 2, #10): ask from the
                        // retained offset when a transfer of this
                        // version was interrupted, else from 0.
                        let resume_from = engine.lock().unwrap().resume_offset(&peer, &path);
                        send_env(
                            stream,
                            &Envelope::file_request(id, next_seq(seq), now, &path, resume_from),
                        );
                    }
                    RemoteAction::DeleteRemote {
                        path,
                        deleted_ms,
                        target_hash,
                    } => {
                        send_env(
                            stream,
                            &Envelope::file_delete_with_target(
                                id,
                                next_seq(seq),
                                now,
                                &path,
                                deleted_ms,
                                target_hash.as_deref(),
                            ),
                        );
                    }
                }
            }
        }
        MessageType::FileRequest => {
            // Resume (Phase 2, #10): the requester carries its
            // already-received offset; an old peer sends None (0).
            let resume_from = env.offset.unwrap_or(0);
            if let Some(path) = env.path {
                let entry = engine.lock().unwrap().on_file_request(&path);
                if let Some(entry) = entry {
                    send_file(stream, id, seq, engine, &entry, resume_from);
                }
            }
        }
        MessageType::FileMeta => {
            if let (Some(path), Some(size), Some(hash), Some(mtime)) =
                (env.path.clone(), env.size, env.hash.clone(), env.mtime_ms)
            {
                let entry = FileEntry {
                    path,
                    size,
                    hash,
                    mtime_ms: mtime,
                };
                let _ = engine.lock().unwrap().on_remote_meta(&peer, &entry);
            }
        }
        MessageType::FileChunk => {
            if let (Some(path), Some(offset), Some(data)) = (env.path, env.offset, env.data) {
                if let Ok(bytes) = B64.decode(&data) {
                    let _ = engine
                        .lock()
                        .unwrap()
                        .on_remote_chunk(&peer, &path, offset, &bytes);
                }
            }
        }
        MessageType::FileDone => {
            if let (Some(path), Some(size), Some(hash), Some(mtime)) =
                (env.path, env.size, env.hash, env.mtime_ms)
            {
                let entry = FileEntry {
                    path,
                    size,
                    hash,
                    mtime_ms: mtime,
                };
                let _ = engine.lock().unwrap().on_remote_done(&peer, &entry);
            }
        }
        MessageType::FileDelete => {
            if let (Some(path), Some(deleted_ms)) = (env.path, env.mtime_ms) {
                let _ =
                    engine
                        .lock()
                        .unwrap()
                        .on_remote_delete(&path, deleted_ms, env.hash.as_deref());
            }
        }
        _ => {}
    }
}

/// One side's driver thread: scan, push, re-send the manifest every
/// 2 s, apply received envelopes.
fn run_side(
    id: String,
    engine: Arc<Mutex<FileEngine>>,
    mut stream: Box<dyn ReadWrite + Send>,
    done: Arc<AtomicBool>,
) {
    let mut seq = 0u64;
    let mut last_manifest: BTreeMap<String, FileEntry> = BTreeMap::new();
    let mut last_manifest_sent = 0u64;
    while !done.load(Ordering::Relaxed) {
        let now = now_ms();
        let root = engine.lock().unwrap().root().to_path_buf();
        let report = scan_dir(&root, Some(&last_manifest)).unwrap();
        last_manifest = report.manifest.clone();
        let changes = engine.lock().unwrap().on_local_scan(report, now);
        for change in changes {
            match change {
                LocalChange::Upsert(entry) => {
                    send_file(&mut stream, &id, &mut seq, &engine, &entry, 0)
                }
                LocalChange::Delete {
                    path,
                    deleted_ms,
                    target_hash,
                } => send_env(
                    &mut stream,
                    &Envelope::file_delete_with_target(
                        &id,
                        next_seq(&mut seq),
                        now,
                        &path,
                        deleted_ms,
                        target_hash.as_deref(),
                    ),
                ),
            }
        }
        if now - last_manifest_sent >= 2000 {
            last_manifest_sent = now;
            let (entries, tombs) = {
                let eng = engine.lock().unwrap();
                (eng.local_manifest(), eng.tombstone_deletes())
            };
            send_env(
                &mut stream,
                &Envelope::file_manifest(&id, next_seq(&mut seq), now, entries),
            );
            for (path, deleted_ms, target_hash) in &tombs {
                send_env(
                    &mut stream,
                    &Envelope::file_delete_with_target(
                        &id,
                        next_seq(&mut seq),
                        now,
                        path,
                        *deleted_ms,
                        target_hash.as_deref(),
                    ),
                );
            }
        }
        match recv_envelope(&mut stream) {
            Ok(Some(env)) => handle_env(&engine, &mut stream, &id, &mut seq, env, now),
            _ => {} // timeout / no data yet
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_file(dir: &std::path::Path, rel: &str, content: &[u8]) {
    let full = dir.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut f = std::fs::File::create(&full).unwrap();
    f.write_all(content).unwrap();
    drop(f);
}

fn read_file(dir: &std::path::Path, rel: &str) -> Option<Vec<u8>> {
    std::fs::read(dir.join(rel)).ok()
}

fn wait_until(name: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..2000 {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {name}");
}

#[test]
fn two_file_engines_sync_create_edit_delete_and_offline_delete() {
    let a_id = DeviceIdentity::generate("MacA").unwrap();
    let b_id = DeviceIdentity::generate("WinB").unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let root_a = dir_a.path().to_path_buf();
    let root_b = dir_b.path().to_path_buf();

    let eng_a = Arc::new(Mutex::new(FileEngine::new(root_a.clone())));
    let eng_b = Arc::new(Mutex::new(FileEngine::new(root_b.clone())));
    let done = Arc::new(AtomicBool::new(false));

    // Phase 1-4 run on one connection.
    let (a_stream, b_stream) = connect_pair(&a_id, &b_id);
    let done_a = done.clone();
    let done_b = done.clone();
    let eng_a2 = eng_a.clone();
    let eng_b2 = eng_b.clone();
    let a_id_str = a_id.id.clone();
    let b_id_str = b_id.id.clone();
    let mut th_a = std::thread::spawn(move || run_side(a_id_str, eng_a2, a_stream, done_a));
    let mut th_b = std::thread::spawn(move || run_side(b_id_str, eng_b2, b_stream, done_b));

    // Phase 1: A writes a file; B receives it byte-identical.
    write_file(&root_a, "notes.txt", b"hello file sync");
    wait_until("notes.txt to reach B", || {
        read_file(&root_b, "notes.txt").as_deref() == Some(b"hello file sync")
    });

    // Phase 2: B edits the file; A receives the edit.
    write_file(&root_b, "notes.txt", b"hello file sync v2, edited on B");
    wait_until("notes.txt v2 to reach A", || {
        read_file(&root_a, "notes.txt").as_deref() == Some(b"hello file sync v2, edited on B")
    });

    // Phase 3: both sides create new files at once.
    write_file(&root_a, "sub/deep.txt", b"deep file from A");
    write_file(&root_b, "other.txt", b"other file from B");
    wait_until("both new files everywhere", || {
        read_file(&root_b, "sub/deep.txt").as_deref() == Some(b"deep file from A")
            && read_file(&root_a, "other.txt").as_deref() == Some(b"other file from B")
    });

    // Phase 4: A deletes notes.txt; B deletes its copy.
    std::fs::remove_file(root_a.join("notes.txt")).unwrap();
    wait_until("notes.txt deleted on B", || {
        !root_b.join("notes.txt").exists()
    });
    assert!(!root_a.join("notes.txt").exists());

    // Phase 5: offline delete. Stop both drivers (dropping the
    // connection), delete other.txt on A while B is down, reconnect.
    done.store(true, Ordering::Relaxed);
    th_a.join().unwrap();
    th_b.join().unwrap();
    done.store(false, Ordering::Relaxed);
    std::fs::remove_file(root_a.join("other.txt")).unwrap();
    // Let A's engine record the tombstone before reconnecting: run a
    // scan directly (the driver is stopped, so do it by hand).
    {
        let report = scan_dir(&root_a, None).unwrap();
        eng_a.lock().unwrap().on_local_scan(report, now_ms());
    }
    assert!(eng_a.lock().unwrap().tombstones().contains_key("other.txt"));
    let (a_stream2, b_stream2) = connect_pair(&a_id, &b_id);
    let done_a2 = done.clone();
    let done_b2 = done.clone();
    let eng_a3 = eng_a.clone();
    let eng_b3 = eng_b.clone();
    let a_id_str2 = a_id.id.clone();
    let b_id_str2 = b_id.id.clone();
    th_a = std::thread::spawn(move || run_side(a_id_str2, eng_a3, a_stream2, done_a2));
    th_b = std::thread::spawn(move || run_side(b_id_str2, eng_b3, b_stream2, done_b2));
    // B must delete its stale copy — and must NOT resurrect it on A.
    wait_until("other.txt deleted on B after reconnect", || {
        !root_b.join("other.txt").exists()
    });
    assert!(!root_a.join("other.txt").exists());
    // The surviving file is still in sync on both sides.
    assert_eq!(
        read_file(&root_a, "sub/deep.txt").as_deref(),
        Some(&b"deep file from A"[..])
    );
    assert_eq!(
        read_file(&root_b, "sub/deep.txt").as_deref(),
        Some(&b"deep file from A"[..])
    );

    done.store(true, Ordering::Relaxed);
    th_a.join().unwrap();
    th_b.join().unwrap();
}
