use super::*;
use macwinsync_core::{
    input::{Event, Pointer},
    transport::TlsClientStream,
};
use std::{
    io::{self, Read, Write},
    sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender},
};

pub(super) fn run(
    mut stream: TlsClientStream,
    t: &Ticket,
    mac_left: bool,
    capture: fn(&Ticket, Pointer, SyncSender<Event>) -> io::Result<()>,
) -> io::Result<()> {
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
        .set_read_timeout(Some(Duration::from_millis(450)))?;
    stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_millis(300)))?;
    // A full queue ends control instead of replaying stale clicks or losing releases.
    let (tx, rx) = sync_channel(64);
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let result = pump(&mut stream, t, rx);
            t.stopped.store(true, Ordering::Release);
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
    rx: std::sync::mpsc::Receiver<Event>,
) -> io::Result<()> {
    let mut pulse = Instant::now();
    let mut pending_ack = false;
    let period = Duration::from_millis(150);
    let mut bytes = Vec::with_capacity(320);
    while t.valid() {
        if pulse.elapsed() >= period {
            // Read the *previous* pulse's response, so sending never routinely
            // stalls for a network round trip.
            if pending_ack {
                let mut ack = [0];
                stream.read_exact(&mut ack)?;
                if ack != [1] {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            Event::Ping.write(stream)?;
            stream.flush()?;
            pending_ack = true;
            pulse = Instant::now();
        }
        match rx.recv_timeout(period.saturating_sub(pulse.elapsed())) {
            Ok(first) => {
                bytes.clear();
                let mut prev = first;
                for next in rx.try_iter().take(63) {
                    if !matches!((prev, next), (Event::Move(..), Event::Move(..))) {
                        prev.write(&mut bytes)?;
                    }
                    prev = next;
                }
                prev.write(&mut bytes)?;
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
        while let Ok(event) = Event::read(&mut s) {
            if event == Event::Ping {
                s.write_all(&[1]).unwrap();
                s.flush().unwrap();
                continue;
            }
            events.push(event);
        }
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
        for event in [
            Event::Enter(10, 5),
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
