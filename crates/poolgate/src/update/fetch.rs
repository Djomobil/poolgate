//! The requests of `poolgate update`: which release is the latest, and its files, into memory.
//!
//! Every function returns the sentence of its failure, which never names a redirect target:
//! those carry signed query strings. Only the address a request started from is named.

use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::LOCATION;
use url::Url;

use super::Version;
use crate::client::hello::describe_error;

/// Longest wait for the latest release's address and for a checksum file.
pub(super) const SMALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for an archive, redirects included per request.
pub(super) const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(600);
/// Largest checksum file read; a release's is one line.
pub(super) const MAX_SUM_BYTES: usize = 1 << 10;
/// Largest archive read; a release's is a few MiB.
pub(super) const MAX_ARCHIVE_BYTES: usize = 64 << 20;
/// Most redirects followed for one file.
const MAX_HOPS: usize = 5;

/// The URL a request starts from, parsed from the text it is named by.
pub(super) fn start_url(text: &str) -> Result<Url, String> {
    Url::parse(text).map_err(|e| format!("{text} is not an address ({e})"))
}

/// The sentence for a request that got no answer.
fn unreachable(start: &Url, e: reqwest::Error) -> String {
    format!(
        "could not reach {start} ({}). `poolgate update` uses no proxy; behind one, run the install script again instead",
        describe_error(e)
    )
}

/// The latest release of the repository at `origin`, read from the redirect of
/// `<origin>/releases/latest` to `.../releases/tag/v<version>`. The body is never read.
pub(super) async fn latest(client: &reqwest::Client, origin: &str) -> Result<Version, String> {
    let start = start_url(&format!("{origin}/releases/latest"))?;
    let resp = client.get(start.clone()).timeout(SMALL_TIMEOUT).send().await.map_err(|e| unreachable(&start, e))?;
    let status = resp.status();
    if status.is_redirection() || status == StatusCode::OK {
        let named = resp
            .headers()
            .get(LOCATION)
            .filter(|_| status.is_redirection())
            .and_then(|location| location.to_str().ok())
            .and_then(|location| start.join(location).ok())
            .and_then(|location| tag_version(&location));
        return named.ok_or_else(|| format!("{origin}/releases/latest names no release"));
    }
    Err(format!("{start} answered {status}"))
}

/// The version of a release page address, whose last path segments are
/// `releases/tag/v<version>`.
fn tag_version(location: &Url) -> Option<Version> {
    let segments: Vec<&str> = location.path_segments()?.collect();
    let [.., releases, tag, name] = segments.as_slice() else {
        return None;
    };
    if *releases != "releases" || *tag != "tag" {
        return None;
    }
    Version::parse(name.strip_prefix('v')?)
}

/// Where a redirect from `from` leads: `location` resolved against it, kept only when it is
/// https, or http too when the first request was not https.
fn next_hop(from: &Url, location: &str, https_only: bool) -> Option<Url> {
    let next = from.join(location).ok()?;
    match next.scheme() {
        "https" => Some(next),
        "http" if !https_only => Some(next),
        _ => None,
    }
}

/// The body of `start`, following at most `MAX_HOPS` redirects, each request within
/// `timeout`; refused once it passes `max_bytes`.
pub(super) async fn fetch(
    client: &reqwest::Client,
    start: &Url,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let https_only = start.scheme() == "https";
    let mut url = start.clone();
    let mut hops = 0;
    loop {
        let mut resp = client.get(url.clone()).timeout(timeout).send().await.map_err(|e| unreachable(start, e))?;
        let status = resp.status();
        let location = resp.headers().get(LOCATION).and_then(|l| l.to_str().ok()).map(str::to_owned);
        match (status.as_u16(), location) {
            (301 | 302 | 303 | 307 | 308, Some(location)) => {
                if hops == MAX_HOPS {
                    return Err(format!("{start} was redirected more than {MAX_HOPS} times"));
                }
                url = next_hop(&url, &location, https_only)
                    .ok_or_else(|| format!("{start} was redirected to an address that is not https"))?;
                hops += 1;
            }
            (200, _) => {
                let mut body = Vec::new();
                while let Some(chunk) = resp.chunk().await.map_err(|e| unreachable(start, e))? {
                    if body.len() + chunk.len() > max_bytes {
                        return Err(format!("{start} sent more data than a release file holds"));
                    }
                    body.extend_from_slice(&chunk);
                }
                return Ok(body);
            }
            _ => return Err(format!("{start} answered {status}")),
        }
    }
}

