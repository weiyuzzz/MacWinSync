//! End-to-end: two SyncEngines over a loopback TLS channel with mock
//! clipboards. A copies -> B receives; B copies -> A receives; and the
//! total number of clipboard writes stays bounded (no echo loop).
//!
//! Both TLS streams are driven concurrently (server in its own thread):
//! rustls handshakes need both sides reading and writing at the same
//! time, so a sequential drive deadlocks.

use macwinsync_core::clipboard::{decode_png, encode_png, Clipboard, MockClipboard};
use macwinsync_core::device::DeviceIdentity;
use macwinsync_core::protocol::Envelope;
use macwinsync_core::sync::{hash_bytes, AppliedClipboard, SyncEngine, DEBOUNCE_MS};
use macwinsync_core::transport::{
    accept_tls, build_client_config, build_server_config, connect_tls, recv_envelope, send_envelope,
};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type SharedClip = Arc<Mutex<MockClipboard>>;

/// One drive step for one side: feed local clipboard changes into the
/// engine, send anything pending, receive anything pending and apply it.
/// Read timeouts keep a step bounded so the other side gets a turn.
/// `outbox` retries a send that failed (e.g. mid-handshake) instead of
/// dropping the envelope.
fn drive<S: std::io::Read + std::io::Write>(
    engine: &mut SyncEngine,
    clip: &SharedClip,
    stream: &mut S,
    last_text: &mut Option<String>,
    outbox: &mut Option<Envelope>,
    now: u64,
) {
    let current = clip.lock().unwrap().get_text().unwrap();
    if current != *last_text {
        if let Some(text) = &current {
            engine.on_local_clipboard(text, now);
        }
        *last_text = current;
    }
    if outbox.is_none() {
        *outbox = engine.poll(now + DEBOUNCE_MS);
    }
    if let Some(env) = outbox.take() {
        match send_envelope(stream, &env) {
            Ok(()) => {}
            Err(_) => *outbox = Some(env), // retry next step
        }
    }
    match recv_envelope(stream) {
        Ok(Some(env)) => {
            if let Some(applied) = engine.on_remote(&env, now) {
                match applied {
                    AppliedClipboard::Text(text) => {
                        clip.lock().unwrap().set_text(&text).unwrap();
                    }
                    AppliedClipboard::Image(png) => {
                        let img = decode_png(&png).unwrap();
                        clip.lock().unwrap().set_image(img).unwrap();
                    }
                }
            }
        }
        _ => {} // timeout / no data yet: the other side gets its turn
    }
}

