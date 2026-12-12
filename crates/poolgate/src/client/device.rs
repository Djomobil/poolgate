//! The device URL (`<origin>/d/<presented key>`), how it is shown without its secret, and
//! the proxy variables that decide whether the poolgate host must be added to `NO_PROXY`.

/// Names of the proxy variables, compared without regard to letter case.
pub const PROXY_VARS: [&str; 3] = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"];

/// A checked device URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceUrl {
    origin: String,
    host: String,
    presented: String,
}

/// What a presented key looks like, for the reasons below.
macro_rules! key_shape {
    () => {
        "1a2b3c4d5e.Qw3rTy... (10 hexadecimal characters, a dot, then letters, digits, - or _)"
    };
}

/// Why a key given alone is refused.
pub const BAD_KEY: &str = concat!("it is not a poolgate device key, which looks like ", key_shape!());
const BAD_KEY_IN_URL: &str =
    concat!("the part after /d/ is not a poolgate device key, which looks like ", key_shape!());
const PATH_SHAPE: &str = "its path must be exactly /d/<key>";

/// The checks a device URL and a server address share: an absolute http or https URL with
/// a host and no userinfo, query or fragment. One trailing slash is dropped.
fn checked(input: &str) -> Result<url::Url, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("nothing was entered");
    }
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let url = url::Url::parse(trimmed)
        .map_err(|_| "it is not a full address; a device URL looks like http://127.0.0.1:8080/d/<key>")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("it must be a full address starting with http:// or https://, as in http://127.0.0.1:8080/d/<key>");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("it must not carry a user name or a password");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("it must not carry a query or a fragment");
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("it has no host");
    }
    Ok(url)
}

impl DeviceUrl {
    /// Checks `input`: an absolute http or https URL whose path is exactly
    /// `/d/<presented key>`, with no query, fragment or userinfo. One trailing slash is
    /// accepted and dropped. The error never contains the input, which may hold a key.
    pub fn parse(input: &str) -> Result<Self, &'static str> {
        let url = checked(input)?;
        let path = url.path();
        if path.is_empty() || path == "/" {
            return Err("the /d/<key> part is missing; a device URL looks like http://127.0.0.1:8080/d/<key>");
        }
        let presented = if path == "/d" { "" } else { path.strip_prefix("/d/").ok_or(PATH_SHAPE)? };
        if presented.contains('/') {
            return Err(PATH_SHAPE);
        }
        if presented.is_empty() {
            return Err("the key after /d/ is missing; a device URL looks like http://127.0.0.1:8080/d/<key>");
        }
        if pg_core::keys::parse_presented(presented).is_none() {
            return Err(BAD_KEY_IN_URL);
        }
        let host =
            url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        Ok(Self { origin: url.origin().ascii_serialization(), host, presented: presented.to_owned() })
    }

    /// The origin, `<scheme>://<host>[:<port>]`, when `input` is a server address alone:
    /// what `parse` accepts, without the `/d/<key>` path (no path, or `/`).
    pub fn server(input: &str) -> Option<String> {
        checked(input).ok().filter(|url| matches!(url.path(), "" | "/")).map(|url| url.origin().ascii_serialization())
    }

    /// The same key at the server address `origin`, an origin `server` returned.
    pub fn at(&self, origin: &str) -> Result<Self, &'static str> {
        DeviceUrl::server(origin).ok_or("it is not a server address alone")?;
        DeviceUrl::parse(&format!("{origin}/d/{}", self.presented))
    }

    /// `<scheme>://<host>[:<port>]`: the server's address, without the key; safe to print.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The whole URL, key included. Goes into files and child environments, never to output.
    pub fn full(&self) -> String {
        format!("{}/d/{}", self.origin, self.presented)
    }

    /// `<device URL>/backend-api/codex`, the Codex CLI's base URL.
    pub fn codex_base(&self) -> String {
        format!("{}/backend-api/codex", self.full())
    }

    /// The base URL a launch gives Claude Code: the device URL, followed by `/pool/<pool>`
    /// when the launch is served by that pool alone. Key included, like `full`.
    pub fn client_base(&self, pool: Option<&str>) -> String {
        match pool {
            Some(pool) => format!("{}/pool/{pool}", self.full()),
            None => self.full(),
        }
    }

    /// `<client_base>/backend-api/codex`, the Codex CLI's base URL for that launch.
    pub fn codex_client_base(&self, pool: Option<&str>) -> String {
        format!("{}/backend-api/codex", self.client_base(pool))
    }

    /// The id part of the key, before the dot: it names the key, not its secret.
    pub fn key_id(&self) -> &str {
        self.presented.split_once('.').map_or(self.presented.as_str(), |(id, _)| id)
    }

    /// The key travels inside TLS to this address.
    pub fn is_https(&self) -> bool {
        self.origin.starts_with("https://")
    }

    /// The host, without brackets for IPv6, as it goes into `NO_PROXY`.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// `<origin>/d/<first 4 characters>…`, the only form ever printed.
    pub fn shown(&self) -> String {
        format!("{}/d/{}…", self.origin, short(&self.presented))
    }

    /// `text` with every occurrence of the presented key replaced by its shown form.
    pub fn scrub(&self, text: &str) -> String {
        text.replace(&self.presented, &format!("{}…", short(&self.presented)))
    }
}

