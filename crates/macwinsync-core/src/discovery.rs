//! LAN discovery via mDNS (`_macwinsync._tcp.local`).
//!
//! Discovery only advertises presence; it never confers trust. Trust comes
//! from the pairing code + pinned certificate fingerprint (see transport).

use crate::{err, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

pub const SERVICE_TYPE: &str = "_macwinsync._tcp.local.";

/// What a discovered peer advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub id: String,
    pub name: String,
    /// First 16 hex chars of the peer's cert fingerprint (display only).
    pub fingerprint_prefix: String,
    pub port: u16,
    /// Resolved IP addresses, IPv4 first (finding 6): an IPv6
    /// link-local without a scope id is not connectable.
    pub addresses: Vec<std::net::IpAddr>,
}

/// A discovery event: a peer appeared/changed, or left the LAN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    Found(DiscoveredPeer),
    /// Peer id that is no longer advertised (finding 12 — evict stale).
    Removed(String),
}

/// Prefer usable addresses: RFC1918 LAN IPv4 first, then Tailscale
/// CGNAT (100.64/10), then other IPv4, then global IPv6, link-local
/// last, loopback last (NEW-8: a loopback address is never a peer).
///
/// The dialer tries addresses in this order with a short per-address
/// timeout, so the LAN path is always tried before the Tailscale
/// path, and a dead-end address costs one timeout, not the
/// connection.
pub fn sort_addresses(addrs: &mut [std::net::IpAddr]) {
    addrs.sort_by_key(|a| match a {
        std::net::IpAddr::V4(v4) => {
            if v4.is_loopback() {
                5
            } else if v4.is_private() {
                0 // RFC1918 LAN (10/8, 172.16/12, 192.168/16)
            } else if is_cgnat_100_64_10(v4) {
                1 // Tailscale / Headscale (100.64.0.0/10)
            } else {
                2 // other IPv4 (e.g. a public address)
            }
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() {
                5
            } else if v6.segments()[0] & 0xffc0 == 0xfe80 {
                4 // link-local (fe80::/10) — unusable without a scope id
            } else {
                3
            }
        }
    });
}

/// True for 100.64.0.0/10 (CGNAT), the range Tailscale and Headscale
/// assign to tailnet nodes. No std helper exists for this range.
pub fn is_cgnat_100_64_10(v4: &std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000
}

/// True for an interface that carries tunnelled / virtual traffic
/// rather than a physical LAN: VPN tunnels (`utun*`, `tun*`, `tap*`,
/// `ppp*`, WireGuard `wg*`, anything with `vpn` in the name) and
/// container/VM bridges (`docker*`, `br-*`, `veth*`, `virbr*`).
/// Only used to *order* advertised addresses (Issue #14): a VPN that
/// took the default route must not outrank the Wi-Fi address, and a
/// Docker bridge must not outrank it either. Nothing is excluded on
/// this basis — a tunnel address is still advertised and tried, just
/// last.
fn is_tunnel_or_virtual_interface(name: &str) -> bool {
    let n = name.to_lowercase();
    n.starts_with("utun")
        || n.starts_with("tun")
        || n.starts_with("tap")
        || n.starts_with("ppp")
        || n.starts_with("wg")
        || n.contains("vpn")
        || n.starts_with("docker")
        || n.starts_with("br-")
        || n.starts_with("veth")
        || n.starts_with("virbr")
}

/// Rank this machine's IPv4 interfaces for advertisement, pure for
/// testing (Issue #14).
///
/// The old `primary_local_ip()` (a UDP `connect` to 8.8.8.8) picked
/// exactly one address — the default route's — and needed a route to
/// the internet to return anything at all. On a purely offline LAN
/// (no gateway) it returned `None`, and when a VPN took the default
/// route it returned the VPN address, so peers dialled a dead end
/// first (3 s timeout) or had nothing to dial.
///
/// Now every usable IPv4 address is ranked and all of them are
/// advertised; the dial side already tries them in order
/// (`sort_addresses`). Order: the default-route (primary) address
/// first when it is not on a tunnel/virtual interface, then other
/// RFC1918 LAN addresses on real interfaces, then other IPv4, then
/// anything on a tunnel/virtual interface; a numeric tiebreak keeps
/// the order deterministic. Loopback, IPv6, and CGNAT (100.64/10)
/// never appear here — the tailnet address comes from
/// `tailscale_ip()` and loopback is never a peer address.
pub fn rank_local_ipv4(
    interfaces: &[(String, std::net::IpAddr)],
    primary: Option<std::net::IpAddr>,
) -> Vec<std::net::IpAddr> {
    let mut addrs: Vec<(std::net::Ipv4Addr, bool)> = interfaces
        .iter()
        .filter_map(|(name, ip)| match ip {
            std::net::IpAddr::V4(v4) if !v4.is_loopback() && !is_cgnat_100_64_10(v4) => {
                Some((*v4, is_tunnel_or_virtual_interface(name)))
            }
            _ => None,
        })
        .collect();
    // One address, one entry: the same IP on two interfaces (an
    // alias) keeps the real-interface row, not the tunnel one.
    addrs.sort_by_key(|(ip, tunnel)| (ip.octets(), *tunnel));
    addrs.dedup_by(|b, a| a.0 == b.0);
    addrs.sort_by_key(|(ip, tunnel)| {
        let is_primary = primary
            .map(|p| p == std::net::IpAddr::V4(*ip))
            .unwrap_or(false);
        (*tunnel, !is_primary, !ip.is_private(), ip.octets())
    });
    addrs
        .into_iter()
        .map(|(ip, _)| std::net::IpAddr::V4(ip))
        .collect()
}

