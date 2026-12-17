//! Run the real CLI with an isolated XDG data directory on Linux CI.
#![cfg(target_os = "linux")]
use macwinsync_core::{
    cli::{Request, Server},
    paths::Mapping,
    store::Store,
};
use std::process::Command;
#[test]
fn cli_paths_and_single_device_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("MacWinSync");
    Store::new(home.clone())
        .save_mappings(&[Mapping {
            mac: "/Users/alex/项目".into(),
            windows: r"D:\Projects".into(),
        }])
        .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mws"))
            .env("XDG_DATA_HOME", temp.path())
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap()
    };
    let path = run(&["path", r"d:\projects\a b.txt", "--to", "mac"]);
    assert!(path.status.success());
    assert_eq!(
        String::from_utf8(path.stdout).unwrap(),
        "/Users/alex/项目/a b.txt\n"
    );
    assert!(!run(&["devices"]).status.success());
    let _server = Server::start(&home, |r| match r {
        Request::Devices => Ok("Mac\nPC".into()),
        Request::Send { peer, paths }
            if peer == "pc" && paths.len() == 2 && paths.iter().all(|p| p.is_absolute()) =>
        {
            Ok("queued".into())
        }
        Request::Clipboard { peer } if peer == "pc" => Ok("image".into()),
        _ => Err("not selected".into()),
    })
    .unwrap();
    assert_eq!(run(&["devices"]).stdout, b"Mac\nPC\n");
    assert_eq!(
        run(&["send", "设计.png", "two files", "--to", "pc"]).stdout,
        b"queued\n"
    );
    assert_eq!(run(&["clipboard", "--to", "pc"]).stdout, b"image\n");
    assert!(!run(&["send", "x", "--to", "mac"]).status.success());
    assert!(!run(&["send", "x"]).status.success());
}
