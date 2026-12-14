//! Online-only extensions to the clipboard. Only a small header is JSON.
//! PNG bytes are streamed in bounded chunks. File lists never transfer a
//! local path or read an arbitrary file from the clipboard. Each end resolves
//! references independently against its own verified sync index.
use crate::{
    auxiliary,
    logger::lock_or_recover,
    state::{AppState, SharedConn},
};
use macwinsync_core::{
    clipboard::{decode_png, Clipboard, SystemClipboard},
    filesync::{hash_file, is_ignored, join_under},
    now_ms,
    protocol::{Envelope, CAP_PROBE_ONLY, MAX_CLIPBOARD_IMAGE_BYTES},
    sync::hash_bytes,
    transport::{send_envelope, TlsServerStream},
};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub(crate) const STREAM_V1: u32 = CAP_PROBE_ONLY | 0x20;
pub(crate) const MAX_PNG: usize = 20 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
const MAX_FILES: usize = 32;
const MAX_HEADER: usize = 32 * 1024;

#[derive(Default)]
pub(crate) struct Transfers {
    epoch: AtomicU64,
    receiving: Mutex<()>,
}

impl Transfers {
    pub(crate) fn cancel(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
enum Content {
    Png { size: usize, hash: String },
    Files(Vec<(String, String)>),
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Header {
    timestamp: u64,
    content: Content,
}

impl Content {
    fn digest(&self) -> io::Result<String> {
        match self {
            Self::Png { size, hash }
                if *size > MAX_CLIPBOARD_IMAGE_BYTES && *size <= MAX_PNG && hash.len() == 64 =>
            {
                Ok(hash.clone())
            }
            Self::Files(list) if !list.is_empty() && list.len() <= MAX_FILES => {
                Ok(hash_bytes(&serde_json::to_vec(list)?))
            }
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

pub(crate) struct Job {
    header: Header,
    png: Vec<u8>,
    epoch: u64,
    root: u64,
    destinations: Vec<(String, SharedConn)>,
}

fn file_ref(state: &AppState, path: &str) -> Option<(PathBuf, String)> {
    if path.contains(':') || is_ignored(path) {
        return None;
    }
    let root = lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger).clone();
    let local = join_under(&root, path).ok()?;
    let hash = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
        .local_entry(path)?
        .hash
        .clone();
    local.is_file().then_some((local, hash))
}

pub(crate) fn files(state: &AppState, tx: &SyncSender<Job>, paths: Vec<PathBuf>) -> Option<()> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return None;
    }
    let generation = state.sync_root_gen.load(Ordering::Acquire);
    let root = lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger).clone();
    let mut refs = Vec::new();
    for path in paths {
        let rel = path
            .strip_prefix(&root)
            .ok()?
            .to_str()?
            .replace(std::path::MAIN_SEPARATOR, "/");
        let (actual, hash) = file_ref(state, &rel)?;
        if actual != path {
            return None;
        }
        refs.push((rel, hash));
    }
    queue(state, tx, Content::Files(refs), vec![], generation);
    Some(())
}

pub(crate) fn image(state: &AppState, tx: &SyncSender<Job>, png: Vec<u8>) {
    queue(
        state,
        tx,
        Content::Png {
            size: png.len(),
            hash: hash_bytes(&png),
        },
        png,
        state.sync_root_gen.load(Ordering::Acquire),
    );
}

fn queue(state: &AppState, tx: &SyncSender<Job>, content: Content, png: Vec<u8>, root: u64) {
    let Ok(hash) = content.digest() else { return };
    let timestamp = now_ms();
    let epoch = state.streamed.epoch.load(Ordering::Acquire);
    if !lock_or_recover(&state.engine, "engine", &state.file_logger).accept_streamed(
        &hash,
        &state.identity.id,
        timestamp,
        timestamp,
    ) {
        return;
    }
    let destinations = lock_or_recover(&state.conns, "conns", &state.file_logger)
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect::<Vec<_>>();
    if destinations.is_empty()
        || tx
            .try_send(Job {
                header: Header { content, timestamp },
                png,
                epoch,
                root,
                destinations,
            })
            .is_err()
    {
        state.push_log(
            "warn",
            "Large image or synced-file list stayed local (offline or busy)".into(),
        );
    }
}

pub(crate) fn worker(state: Arc<AppState>) -> SyncSender<Job> {
    let (tx, rx) = sync_channel::<Job>(1);
    std::thread::spawn(move || {
        for job in rx {
            for (id, conn) in &job.destinations {
                if send(&state, id, conn, &job).is_err() {
                    state.push_log("warn","Could not share large image or synced-file list. Check both versions and connection.".into());
                } else {
                    state.record_sync_sent(id);
                }
            }
        }
    });
    tx
}

fn current(s: &AppState, id: &str, conn: &SharedConn, epoch: u64, root: u64) -> bool {
    s.streamed.epoch.load(Ordering::Acquire) == epoch
        && s.sync_root_gen.load(Ordering::Acquire) == root
        && s.get_conn(id).is_some_and(|live| Arc::ptr_eq(&live, conn))
        && !s.is_paused()
}

// The index can lag an edit. Verify both copies from disk.
fn verified_paths(
    state: &AppState,
    list: &[(String, String)],
    valid: impl Fn() -> bool,
) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for (path, expected) in list {
        let (actual, indexed) = file_ref(state, path).ok_or(io::ErrorKind::NotFound)?;
        if !valid()
            || &indexed != expected
            || hash_file(&actual).map_err(io::Error::other)? != *expected
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        paths.push(actual);
    }
    Ok(paths)
}

fn send(state: &AppState, id: &str, conn: &SharedConn, job: &Job) -> io::Result<()> {
    let valid = || current(state, id, conn, job.epoch, job.root);
    let peer = state
        .store
        .load_paired()
        .map_err(io::Error::other)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or(io::ErrorKind::PermissionDenied)?;
    if let Content::Files(list) = &job.header.content {
        verified_paths(state, list, valid)?;
    }
    let bytes = serde_json::to_vec(&job.header)?;
    if bytes.len() > MAX_HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut stream = auxiliary::open(state, id, &peer.fingerprint, STREAM_V1, valid)
        .map_err(io::Error::other)?;
    if !valid() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(12)))?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    for chunk in job.png.chunks(CHUNK) {
        if !valid() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        stream.write_all(chunk)?;
    }
    stream.flush()?;
    let mut ack = [0];
    stream.read_exact(&mut ack)?;
    if ack != [1] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn read_header(stream: &mut impl Read) -> io::Result<Header> {
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; n];
    stream.read_exact(&mut data)?;
    let header: Header = serde_json::from_slice(&data)?;
    header.content.digest()?;
    Ok(header)
}