/// This machine's non-loopback, non-CGNAT IPv4 addresses, ranked for
/// advertisement (Issue #14). Best-effort: on any error it returns an
/// empty list instead of failing.
pub fn local_ipv4_candidates() -> Vec<std::net::IpAddr> {
    rank_local_ipv4(&list_interfaces(), primary_local_ip())
}

/// All non-loopback interfaces as (name, address) pairs.
/// Best-effort: on any error it returns an empty list.
fn list_interfaces() -> Vec<(String, std::net::IpAddr)> {
    if_addrs::get_if_addrs()
        .map(|ifaces| {
            ifaces
                .into_iter()
                .filter(|iface| !iface.addr.ip().is_loopback())
                .map(|iface| (iface.name, iface.addr.ip()))
                .collect()
        })
        .unwrap_or_default()
}

/// Pick the Tailscale address out of an interface list, pure for
/// testing. Only an interface whose name literally contains
/// `tailscale` (`tailscale0`, `Tailscale`) qualifies (Issue #13).
///
/// The old rule also accepted macOS `utun*` — but `utun*` is the
/// generic tunnel interface: any VPN (WireGuard, OpenVPN, a company
/// VPN) creates one, so a 100.64/10 address on a company VPN's
/// `utun` was misidentified as a tailnet address and broadcast to
/// peers. A `utun*` interface alone no longer qualifies; the
/// authoritative source is `tailscale status --json`
/// (`tailscale_ip_from_status_json`), and this name check is only
/// its fallback when the CLI is unavailable. A 100.64/10 address on
/// an unnamed interface is an ISP CGNAT WAN address, not a tailnet
/// address — advertising it would be a dead end that costs a 3 s
/// dial timeout whenever LAN is down, so it is deliberately NOT
/// picked (review S3).
pub fn pick_tailscale_ip(interfaces: &[(String, std::net::IpAddr)]) -> Option<std::net::IpAddr> {
    interfaces
        .iter()
        .find(|(name, ip)| {
            name.to_lowercase().contains("tailscale")
                && match ip {
                    std::net::IpAddr::V4(v4) => is_cgnat_100_64_10(v4),
                    _ => false,
                }
        })
        .map(|(_, ip)| *ip)
}

/// Parse `tailscale status --json`: the daemon's own answer for this
/// node's tailnet address (`Self.TailscaleIPs`, first IPv4 in
/// 100.64/10). Pure for testing; `None` on malformed JSON, a missing
/// `Self` block, or no CGNAT address (Tailscale not logged in).
pub fn tailscale_ip_from_status_json(json: &str) -> Option<std::net::IpAddr> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let ips = v.get("Self")?.get("TailscaleIPs")?.as_array()?;
    ips.iter()
        .filter_map(|ip| ip.as_str()?.parse::<std::net::IpAddr>().ok())
        .find(|ip| matches!(ip, std::net::IpAddr::V4(v4) if is_cgnat_100_64_10(v4)))
}

/// Candidate locations for the `tailscale` CLI, in order: PATH first,
/// then the macOS app bundle (the GUI app is not on PATH — the App
/// Store / direct-download install puts no `tailscale` on `$PATH`,
/// but `/Applications/Tailscale.app/Contents/MacOS/Tailscale`
/// accepts the same CLI arguments), Homebrew, /usr/local, and the
/// Windows install dir.
#[cfg(windows)]
const TAILSCALE_CLI_CANDIDATES: &[&str] =
    &["tailscale", r"C:\Program Files\Tailscale\tailscale.exe"];
#[cfg(not(windows))]
const TAILSCALE_CLI_CANDIDATES: &[&str] = &[
    "tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
];