fn short(presented: &str) -> &str {
    presented.get(..4).unwrap_or(presented)
}

/// A value read from another program's file, made safe to print: a URL whose path starts
/// with `/d/` is shortened like a device URL, and a URL's password is hidden.
pub fn shown_value(value: &str) -> String {
    let Ok(mut url) = url::Url::parse(value.trim()) else { return value.to_owned() };
    if url.password().is_some() {
        let _ = url.set_password(Some("***"));
    }
    if let Some(rest) = url.path().strip_prefix("/d/").map(str::to_owned) {
        let key = rest.split('/').next().unwrap_or_default();
        return format!("{}/d/{}…", url.origin().ascii_serialization(), short(key));
    }
    if url.password().is_some() { url.to_string() } else { value.to_owned() }
}

/// True when `name` is one of the proxy variables, in any letter case.
pub fn is_proxy_var(name: &str) -> bool {
    PROXY_VARS.iter().any(|p| p.eq_ignore_ascii_case(name))
}

/// True when the `NO_PROXY` list `list` already exempts `host`: an entry `*`, the host
/// itself, or a domain the host belongs to (`example.org` or `.example.org`). Entries may
/// carry a port, which is ignored.
pub fn no_proxy_covers(list: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    list.split(',').map(str::trim).filter(|e| !e.is_empty()).any(|entry| {
        let entry = entry.to_ascii_lowercase();
        if entry == "*" {
            return true;
        }
        let entry = entry.trim_start_matches('[');
        let entry = match entry.split_once(']') {
            Some((v6, _)) => v6.to_owned(),
            None if entry.matches(':').count() == 1 => entry.split(':').next().unwrap_or_default().to_owned(),
            None => entry.to_owned(),
        };
        let domain = entry.trim_start_matches('.');
        host == entry || host == domain || host.ends_with(&format!(".{domain}"))
    })
}

