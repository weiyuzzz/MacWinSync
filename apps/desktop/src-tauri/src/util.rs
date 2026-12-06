//! Small pure helpers shared by the status window and the sync
//! threads: short device ids for display, IPv4-only address lists,
//! and same-LAN-segment checks.

use std::net::IpAddr;

/// First 8 chars of a device id, for display.
pub(crate) fn short_id(id: &str) -> String {
    if id.len() > 8 {
        format!("{}…", &id[..8])
    } else {
        id.to_string()
    }
}

/// Addresses for display: IPv4 only. A machine usually has a pile of
/// IPv6 link-local (fe80::) addresses — one per interface — which are
/// unreadable noise in the UI, and LAN sync prefers IPv4 anyway.
/// Connectivity still uses the full address set from discovery.
pub(crate) fn display_ips(addrs: impl Iterator<Item = IpAddr>) -> Vec<String> {
    addrs
        .filter(|ip| ip.is_ipv4())
        .map(|ip| ip.to_string())
        .collect()
}

/// True when two IPv4 addresses share the same /24 (same LAN segment).
pub(crate) fn same_subnet24(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(x), IpAddr::V4(y)) => x.octets()[..3] == y.octets()[..3],
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_id_truncates_to_eight_chars() {
        assert_eq!(short_id("abcdefghij"), "abcdefgh\u{2026}");
        assert_eq!(short_id("abcdefgh"), "abcdefgh");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn display_ips_keeps_ipv4_only() {
        let addrs: [IpAddr; 3] = [
            "192.168.1.2".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "10.0.0.5".parse().unwrap(),
        ];
        let ips = display_ips(addrs.into_iter());
        assert_eq!(ips, vec!["192.168.1.2", "10.0.0.5"]);
    }

    #[test]
    fn same_subnet24_matches_same_slash24() {
        let a: IpAddr = "192.168.1.2".parse().unwrap();
        let b: IpAddr = "192.168.1.200".parse().unwrap();
        let c: IpAddr = "192.168.2.2".parse().unwrap();
        let v6: IpAddr = "fe80::1".parse().unwrap();
        assert!(same_subnet24(a, b));
        assert!(!same_subnet24(a, c));
        assert!(!same_subnet24(a, v6));
    }
}
