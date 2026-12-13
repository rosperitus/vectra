use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// An address range: `10.0.0.0/8`, `2001:db8::/32` or a single address.
/// IPv4-mapped IPv6 addresses match the IPv4 ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpRange {
    network: IpAddr,
    prefix: u32,
}

impl std::str::FromStr for IpRange {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        let invalid = || format!("`{value}` is not an IP address or CIDR range");
        let (address, prefix) = match value.trim().split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (value.trim(), None),
        };
        let network = address.parse::<IpAddr>().map_err(|_| invalid())?.to_canonical();
        let bits = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix.parse::<u32>().ok().filter(|prefix| *prefix <= bits).ok_or_else(invalid)?,
            None => bits,
        };
        Ok(Self { network, prefix })
    }
}

impl IpRange {
    pub fn contains(&self, ip: IpAddr) -> bool {
        // The differing bits must all lie past the prefix.
        match (self.network, ip.to_canonical()) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                (u32::from(network) ^ u32::from(ip)).checked_shr(32 - self.prefix).unwrap_or(0) == 0
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                (u128::from(network) ^ u128::from(ip)).checked_shr(128 - self.prefix).unwrap_or(0) == 0
            }
            _ => false,
        }
    }
}

/// DNS resolver that refuses to connect to private, loopback, link-local,
/// multicast and documentation addresses. Validation happens on the addresses
/// that are handed to the connector, so a rebinding response cannot swap in a
/// private address after the check.
pub struct PublicOnlyResolver {
    allow_private: bool,
}

impl PublicOnlyResolver {
    pub fn new(allow_private: bool) -> Self {
        Self { allow_private }
    }
}

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let allow_private = self.allow_private;
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let allowed: Vec<SocketAddr> = addresses
                .filter(|address| allow_private || is_public_ip(address.ip()))
                .collect();
            if allowed.is_empty() {
                return Err(format!("upstream host '{host}' resolves only to non-public addresses").into());
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

/// Returns true for addresses that are safe to reach from an upstream proxy
/// lookup. Private and special-use ranges are rejected.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_public_v4(mapped);
            }
            is_public_v6(ip)
        }
    }
}

/// Rejects literal private addresses in configured upstream URLs. Hostnames
/// are validated by [`PublicOnlyResolver`] at connection time.
pub fn ensure_allowed_host(host: &str, allow_private: bool) -> Result<(), String> {
    if allow_private {
        return Ok(());
    }
    if let Ok(ip) = host.parse::<IpAddr>()
        && !is_public_ip(ip)
    {
        return Err("upstream host resolves to a non-public address".to_owned());
    }
    Ok(())
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    if a == 0 || a == 10 || a == 127 {
        return false;
    }
    if a == 169 && b == 254 {
        return false;
    }
    if a == 172 && (16..=31).contains(&b) {
        return false;
    }
    if a == 192 && b == 168 {
        return false;
    }
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return false;
    }
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    a < 224
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    if ip.is_loopback() || ip.is_unspecified() {
        return false;
    }
    if (first & 0xfe00) == 0xfc00 {
        return false;
    }
    if (first & 0xffc0) == 0xfe80 {
        return false;
    }
    if (first & 0xff00) == 0xff00 {
        return false;
    }
    // Documentation prefix 2001:db8::/32 and Teredo 2001::/32.
    if first == 0x2001 && (second == 0x0db8 || second == 0x0000) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_address_ranges() {
        let range = |value: &str| value.parse::<IpRange>().unwrap();
        let ip = |value: &str| value.parse::<IpAddr>().unwrap();
        assert!(range("10.0.0.0/8").contains(ip("10.255.1.2")));
        assert!(!range("10.0.0.0/8").contains(ip("11.0.0.1")));
        assert!(range("10.0.0.0/8").contains(ip("::ffff:10.1.2.3")), "IPv4-mapped addresses match");
        assert!(range("192.168.1.5").contains(ip("192.168.1.5")));
        assert!(!range("192.168.1.5").contains(ip("192.168.1.6")));
        assert!(range("0.0.0.0/0").contains(ip("8.8.8.8")));
        assert!(range("2001:db8::/32").contains(ip("2001:db8:1::5")));
        assert!(!range("2001:db8::/32").contains(ip("2001:db9::5")));
        assert!(!range("2001:db8::/32").contains(ip("10.0.0.1")));
        for bad in ["", "10.0.0.0/33", "fd00::/129", "example.com", "10.0.0.0/x"] {
            assert!(bad.parse::<IpRange>().is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_private_and_special_use_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "192.0.2.10",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_public_ip(ip.parse().expect("ip")), "accepted {ip}");
        }
    }

    #[test]
    fn accepts_public_addresses() {
        for ip in ["1.1.1.1", "8.8.8.8", "104.16.0.1", "2606:4700:4700::1111"] {
            assert!(is_public_ip(ip.parse().expect("ip")), "rejected {ip}");
        }
    }

    #[test]
    fn literal_hosts_follow_the_policy() {
        assert!(ensure_allowed_host("registry.npmjs.org", false).is_ok());
        assert!(ensure_allowed_host("10.0.0.5", false).is_err());
        assert!(ensure_allowed_host("10.0.0.5", true).is_ok());
    }
}
