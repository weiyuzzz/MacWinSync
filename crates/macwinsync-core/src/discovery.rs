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

/// Pick the Tailscale address out of an interface list, pure for
/// testing. Only an interface whose name looks like Tailscale
/// (`tailscale0`, `Tailscale`, macOS `utun*` — Tailscale's tunnel
/// interface) qualifies. A 100.64/10 address on an unnamed interface
/// is an ISP CGNAT WAN address, not a tailnet address — advertising
/// it would be a dead end that costs a 3 s dial timeout whenever
/// LAN is down, so it is deliberately NOT picked (review S3).
pub fn pick_tailscale_ip(interfaces: &[(String, std::net::IpAddr)]) -> Option<std::net::IpAddr> {
    interfaces
        .iter()
        .find(|(name, ip)| {
            let n = name.to_lowercase();
            (n.contains("tailscale") || n.starts_with("utun"))
                && match ip {
                    std::net::IpAddr::V4(v4) => is_cgnat_100_64_10(v4),
                    _ => false,
                }
        })
        .map(|(_, ip)| *ip)
}

/// This machine's Tailscale address (100.64/10), if a Tailscale
/// interface exists. Best-effort: None when Tailscale is not running
/// or has no address (LAN-only is the common case).
pub fn tailscale_ip() -> Option<std::net::IpAddr> {
    let interfaces: Vec<(String, std::net::IpAddr)> = if_addrs::get_if_addrs()
        .map(|ifaces| {
            ifaces
                .into_iter()
                .filter(|iface| !iface.addr.ip().is_loopback())
                .map(|iface| (iface.name, iface.addr.ip()))
                .collect()
        })
        .unwrap_or_default();
    pick_tailscale_ip(&interfaces)
}

/// Addresses to advertise in mDNS (v0.4): the LAN address from the
/// default route first, then the Tailscale address when one exists.
/// The dialer tries them in this order, so a peer on the same Wi-Fi
/// connects over LAN and a peer on another network (or behind a VPN
/// that blocks LAN multicast) falls back to the tailnet address.
/// Empty when neither is known — the caller falls back to addr-auto
/// instead of advertising nothing.
pub fn advertise_addresses() -> Vec<std::net::IpAddr> {
    let mut addrs = Vec::new();
    if let Some(primary) = primary_local_ip() {
        addrs.push(primary);
    }
    if let Some(ts) = tailscale_ip() {
        if !addrs.contains(&ts) {
            addrs.push(ts);
        }
    }
    addrs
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
/// Address advertisement (v0.2.1, extended in v0.4): the service
/// is registered with explicit addresses — the default-route
/// interface from `primary_local_ip()` (e.g. 192.168.31.39) plus
/// the Tailscale address when one exists (100.64/10) — not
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
            ("utun4".to_string(), "100.64.1.3".parse().unwrap()),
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
    fn advertise_addresses_is_lan_first_tailscale_second() {
        // On this VM there is no Tailscale interface, so the list is
        // at most the primary LAN address — the ordering property is
        // what this locks: primary first, no duplicates.
        let addrs = advertise_addresses();
        assert!(addrs.len() <= 2);
        if let Some(primary) = primary_local_ip() {
            assert_eq!(addrs[0], primary);
        }
        assert_eq!(
            addrs.len(),
            addrs.iter().collect::<std::collections::HashSet<_>>().len()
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
