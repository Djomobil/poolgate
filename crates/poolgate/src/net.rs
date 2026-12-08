//! Client addresses: the ranges of trusted reverse proxies, the address a request comes
//! from once their `X-Forwarded-For` is read, and the source an address is counted under.

use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Mutex;

use http::HeaderMap;

/// A range of IPv4 or IPv6 addresses in CIDR notation, such as `10.0.0.0/8` or
/// `2001:db8::/32`. A bare address is a range of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpRange {
    /// The first address of the range: the bits past the prefix are zero.
    network: IpAddr,
    prefix: u8,
}

/// Why a text is not an `IpRange`. It never repeats the text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IpRangeError {
    #[error("is not an IPv4 or IPv6 address followed by an optional /prefix, such as 10.0.0.0/8")]
    Malformed,
    #[error("has a prefix longer than its address (at most /32 for IPv4, /128 for IPv6)")]
    PrefixTooLong,
}

impl IpRange {
    /// Whether `ip` is inside the range. An IPv4-mapped IPv6 address counts as its IPv4 address.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                masked(u128::from(u32::from(ip)), 32, self.prefix) == u128::from(u32::from(net))
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => masked(u128::from(ip), 128, self.prefix) == u128::from(net),
            _ => false,
        }
    }
}

/// `bits` (an address of `width` bits) with every bit past `prefix` cleared.
fn masked(bits: u128, width: u8, prefix: u8) -> u128 {
    let host_bits = u32::from(width - prefix.min(width));
    let mask = if host_bits >= 128 { 0 } else { u128::MAX << host_bits };
    bits & mask & (u128::MAX >> (128 - u32::from(width)))
}

impl FromStr for IpRange {
    type Err = IpRangeError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, prefix)) => {
                if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) || prefix.len() > 3 {
                    return Err(IpRangeError::Malformed);
                }
                (addr, Some(prefix.parse::<u8>().map_err(|_| IpRangeError::PrefixTooLong)?))
            }
            None => (text, None),
        };
        let ip: IpAddr = addr.parse().map_err(|_| IpRangeError::Malformed)?;
        let ip = ip.to_canonical();
        let width = if ip.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(width);
        if prefix > width {
            return Err(IpRangeError::PrefixTooLong);
        }
        let network = match ip {
            IpAddr::V4(v4) => IpAddr::V4((masked(u128::from(u32::from(v4)), 32, prefix) as u32).into()),
            IpAddr::V6(v6) => IpAddr::V6(masked(u128::from(v6), 128, prefix).into()),
        };
        Ok(Self { network, prefix })
    }
}

impl fmt::Display for IpRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

/// Whether `ip` is inside one of `ranges`.
pub(crate) fn is_trusted(ranges: &[IpRange], ip: IpAddr) -> bool {
    ranges.iter().any(|r| r.contains(ip))
}

/// The address a request comes from, as every rule and every log line uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClientAddr(pub IpAddr);

impl ClientAddr {
    /// The client address a request carries; the unspecified address when none was set.
    pub(crate) fn of<B>(req: &http::Request<B>) -> IpAddr {
        req.extensions().get::<ClientAddr>().map_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), |c| c.0)
    }
}

/// One entry of `X-Forwarded-For`: an address, possibly with a port or in brackets.
fn forwarded_entry(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Ok(sock) = text.parse::<SocketAddr>() {
        return Some(sock.ip());
    }
    text.strip_prefix('[').and_then(|t| t.strip_suffix(']')).and_then(|t| t.parse::<Ipv6Addr>().ok()).map(IpAddr::V6)
}

/// The client of a request whose connection comes from `peer`. When `peer` is inside a
/// trusted range, `X-Forwarded-For` is read from its right end: each trusted address is a
/// proxy that appended the address it received the request from, and the first address
/// that is not trusted is the client. A list made only of trusted addresses gives its
/// leftmost one; an entry that is not an address ends the reading at the last trusted
/// address before it. Otherwise, and when `peer` is not trusted, the header is ignored.
pub(crate) fn client_addr(peer: IpAddr, headers: &HeaderMap, trusted: &[IpRange]) -> IpAddr {
    let peer = peer.to_canonical();
    if !is_trusted(trusted, peer) {
        return peer;
    }
    let entries: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    let mut client = peer;
    for entry in entries.iter().rev() {
        let Some(ip) = forwarded_entry(entry) else {
            return client;
        };
        client = ip.to_canonical();
        if !is_trusted(trusted, client) {
            return client;
        }
    }
    client
}

