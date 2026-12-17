//! User-facing CLI. The desktop owns all peer connections and permissions.
use macwinsync_core::{
    cli::{call, Request},
    device::data_dir,
    err, paths,
    protocol::MAX_CLIPBOARD_TEXT_BYTES,
    Result,
};
use std::io::Read;
const HELP: &str = "mws status | devices | paste
mws path PATH --to mac|windows
mws send FILE... --to DEVICE_ID
mws clipboard --to DEVICE_ID     Send copied files or an image
mws copy --to DEVICE_ID          Send UTF-8 text from stdin

Enable Local CLI in Settings. Select the destination under Files before sending.";
fn run(args: &[String]) -> Result<String> {
    let dir = data_dir();
    if args.is_empty() || matches!(args[0].as_str(), "--help" | "-h" | "help") {
        return Ok(format!("{HELP}\n"));
    }
    let request = match args {
        [cmd] if cmd == "status" => Request::Status,
        [cmd] if cmd == "devices" => Request::Devices,
        [cmd] if cmd == "paste" => Request::Paste,
        [cmd, value, flag, to] if cmd == "path" && flag == "--to" => {
            let maps = paths::load(&dir)?;
            return Ok(format!("{}\n", paths::convert(&maps, value, to)?));
        }
        [cmd, flag, peer] if cmd == "copy" && flag == "--to" => {
            let mut text = String::new();
            std::io::stdin()
                .take((MAX_CLIPBOARD_TEXT_BYTES + 1) as u64)
                .read_to_string(&mut text)?;
            if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return Err(err("Expected 1 byte to 1 MiB of UTF-8 text"));
            }
            Request::Copy {
                peer: peer.clone(),
                text,
            }
        }
        [cmd, flag, peer] if cmd == "clipboard" && flag == "--to" => {
            Request::Clipboard { peer: peer.clone() }
        }
        [cmd, files @ .., flag, peer] if cmd == "send" && !files.is_empty() && flag == "--to" => {
            let paths = files
                .iter()
                .map(std::path::absolute)
                .collect::<std::io::Result<Vec<_>>>()?;
            Request::Send {
                peer: peer.clone(),
                paths,
            }
        }
        _ => return Err(err(HELP)),
    };
    let mut answer = call(&dir, &request)?;
    if !matches!(request, Request::Paste) {
        answer.push('\n');
    }
    Ok(answer)
}
fn main() {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(reply) => print!("{reply}"),
        Err(e) => {
            eprintln!("mws: {e}");
            std::process::exit(1)
        }
    }
}