/// Run `tailscale status --json` with one binary and return the
/// tailnet address, or `None` when the binary is missing, the daemon
/// is not running, or the output does not parse. Bounded to 2 s: a
/// wedged daemon must not stall discovery (the network watcher calls
/// `advertise_addresses()` every 5 s). Stdout is read on its own
/// thread while waiting: a big tailnet's status JSON can exceed the
/// 64 KiB pipe buffer, and reading only after exit would deadlock
/// the child instead.
fn tailscale_ip_via_cli_bin(bin: &str) -> Option<std::net::IpAddr> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut command = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        // The desktop app has no console. Keep periodic probes from opening one.
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = out_tx.send(out);
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                // The pipe closes when the child exits, so the reader
                // finishes promptly; 1 s is only a bound, not a wait.
                let out = out_rx
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .ok()?;
                return tailscale_ip_from_status_json(&out);
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// This machine's Tailscale address via the CLI (Issue #13), cached
/// for 30 s: the network watcher calls `advertise_addresses()` every
/// 5 s and must not spawn a process on every tick. Both a hit and a
/// miss are cached — a miss means tailscaled is not answering, and
/// re-probing it every 5 s buys nothing. The fallback notice is
/// logged only when a fresh probe fails, so it fires at most once
/// per 30 s and only when a CGNAT-shaped address exists at all.
fn tailscale_ip_via_cli_cached() -> Option<std::net::IpAddr> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<(Option<std::time::Instant>, Option<std::net::IpAddr>)>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new((None, None)));
    {
        // Check the cache, then release the lock BEFORE the probe:
        // the probe can take up to 2 s per candidate binary, and
        // holding the mutex across it would stall every other
        // caller of `advertise_addresses()` (notably the 5 s network
        // watcher). Two threads probing at once is harmless — the
        // result is idempotent and both store it.
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(at), value) = (guard.0, guard.1) {
            if at.elapsed() < std::time::Duration::from_secs(30) {
                return value;
            }
        }
    }
    let value = TAILSCALE_CLI_CANDIDATES
        .iter()
        .find_map(|bin| tailscale_ip_via_cli_bin(bin));
    if value.is_none() {
        crate::diag(
            "MacWinSync: `tailscale status` unavailable; falling back to interface-name heuristic for the Tailscale address",
        );
    }
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = (Some(std::time::Instant::now()), value);
    }
    value
}

/// This machine's Tailscale address (100.64/10), if Tailscale is
/// running. Best-effort: None when Tailscale is not running or has
/// no address (LAN-only is the common case).
///
/// Authoritative first: `tailscale status --json` (the daemon's own
/// answer — interface names are never consulted). Only when the CLI
/// is unavailable does it fall back to the interface-name heuristic
/// (`pick_tailscale_ip`, an interface literally named *tailscale*);
/// a `utun*` interface alone is no longer treated as Tailscale, so
/// a company VPN's 100.64/10 address is never broadcast as a
/// tailnet address (Issue #13). Discovery never breaks when
/// Tailscale is absent: the fast path below skips the CLI entirely
/// when no CGNAT-shaped address exists on any interface.
pub fn tailscale_ip() -> Option<std::net::IpAddr> {
    let interfaces = list_interfaces();
    if !interfaces
        .iter()
        .any(|(_, ip)| matches!(ip, std::net::IpAddr::V4(v4) if is_cgnat_100_64_10(v4)))
    {
        return None;
    }
    if let Some(ip) = tailscale_ip_via_cli_cached() {
        return Some(ip);
    }
    pick_tailscale_ip(&interfaces)
}

/// Addresses to advertise in mDNS (v0.4, extended in Phase 2):
/// every ranked local IPv4 candidate (Issue #14 — the old code
/// advertised only the default-route address, which is `None` on an
/// offline LAN and the VPN address when a VPN takes the default
/// route), then the Tailscale address when one exists. The dialer
/// tries them in this order (sorted LAN-first by `sort_addresses`
/// on receipt), so a peer on the same Wi-Fi connects over LAN and a
/// peer on another network (or behind a VPN that blocks LAN
/// multicast) falls back to the tailnet address. Empty when neither
/// is known — the caller falls back to addr-auto instead of
/// advertising nothing.
///
/// Pure form (Round 2, #42): the LAN candidates and the Tailscale
/// address are inputs, so the ordering / dedup rules are testable
/// with injected data instead of depending on the test host's NICs.
pub fn advertise_addresses_from(
    lan: Vec<std::net::IpAddr>,
    tailscale: Option<std::net::IpAddr>,
) -> Vec<std::net::IpAddr> {
    let mut addrs = lan;
    if let Some(ts) = tailscale {
        if !addrs.contains(&ts) {
            addrs.push(ts);
        }
    }
    addrs
}

