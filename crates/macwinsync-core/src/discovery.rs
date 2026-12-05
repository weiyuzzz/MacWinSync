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

/// Prefer usable addresses: IPv4 first, then global IPv6, link-local
/// last, loopback last (NEW-8: a loopback address is never a peer).
pub fn sort_addresses(addrs: &mut [std::net::IpAddr]) {
    addrs.sort_by_key(|a| match a {
        std::net::IpAddr::V4(v4) => {
            if v4.is_loopback() {
                3
            } else {
                0
            }
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() {
                3
            } else if v6.segments()[0] & 0xffc0 == 0xfe80 {
                2 // link-local (fe80::/10) — unusable without a scope id
            } else {
                1
            }
        }
    });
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

/// A running discovery session: registers this device and browses for peers.
pub struct Discovery {
    daemon: ServiceDaemon,
    service_name: String,
}

impl Discovery {
    /// Register this device on `port` and start browsing. `on_peer` is
    /// called on the browsing thread for each resolved peer.
    ///
    /// Address advertisement (v0.2.1): the service is registered with
    /// ONE explicit address — the default-route interface from
    /// `primary_local_ip()` (e.g. 192.168.31.39) — not
    /// `enable_addr_auto()`. Addr-auto advertised every interface,
    /// so peers were offered Tailscale (100.64/10) and VM host-only
    /// (192.168.56.1) addresses first and dialled dead ends. When no
    /// default route exists (offline LAN with no gateway) the primary
    /// lookup returns None and we fall back to addr-auto, so the
    /// service is still discoverable instead of advertising nothing.
    /// Trade-off: the advertised address is picked once at startup —
    /// switching Wi-Fi networks needs an app restart to re-advertise.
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
        let host = format!("{id}.local.");
        let props = txt_properties(id, fingerprint);
        let props_ref: Vec<(&str, &str)> = props
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let primary = primary_local_ip();
        let info = match primary {
            Some(ip) => ServiceInfo::new(SERVICE_TYPE, &name, &host, ip, port, &props_ref[..])
                .map_err(|e| err(format!("mDNS service info failed: {e}")))?,
            None => ServiceInfo::new(SERVICE_TYPE, &name, &host, "", port, &props_ref[..])
                .map_err(|e| err(format!("mDNS service info failed: {e}")))?
                .enable_addr_auto(),
        };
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
            },
            rx,
        ))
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
}
