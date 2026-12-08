//! What `poolgate serve` prints at start: the addresses people use first, then where it
//! listens, which in a container are not addresses anyone can use.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;

/// Stands for the address of the machine when a listener is bound to every address.
pub const THIS_MACHINE: &str = "<this machine's address>";

/// What the start-up text is made of.
#[derive(Debug, Clone)]
pub struct StartInfo<'a> {
    pub version: &'a str,
    /// Base of the device URLs, as the server hands it out.
    pub public_url: &'a str,
    /// `--admin-url`, when given.
    pub admin_url: Option<&'a str>,
    pub addr: SocketAddr,
    pub admin_addr: SocketAddr,
    pub data_dir: &'a Path,
}

/// The first lines of the start-up text, up to the data directory.
pub fn lines(info: &StartInfo<'_>) -> Vec<String> {
    vec![
        format!("poolgate {}", info.version),
        format!("  devices use         {}/d/<key>", devices_base(info.public_url)),
        format!("  web UI and admin    {}/", admin_base(info.admin_url, info.admin_addr)),
        format!("  listening on        {} (devices), {} (web UI and admin)", info.addr, info.admin_addr),
        format!("  data directory      {}", info.data_dir.display()),
    ]
}

/// The address the web UI is opened at: the admin URL when given, else the listener's
/// address, with a placeholder for the host when it is bound to every address.
pub fn admin_base(admin_url: Option<&str>, admin_addr: SocketAddr) -> String {
    match admin_url {
        Some(url) => url.trim_end_matches('/').to_owned(),
        None if admin_addr.ip().is_unspecified() => format!("http://{THIS_MACHINE}:{}", admin_addr.port()),
        None => format!("http://{admin_addr}"),
    }
}

/// The device base URL as shown: a URL naming an unspecified host (`0.0.0.0`, `::`), which is
/// what the server falls back to when bound to every address without a public URL, shows the
/// placeholder instead.
pub fn devices_base(public_url: &str) -> String {
    let Ok(url) = url::Url::parse(public_url) else { return public_url.to_owned() };
    let unspecified = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => ip.is_unspecified(),
        _ => false,
    };
    if !unspecified {
        return public_url.to_owned();
    }
    match url.port_or_known_default() {
        Some(port) => format!("{}://{THIS_MACHINE}:{port}", url.scheme()),
        None => format!("{}://{THIS_MACHINE}", url.scheme()),
    }
}

/// The warning for a listener other machines can reach; `None` for a loopback one. `what`
/// names the listener, e.g. `device`.
pub fn exposure_warning(what: &str, addr: SocketAddr) -> Option<String> {
    if is_loopback(addr.ip()) {
        return None;
    }
    let mut text = format!(
        "WARNING: the {what} listener on {addr} is reachable from other machines and speaks plain HTTP: keep it on \
         a private network or a VPN, or put a TLS reverse proxy in front of it (deploy/README.md)."
    );
    if what == "admin" {
        text.push_str(" Never publish it on the internet.");
    }
    Some(text)
}