/// Whether a request from `peer` names a client in `X-Forwarded-For` that is not read,
/// `peer` being outside every trusted range: a reverse proxy poolgate was not told to trust.
pub(crate) fn forwarded_for_ignored(peer: IpAddr, headers: &HeaderMap, trusted: &[IpRange]) -> bool {
    headers.contains_key("x-forwarded-for") && !is_trusted(trusted, peer.to_canonical())
}

/// Most peers `UntrustedForwarders` remembers; past it, new ones are no longer warned about.
const MAX_WARNED_PEERS: usize = 1024;

/// The peers that sent `X-Forwarded-For` without being trusted, each warned about once.
#[derive(Default)]
pub(crate) struct UntrustedForwarders {
    warned: Mutex<HashSet<IpAddr>>,
}

impl UntrustedForwarders {
    /// True the first time `peer` is seen, while fewer than `MAX_WARNED_PEERS` are held.
    pub(crate) fn first_time(&self, peer: IpAddr) -> bool {
        let mut warned = crate::state::lock(&self.warned);
        warned.len() < MAX_WARNED_PEERS && warned.insert(peer.to_canonical())
    }
}

/// The source an address is counted under: an IPv4 address, or the /64 of an IPv6 address,
/// since one IPv6 host can take any address of its network.
pub(crate) fn source_of(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        ip @ IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(list: &[&str]) -> Vec<IpRange> {
        list.iter().map(|r| r.parse().unwrap()).collect()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn xff(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("x-forwarded-for", v.parse().unwrap());
        }
        h
    }

    #[test]
    fn ranges_parse_and_match() {
        let r: IpRange = "10.1.2.3/8".parse().unwrap();
        assert_eq!(r.to_string(), "10.0.0.0/8");
        assert!(r.contains(ip("10.255.0.1")) && !r.contains(ip("11.0.0.1")));
        assert!(r.contains(ip("::ffff:10.0.0.9")), "a mapped IPv4 address is its IPv4 address");
        assert!(!r.contains(ip("::1")));
        let one: IpRange = " 192.168.1.10 ".parse().unwrap();
        assert_eq!(one.to_string(), "192.168.1.10/32");
        assert!(one.contains(ip("192.168.1.10")) && !one.contains(ip("100.64.0.5")));
        let v6: IpRange = "2001:db8::/32".parse().unwrap();
        assert!(v6.contains(ip("2001:db8:ffff::1")) && !v6.contains(ip("2001:db9::1")));
        assert!(!v6.contains(ip("10.0.0.1")));
        let all: IpRange = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains(ip("203.0.113.8")) && !all.contains(ip("2001:db8::1")));
        let all6: IpRange = "::/0".parse().unwrap();
        assert!(all6.contains(ip("2001:db8::1")));
        let host6: IpRange = "::1".parse().unwrap();
        assert_eq!(host6.to_string(), "::1/128");
        assert!(host6.contains(ip("::1")));

        for bad in ["", "10.0.0.0/", "10.0.0.0/x", "10.0.0/8", "host/8", "10.0.0.0/8/8", "10.0.0.0/-1", "10.0.0.0/0008"]
        {
            assert_eq!(bad.parse::<IpRange>(), Err(IpRangeError::Malformed), "{bad:?}");
        }
        assert_eq!("10.0.0.0/33".parse::<IpRange>(), Err(IpRangeError::PrefixTooLong));
        assert_eq!("::/129".parse::<IpRange>(), Err(IpRangeError::PrefixTooLong));
        assert_eq!("::/999".parse::<IpRange>(), Err(IpRangeError::PrefixTooLong));
    }

    #[test]
    fn the_header_counts_only_from_a_trusted_peer() {
        let trusted = ranges(&["10.0.0.0/8", "fd00::/8"]);
        let h = xff(&["203.0.113.7"]);
        assert_eq!(client_addr(ip("192.168.1.10"), &h, &trusted), ip("192.168.1.10"), "spoofed by an untrusted peer");
        assert_eq!(client_addr(ip("10.0.0.2"), &h, &trusted), ip("203.0.113.7"));
        assert_eq!(client_addr(ip("10.0.0.2"), &HeaderMap::new(), &trusted), ip("10.0.0.2"), "no header");
        assert_eq!(client_addr(ip("::ffff:10.0.0.2"), &h, &trusted), ip("203.0.113.7"), "a mapped peer");
        assert_eq!(client_addr(ip("10.0.0.2"), &h, &[]), ip("10.0.0.2"), "nothing trusted");
    }

    #[test]
    fn the_rightmost_untrusted_address_is_the_client() {
        let trusted = ranges(&["10.0.0.0/8"]);
        let peer = ip("10.0.0.2");
        // The client put its own guess first; the proxies appended what they saw.
        let h = xff(&["203.0.113.1, 203.0.113.7, 10.0.0.9"]);
        assert_eq!(client_addr(peer, &h, &trusted), ip("203.0.113.7"));
        // Several header lines read as one list, in order.
        let h = xff(&["203.0.113.1", "203.0.113.7", "10.0.0.9"]);
        assert_eq!(client_addr(peer, &h, &trusted), ip("203.0.113.7"));
        // Only proxies: the leftmost.
        let h = xff(&["10.0.0.7, 10.0.0.9"]);
        assert_eq!(client_addr(peer, &h, &trusted), ip("10.0.0.7"));
        // A port, brackets, a mapped address.
        assert_eq!(client_addr(peer, &xff(&["203.0.113.7:5555"]), &trusted), ip("203.0.113.7"));
        assert_eq!(client_addr(peer, &xff(&["[2001:db8::7]:443"]), &trusted), ip("2001:db8::7"));
        assert_eq!(client_addr(peer, &xff(&["[2001:db8::7]"]), &trusted), ip("2001:db8::7"));
        assert_eq!(client_addr(peer, &xff(&["::ffff:203.0.113.7"]), &trusted), ip("203.0.113.7"));
        // An entry that is not an address stops the reading at the last trusted one.
        assert_eq!(client_addr(peer, &xff(&["203.0.113.7, unknown"]), &trusted), peer);
        assert_eq!(client_addr(peer, &xff(&["203.0.113.7, junk, 10.0.0.9"]), &trusted), ip("10.0.0.9"));
        assert_eq!(client_addr(peer, &xff(&[" , "]), &trusted), peer);
    }

    #[test]
    fn a_forwarded_for_from_an_untrusted_peer_is_noticed_once_per_peer() {
        let trusted = ranges(&["10.0.0.0/8"]);
        let h = xff(&["203.0.113.7"]);
        assert!(forwarded_for_ignored(ip("192.168.1.10"), &h, &trusted));
        assert!(forwarded_for_ignored(ip("192.168.1.10"), &h, &[]));
        assert!(!forwarded_for_ignored(ip("10.0.0.2"), &h, &trusted), "read from a trusted proxy");
        assert!(!forwarded_for_ignored(ip("192.168.1.10"), &HeaderMap::new(), &trusted), "nothing to read");

        let seen = UntrustedForwarders::default();
        assert!(seen.first_time(ip("192.168.1.10")));
        assert!(!seen.first_time(ip("192.168.1.10")));
        assert!(!seen.first_time(ip("::ffff:192.168.1.10")), "a mapped address is the same peer");
        assert!(seen.first_time(ip("100.64.0.5")));
        for i in 0..(MAX_WARNED_PEERS as u32) {
            seen.first_time(IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i)));
        }
        assert!(!seen.first_time(ip("172.16.0.1")), "the list is bounded");
    }

    #[test]
    fn sources_group_an_ipv6_network() {
        assert_eq!(source_of(ip("192.168.1.10")), ip("192.168.1.10"));
        assert_eq!(source_of(ip("2001:db8:0:1:aaaa::1")), ip("2001:db8:0:1::"));
        assert_eq!(source_of(ip("::ffff:192.168.1.10")), ip("192.168.1.10"));
    }
}
