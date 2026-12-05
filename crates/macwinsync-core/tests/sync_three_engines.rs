//! End-to-end: three SyncEngines in a full mesh (A-B, A-C, B-C), each
//! pair connected by a single loopback TLS channel. A copy on any node
//! reaches the other two, and clipboard writes stay bounded (no echo
//! loop).
//!
//! This is the multi-device test for MacWinSync v0.1: the desktop app
//! fans one envelope out to every paired peer, and each pair carries
//! traffic both ways on one connection — the dialling side reads the
//! peer's data on the connection it opened, it does not wait for the
//! peer to dial back. The driver below mirrors that: each node polls
//! its engine once per step, fans the envelope out to all of its
//! streams, and reads every stream.

use macwinsync_core::clipboard::{decode_png, Clipboard, MockClipboard};
use macwinsync_core::device::DeviceIdentity;
use macwinsync_core::protocol::Envelope;
use macwinsync_core::sync::{AppliedClipboard, SyncEngine, DEBOUNCE_MS};
use macwinsync_core::transport::{
    accept_tls, build_client_config, build_server_config, connect_tls, recv_envelope, send_envelope,
};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type SharedClip = Arc<Mutex<MockClipboard>>;

/// One shared millisecond clock for all nodes, so last-write-wins
/// ordering matches wall-clock order across threads.
static CLOCK: AtomicU64 = AtomicU64::new(10_000);

fn now_ms() -> u64 {
    CLOCK.fetch_add(50, Ordering::Relaxed)
}