/// The checksum of a `.sha256` file: its first whitespace-separated field when that is 64 hex
/// digits of either case, in lower case. What both install scripts accept.
pub(super) fn published_sha256(text: &[u8]) -> Option<String> {
    let field = std::str::from_utf8(text).ok()?.split_whitespace().next()?;
    (field.len() == 64 && field.bytes().all(|b| b.is_ascii_hexdigit())).then(|| field.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_tag_is_read_from_the_redirect() {
        let request = Url::parse("https://github.com/Djomobil/poolgate/releases/latest").unwrap();
        let at = |location: &str| tag_version(&request.join(location).unwrap());
        assert_eq!(at("https://github.com/Djomobil/poolgate/releases/tag/v0.2.0"), Some(Version(0, 2, 0)));
        assert_eq!(at("/Djomobil/poolgate/releases/tag/v0.2.0"), Some(Version(0, 2, 0)));
        assert_eq!(at("/releases/tag/v0.2.0"), Some(Version(0, 2, 0)));
        for refused in [
            "/Djomobil/poolgate/releases",
            "/releases",
            "/releases/tag/0.2.0",
            "/releases/tag/v0.2",
            "/releases/tag/v0.2.0/x",
            "/releases/tag/v0.2.0-rc1",
            "/releases/download/v0.2.0",
        ] {
            assert_eq!(at(refused), None, "{refused}");
        }
    }

    #[test]
    fn the_published_checksum_is_the_first_field() {
        let hex = "0123456789abcdef".repeat(4);
        let line = format!("{hex}  poolgate-x86_64-unknown-linux-musl.tar.gz\n");
        assert_eq!(published_sha256(line.as_bytes()), Some(hex.clone()));
        assert_eq!(published_sha256(hex.to_uppercase().as_bytes()), Some(hex.clone()));
        assert_eq!(published_sha256(format!("{hex} *poolgate.zip\r\n").as_bytes()), Some(hex.clone()));
        assert_eq!(published_sha256(format!("{hex}\r\n").as_bytes()), Some(hex.clone()));
        assert_eq!(published_sha256(&hex.as_bytes()[..63]), None, "63 digits");
        assert_eq!(published_sha256(format!("{hex}0").as_bytes()), None, "65 digits");
        assert_eq!(published_sha256(format!("{}g", &hex[..63]).as_bytes()), None, "not hex");
        assert_eq!(published_sha256(b""), None, "empty");
        assert_eq!(published_sha256(b" \n"), None, "blank");
        let mut not_text = hex.clone().into_bytes();
        not_text.push(0xff);
        assert_eq!(published_sha256(&not_text), None, "not UTF-8");
    }

    #[test]
    fn redirects_stay_on_https() {
        let https = Url::parse("https://github.com/o/p/releases/download/v1.0.0/a.zip").unwrap();
        let next = next_hop(&https, "https://objects.example.com/a?sig=1", true).unwrap();
        assert_eq!(next.as_str(), "https://objects.example.com/a?sig=1");
        assert_eq!(next_hop(&https, "/cdn/a.zip", true).unwrap().as_str(), "https://github.com/cdn/a.zip");
        assert_eq!(next_hop(&https, "http://objects.example.com/a", true), None);
        assert_eq!(next_hop(&https, "ftp://objects.example.com/a", true), None);
        let http = Url::parse("http://127.0.0.1:9/o/releases/download/v1.0.0/a.zip").unwrap();
        assert_eq!(
            next_hop(&http, "http://127.0.0.1:9/cdn/a.zip", false).unwrap().as_str(),
            "http://127.0.0.1:9/cdn/a.zip"
        );
        assert_eq!(next_hop(&http, "/cdn/a.zip", false).unwrap().as_str(), "http://127.0.0.1:9/cdn/a.zip");
        assert!(next_hop(&http, "https://cdn.example.com/a", false).is_some());
    }
}
