//! Opt-in local CLI. Per-session identities are independent of LAN pairing.
//! No remote addresses are accepted, even in the discovery file.
use crate::{
    device::DeviceIdentity,
    err,
    transport::{accept_tls, build_client_config, build_server_config, connect_tls_timeout},
    Result,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const FILE: &str = "cli-session.json";
const TIMEOUT: Duration = Duration::from_secs(4);
const MAX: usize = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize, Debug)]
pub enum Request {
    Devices,
    Status,
    Paste,
    Copy { peer: String, text: String },
    Send { peer: String, paths: Vec<PathBuf> },
    Clipboard { peer: String },
}
pub type Reply = std::result::Result<String, String>;
#[derive(Serialize, Deserialize)]
struct Credentials {
    port: u16,
    server: String,
    cert: String,
    key: String,
}

fn write_frame(w: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX {
        return Err(err("CLI message too large"));
    }
    w.write_all(&(bytes.len() as u32).to_be_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}
fn read_frame<T: DeserializeOwned>(r: &mut impl Read) -> Result<T> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX {
        return Err(err("CLI message too large"));
    }
    let mut bytes = vec![0; n];
    r.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
fn timeouts(s: &TcpStream) -> Result<()> {
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    Ok(())
}

pub struct Server {
    addr: SocketAddr,
    active: Arc<AtomicBool>,
    file: PathBuf,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        let _ = std::fs::remove_file(&self.file);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}
impl Server {
    pub fn start(dir: &Path, handle: impl Fn(Request) -> Reply + Send + 'static) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        let host = DeviceIdentity::generate("mws-desktop")?;
        let client = DeviceIdentity::generate("mws-cli")?;
        let cfg = Arc::new(build_server_config(&host, &[&client.cert_pem])?);
        let info = Credentials {
            port: addr.port(),
            server: host.cert_pem,
            cert: client.cert_pem,
            key: client.key_pem,
        };
        std::fs::create_dir_all(dir)?;
        let file = dir.join(FILE);
        let temp = dir.join(format!(".cli-{}.tmp", uuid::Uuid::new_v4()));
        let publish = || -> Result<()> {
            let mut f = std::fs::File::create_new(&temp)?;
            crate::acl::restrict_to_current_user(&temp)?;
            f.write_all(&serde_json::to_vec(&info)?)?;
            drop(f);
            std::fs::rename(&temp, &file)?;
            Ok(())
        };
        if let Err(e) = publish() {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        let active = Arc::new(AtomicBool::new(true));
        let server = Self {
            addr,
            file,
            active: active.clone(),
        };
        std::thread::Builder::new()
            .name("mws-local".into())
            .spawn(move || {
                while active.load(Ordering::Acquire) {
                    let Ok(mut stream) = accept_tls(&listener, cfg.clone()) else {
                        break;
                    };
                    if !active.load(Ordering::Acquire) {
                        break;
                    }
                    if timeouts(stream.get_ref()).is_err() {
                        continue;
                    }
                    let Ok(request) = read_frame(&mut stream) else {
                        continue;
                    };
                    if active.load(Ordering::Acquire) {
                        let _ = write_frame(&mut stream, &handle(request));
                    }
                }
            })?;
        Ok(server)
    }
}

pub fn call(dir: &Path, request: &Request) -> Result<String> {
    let bytes = std::fs::read(dir.join(FILE))
        .map_err(|_| err("Open MacWinSync and enable Settings → Local CLI"))?;
    let info: Credentials = serde_json::from_slice(&bytes)?;
    let client = DeviceIdentity {
        id: String::new(),
        name: String::new(),
        cert_pem: info.cert,
        key_pem: info.key,
    };
    let cfg = build_client_config(&client, &[&info.server])?;
    let addr = (Ipv4Addr::LOCALHOST, info.port).into();
    let mut stream = connect_tls_timeout(&addr, Arc::new(cfg), TIMEOUT)?;
    timeouts(stream.get_ref())?;
    write_frame(&mut stream, request)?;
    read_frame::<Reply>(&mut stream)?.map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_authentication_and_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let server = Server::start(dir, |r| match r {
            Request::Status => Ok("ready".into()),
            _ => Err("paused".into()),
        })
        .unwrap();
        assert_eq!(call(dir, &Request::Status).unwrap(), "ready");
        assert_eq!(
            call(dir, &Request::Paste).unwrap_err().to_string(),
            "paused"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join(FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let mut info: Credentials =
            serde_json::from_slice(&std::fs::read(dir.join(FILE)).unwrap()).unwrap();
        let stranger = DeviceIdentity::generate("unpaired").unwrap();
        info.cert = stranger.cert_pem;
        info.key = stranger.key_pem;
        std::fs::write(dir.join(FILE), serde_json::to_vec(&info).unwrap()).unwrap();
        assert!(call(dir, &Request::Status).is_err());
        drop(server);
        assert!(!dir.join(FILE).exists());
        assert!(call(dir, &Request::Status).is_err());
    }
}