pub fn advertise_addresses() -> Vec<std::net::IpAddr> {
    advertise_addresses_from(local_ipv4_candidates(), tailscale_ip())
}

/// This machine's own LAN addresses (loopback excluded), IPv4 first.
///
/// Shown in the status window so the user can read off the IP to type
/// on the other device when pairing. Best-effort: on any error it
/// returns an empty list instead of failing.
/// The single "real" IP of this machine: the source address the OS
/// picks for the default route. A UDP `connect` sends nothing — the OS
/// just selects the interface — so this returns the LAN/Wi-Fi address
/// (e.g. 192.168.31.39), not a Tailscale address (100.64/10) or a
/// VM host-only adapter (e.g. 192.168.56.1). `None` when offline or
/// when no usable route exists; callers fall back to the full list.
pub fn primary_local_ip() -> Option<std::net::IpAddr> {
    use std::net::UdpSocket;
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_ipv4() && !ip.is_loopback() {
        Some(ip)
    } else {
        None
    }
}

pub fn local_addresses() -> Vec<std::net::IpAddr> {
    let mut addrs: Vec<std::net::IpAddr> = if_addrs::get_if_addrs()
        .map(|ifaces| {
            ifaces
                .into_iter()
                .filter(|iface| !iface.addr.ip().is_loopback())
                .map(|iface| iface.addr.ip())
                .collect()
        })
        .unwrap_or_default();
    addrs.sort();
    addrs.dedup();
    sort_addresses(&mut addrs);
    addrs
}

/// Build the TXT properties we advertise.
pub fn txt_properties(id: &str, fingerprint: &str) -> Vec<(String, String)> {
    vec![
        ("id".to_string(), id.to_string()),
        ("fp".to_string(), fingerprint.chars().take(16).collect()),
    ]
}

/// Parse TXT properties back into (id, fingerprint prefix).
pub fn parse_txt(props: &mdns_sd::TxtProperties) -> Result<(String, String)> {
    let id = props
        .get_property_val_str("id")
        .ok_or_else(|| err("discovery TXT missing id"))?;
    let fp = props
        .get_property_val_str("fp")
        .ok_or_else(|| err("discovery TXT missing fp"))?;
    Ok((id.to_string(), fp.to_string()))
}

/// Order-insensitive address-set comparison (Phase 1, #2): true
/// when the two sets differ — an address appeared, vanished, or
/// changed. Used by the network watcher to decide whether the
/// advertised set needs re-registering. Duplicates and ordering
/// are ignored; only membership matters.
pub fn addresses_changed(old: &[std::net::IpAddr], new: &[std::net::IpAddr]) -> bool {
    use std::collections::HashSet;
    let a: HashSet<_> = old.iter().collect();
    let b: HashSet<_> = new.iter().collect();
    a != b
}

/// Build the mDNS service record for this device (shared by
/// `start` and `re_register`, Phase 1 #2).
///
/// Address advertisement (v0.2.1, extended in v0.4, Phase 2): the
/// service is registered with explicit addresses — every ranked
/// local IPv4 candidate (Issue #14, not just the default-route one)
/// plus the Tailscale address when one exists (100.64/10, confirmed
/// via `tailscale status --json`, Issue #13) — not
/// `enable_addr_auto()`. Addr-auto advertised every interface,
/// so peers were offered Tailscale (100.64/10) and VM host-only
/// (192.168.56.1) addresses first and dialled dead ends. When no
/// usable address is known (offline LAN with no gateway, no
/// Tailscale) the lookup returns an empty list and we fall back
/// to addr-auto, so the service is still discoverable instead of
/// advertising nothing.
fn build_service_info(id: &str, name: &str, fingerprint: &str, port: u16) -> Result<ServiceInfo> {
    let name = crate::device::sanitize_device_name(name);
    let host = format!("{id}.local.");
    let props = txt_properties(id, fingerprint);
    let props_ref: Vec<(&str, &str)> = props
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let primary = advertise_addresses();
    if !primary.is_empty() {
        // mdns-sd accepts a slice of addresses (AsIpAddrs for
        // &[IpAddr]): LAN first, Tailscale second. The peer's
        // dialer tries them in the order discovery delivers them
        // (sorted LAN-first by sort_addresses on receipt).
        ServiceInfo::new(
            SERVICE_TYPE,
            &name,
            &host,
            &primary[..],
            port,
            &props_ref[..],
        )
        .map_err(|e| err(format!("mDNS service info failed: {e}")))
    } else {
        Ok(
            ServiceInfo::new(SERVICE_TYPE, &name, &host, "", port, &props_ref[..])
                .map_err(|e| err(format!("mDNS service info failed: {e}")))?
                .enable_addr_auto(),
        )
    }
}

