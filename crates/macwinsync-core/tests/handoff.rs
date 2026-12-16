//! Real framed TLS traffic, isolated folders and no access to the host clipboard.
use macwinsync_core::{
    device::DeviceIdentity,
    handoff::{Batch, CHUNK},
    protocol::{Envelope, MessageType as M, CAP_HANDOFF},
    transport::{
        accept_tls, build_client_config, build_server_config, connect_tls, recv_envelope,
        send_envelope,
    },
};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::Arc,
    time::Duration,
};

fn send<S: Read + Write>(s: &mut S, id: &str, batch: &Batch) {
    let mut start = Envelope::hello(id, 42, 0);
    start.msg_type = M::HandoffStart;
    start.text = Some(serde_json::to_string(&batch.manifest).unwrap());
    send_envelope(s, &start).unwrap();
    for offset in (0..batch.bytes().len()).step_by(CHUNK) {
        send_envelope(s, &batch.chunk_frame(id, 42, offset).unwrap()).unwrap();
    }
    let mut end = Envelope::hello(id, 42, 0);
    end.msg_type = M::HandoffEnd;
    send_envelope(s, &end).unwrap();
    let ack = recv_envelope(s).unwrap().unwrap();
    assert_eq!((ack.seq, ack.msg_type), (42, M::HandoffSaved));
}
fn receive<S: Read + Write>(s: &mut S, id: &str) -> Batch {
    let start = recv_envelope(s).unwrap().unwrap();
    assert_eq!(start.msg_type, M::HandoffStart);
    let mut received =
        Batch::receive(serde_json::from_str(start.text.as_ref().unwrap()).unwrap()).unwrap();
    loop {
        let env = recv_envelope(s).unwrap().unwrap();
        assert_eq!(env.seq, start.seq);
        if env.msg_type == M::HandoffEnd {
            break;
        }
        let before = received.bytes().len();
        received.apply_chunk(&env).unwrap();
        assert!(received.bytes().len() > before);
    }
    let tmp = tempfile::tempdir().unwrap();
    let paths = received.save(tmp.path()).unwrap();
    assert_eq!(std::fs::read(&paths[0]).unwrap(), received.bytes());
    let mut ack = Envelope::hello(id, start.seq, 0);
    ack.msg_type = M::HandoffSaved;
    send_envelope(s, &ack).unwrap();
    received
}

#[test]
fn bidirectional_chunked_batch_and_save_receipt() {
    let a = DeviceIdentity::generate("A").unwrap();
    let b = DeviceIdentity::generate("B").unwrap();
    let server_cfg = Arc::new(build_server_config(&b, &[&a.cert_pem]).unwrap());
    let client_cfg = Arc::new(build_client_config(&a, &[&b.cert_pem]).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let child = std::thread::spawn(move || {
        let mut server = accept_tls(&listener, server_cfg).unwrap();
        server
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let hello = recv_envelope(&mut server).unwrap().unwrap();
        assert_ne!(hello.caps() & CAP_HANDOFF, 0);
        let batch = receive(&mut server, &b.id);
        send(&mut server, &b.id, &batch);
    });
    let mut client = connect_tls(&addr, client_cfg).unwrap();
    client
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    send_envelope(&mut client, &Envelope::hello_caps(&a.id, 0, 0, CAP_HANDOFF)).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("跨平台.bin");
    std::fs::write(&path, vec![19; CHUNK * 2 + 5]).unwrap();
    let source = Batch::files(&[path]).unwrap();
    send(&mut client, &a.id, &source);
    let result = receive(&mut client, &a.id);
    assert_eq!(result.bytes(), source.bytes());
    child.join().unwrap();
}

#[test]
fn cancel_then_retry_large_screenshot() {
    let bytes: Vec<u8> = (0..1024 * 1024)
        .flat_map(|n: u32| n.wrapping_mul(2654435761).to_le_bytes())
        .collect();
    let image = arboard::ImageData {
        width: 1024,
        height: 1024,
        bytes: bytes.into(),
    };
    let png = macwinsync_core::clipboard::encode_png(&image).unwrap();
    assert!(png.len() > 2 * 1024 * 1024);
    let batch = Batch::image(png).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut rx = Batch::receive(batch.manifest.clone()).unwrap();
    let first = batch.chunk_frame("a", 10, 0).unwrap();
    rx.apply_chunk(&first).unwrap();
    assert!(rx.apply_chunk(&first).is_err());
    assert!(rx.save(tmp.path()).is_err());
    drop(rx);
    let mut retry = Batch::receive(batch.manifest.clone()).unwrap();
    for offset in (0..batch.bytes().len()).step_by(CHUNK) {
        retry
            .apply_chunk(&batch.chunk_frame("a", 11, offset).unwrap())
            .unwrap();
    }
    let paths = retry.save(tmp.path()).unwrap();
    assert_eq!(paths.len(), 1);
    let decoded = macwinsync_core::clipboard::decode_png(retry.bytes()).unwrap();
    assert_eq!(decoded.bytes, image.bytes);
}