/// Open one TLS channel between two identities. Returns
/// (dialler stream, accepter stream). Mirrors the app: the dialler
/// sends first, the accepter reads first.
fn connect_pair(
    a: &DeviceIdentity,
    b: &DeviceIdentity,
) -> (
    macwinsync_core::transport::TlsClientStream,
    macwinsync_core::transport::TlsServerStream,
) {
    let server_cfg = Arc::new(build_server_config(b, &[&a.cert_pem]).expect("server config"));
    let client_cfg = Arc::new(build_client_config(a, &[&b.cert_pem]).expect("client config"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle =
        std::thread::spawn(move || accept_tls(&listener, server_cfg).expect("accept"));
    let client = connect_tls(&addr, client_cfg).expect("connect");
    let server = server_handle.join().expect("server accept");
    // Short read timeouts keep a drive step bounded so the other side
    // gets a turn; a timeout is just "no data yet".
    client
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    server
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    (client, server)
}

/// One drive step for one node: feed local clipboard changes into the
/// engine, fan one polled envelope out to every stream, then send
/// pending retries and receive on every stream.
///
/// Streams are boxed: a node holds one accepted stream (server side)
/// and one dialled stream (client side), and the two stream types
/// differ — same erasure the desktop app uses for its shared
/// connections. (`dyn Read + Write` does not compile — a trait object
/// allows only one non-auto trait — so the two are fused first.)
trait ReadWrite: std::io::Read + std::io::Write {}
impl<T: std::io::Read + std::io::Write> ReadWrite for T {}

struct Node {
    engine: SyncEngine,
    clip: SharedClip,
    streams: Vec<Box<dyn ReadWrite + Send>>,
    outboxes: Vec<Option<Envelope>>,
    last_text: Option<String>,
}

impl Node {
    fn drive(&mut self) {
        let now = now_ms();
        let current = self.clip.lock().unwrap().get_text().unwrap();
        if current != self.last_text {
            if let Some(text) = &current {
                self.engine.on_local_clipboard(text, now);
            }
            self.last_text = current;
        }
        if let Some(env) = self.engine.poll(now + DEBOUNCE_MS) {
            for outbox in self.outboxes.iter_mut() {
                *outbox = Some(env.clone());
            }
        }
        for (stream, outbox) in self.streams.iter_mut().zip(self.outboxes.iter_mut()) {
            if let Some(env) = outbox.take() {
                if send_envelope(stream, &env).is_err() {
                    *outbox = Some(env); // retry next step
                }
            }
            match recv_envelope(stream) {
                Ok(Some(env)) => {
                    if let Some(applied) = self.engine.on_remote(&env, now) {
                        match applied {
                            AppliedClipboard::Text(text) => {
                                self.clip.lock().unwrap().set_text(&text).unwrap();
                            }
                            AppliedClipboard::Image(png) => {
                                let img = decode_png(&png).unwrap();
                                self.clip.lock().unwrap().set_image(img).unwrap();
                            }
                        }
                    }
                }
                _ => {} // timeout / no data yet
            }
        }
    }
}

fn text_of(clip: &SharedClip) -> Option<String> {
    clip.lock().unwrap().get_text().unwrap()
}

fn writes_of(clip: &SharedClip) -> usize {
    clip.lock().unwrap().writes
}

/// Wait until `cond` holds, up to ~20 s of drive steps, then assert.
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
fn three_engines_mesh_sync_every_way_without_echo_loop() {
    let a_id = DeviceIdentity::generate("MacA").unwrap();
    let b_id = DeviceIdentity::generate("WinB").unwrap();
    let c_id = DeviceIdentity::generate("MacC").unwrap();

    // Full mesh, one connection per pair. The dialler is listed first.
    let (a_to_b, b_from_a) = connect_pair(&a_id, &b_id);
    let (a_to_c, c_from_a) = connect_pair(&a_id, &c_id);
    let (b_to_c, c_from_b) = connect_pair(&b_id, &c_id);

    let clip_a: SharedClip = Arc::new(Mutex::new(MockClipboard::with_text("from A")));
    let clip_b: SharedClip = Arc::new(Mutex::new(MockClipboard::new()));
    let clip_c: SharedClip = Arc::new(Mutex::new(MockClipboard::new()));
    let done = Arc::new(AtomicBool::new(false));

    // B runs in its own thread (streams: accepted from A, dialled to C).
    let clip_b2 = clip_b.clone();
    let done_b = done.clone();
    let b_thread = std::thread::spawn(move || {
        let mut node = Node {
            engine: SyncEngine::new(&b_id.id),
            clip: clip_b2,
            streams: vec![Box::new(b_from_a), Box::new(b_to_c)],
            outboxes: vec![None, None],
            last_text: None,
        };
        while !done_b.load(Ordering::Relaxed) {
            node.drive();
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    // C runs in its own thread (streams: accepted from A, accepted from B).
    let clip_c2 = clip_c.clone();
    let done_c = done.clone();
    let c_thread = std::thread::spawn(move || {
        let mut node = Node {
            engine: SyncEngine::new(&c_id.id),
            clip: clip_c2,
            streams: vec![Box::new(c_from_a), Box::new(c_from_b)],
            outboxes: vec![None, None],
            last_text: None,
        };
        while !done_c.load(Ordering::Relaxed) {
            node.drive();
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    // Main thread drives A (streams: dialled to B, dialled to C).
    let mut node_a = Node {
        engine: SyncEngine::new(&a_id.id),
        clip: clip_a.clone(),
        streams: vec![Box::new(a_to_b), Box::new(a_to_c)],
        outboxes: vec![None, None],
        last_text: None,
    };
    let drive_a = |node: &mut Node| {
        node.drive();
        std::thread::sleep(Duration::from_millis(10));
    };

    // Phase 1: A's copy reaches B and C.
    wait_until("A's copy to reach B and C", || {
        drive_a(&mut node_a);
        text_of(&clip_b).as_deref() == Some("from A")
            && text_of(&clip_c).as_deref() == Some("from A")
    });

    // Phase 2: B's copy reaches A and C — B never dials A; its data
    // travels on the connection A opened (the bidirectional fix).
    clip_b.lock().unwrap().set_text("from B").unwrap();
    wait_until("B's copy to reach A and C", || {
        drive_a(&mut node_a);
        text_of(&clip_a).as_deref() == Some("from B")
            && text_of(&clip_c).as_deref() == Some("from B")
    });

    // Phase 3: C's copy reaches A and B.
    clip_c.lock().unwrap().set_text("from C").unwrap();
    wait_until("C's copy to reach A and B", || {
        drive_a(&mut node_a);
        text_of(&clip_a).as_deref() == Some("from C")
            && text_of(&clip_b).as_deref() == Some("from C")
    });

    done.store(true, Ordering::Relaxed);
    b_thread.join().unwrap();
    c_thread.join().unwrap();

    assert_eq!(text_of(&clip_a).as_deref(), Some("from C"));
    assert_eq!(text_of(&clip_b).as_deref(), Some("from C"));
    assert_eq!(text_of(&clip_c).as_deref(), Some("from C"));
    // No echo loop: each clipboard is written exactly as often as it
    // should be — A: 2 applies (from B, from C); B and C: 2 applies
    // plus the 1 copy the test itself set.
    assert_eq!(writes_of(&clip_a), 2);
    assert_eq!(writes_of(&clip_b), 3);
    assert_eq!(writes_of(&clip_c), 3);
}
