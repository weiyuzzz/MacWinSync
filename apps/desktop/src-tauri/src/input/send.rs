use super::*;
use macwinsync_core::{
    input::{Event, Pointer},
    transport::TlsClientStream,
};
use std::{
    io::{self, Read, Write},
    sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender},
};

// Wake the network thread once per batch. Merge adjacent positions BEFORE
// queueing so a brief delay at 1000+ Hz cannot exhaust the transition budget.
pub(super) struct Outbox {
    events: Arc<Mutex<Vec<Event>>>,
    wake: SyncSender<()>,
}

impl Outbox {
    fn new() -> (Self, std::sync::mpsc::Receiver<()>) {
        let (wake, rx) = sync_channel(1);
        (
            Self {
                events: Arc::new(Mutex::new(Vec::with_capacity(64))),
                wake,
            },
            rx,
        )
    }
    pub(super) fn send(&self, event: Event) -> io::Result<()> {
        let mut q = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(prev @ Event::Move(..)), Event::Move(..)) = (q.last_mut(), event) {
            *prev = event;
            return Ok(());
        }
        if q.len() >= 64 {
            return Err(io::Error::other("input transition backlog"));
        }
        if q.is_empty() {
            self.wake
                .try_send(())
                .map_err(|_| io::Error::other("network worker closed"))?;
        }
        q.push(event);
        Ok(())
    }
}

pub(super) fn run(
    mut stream: TlsClientStream,
    t: &Ticket,
    mac_left: bool,
    capture: impl FnOnce(&Ticket, Pointer, Outbox) -> io::Result<()>,
) -> io::Result<()> {
    stream.get_ref().set_read_timeout(Some(LINK_TIMEOUT))?;
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let [a, b, c, d] = size;
    let (width, height) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
    if width < 8 || height < 8 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let pointer = Pointer {
        x: width / 2,
        y: height / 2,
        width,
        height,
        mac_left,
    };
    stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(1)))?;
    // A full queue ends control instead of replaying stale clicks or losing releases.
    let (tx, rx) = Outbox::new();
    let events = tx.events.clone();
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let result = pump(&mut stream, t, rx, events);
            if t.stopped.load(Ordering::Acquire) {
                let _ = stream.get_ref().set_nonblocking(false);
                let _ = Event::Stop.write(&mut stream).and_then(|_| stream.flush());
            }
            t.interrupt();
            result
        });
        capture(t, pointer, tx)?;
        worker
            .join()
            .map_err(|_| io::Error::other("input worker failed"))?
    })
}

