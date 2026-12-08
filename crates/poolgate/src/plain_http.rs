//! The rule `poolgate login` and `poolgate setup` share for plain http:// addresses: a secret
//! sent over http crosses the network in clear, so such an address is accepted only for a
//! host on this machine or on a private network, unless the user says the network on the
//! way is theirs (`--insecure-http`).

use std::net::Ipv4Addr;

/// Whether `host` is this machine or on a private network: a loopback, private (10/8,
/// 172.16/12, 192.168/16, fc00::/7), carrier-grade NAT (100.64/10, where mesh VPNs such as
/// Tailscale give their encrypted addresses) or link-local address, `localhost`, a
/// single-label name, or a name ending in `.local`, `.lan`, `.home.arpa` or `.internal`.
pub fn is_private_host(host: &url::Host<&str>) -> bool {
    let v4 = |ip: Ipv4Addr| {
        let [a, b, ..] = ip.octets();
        ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
    };
    match host {
        url::Host::Ipv4(ip) => v4(*ip),
        url::Host::Ipv6(ip) => match ip.to_ipv4_mapped() {
            Some(mapped) => v4(mapped),
            None => {
                let first = ip.segments()[0];
                ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
            }
        },
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            !name.is_empty()
                && (!name.contains('.')
                    || [".local", ".lan", ".home.arpa", ".internal"].iter().any(|suffix| name.ends_with(suffix)))
        }
    }
}

/// True when `url` is an http:// address whose host is neither on this machine nor on a
/// private network.
pub fn is_public_http(url: &url::Url) -> bool {
    url.scheme() == "http" && !url.host().is_some_and(|h| is_private_host(&h))
}

/// Why an http:// address is refused: `what` names the option or the answer that gave it,
/// `secret` what would cross the network (as in "the admin token"). It never repeats the
/// address.
pub fn refusal(what: &str, secret: &str) -> String {
    format!(
        "{what} is an http:// address of a host that is not on this machine or a private network: {secret} would \
         cross the network in clear. Use the https:// address of a TLS reverse proxy in front of poolgate, or add \
         --insecure-http if the network on the way is yours"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(text: &str) -> bool {
        is_public_http(&url::Url::parse(text).unwrap())
    }

    #[test]
    fn private_and_public_hosts() {
        for private in [
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
            "http://10.1.2.3",
            "http://172.16.0.1",
            "http://172.31.255.254",
            "http://192.168.1.10:8080",
            "http://100.64.0.5:8080",
            "http://100.127.255.254",
            "http://169.254.10.10",
            "http://[fd12::1]",
            "http://[fe80::1]",
            "http://[::ffff:192.168.1.10]",
            "http://homeserver:8080",
            "http://homeserver.lan",
            "http://x.home.arpa",
            "http://homeserver.internal",
            "https://gateway.example.org",
            "https://203.0.113.5",
        ] {
            assert!(!public(private), "{private}");
        }
        for open in [
            "http://100.128.0.1",
            "http://100.63.255.255",
            "http://172.32.0.1",
            "http://203.0.113.5:8080",
            "http://[2001:db8::1]",
            "http://gateway.example.org",
            "http://homeserver.local.example.org",
        ] {
            assert!(public(open), "{open}");
        }
        let why = refusal("--add-address", "the device key");
        assert!(why.starts_with("--add-address is an http:// address") && why.contains("--insecure-http"), "{why}");
    }
}