#[test]
fn two_engines_sync_both_ways_without_echo_loop() {
    let a_id = DeviceIdentity::generate("MacA").unwrap();
    let b_id = DeviceIdentity::generate("WinB").unwrap();

    let server_cfg =
        Arc::new(build_server_config(&b_id, &[&a_id.cert_pem]).expect("server config"));
    let client_cfg =
        Arc::new(build_client_config(&a_id, &[&b_id.cert_pem]).expect("client config"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle =
        std::thread::spawn(move || accept_tls(&listener, server_cfg).expect("accept"));
    let mut a_stream = connect_tls(&addr, client_cfg).expect("connect");
    let mut b_stream = server_handle.join().expect("server accept");
    a_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    b_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();

    let clip_a: SharedClip = Arc::new(Mutex::new(MockClipboard::with_text("hello from A")));
    let clip_b: SharedClip = Arc::new(Mutex::new(MockClipboard::new()));
    let done = Arc::new(AtomicBool::new(false));

    // Server side (B) runs in its own thread.
    let clip_b2 = clip_b.clone();
    let done2 = done.clone();
    let b_thread = std::thread::spawn(move || {
        let mut eng_b = SyncEngine::new(&b_id.id);
        let mut last_text: Option<String> = None;
        let mut outbox: Option<Envelope> = None;
        let mut now = 20_000u64;
        while !done2.load(Ordering::Relaxed) {
            now += 50;
            drive(
                &mut eng_b,
                &clip_b2,
                &mut b_stream,
                &mut last_text,
                &mut outbox,
                now,
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    // Main thread drives A.
    let mut eng_a = SyncEngine::new(&a_id.id);
    let mut last_text: Option<String> = None;
    let mut outbox: Option<Envelope> = None;
    let mut now = 10_000u64;
    let mut phase2_started = false;
    for _ in 0..400 {
        now += 50;
        drive(
            &mut eng_a,
            &clip_a,
            &mut a_stream,
            &mut last_text,
            &mut outbox,
            now,
        );
        let b_text = clip_b.lock().unwrap().get_text().unwrap();
        if b_text.as_deref() == Some("hello from A") && !phase2_started {
            // Phase 2: simulate the user copying on B.
            clip_b.lock().unwrap().set_text("reply from B").unwrap();
            phase2_started = true;
        }
        let a_text = clip_a.lock().unwrap().get_text().unwrap();
        if phase2_started && a_text.as_deref() == Some("reply from B") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done.store(true, Ordering::Relaxed);
    b_thread.join().unwrap();

    assert_eq!(
        clip_b.lock().unwrap().get_text().unwrap().as_deref(),
        Some("reply from B"),
        "B's clipboard ends with its own phase-2 copy"
    );
    assert_eq!(
        clip_a.lock().unwrap().get_text().unwrap().as_deref(),
        Some("reply from B")
    );
    // No echo loop: A applied B's text exactly once, B applied A's once.
    assert_eq!(clip_a.lock().unwrap().writes, 1);
    // B: 1 apply from A + 1 phase-2 set by the test itself.
    assert_eq!(clip_b.lock().unwrap().writes, 2);
}

fn test_image() -> arboard::ImageData<'static> {
    // 4x4 RGBA: a red square.
    arboard::ImageData {
        width: 4,
        height: 4,
        bytes: std::borrow::Cow::Owned(vec![255u8, 0, 0, 255].repeat(16)),
    }
}

/// One drive step for the image test: same shape as `drive`, but the
/// local change is an image (PNG bytes hashed for change detection).
fn drive_image<S: std::io::Read + std::io::Write>(
    engine: &mut SyncEngine,
    clip: &SharedClip,
    stream: &mut S,
    last_image_hash: &mut Option<String>,
    outbox: &mut Option<Envelope>,
    now: u64,
) {
    let current = clip.lock().unwrap().get_image().unwrap();
    let current_png = current.as_ref().map(|img| encode_png(img).unwrap());
    let current_hash = current_png.as_ref().map(|png| hash_bytes(png));
    if current_hash != *last_image_hash {
        if let Some(png) = &current_png {
            engine.on_local_image(png, now);
        }
        *last_image_hash = current_hash;
    }
    if outbox.is_none() {
        *outbox = engine.poll(now + DEBOUNCE_MS);
    }
    if let Some(env) = outbox.take() {
        match send_envelope(stream, &env) {
            Ok(()) => {}
            Err(_) => *outbox = Some(env),
        }
    }
    match recv_envelope(stream) {
        Ok(Some(env)) => {
            if let Some(AppliedClipboard::Image(png)) = engine.on_remote(&env, now) {
                let img = decode_png(&png).unwrap();
                clip.lock().unwrap().set_image(img).unwrap();
            }
        }
        _ => {}
    }
}

#[test]
fn two_engines_sync_image_without_echo_loop() {
    // v0.4: an image copied on A arrives on B's clipboard, and the
    // echo back to A is suppressed (B's watcher sees the applied
    // image but its hash is already in the seen-set).
    let a_id = DeviceIdentity::generate("MacA").unwrap();
    let b_id = DeviceIdentity::generate("WinB").unwrap();

    let server_cfg =
        Arc::new(build_server_config(&b_id, &[&a_id.cert_pem]).expect("server config"));
    let client_cfg =
        Arc::new(build_client_config(&a_id, &[&b_id.cert_pem]).expect("client config"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle =
        std::thread::spawn(move || accept_tls(&listener, server_cfg).expect("accept"));
    let mut a_stream = connect_tls(&addr, client_cfg).expect("connect");
    let mut b_stream = server_handle.join().expect("server accept");
    a_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    b_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();

    let img = test_image();
    let clip_a: SharedClip = Arc::new(Mutex::new(MockClipboard::with_image(img.clone())));
    let clip_b: SharedClip = Arc::new(Mutex::new(MockClipboard::new()));
    let done = Arc::new(AtomicBool::new(false));

    let clip_b2 = clip_b.clone();
    let done2 = done.clone();
    let b_thread = std::thread::spawn(move || {
        let mut eng_b = SyncEngine::new(&b_id.id);
        let mut last_image_hash: Option<String> = None;
        let mut outbox: Option<Envelope> = None;
        let mut now = 20_000u64;
        while !done2.load(Ordering::Relaxed) {
            now += 50;
            drive_image(
                &mut eng_b,
                &clip_b2,
                &mut b_stream,
                &mut last_image_hash,
                &mut outbox,
                now,
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let mut eng_a = SyncEngine::new(&a_id.id);
    let mut last_image_hash: Option<String> = None;
    let mut outbox: Option<Envelope> = None;
    let mut now = 10_000u64;
    for _ in 0..400 {
        now += 50;
        drive_image(
            &mut eng_a,
            &clip_a,
            &mut a_stream,
            &mut last_image_hash,
            &mut outbox,
            now,
        );
        let b_img = clip_b.lock().unwrap().get_image().unwrap();
        if let Some(b_img) = b_img {
            if b_img.width == img.width
                && b_img.height == img.height
                && b_img.bytes.as_ref() == img.bytes.as_ref()
            {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done.store(true, Ordering::Relaxed);
    b_thread.join().unwrap();

    let b_img = clip_b
        .lock()
        .unwrap()
        .get_image()
        .unwrap()
        .expect("B got the image");
    assert_eq!(b_img.width, img.width);
    assert_eq!(b_img.height, img.height);
    assert_eq!(b_img.bytes.as_ref(), img.bytes.as_ref());
    // Applied exactly once on B; A never re-sent its own image.
    assert_eq!(clip_b.lock().unwrap().image_writes, 1);
    assert_eq!(clip_a.lock().unwrap().image_writes, 0);
}