/// A running discovery session: registers this device and browses for peers.
pub struct Discovery {
    daemon: ServiceDaemon,
    service_name: String,
    /// Registration params, kept so `re_register` can re-announce
    /// with fresh addresses after a wake / network change (Phase 1,
    /// #1/#2) without the caller re-supplying them.
    id: String,
    fingerprint: String,
    port: u16,
}

impl Discovery {
    /// Register this device on `port` and start browsing. `on_peer` is
    /// called on the browsing thread for each resolved peer.
    ///
    /// Address advertisement (v0.2.1, extended in v0.4): see
    /// `build_service_info`. The registration params are kept on the
    /// session, so `re_register` can re-announce with the current
    /// addresses after a wake or a network change (Phase 1, #1/#2)
    /// instead of the old "picked once at startup, restart to
    /// re-advertise" behaviour.
    pub fn start(
        id: &str,
        name: &str,
        fingerprint: &str,
        port: u16,
    ) -> Result<(Self, std::sync::mpsc::Receiver<DiscoveryEvent>)> {
        // v0.3.2: a DNS-SD instance name is a single label — sanitize
        // defensively here too, so a legacy stored name with a dot
        // (`MacBook-Air.local`) can never reach ServiceInfo::new.
        let name = crate::device::sanitize_device_name(name);
        let daemon = ServiceDaemon::new().map_err(|e| err(format!("mDNS failed: {e}")))?;
        let info = build_service_info(id, &name, fingerprint, port)?;
        daemon
            .register(info)
            .map_err(|e| err(format!("mDNS register failed: {e}")))?;
        let receiver = daemon
            .browse(SERVICE_TYPE)
            .map_err(|e| err(format!("mDNS browse failed: {e}")))?;
        let (tx, rx) = std::sync::mpsc::channel::<DiscoveryEvent>();
        std::thread::spawn(move || {
            // ServiceRemoved only carries the instance fullname, not the
            // TXT properties, so keep a fullname -> id map (finding 12).
            let mut by_fullname: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for event in receiver.iter() {
                let ev = match event {
                    ServiceEvent::ServiceResolved(info) => {
                        match parse_txt(info.get_properties()) {
                            Ok((peer_id, fp)) => {
                                // Display name is the instance name, not
                                // the full "name._macwinsync._tcp.local."
                                // string (nit 19).
                                let name = info
                                    .get_fullname()
                                    .strip_suffix("._macwinsync._tcp.local.")
                                    .unwrap_or(info.get_fullname())
                                    .to_string();
                                by_fullname
                                    .insert(info.get_fullname().to_string(), peer_id.clone());
                                let mut addresses: Vec<std::net::IpAddr> = info
                                    .get_addresses()
                                    .iter()
                                    .map(|a| a.to_ip_addr())
                                    .collect();
                                sort_addresses(&mut addresses);
                                Some(DiscoveryEvent::Found(DiscoveredPeer {
                                    id: peer_id,
                                    name,
                                    fingerprint_prefix: fp,
                                    port: info.get_port(),
                                    addresses,
                                }))
                            }
                            Err(_) => None,
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        by_fullname.remove(&fullname).map(DiscoveryEvent::Removed)
                    }
                    _ => None,
                };
                if let Some(ev) = ev {
                    if tx.send(ev).is_err() {
                        break;
                    }
                }
            }
        });
        Ok((
            Self {
                daemon,
                service_name: name,
                id: id.to_string(),
                fingerprint: fingerprint.to_string(),
                port,
            },
            rx,
        ))
    }

    /// Re-announce this device with the *current* local addresses
    /// (Phase 1, #1/#2): call after a wake or a network change, when
    /// the addresses picked at startup may be stale (new DHCP lease,
    /// switched Wi-Fi).
    ///
    /// mdns-sd re-registering the same service replaces the old
    /// announcement — no `unregister` first — and the browse session
    /// (and its receiver) is untouched, so discovery of peers keeps
    /// running. Returns the addresses just advertised, so the
    /// caller can record the new advertised set.
    pub fn re_register(&self) -> Result<Vec<std::net::IpAddr>> {
        let info = build_service_info(&self.id, &self.service_name, &self.fingerprint, self.port)?;
        self.daemon
            .register(info)
            .map_err(|e| err(format!("mDNS re-register failed: {e}")))?;
        Ok(advertise_addresses())
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses_never_includes_loopback() {
        for addr in local_addresses() {
            assert!(!addr.is_loopback(), "loopback leaked: {addr}");
        }
    }

    #[test]
    fn primary_local_ip_is_ipv4_if_present() {
        if let Some(ip) = primary_local_ip() {
            assert!(ip.is_ipv4(), "primary IP is not IPv4: {ip}");
            assert!(!ip.is_loopback(), "primary IP is loopback: {ip}");
        }
    }

    #[test]
    fn sort_addresses_prefers_ipv4_over_link_local_v6() {
        let mut addrs = vec![
            "fe80::1".parse().unwrap(),
            "2001:db8::1".parse().unwrap(),
            "192.168.1.5".parse().unwrap(),
        ];
        sort_addresses(&mut addrs);
        assert_eq!(addrs[0].to_string(), "192.168.1.5");
        assert_eq!(addrs[1].to_string(), "2001:db8::1");
        assert_eq!(addrs[2].to_string(), "fe80::1");
    }

    #[test]
    fn sort_addresses_puts_tailscale_after_lan_before_global_v6() {
        // v0.4: the dialer tries LAN first, then the tailnet address.
        let mut addrs = vec![
            "2001:db8::1".parse().unwrap(),
            "100.64.1.2".parse().unwrap(),
            "192.168.1.5".parse().unwrap(),
            "8.8.8.8".parse().unwrap(),
        ];
        sort_addresses(&mut addrs);
        assert_eq!(addrs[0].to_string(), "192.168.1.5");
        assert_eq!(addrs[1].to_string(), "100.64.1.2");
        assert_eq!(addrs[2].to_string(), "8.8.8.8");
        assert_eq!(addrs[3].to_string(), "2001:db8::1");
    }

    #[test]
    fn cgnat_range_detection() {
        assert!(is_cgnat_100_64_10(&"100.64.0.1".parse().unwrap()));
        assert!(is_cgnat_100_64_10(&"100.127.255.255".parse().unwrap()));
        assert!(!is_cgnat_100_64_10(&"100.63.255.255".parse().unwrap()));
        assert!(!is_cgnat_100_64_10(&"100.128.0.1".parse().unwrap()));
        assert!(!is_cgnat_100_64_10(&"192.168.1.1".parse().unwrap()));
    }

    #[test]
    fn pick_tailscale_ip_prefers_named_interface() {
        let ifaces = vec![
            ("eth0".to_string(), "100.64.1.2".parse().unwrap()),
            ("tailscale0".to_string(), "100.64.1.3".parse().unwrap()),
        ];
        assert_eq!(
            pick_tailscale_ip(&ifaces).map(|ip| ip.to_string()),
            Some("100.64.1.3".to_string())
        );
        // No named interface: an unnamed CGNAT address is an ISP
        // CGNAT WAN address, not a tailnet address — do not pick it
        // (review S3: advertising it would be a dead-end dial).
        let ifaces = vec![("eth0".to_string(), "100.64.1.2".parse().unwrap())];
        assert_eq!(pick_tailscale_ip(&ifaces), None);
        // No CGNAT address at all.
        let ifaces = vec![("eth0".to_string(), "192.168.1.5".parse().unwrap())];
        assert_eq!(pick_tailscale_ip(&ifaces), None);
        // A named Tailscale interface with a non-CGNAT address is not
        // a tailnet address either.
        let ifaces = vec![("tailscale0".to_string(), "192.168.1.5".parse().unwrap())];
        assert_eq!(pick_tailscale_ip(&ifaces), None);
    }

    #[test]
    fn pick_tailscale_ip_rejects_company_vpn_utun() {
        // Issue #13: macOS `utun*` is the generic tunnel interface —
        // a company VPN's 100.64/10 address on `utun5` must NOT be
        // mistaken for a tailnet address, even though it looks
        // exactly like one. Only an interface literally named
        // *tailscale* qualifies now; the authoritative source is
        // `tailscale status --json`.
        let ifaces = vec![("utun5".to_string(), "100.64.1.2".parse().unwrap())];
        assert_eq!(pick_tailscale_ip(&ifaces), None);
        let ifaces = vec![
            ("utun5".to_string(), "100.64.1.2".parse().unwrap()),
            ("tailscale0".to_string(), "100.64.1.3".parse().unwrap()),
        ];
        assert_eq!(
            pick_tailscale_ip(&ifaces).map(|ip| ip.to_string()),
            Some("100.64.1.3".to_string())
        );
    }

    #[test]
    fn tailscale_ip_from_status_json_reads_self_ips() {
        // `tailscale status --json`: Self.TailscaleIPs carries the
        // tailnet IPv4 first, then the ULA IPv6.
        let json = r#"{"Self":{"TailscaleIPs":["100.101.2.3","fd7a:115c:a1e0::1"],"Online":true},"Peer":{}}"#;
        assert_eq!(
            tailscale_ip_from_status_json(json).map(|ip| ip.to_string()),
            Some("100.101.2.3".to_string())
        );
        // No CGNAT address (not logged in / exit-node-only): None.
        let json = r#"{"Self":{"TailscaleIPs":["fd7a:115c:a1e0::1"]}}"#;
        assert_eq!(tailscale_ip_from_status_json(json), None);
        // Missing Self, empty list, malformed JSON: None, never a
        // panic — a wedged daemon must not break discovery.
        assert_eq!(tailscale_ip_from_status_json(r#"{"Peer":{}}"#), None);
        assert_eq!(
            tailscale_ip_from_status_json(r#"{"Self":{"TailscaleIPs":[]}}"#),
            None
        );
        assert_eq!(tailscale_ip_from_status_json("not json"), None);
        assert_eq!(tailscale_ip_from_status_json(""), None);
    }

    #[test]
    fn rank_local_ipv4_prefers_lan_over_vpn_default_route() {
        // Issue #14: a VPN took the default route, so the 8.8.8.8
        // probe returns the VPN address (10.8.0.2 on utun3) — the
        // Wi-Fi LAN address must still rank first.
        let ifaces = vec![
            ("utun3".to_string(), "10.8.0.2".parse().unwrap()),
            ("en0".to_string(), "192.168.1.5".parse().unwrap()),
        ];
        let ranked = rank_local_ipv4(&ifaces, Some("10.8.0.2".parse().unwrap()));
        assert_eq!(ranked[0].to_string(), "192.168.1.5");
        assert_eq!(ranked[1].to_string(), "10.8.0.2");
    }

    #[test]
    fn rank_local_ipv4_offline_lan_without_default_route() {
        // Issue #14: pure offline LAN, no gateway — primary is None,
        // but the Wi-Fi address is still advertised, ahead of the
        // Docker bridge.
        let ifaces = vec![
            ("docker0".to_string(), "172.17.0.1".parse().unwrap()),
            ("en0".to_string(), "192.168.1.5".parse().unwrap()),
        ];
        let ranked = rank_local_ipv4(&ifaces, None);
        assert_eq!(ranked[0].to_string(), "192.168.1.5");
        assert_eq!(ranked[1].to_string(), "172.17.0.1");
    }

    #[test]
    fn rank_local_ipv4_primary_first_and_excludes_cgnat_loopback() {
        let ifaces = vec![
            ("lo".to_string(), "127.0.0.1".parse().unwrap()),
            ("eth0".to_string(), "10.0.0.9".parse().unwrap()),
            ("en0".to_string(), "192.168.1.5".parse().unwrap()),
            ("utun4".to_string(), "100.64.1.2".parse().unwrap()),
        ];
        let ranked = rank_local_ipv4(&ifaces, Some("192.168.1.5".parse().unwrap()));
        // Primary first, then the other LAN address; loopback and the
        // CGNAT (tailnet) address are never local candidates.
        assert_eq!(
            ranked.iter().map(|ip| ip.to_string()).collect::<Vec<_>>(),
            vec!["192.168.1.5", "10.0.0.9"]
        );
        // Same interface listed twice (alias): one entry.
        let ifaces = vec![
            ("en0".to_string(), "192.168.1.5".parse().unwrap()),
            ("bridge0".to_string(), "192.168.1.5".parse().unwrap()),
        ];
        assert_eq!(rank_local_ipv4(&ifaces, None).len(), 1);
    }

    #[test]
    fn advertise_addresses_is_lan_first_tailscale_second() {
        // Round 2, #42: this used to call the live
        // `advertise_addresses()`, so its result depended on the
        // test host's NICs (a host with no Tailscale interface, or
        // with a CGNAT WAN address, exercised a different branch
        // than a developer's Mac). The ordering / dedup rules now
        // run on injected data, so the result is identical on every
        // host: LAN candidates first (already ranked by
        // `rank_local_ipv4`), the tailnet address second, no
        // duplicates, no CGNAT in the LAN part.
        let lan = rank_local_ipv4(
            &[
                ("en0".to_string(), "192.168.1.5".parse().unwrap()),
                // Same IP on a second interface (an alias): one entry.
                ("bridge0".to_string(), "192.168.1.5".parse().unwrap()),
                ("en1".to_string(), "10.0.0.7".parse().unwrap()),
                // CGNAT (ISP WAN) and loopback never advertise.
                ("en2".to_string(), "100.64.1.2".parse().unwrap()),
                ("lo0".to_string(), "127.0.0.1".parse().unwrap()),
            ],
            Some("192.168.1.5".parse().unwrap()),
        );
        let ts: std::net::IpAddr = "100.64.9.9".parse().unwrap();
        let addrs = advertise_addresses_from(lan, Some(ts));
        assert_eq!(
            addrs,
            vec![
                "192.168.1.5".parse().unwrap(),
                "10.0.0.7".parse().unwrap(),
                ts,
            ]
        );
        // A tailnet address that is already a LAN candidate is not
        // duplicated (and stays in its LAN position, not appended).
        let addrs = advertise_addresses_from(
            vec!["192.168.1.5".parse().unwrap()],
            Some("192.168.1.5".parse().unwrap()),
        );
        assert_eq!(
            addrs,
            vec!["192.168.1.5".parse::<std::net::IpAddr>().unwrap()]
        );
        // No Tailscale: just the LAN list, unchanged.
        let addrs = advertise_addresses_from(vec!["192.168.1.5".parse().unwrap()], None);
        assert_eq!(
            addrs,
            vec!["192.168.1.5".parse::<std::net::IpAddr>().unwrap()]
        );
    }

    #[test]
    fn addresses_changed_is_order_and_duplicate_insensitive() {
        let a: Vec<std::net::IpAddr> = vec!["192.168.1.5".parse().unwrap()];
        let b: Vec<std::net::IpAddr> = vec!["192.168.1.5".parse().unwrap()];
        assert!(!addresses_changed(&a, &b));
        // Same set, different order / duplicates: no change.
        let c: Vec<std::net::IpAddr> = vec![
            "100.64.1.2".parse().unwrap(),
            "192.168.1.5".parse().unwrap(),
            "192.168.1.5".parse().unwrap(),
        ];
        let d: Vec<std::net::IpAddr> = vec![
            "192.168.1.5".parse().unwrap(),
            "100.64.1.2".parse().unwrap(),
        ];
        assert!(!addresses_changed(&c, &d));
        // An address appeared, vanished, or changed: change.
        let e: Vec<std::net::IpAddr> = vec!["192.168.1.6".parse().unwrap()];
        assert!(addresses_changed(&a, &e));
        assert!(addresses_changed(&a, &[]));
        assert!(addresses_changed(&[], &b));
    }

    #[test]
    fn re_register_reannounces_with_current_addresses() {
        // Needs a working mDNS daemon (UDP sockets). In a sandbox
        // without one this is untestable, not a failure — skip
        // instead of failing the suite.
        let Ok((discovery, _rx)) = Discovery::start(
            "test-device-1",
            "TestMac",
            "abcdef0123456789abcdef0123456789",
            53318,
        ) else {
            eprintln!("skipping re_register test: mDNS daemon unavailable");
            return;
        };
        let addrs = discovery.re_register().expect("re-register must succeed");
        assert_eq!(addrs, advertise_addresses());
        // A second re-register is equally fine (wake storms).
        let again = discovery
            .re_register()
            .expect("repeat re-register must succeed");
        assert_eq!(again, addrs);
    }

    #[test]
    fn txt_round_trip() {
        let fp = "abcdef0123456789abcdef0123456789";
        let props = txt_properties("device-1", fp);
        let props_ref: Vec<(&str, &str)> = props
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "TestMac",
            "device-1.local.",
            "192.168.1.2",
            53318,
            &props_ref[..],
        )
        .unwrap();
        let (id, prefix) = parse_txt(info.get_properties()).unwrap();
        assert_eq!(id, "device-1");
        assert_eq!(prefix, "abcdef0123456789");
    }

    #[test]
    fn service_info_accepts_explicit_ipaddr() {
        // v0.2.1: registration passes the default-route IP as an
        // IpAddr (not a string, not addr-auto) — lock the call shape.
        let props = txt_properties("device-1", "abcdef0123456789abcdef0123456789");
        let props_ref: Vec<(&str, &str)> = props
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let ip: std::net::IpAddr = "192.168.1.2".parse().unwrap();
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "TestMac",
            "device-1.local.",
            ip,
            53318,
            &props_ref[..],
        )
        .unwrap();
        assert!(!info.is_addr_auto());
        assert_eq!(info.get_addresses().len(), 1);
    }

    #[test]
    fn service_info_accepts_lan_plus_tailscale_slice() {
        // v0.4: registration passes a slice of addresses (LAN +
        // Tailscale) — both must be advertised, no addr-auto.
        let props = txt_properties("device-1", "abcdef0123456789abcdef0123456789");
        let props_ref: Vec<(&str, &str)> = props
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let addrs: Vec<std::net::IpAddr> = vec![
            "192.168.1.2".parse().unwrap(),
            "100.64.1.2".parse().unwrap(),
        ];
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "TestMac",
            "device-1.local.",
            &addrs[..],
            53318,
            &props_ref[..],
        )
        .unwrap();
        assert!(!info.is_addr_auto());
        assert_eq!(info.get_addresses().len(), 2);
    }
}