/// The `NO_PROXY` value that also exempts `host`, from the current one; `None` when the
/// current one already does.
pub fn no_proxy_with(current: Option<&str>, host: &str) -> Option<String> {
    match current {
        Some(list) if no_proxy_covers(list, host) => None,
        Some(list) if !list.trim().is_empty() => Some(format!("{list},{host}")),
        _ => Some(host.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789.abcDEF_-xyz";

    #[test]
    fn parses_and_hides() {
        let d = DeviceUrl::parse(&format!(" http://Gateway.example.org:8080/d/{KEY}/ ")).unwrap();
        assert_eq!(d.full(), format!("http://gateway.example.org:8080/d/{KEY}"));
        assert_eq!(d.shown(), "http://gateway.example.org:8080/d/0123…");
        assert_eq!(d.codex_base(), format!("http://gateway.example.org:8080/d/{KEY}/backend-api/codex"));
        assert_eq!(d.host(), "gateway.example.org");
        assert!(!d.scrub(&format!("x {KEY} y")).contains(KEY));
        let v6 = DeviceUrl::parse(&format!("https://[::1]/d/{KEY}")).unwrap();
        assert_eq!(v6.host(), "::1");
        assert_eq!(v6.full(), format!("https://[::1]/d/{KEY}"));
    }

    #[test]
    fn a_pool_goes_between_the_device_url_and_the_codex_path() {
        let d = DeviceUrl::parse(&format!("http://h:8080/d/{KEY}")).unwrap();
        assert_eq!(d.client_base(None), d.full());
        assert_eq!(d.codex_client_base(None), d.codex_base());
        assert_eq!(d.client_base(Some("redteam")), format!("http://h:8080/d/{KEY}/pool/redteam"));
        assert_eq!(
            d.codex_client_base(Some("redteam")),
            format!("http://h:8080/d/{KEY}/pool/redteam/backend-api/codex")
        );
    }

    #[test]
    fn refuses_without_echo() {
        for bad in [
            format!("ftp://h/d/{KEY}"),
            format!("http://u:p@h/d/{KEY}"),
            format!("http://h/d/{KEY}?x=1"),
            format!("http://h/d/{KEY}#f"),
            format!("http://h/x/d/{KEY}"),
            format!("http://h/d/{KEY}/v1"),
            "http://h/d/nokey".to_owned(),
            format!("h/d/{KEY}"),
            format!("localhost:8080/d/{KEY}"),
            "http://h:8080".to_owned(),
            "http://h/d/".to_owned(),
            String::new(),
        ] {
            let err = DeviceUrl::parse(&bad).unwrap_err();
            assert!(!err.contains(KEY) && !err.contains("nokey"), "{err}");
        }
    }

    #[test]
    fn reasons_say_what_is_wrong() {
        let reason = |input: &str| DeviceUrl::parse(input).unwrap_err();
        assert_eq!(reason(""), "nothing was entered");
        assert_eq!(reason("  \n"), "nothing was entered");
        for not_http in [format!("h/d/{KEY}"), "just words".to_owned()] {
            let why = reason(&not_http);
            assert!(why.contains("full address") && why.contains("http://127.0.0.1:8080/d/<key>"), "{why}");
        }
        for other_scheme in [format!("ftp://h/d/{KEY}"), format!("localhost:8080/d/{KEY}")] {
            let why = reason(&other_scheme);
            assert!(
                why.contains("full address starting with http:// or https://")
                    && why.contains("http://127.0.0.1:8080/d/<key>"),
                "{why}"
            );
        }
        for no_path in ["http://127.0.0.1:8080", "http://127.0.0.1:8080/", "https://gateway.example.org"] {
            let why = reason(no_path);
            assert!(
                why.contains("the /d/<key> part is missing") && why.contains("http://127.0.0.1:8080/d/<key>"),
                "{why}"
            );
        }
        assert!(reason("http://h/d/").contains("the key after /d/ is missing"));
        for bad_key in ["http://h/d/nokey", "http://h/d/0123456789", "http://h/d/ABCDEF0123.secret"] {
            let why = reason(bad_key);
            assert!(why.contains("not a poolgate device key") && why.contains("10 hexadecimal characters"), "{why}");
        }
        assert_eq!(reason(&format!("http://u:p@h/d/{KEY}")), "it must not carry a user name or a password");
        assert_eq!(reason(&format!("http://h/d/{KEY}?x=1")), "it must not carry a query or a fragment");
        assert_eq!(reason(&format!("http://h/d/{KEY}#f")), "it must not carry a query or a fragment");
        assert_eq!(reason(&format!("http://h/x/d/{KEY}")), "its path must be exactly /d/<key>");
        assert_eq!(reason(&format!("http://h/d/{KEY}/v1")), "its path must be exactly /d/<key>");
    }

    #[test]
    fn server_addresses() {
        assert_eq!(DeviceUrl::server(" http://127.0.0.1:8080/ ").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(DeviceUrl::server("https://Gateway.example.org").as_deref(), Some("https://gateway.example.org"));
        assert_eq!(DeviceUrl::server("http://[::1]:8080").as_deref(), Some("http://[::1]:8080"));
        for bad in [
            format!("http://h/d/{KEY}"),
            "http://h/x".to_owned(),
            "ftp://h".to_owned(),
            "http://u:p@h".to_owned(),
            "http://h/?q=1".to_owned(),
            "homeserver:8080".to_owned(),
            String::new(),
        ] {
            assert_eq!(DeviceUrl::server(&bad), None, "{bad}");
        }
    }

    #[test]
    fn shown_values() {
        assert_eq!(shown_value(&format!("http://old:8080/d/{KEY}")), "http://old:8080/d/0123…");
        assert_eq!(shown_value("https://api.example.org"), "https://api.example.org");
        assert!(!shown_value("http://u:secret@proxy:3128").contains("secret"));
        assert_eq!(shown_value("not a url"), "not a url");
    }

    #[test]
    fn no_proxy_lists() {
        assert!(no_proxy_covers("localhost, Gateway.Example.org", "gateway.example.org"));
        assert!(no_proxy_covers(".example.org", "gateway.example.org"));
        assert!(no_proxy_covers("example.org", "gateway.example.org"));
        assert!(no_proxy_covers("*", "x"));
        assert!(no_proxy_covers("gate:8080", "gate"));
        assert!(no_proxy_covers("[::1]:8080", "::1"));
        assert!(no_proxy_covers("::1", "::1"));
        assert!(!no_proxy_covers("ample.org", "gateway.example.org"));
        assert!(!no_proxy_covers("", "gate"));
        assert_eq!(no_proxy_with(None, "gate"), Some("gate".into()));
        assert_eq!(no_proxy_with(Some(" "), "gate"), Some("gate".into()));
        assert_eq!(no_proxy_with(Some("a,b"), "gate"), Some("a,b,gate".into()));
        assert_eq!(no_proxy_with(Some("a,gate"), "gate"), None);
        assert!(is_proxy_var("https_proxy") && is_proxy_var("All_Proxy") && !is_proxy_var("NO_PROXY"));
    }
}