fn read_png(
    input: &mut impl Read,
    n: usize,
    hash: &str,
    valid: impl Fn() -> bool,
) -> io::Result<Vec<u8>> {
    if n <= MAX_CLIPBOARD_IMAGE_BYTES || n > MAX_PNG {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; n];
    for chunk in data.chunks_mut(CHUNK) {
        if !valid() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        input.read_exact(chunk)?;
    }
    if hash_bytes(&data) != hash {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}

pub(crate) fn receive(state: &AppState, id: &str, mut stream: TlsServerStream) -> io::Result<()> {
    let _guard = state
        .streamed
        .receiving
        .try_lock()
        .map_err(|_| io::ErrorKind::WouldBlock)?;
    let conn = state.get_conn(id).ok_or(io::ErrorKind::NotConnected)?;
    let epoch = state.streamed.epoch.load(Ordering::Acquire);
    let root = state.sync_root_gen.load(Ordering::Acquire);
    let started = Instant::now();
    let valid =
        || current(state, id, &conn, epoch, root) && started.elapsed() < Duration::from_secs(30);
    if !valid() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    let mut cb = SystemClipboard::new().map_err(io::Error::other)?;
    let before = cb.change_count().map_err(io::Error::other)?;
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(3)))?;
    stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(2)))?;
    send_envelope(
        &mut stream,
        &Envelope::hello_caps(&state.identity.id, 0, now_ms(), STREAM_V1),
    )
    .map_err(io::Error::other)?;
    let header = read_header(&mut stream)?;
    let hash = header.content.digest()?;
    let mut paths = vec![];
    let image = match header.content {
        Content::Png { size, .. } => {
            let png = read_png(&mut stream, size, &hash, valid)?;
            Some(decode_png(&png).map_err(io::Error::other)?)
        }
        Content::Files(list) => {
            paths = verified_paths(state, &list, valid)?;
            None
        }
    };
    if !valid()
        || cb.change_count().map_err(io::Error::other)? != before
        || !lock_or_recover(&state.engine, "engine", &state.file_logger).accept_streamed(
            &hash,
            id,
            header.timestamp,
            now_ms(),
        )
    {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    if let Some(img) = image {
        cb.set_image(img)
    } else {
        cb.set_files(&paths)
    }
    .map_err(io::Error::other)?;
    state.record_sync_received(id);
    stream.write_all(&[1])?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_limits() {
        assert!(read_header(&mut &[255; 4][..]).is_err());
        assert!(Content::Files(vec![]).digest().is_err());
        assert!(Content::Files(vec![("x".into(), "y".into()); 33])
            .digest()
            .is_err());
        assert!(read_png(&mut io::empty(), MAX_PNG + 1, "", || true).is_err());
    }
    #[test]
    fn large_png_round_trip() {
        let mut seed = 0x5432_192au32;
        let bytes: Vec<u8> = (0..1024 * 640 * 4)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        let image = arboard::ImageData {
            width: 1024,
            height: 640,
            bytes: bytes.into(),
        };
        let png = macwinsync_core::clipboard::encode_png(&image).unwrap();
        assert!(png.len() > MAX_CLIPBOARD_IMAGE_BYTES);
        let header = Header {
            timestamp: 10,
            content: Content::Png {
                size: png.len(),
                hash: hash_bytes(&png),
            },
        };
        let data = serde_json::to_vec(&header).unwrap();
        let mut buffer = (data.len() as u32).to_be_bytes().to_vec();
        buffer.extend(data);
        buffer.extend(&png);
        let mut wire = &buffer[..];
        let header = read_header(&mut wire).unwrap();
        let Content::Png { size, hash } = header.content else {
            panic!()
        };
        let decoded = decode_png(&read_png(&mut wire, size, &hash, || true).unwrap()).unwrap();
        assert_eq!((decoded.width, decoded.height), (1024, 640));
        assert!(decoded.bytes == image.bytes);
        assert!(wire.is_empty());
    }

    #[test]
    fn chunks_validate_hash_and_stop() {
        let data = vec![42; MAX_CLIPBOARD_IMAGE_BYTES + 83];
        let hash = hash_bytes(&data);
        assert_eq!(
            read_png(&mut &data[..], data.len(), &hash, || true).unwrap(),
            data
        );
        assert!(read_png(&mut &data[..], data.len(), "bad", || true).is_err());
        assert!(read_png(&mut &data[..], data.len(), &hash, || false).is_err());
        assert!(read_png(&mut &data[..5], data.len(), &hash, || true).is_err());
    }
}
