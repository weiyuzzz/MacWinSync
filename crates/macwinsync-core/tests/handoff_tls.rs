//! Real paired TLS, including a zero-length file and a multi-chunk payload.
use macwinsync_core::{
    device::DeviceIdentity,
    transfer::{self, Offer},
    transport,
};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::Arc,
    time::Duration,
};
#[test]
fn encrypted_batch_saved_before_ack() {
    let temp = tempfile::tempdir().unwrap();
    let files = [temp.path().join("empty.txt"), temp.path().join("示例.bin")];
    fs::write(&files[0], []).unwrap();
    fs::write(&files[1], vec![53; 2_000_001]).unwrap();
    let list = files
        .iter()
        .map(|path| Offer::at(path).unwrap())
        .collect::<Vec<_>>();
    let out = temp.path().join("received");
    let target = out.clone();
    let client = DeviceIdentity::generate("controller").unwrap();
    let server = DeviceIdentity::generate("receiver").unwrap();
    let sc = transport::build_server_config(&server, &[&client.cert_pem]).unwrap();
    let cc = transport::build_client_config(&client, &[&server.cert_pem]).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let thread = std::thread::spawn(move || {
        let mut s = transport::accept_tls(&listener, Arc::new(sc)).unwrap();
        s.get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for item in transfer::offers(&mut s).unwrap() {
            let dst = transfer::receive(&mut s, &target, &item, || true).unwrap();
            assert!(dst.is_file());
        }
        s.write_all(&[1]).unwrap();
        s.flush().unwrap();
    });
    let mut s = transport::connect_tls(&addr, Arc::new(cc)).unwrap();
    s.get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    transfer::header(&mut s, &list).unwrap();
    for (file, item) in files.iter().zip(list.iter()) {
        transfer::send(&mut s, file, item, || true).unwrap();
    }
    let mut ack = [0];
    s.read_exact(&mut ack).unwrap();
    assert_eq!(ack, [1]);
    thread.join().unwrap();
    for (file, item) in files.iter().zip(list.iter()) {
        assert_eq!(
            fs::read(file).unwrap(),
            fs::read(out.join(&item.name)).unwrap()
        );
    }
}