/// The note for a device listener other machines can reach while no reverse proxy is
/// trusted; `None` for a loopback listener or when some proxy is trusted.
pub fn untrusted_proxy_note(addr: SocketAddr, trusts_a_proxy: bool) -> Option<String> {
    if trusts_a_proxy || is_loopback(addr.ip()) {
        return None;
    }
    Some(
        "NOTE: no reverse proxy is trusted (--trusted-proxy, POOLGATE_TRUSTED_PROXIES). If one is in front of \
         poolgate, every client behind it counts as the proxy's address: they share its connection caps and its \
         lock after failed authentications."
            .to_owned(),
    )
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// One line for each bound of `limits` that `serve` can set and that differs from its
/// default; with the lockout off, a line that says so.
pub fn limit_lines(limits: &crate::Limits) -> Vec<String> {
    let default = crate::Limits::default();
    let mut out = Vec::new();
    if limits.max_connections != default.max_connections {
        out.push(format!("  max connections     {} (devices, all sources)", limits.max_connections));
    }
    if limits.device_connections_per_source != default.device_connections_per_source {
        out.push(format!("  connections/source  {} (devices)", limits.device_connections_per_source));
    }
    if limits.key_in_flight != default.key_in_flight {
        out.push(format!("  key in flight       {} requests per device key", limits.key_in_flight));
    }
    if limits.auth_failures == 0 {
        out.push(
            "  auth lockout        off: no source is locked out after failed authentications (they are still logged)"
                .to_owned(),
        );
    } else if limits.auth_failures != default.auth_failures || limits.auth_lockout != default.auth_lockout {
        out.push(format!(
            "  auth lockout        {} failures lock a source out for {} s",
            limits.auth_failures,
            limits.auth_lockout.as_secs()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bounds_set_away_from_their_default_are_shown() {
        let default = crate::Limits::default();
        assert!(limit_lines(&default).is_empty());
        let set = crate::Limits {
            max_connections: 4096,
            device_connections_per_source: 512,
            key_in_flight: 128,
            auth_lockout: std::time::Duration::from_secs(300),
            ..default
        };
        assert_eq!(
            limit_lines(&set),
            [
                "  max connections     4096 (devices, all sources)",
                "  connections/source  512 (devices)",
                "  key in flight       128 requests per device key",
                &format!("  auth lockout        {} failures lock a source out for 300 s", default.auth_failures),
            ]
        );
        let off = limit_lines(&crate::Limits { auth_failures: 0, ..default });
        assert_eq!(off.len(), 1);
        assert!(off[0].contains("off: no source is locked out"), "{off:?}");
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_addresses_people_use_come_first() {
        let info = StartInfo {
            version: "1.2.3",
            public_url: "https://gate.example.org",
            admin_url: Some("https://admin.example.org/"),
            addr: addr("0.0.0.0:8080"),
            admin_addr: addr("0.0.0.0:8081"),
            data_dir: Path::new("/data"),
        };
        assert_eq!(
            lines(&info),
            [
                "poolgate 1.2.3",
                "  devices use         https://gate.example.org/d/<key>",
                "  web UI and admin    https://admin.example.org/",
                "  listening on        0.0.0.0:8080 (devices), 0.0.0.0:8081 (web UI and admin)",
                &format!("  data directory      {}", Path::new("/data").display()),
            ]
        );
    }

    #[test]
    fn without_urls_the_listeners_or_a_placeholder_are_shown() {
        assert_eq!(admin_base(None, addr("127.0.0.1:8081")), "http://127.0.0.1:8081");
        assert_eq!(admin_base(None, addr("192.168.1.10:8081")), "http://192.168.1.10:8081");
        assert_eq!(admin_base(None, addr("[::1]:8081")), "http://[::1]:8081");
        assert_eq!(admin_base(None, addr("0.0.0.0:9000")), "http://<this machine's address>:9000");
        assert_eq!(admin_base(None, addr("[::]:8081")), "http://<this machine's address>:8081");

        assert_eq!(devices_base("http://0.0.0.0:8080"), "http://<this machine's address>:8080");
        assert_eq!(devices_base("http://[::]:8080"), "http://<this machine's address>:8080");
        assert_eq!(devices_base("http://127.0.0.1:8080"), "http://127.0.0.1:8080");
        assert_eq!(devices_base("http://homeserver.lan:8080"), "http://homeserver.lan:8080");
    }

    #[test]
    fn exposed_listeners_are_warned_about() {
        assert_eq!(exposure_warning("device", addr("127.0.0.1:8080")), None);
        assert_eq!(exposure_warning("admin", addr("[::1]:8081")), None);
        let device = exposure_warning("device", addr("0.0.0.0:8080")).unwrap();
        assert_eq!(
            device,
            "WARNING: the device listener on 0.0.0.0:8080 is reachable from other machines and speaks plain HTTP: \
             keep it on a private network or a VPN, or put a TLS reverse proxy in front of it (deploy/README.md)."
        );
        let admin = exposure_warning("admin", addr("192.168.1.10:8081")).unwrap();
        assert!(admin.starts_with("WARNING: the admin listener on 192.168.1.10:8081 is reachable"), "{admin}");
        assert!(admin.ends_with("(deploy/README.md). Never publish it on the internet."), "{admin}");
    }

    #[test]
    fn a_reachable_device_listener_without_a_trusted_proxy_gets_a_note() {
        assert_eq!(untrusted_proxy_note(addr("127.0.0.1:8080"), false), None);
        assert_eq!(untrusted_proxy_note(addr("0.0.0.0:8080"), true), None);
        let note = untrusted_proxy_note(addr("0.0.0.0:8080"), false).unwrap();
        assert!(note.contains("--trusted-proxy") && note.contains("POOLGATE_TRUSTED_PROXIES"), "{note}");
    }
}