fn pump(
    stream: &mut TlsClientStream,
    t: &Ticket,
    rx: std::sync::mpsc::Receiver<()>,
    events: Arc<Mutex<Vec<Event>>>,
) -> io::Result<()> {
    let mut pulse = Instant::now();
    let mut last_ack = Instant::now();
    let period = Duration::from_millis(200);
    let mut bytes = Vec::with_capacity(320);
    let mut batch = Vec::with_capacity(64);
    while t.valid() {
        if pulse.elapsed() >= period {
            // Sample any available replies without waiting for a particular
            // ping. A delayed ACK must never stall mouse and key delivery.
            stream.get_ref().set_nonblocking(true)?;
            let mut ack = [0; 32];
            // Drain delayed replies together so stale ACKs cannot keep a
            // dead connection alive for several more heartbeat intervals.
            for _ in 0..16 {
                match stream.read(&mut ack) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) if ack[..n].iter().all(|&b| b == 1) => last_ack = Instant::now(),
                    Ok(n) if ack[..n].contains(&2) => {
                        t.stop();
                        return Ok(());
                    }
                    Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
            stream.get_ref().set_nonblocking(false)?;
            if last_ack.elapsed() >= LINK_TIMEOUT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no heartbeat replies from peer",
                ));
            }
            Event::Ping.write(stream)?;
            stream.flush()?;
            pulse = Instant::now();
        }
        match rx.recv_timeout(period.saturating_sub(pulse.elapsed())) {
            Ok(()) => {
                bytes.clear();
                std::mem::swap(
                    &mut *events.lock().unwrap_or_else(|e| e.into_inner()),
                    &mut batch,
                );
                for event in batch.drain(..) {
                    event.write(&mut bytes)?;
                }
                if !t.valid() {
                    break;
                }
                stream.write_all(&bytes)?;
                stream.flush()?;
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    Ok(())
}

#[test]
fn motion_burst_preserves_click_boundaries() {
    let (tx, rx) = Outbox::new();
    for i in 0..8000 {
        tx.send(Event::Move(i, 0)).unwrap();
    }
    tx.send(Event::Button(0, true)).unwrap();
    for i in 0..8000 {
        tx.send(Event::Move(0, i)).unwrap();
    }
    tx.send(Event::Button(0, false)).unwrap();
    rx.try_recv().unwrap();
    assert_eq!(
        *tx.events.lock().unwrap(),
        [
            Event::Move(7999, 0),
            Event::Button(0, true),
            Event::Move(0, 7999),
            Event::Button(0, false)
        ]
    );
}

#[test]
fn paired_loopback() {
    use macwinsync_core::{device::DeviceIdentity, input::INPUT_V1, protocol::Envelope, transport};
    let client = DeviceIdentity::generate("test windows").unwrap();
    let server = DeviceIdentity::generate("test mac").unwrap();
    let sc = transport::build_server_config(&server, &[&client.cert_pem]).unwrap();
    let cc = transport::build_client_config(&client, &[&server.cert_pem]).unwrap();
    let gate = Gate::default();
    let t = gate
        .begin(server.id.clone(), server.fingerprint().unwrap(), true)
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let remote = std::thread::spawn(move || {
        let mut s = transport::accept_tls(&listener, Arc::new(sc)).unwrap();
        s.get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let hello = transport::recv_envelope(&mut s).unwrap().unwrap();
        assert_eq!(hello.caps(), INPUT_V1);
        assert!(hello.is_probe_hello());
        transport::send_envelope(&mut s, &Envelope::hello_caps(&server.id, 0, 0, INPUT_V1))
            .unwrap();
        s.get_ref().set_nodelay(true).unwrap();
        // Isolate frame + TLS loopback cost from the OS and display.
        for _ in 0..256 {
            assert_eq!(Event::read(&mut s).unwrap(), Event::Ping);
            s.write_all(&[1]).unwrap();
            s.flush().unwrap();
        }
        s.write_all(&[4, 0, 3, 0]).unwrap();
        s.flush().unwrap();
        let mut events = vec![];
        let mut pings = 0;
        while let Ok(event) = Event::read(&mut s) {
            if event == Event::Ping {
                pings += 1;
                if pings <= 5 {
                    continue;
                }
                s.write_all(&[1]).unwrap();
                s.flush().unwrap();
                continue;
            }
            events.push(event);
        }
        assert!(pings > 5);
        events
    });
    let mut s = transport::connect_tls(&addr, Arc::new(cc)).unwrap();
    crate::auxiliary::handshake(&mut s, &client.id, &t.id, &t.fingerprint, INPUT_V1).unwrap();
    assert!(s.get_ref().nodelay().unwrap());
    let mut times = Vec::new();
    for _ in 0..256 {
        let begin = Instant::now();
        Event::Ping.write(&mut s).unwrap();
        s.flush().unwrap();
        let mut ack = [0];
        s.read_exact(&mut ack).unwrap();
        assert_eq!(ack, [1]);
        times.push(begin.elapsed());
    }
    times.sort_unstable();
    println!(
        "TLS loopback RTT (256 samples, no OS input): median {:?}, p95 {:?}, p99 {:?}",
        times[127], times[243], times[253]
    );
    run(s, &t, false, |_, p, tx| {
        assert_eq!((p.width, p.height), (1024, 768));
        tx.send(Event::Enter(10, 5))?;
        // Cover the reported failure after roughly 15 s, including an
        // initial second of missed replies, without injecting OS input.
        std::thread::sleep(Duration::from_secs(18));
        for event in [
            Event::Key(17, true),
            Event::Button(0, true),
            Event::Button(0, false),
            Event::Key(17, false),
            Event::Leave,
        ] {
            tx.send(event).unwrap();
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        remote.join().unwrap(),
        [
            Event::Enter(10, 5),
            Event::Key(17, true),
            Event::Button(0, true),
            Event::Button(0, false),
            Event::Key(17, false),
            Event::Leave
        ]
    );
}

#[test]
fn silent_peer_ends_capture_even_if_socket_is_open() {
    use macwinsync_core::{device::DeviceIdentity, transport};
    let client = DeviceIdentity::generate("client").unwrap();
    let server = DeviceIdentity::generate("server").unwrap();
    let sc = transport::build_server_config(&server, &[&client.cert_pem]).unwrap();
    let cc = transport::build_client_config(&client, &[&server.cert_pem]).unwrap();
    let t = Gate::default()
        .begin(server.id.clone(), server.fingerprint().unwrap(), true)
        .unwrap();
    t.connected.store(true, Ordering::Release);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = std::thread::spawn(move || {
        let mut s = transport::accept_tls(&listener, Arc::new(sc)).unwrap();
        s.get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        s.write_all(&[4, 0, 3, 0]).unwrap();
        s.flush().unwrap();
        // Read normally but never acknowledge a heartbeat.
        while let Ok(event) = Event::read(&mut s) {
            assert_eq!(event, Event::Ping);
        }
    });
    let s = transport::connect_tls(&addr, Arc::new(cc)).unwrap();
    let result = run(s, &t, false, |t, _, _tx| {
        let start = Instant::now();
        while t.valid() && start.elapsed() < LINK_TIMEOUT * 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!t.valid());
        Ok(())
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    peer.join().unwrap();
}
