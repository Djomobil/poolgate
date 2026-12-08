//! `poolgate healthcheck`: asks `GET /api/health` of the admin listener, for a container's
//! health check.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// The admin port when `POOLGATE_ADMIN_LISTEN` is not set.
pub const DEFAULT_ADMIN_PORT: u16 = 8081;

/// Longest wait for the answer, connection included.
pub const TIMEOUT: Duration = Duration::from_secs(3);

/// The admin base URL asked when none is given, from `POOLGATE_ADMIN_LISTEN` (`None` when
/// unset or empty): 127.0.0.1 and its port when it binds every address or is unset, else the
/// address it binds, which 127.0.0.1 would not reach.
pub fn default_base(admin_listen: Option<&str>) -> Result<String, String> {
    let addr = match admin_listen {
        None => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_ADMIN_PORT),
        Some(text) => {
            let listen: SocketAddr = text
                .trim()
                .parse()
                .map_err(|_| "POOLGATE_ADMIN_LISTEN is not an address such as 0.0.0.0:8081".to_owned())?;
            if listen.ip().is_unspecified() {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen.port())
            } else {
                listen
            }
        }
    };
    Ok(format!("http://{addr}"))
}

/// `<base>/api/health`, for an `http` or `https` base URL.
pub fn health_url(base: &str) -> Result<url::Url, String> {
    let bad = || "--url must be the admin base URL, such as http://127.0.0.1:8081".to_owned();
    let mut url = url::Url::parse(base.trim()).map_err(|_| bad())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return Err(bad());
    }
    let path = format!("{}/api/health", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// The URL as an error line names it: no user name or password.
fn shown(url: &url::Url) -> String {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.to_string()
}

/// Asks `url` once, without any proxy, within `TIMEOUT`. `Err` holds the one line to print.
pub async fn check(url: &url::Url) -> Result<(), String> {
    let client = pg_upstream::http_client(concat!("poolgate/", env!("CARGO_PKG_VERSION")))
        .map_err(|e| format!("no HTTP client: {e}"))?;
    let target = shown(url);
    match client.get(url.clone()).timeout(TIMEOUT).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::OK => Ok(()),
        Ok(resp) => Err(format!("{target} answered {}", resp.status())),
        Err(e) if e.is_timeout() => Err(format!("{target} gave no answer within {} s", TIMEOUT.as_secs())),
        Err(e) if e.is_connect() => Err(format!("could not connect to {target}")),
        Err(_) => Err(format!("the request to {target} failed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_target_follows_the_admin_listener() {
        assert_eq!(default_base(None).unwrap(), "http://127.0.0.1:8081");
        assert_eq!(default_base(Some("0.0.0.0:9000")).unwrap(), "http://127.0.0.1:9000");
        assert_eq!(default_base(Some("[::]:9001")).unwrap(), "http://127.0.0.1:9001");
        assert_eq!(default_base(Some("127.0.0.1:9002")).unwrap(), "http://127.0.0.1:9002");
        assert_eq!(default_base(Some("[::1]:9003")).unwrap(), "http://[::1]:9003");
        assert_eq!(default_base(Some("10.1.2.3:9004")).unwrap(), "http://10.1.2.3:9004");
        let e = default_base(Some("bogus-value")).unwrap_err();
        assert!(e.starts_with("POOLGATE_ADMIN_LISTEN is not an address"), "{e}");
        assert!(!e.contains("bogus"), "the value is not repeated: {e}");
    }

    #[test]
    fn the_health_url_is_under_the_base() {
        assert_eq!(health_url("http://127.0.0.1:8081").unwrap().as_str(), "http://127.0.0.1:8081/api/health");
        assert_eq!(health_url("http://h:8081/").unwrap().as_str(), "http://h:8081/api/health");
        assert_eq!(
            health_url("https://gate.example.org/admin/").unwrap().as_str(),
            "https://gate.example.org/admin/api/health"
        );
        assert_eq!(health_url("http://h:1/?x=1#y").unwrap().as_str(), "http://h:1/api/health");
        for bad in ["127.0.0.1:8081", "ftp://h", "", "http://"] {
            assert!(health_url(bad).is_err(), "{bad}");
        }
        assert_eq!(shown(&health_url("http://user:pw@h:1").unwrap()), "http://h:1/api/health");
    }
}
