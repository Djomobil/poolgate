//! Pure helpers of the server: data-plane route classification, admin input validation,
//! usage windows. No IO, no clock.

use http::Method;
use pg_core::Provider;
use pg_core::api::{GroupBy, Metric};
use pg_store::LedgerPosition;

/// What the data plane does with a request, decided from its method and raw path alone.
///
/// A device path may name one pool between the key and the tail,
/// `/d/{presented}/pool/{pool}/{tail}`: the request is then served by that pool alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DataRoute<'a> {
    /// `HEAD /d/{presented}[/pool/{pool}]/api/hello`: answered 200 with no body, without
    /// looking at the key.
    HelloHead,
    /// `GET /d/{presented}[/pool/{pool}]/api/hello`: the key is checked and named in the
    /// answer, and the pool, when one is named, is checked against the key's route.
    HelloGet {
        presented: &'a str,
        pool: Option<&'a str>,
    },
    /// A call to forward. `upstream_path` is what follows the device prefix and the pool
    /// segment, and is sent as it is.
    Forward {
        presented: &'a str,
        pool: Option<&'a str>,
        upstream_path: &'a str,
        provider: Provider,
        inference: bool,
    },
    /// `POST /enroll`: a laptop asks for a device key; no key is needed.
    Enroll,
    /// `GET /enroll/{id}`: the laptop reads the answer to its request. `id` is whatever
    /// non-empty segment the path carries.
    EnrollPoll {
        id: &'a str,
    },
    NotFound,
}

/// One forwarded device path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DevicePath {
    pub method: &'static str,
    pub tail: &'static str,
    pub provider: Provider,
    /// A model call, as opposed to a counting or listing one: only these may reach a paid account.
    pub inference: bool,
}

/// Every path the data plane forwards; any other is 404.
pub(crate) const DEVICE_PATHS: &[DevicePath] = &[
    DevicePath { method: "POST", tail: "/v1/messages", provider: Provider::Anthropic, inference: true },
    DevicePath { method: "POST", tail: "/v1/messages/count_tokens", provider: Provider::Anthropic, inference: false },
    DevicePath { method: "POST", tail: "/backend-api/codex/responses", provider: Provider::Codex, inference: true },
    DevicePath {
        method: "POST",
        tail: "/backend-api/codex/responses/compact",
        provider: Provider::Codex,
        inference: true,
    },
    DevicePath { method: "GET", tail: "/backend-api/codex/models", provider: Provider::Codex, inference: false },
];

pub(crate) fn classify<'a>(method: &Method, path: &'a str) -> DataRoute<'a> {
    if path == "/enroll" {
        return if *method == Method::POST { DataRoute::Enroll } else { DataRoute::NotFound };
    }
    if let Some(id) = path.strip_prefix("/enroll/") {
        return if *method == Method::GET && !id.is_empty() && !id.contains('/') {
            DataRoute::EnrollPoll { id }
        } else {
            DataRoute::NotFound
        };
    }
    let Some(DevicePathParts { presented, pool, tail }) = device_path_parts(path) else {
        return DataRoute::NotFound;
    };
    if pool.is_some_and(|name| !is_pool_name(name)) {
        return DataRoute::NotFound;
    }
    if tail == "/api/hello" {
        return match *method {
            Method::HEAD => DataRoute::HelloHead,
            Method::GET => DataRoute::HelloGet { presented, pool },
            _ => DataRoute::NotFound,
        };
    }
    match DEVICE_PATHS.iter().find(|p| p.tail == tail && p.method == method.as_str()) {
        Some(p) => {
            DataRoute::Forward { presented, pool, upstream_path: tail, provider: p.provider, inference: p.inference }
        }
        None => DataRoute::NotFound,
    }
}

/// A device path cut into its parts: `/d/{presented}[/pool/{pool}]{tail}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DevicePathParts<'a> {
    pub presented: &'a str,
    /// The segment after `/pool/`, whatever it holds: `classify` checks it is a pool name.
    pub pool: Option<&'a str>,
    /// What follows the key and the pool segment, from its leading `/`.
    pub tail: &'a str,
}

/// The parts of `/d/{presented}[/pool/{pool}]{tail}`; `None` when the path is not under
/// `/d/`, the key is empty or nothing follows it. Only one pool segment is taken: a second
/// stays in the tail. `/pool/{pool}` with nothing after it is a tail, not a pool.
pub(crate) fn device_path_parts(path: &str) -> Option<DevicePathParts<'_>> {
    let rest = path.strip_prefix("/d/")?;
    let slash = rest.find('/')?;
    let (presented, tail) = rest.split_at(slash);
    if presented.is_empty() {
        return None;
    }
    let chosen = tail.strip_prefix("/pool/").and_then(|after| after.find('/').map(|end| after.split_at(end)));
    Some(match chosen {
        Some((pool, tail)) => DevicePathParts { presented, pool: Some(pool), tail },
        None => DevicePathParts { presented, pool: None, tail },
    })
}

/// Longest codex `session-id` header kept.
const MAX_CODEX_SESSION_CHARS: usize = 128;

/// The codex `session-id` header value when it is 1 to 128 of `[A-Za-z0-9._-]`; any other
/// value is no session.
pub(crate) fn codex_session_id(value: &str) -> Option<&str> {
    let ok = (1..=MAX_CODEX_SESSION_CHARS).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    ok.then_some(value)
}

/// An input the admin API refuses: which field, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invalid {
    pub field: &'static str,
    /// Stable reason code, e.g. `trailing_slash`.
    pub code: &'static str,
    pub reason: String,
}

impl Invalid {
    fn new(field: &'static str, code: &'static str, reason: impl Into<String>) -> Self {
        Self { field, code, reason: reason.into() }
    }

    /// A field that must be given: code `required`.
    pub fn required(field: &'static str, reason: &str) -> Self {
        Self::new(field, "required", reason)
    }

    pub fn message(&self) -> String {
        format!("{}: {}", self.field, self.reason)
    }
}

/// An API-key account for `provider`: only a pair `supported_kind` accepts, else code
/// `unsupported_kind`.
pub(crate) fn api_key_provider(provider: pg_core::Provider) -> Result<(), Invalid> {
    if pg_core::supported_kind(provider, pg_core::AccountKind::ApiKey) {
        Ok(())
    } else {
        Err(Invalid::new(
            "provider",
            "unsupported_kind",
            format!("{} accounts have no API-key kind", provider.as_str()),
        ))
    }
}

pub(crate) const MAX_NAME_CHARS: usize = 64;

/// A display name: trimmed, non-empty, at most 64 characters.
pub(crate) fn name(field: &'static str, value: &str) -> Result<String, Invalid> {
    let v = value.trim();
    if v.is_empty() {
        return Err(Invalid::new(field, "empty", "must not be empty"));
    }
    if v.chars().count() > MAX_NAME_CHARS {
        return Err(Invalid::new(field, "too_long", format!("must be at most {MAX_NAME_CHARS} characters")));
    }
    if v.chars().any(char::is_control) {
        return Err(Invalid::new(field, "control_characters", "must not contain control characters"));
    }
    Ok(v.to_owned())
}

/// An optional owner: an empty string clears it.
pub(crate) fn owner(value: &str) -> Result<Option<String>, Invalid> {
    if value.trim().is_empty() { Ok(None) } else { name("owner", value).map(Some) }
}

/// Whether `value` is 1 to 32 characters of a-z, 0-9, _ and -.
pub(crate) fn is_pool_name(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub(crate) fn pool_name(field: &'static str, value: &str) -> Result<(), Invalid> {
    if is_pool_name(value) {
        Ok(())
    } else {
        Err(Invalid::new(
            field,
            "invalid_pool_name",
            format!("pool name {value:?} must be 1 to 32 characters of a-z, 0-9, _ and -"),
        ))
    }
}

/// A route or a pool list: non-empty, valid names, no duplicates.
pub(crate) fn pool_list(field: &'static str, values: &[String]) -> Result<(), Invalid> {
    if values.is_empty() {
        return Err(Invalid::new(field, "empty", "must name at least one pool"));
    }
    for (i, v) in values.iter().enumerate() {
        pool_name(field, v)?;
        if values[..i].contains(v) {
            return Err(Invalid::new(field, "duplicate", format!("pool {v:?} is listed twice")));
        }
    }
    Ok(())
}

pub(crate) fn switch_threshold(value: f64) -> Result<(), Invalid> {
    if value.is_finite() && (0.5..=1.0).contains(&value) {
        Ok(())
    } else {
        Err(Invalid::new("switch_threshold", "out_of_range", "must be between 0.5 and 1.0"))
    }
}

/// Session affinity lifetime: one minute to one week.
pub(crate) fn session_ttl(value: i64) -> Result<(), Invalid> {
    if (60..=7 * 86_400).contains(&value) {
        Ok(())
    } else {
        Err(Invalid::new("session_ttl_secs", "out_of_range", "must be between 60 and 604800 seconds"))
    }
}

/// Quota probe interval: 0 (off), or 60 to 86400 seconds.
pub(crate) fn quota_probe_secs(value: u32) -> Result<(), Invalid> {
    if value == 0 || (pg_core::QUOTA_PROBE_MIN_SECS..=pg_core::QUOTA_PROBE_MAX_SECS).contains(&value) {
        Ok(())
    } else {
        Err(Invalid::new("quota_probe_secs", "out_of_range", "must be 0 (off) or between 60 and 86400 seconds"))
    }
}

/// Ledger retention: 0 (keep everything) to 3650 days.
pub(crate) fn ledger_retention_days(value: u32) -> Result<(), Invalid> {
    if value <= pg_core::MAX_LEDGER_RETENTION_DAYS {
        Ok(())
    } else {
        Err(Invalid::new("ledger_retention_days", "out_of_range", "must be between 0 and 3650 days"))
    }
}

/// The fields of a settings patch whose JSON type the typed body cannot report by name:
/// `distribute_sessions` must be one of the modes, the two day and second counts must be
/// whole numbers within `u32`, `key_requests` one of `"off"`, `"window"` and `"always"`, or
/// a boolean (`true` is `always`, `false` is `off`). `null` and absent fields pass.
pub(crate) fn settings_shape(body: &serde_json::Value) -> Result<(), Invalid> {
    if body.get("key_requests").is_some_and(|v| !v.is_null() && pg_core::KeyRequestMode::from_json(v).is_none()) {
        return Err(Invalid::new("key_requests", "unknown_value", "must be \"off\", \"window\" or \"always\""));
    }
    if let Some(v) = body.get("distribute_sessions").filter(|v| !v.is_null())
        && v.as_str().and_then(pg_core::Distribution::parse).is_none()
    {
        let names: Vec<&str> = pg_core::Distribution::ALL.iter().map(|d| d.as_str()).collect();
        return Err(Invalid::new(
            "distribute_sessions",
            "unknown_value",
            format!("{v} is not one of {}", names.join(", ")),
        ));
    }
    for (field, range) in [
        ("quota_probe_secs", "must be 0 (off) or between 60 and 86400 seconds"),
        ("ledger_retention_days", "must be between 0 and 3650 days"),
    ] {
        if let Some(v) = body.get(field).filter(|v| !v.is_null())
            && v.as_u64().is_none_or(|n| n > u64::from(u32::MAX))
        {
            return Err(Invalid::new(field, "out_of_range", range));
        }
    }
    Ok(())
}

/// The length of a key request window, from the body of `POST /api/enrollments/window`: its
/// `minutes`, a whole number from 1 to 60, or 10 when absent or `null`. Other fields are
/// ignored.
pub(crate) fn window_minutes(body: &serde_json::Value) -> Result<u64, Invalid> {
    if !body.is_object() {
        return Err(Invalid::new("body", "not_an_object", "must be a JSON object"));
    }
    match body.get("minutes").filter(|v| !v.is_null()) {
        None => Ok(crate::enroll::WINDOW_DEFAULT_MINUTES),
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=crate::enroll::WINDOW_MAX_MINUTES).contains(n))
            .ok_or_else(|| Invalid::new("minutes", "out_of_range", "must be a whole number of minutes from 1 to 60")),
    }
}

/// `allowed_sources` of a device key: `null` or a list of at most `MAX_ALLOWED_SOURCES`
/// address ranges in the notation of `--trusted-proxy`, none twice. Returns the ranges as the
/// server writes them (`192.168.1.10` becomes `192.168.1.10/32`); `null` and an empty list give
/// none. An entry that is refused is named by its position, never repeated.
pub(crate) fn allowed_sources(value: &serde_json::Value) -> Result<Vec<String>, Invalid> {
    const FIELD: &str = "allowed_sources";
    let max = pg_core::MAX_ALLOWED_SOURCES;
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(entries) = value.as_array() else {
        return Err(Invalid::new(
            FIELD,
            "not_a_list",
            "must be a list of address ranges, such as [\"192.168.1.0/24\"]",
        ));
    };
    if entries.len() > max {
        return Err(Invalid::new(FIELD, "too_many", format!("must have at most {max} entries")));
    }
    let mut ranges: Vec<crate::net::IpRange> = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let position = i + 1;
        let Some(text) = entry.as_str() else {
            return Err(Invalid::new(FIELD, "bad_range", format!("entry {position} is not a text")));
        };
        let range: crate::net::IpRange =
            text.parse().map_err(|e| Invalid::new(FIELD, "bad_range", format!("entry {position} {e}")))?;
        if ranges.contains(&range) {
            return Err(Invalid::new(FIELD, "duplicate", format!("entry {position} repeats an earlier range")));
        }
        ranges.push(range);
    }
    Ok(ranges.iter().map(ToString::to_string).collect())
}

/// A limit of a device key: `null` (none), or a whole number from 1 to `max`.
pub(crate) fn key_limit(field: &'static str, value: &serde_json::Value, max: u64) -> Result<Option<u64>, Invalid> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_u64()
        .filter(|n| (1..=max).contains(n))
        .map(Some)
        .ok_or_else(|| Invalid::new(field, "out_of_range", format!("must be a whole number from 1 to {max}")))
}

/// The limits of a new device key, checked.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct KeyLimits {
    pub allowed_sources: Vec<String>,
    pub max_in_flight: Option<u32>,
    pub requests_per_minute: Option<u32>,
    pub tokens_per_day: Option<u64>,
}

/// Checks the limits given for a new device key; an absent one is none.
pub(crate) fn key_limits(input: &pg_core::api::KeyLimitsInput) -> Result<KeyLimits, Invalid> {
    let null = serde_json::Value::Null;
    Ok(KeyLimits {
        allowed_sources: allowed_sources(input.allowed_sources.as_ref().unwrap_or(&null))?,
        max_in_flight: key_limit_u32(
            "max_in_flight",
            input.max_in_flight.as_ref().unwrap_or(&null),
            pg_core::MAX_KEY_IN_FLIGHT,
        )?,
        requests_per_minute: key_limit_u32(
            "requests_per_minute",
            input.requests_per_minute.as_ref().unwrap_or(&null),
            pg_core::MAX_REQUESTS_PER_MINUTE,
        )?,
        tokens_per_day: key_limit(
            "tokens_per_day",
            input.tokens_per_day.as_ref().unwrap_or(&null),
            pg_core::MAX_TOKENS_PER_DAY,
        )?,
    })
}

/// `key_limit` for a limit held as a `u32`.
pub(crate) fn key_limit_u32(field: &'static str, value: &serde_json::Value, max: u32) -> Result<Option<u32>, Invalid> {
    Ok(key_limit(field, value, u64::from(max))?.map(|n| u32::try_from(n).unwrap_or(max)))
}

/// Largest daily cap of an API-key account, USD.
pub(crate) const MAX_ACCOUNT_CAP_USD: f64 = 10_000.0;

/// A USD amount as micro-USD: more than 0, at most `max` when given, at most 6 decimals.
pub(crate) fn usd_amount(field: &'static str, value: f64, max: Option<f64>) -> Result<i64, Invalid> {
    if !value.is_finite() || value <= 0.0 || max.is_some_and(|m| value > m) {
        let range = match max {
            Some(m) => format!("must be more than 0 and at most {m}"),
            None => "must be more than 0".to_owned(),
        };
        return Err(Invalid::new(field, "out_of_range", range));
    }
    pg_core::spend::usd_to_micros(value)
        .ok_or_else(|| Invalid::new(field, "too_precise", "must have at most 6 decimals"))
}

/// Longest API key accepted.
const MAX_API_KEY_CHARS: usize = 512;
/// Most entries of each list or map of an API-key account's configuration.
const MAX_API_LIST_LEN: usize = 64;
/// Longest top-level field name in `strip_request_fields`.
const MAX_FIELD_NAME_CHARS: usize = 64;
/// Highest price accepted, micro-USD per million tokens (1000 USD).
const MAX_PRICE_MICROS: i64 = 1_000_000_000;

/// An API key: 1 to 512 visible ASCII characters. The message never repeats it.
pub(crate) fn api_key(value: &str) -> Result<(), Invalid> {
    const FIELD: &str = "api_key";
    if value.is_empty() {
        return Err(Invalid::new(FIELD, "empty", "must not be empty"));
    }
    if value.len() > MAX_API_KEY_CHARS || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Invalid::new(
            FIELD,
            "bad_format",
            format!("must be 1 to {MAX_API_KEY_CHARS} visible ASCII characters"),
        ));
    }
    Ok(())
}

/// Whether `url` names this machine: `localhost`, 127.0.0.0/8 or ::1.
fn is_loopback_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Whether an upstream base URL may not lead to `ip`: an address that reaches nothing on the
/// network or the machine's own services rather than a model server. That is unspecified
/// (0.0.0.0/8, ::), link-local (169.254.0.0/16, fe80::/10, where cloud metadata services
/// answer), multicast and broadcast, and the cloud metadata addresses outside those ranges
/// (fd00:ec2::254, 100.100.100.200). An IPv4 address written as IPv6 (`::ffff:a.b.c.d`, or
/// NAT64 `64:ff9b::a.b.c.d`) is judged as the IPv4 address. Loopback and private addresses
/// pass: a model server on this machine or the local network is a normal upstream.
pub(crate) fn forbidden_upstream_ip(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let v4 = |ip: Ipv4Addr| {
        ip.octets()[0] == 0
            || ip.is_link_local()
            || ip.is_multicast()
            || ip.is_broadcast()
            || ip == Ipv4Addr::new(100, 100, 100, 200)
    };
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return v4(mapped);
            }
            let s = ip.segments();
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let o = ip.octets();
                return v4(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
            }
            ip.is_unspecified()
                || ip.is_multicast()
                || (s[0] & 0xffc0) == 0xfe80
                || ip == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
        }
    }
}

/// The message of an upstream base refused for its address; it never shows the address.
fn forbidden_address(resolved: bool) -> Invalid {
    let what = if resolved { "resolves to" } else { "names" };
    Invalid::new(
        "upstream_base",
        "forbidden_address",
        format!(
            "{what} a link-local, unspecified, multicast or cloud metadata address, which no model server uses; \
             loopback and private addresses are accepted"
        ),
    )
}

/// The refusal of an upstream base whose name resolves to an address that
/// `forbidden_upstream_ip` refuses.
pub(crate) fn upstream_resolves_to_forbidden() -> Invalid {
    forbidden_address(true)
}

/// The host and port to resolve to check an upstream base that `upstream_base` accepted:
/// `None` when its host is an address, checked already, or `localhost`.
pub(crate) fn upstream_lookup_target(base: &str) -> Option<(String, u16)> {
    let url = url::Url::parse(base).ok()?;
    match url.host()? {
        url::Host::Domain(d) if !d.eq_ignore_ascii_case("localhost") => {
            Some((d.to_owned(), url.port_or_known_default()?))
        }
        _ => None,
    }
}

/// The base URL of an API-key upstream: absolute, with a host, no credentials, query,
/// fragment or trailing slash; https, or http to a loopback host. A host written as an
/// address must not be one `forbidden_upstream_ip` refuses; a name is checked once resolved
/// (`upstream_lookup_target`).
pub(crate) fn upstream_base(value: &str) -> Result<(), Invalid> {
    const FIELD: &str = "upstream_base";
    if value.ends_with('/') {
        return Err(Invalid::new(FIELD, "trailing_slash", "must not end with a slash"));
    }
    let url = url::Url::parse(value).map_err(|e| Invalid::new(FIELD, "not_a_url", format!("is not a URL ({e})")))?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err(Invalid::new(FIELD, "no_host", "must name a host"));
    }
    let literal = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(std::net::IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(std::net::IpAddr::V6(ip)),
        _ => None,
    };
    if literal.is_some_and(forbidden_upstream_ip) {
        return Err(forbidden_address(false));
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_host(&url) => {}
        "http" => {
            return Err(Invalid::new(FIELD, "https_required", "must use https:// unless the host is this machine"));
        }
        _ => return Err(Invalid::new(FIELD, "bad_scheme", "must start with https://")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Invalid::new(FIELD, "credentials", "must not carry credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Invalid::new(FIELD, "query_or_fragment", "must not carry a query or a fragment"));
    }
    Ok(())
}

fn list_len(field: &'static str, len: usize) -> Result<(), Invalid> {
    if len > MAX_API_LIST_LEN {
        return Err(Invalid::new(field, "too_many", format!("must have at most {MAX_API_LIST_LEN} entries")));
    }
    Ok(())
}

/// Model patterns (`models`, `direct_models`): each 1 to 128 printable ASCII characters,
/// `*` matching any run.
pub(crate) fn model_patterns(field: &'static str, values: &[String]) -> Result<(), Invalid> {
    list_len(field, values.len())?;
    match values.iter().find(|v| !pg_core::glob::valid_glob(v)) {
        Some(v) => {
            Err(Invalid::new(field, "bad_pattern", format!("{v:?} must be 1 to 128 printable ASCII characters")))
        }
        None => Ok(()),
    }
}

/// `model_map`: request model to upstream model, both 1 to 128 printable ASCII characters.
pub(crate) fn model_map(map: &std::collections::BTreeMap<String, String>) -> Result<(), Invalid> {
    const FIELD: &str = "model_map";
    list_len(FIELD, map.len())?;
    match map.iter().flat_map(|(k, v)| [k, v]).find(|s| !pg_core::glob::valid_glob(s)) {
        Some(s) => Err(Invalid::new(FIELD, "bad_model", format!("{s:?} must be 1 to 128 printable ASCII characters"))),
        None => Ok(()),
    }
}

/// `strip_request_fields`: top-level JSON field names, 1 to 64 printable ASCII characters,
/// none twice.
pub(crate) fn strip_request_fields(values: &[String]) -> Result<(), Invalid> {
    const FIELD: &str = "strip_request_fields";
    list_len(FIELD, values.len())?;
    for (i, v) in values.iter().enumerate() {
        if v.is_empty() || v.len() > MAX_FIELD_NAME_CHARS || !v.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Invalid::new(
                FIELD,
                "bad_field",
                format!("{v:?} must be 1 to {MAX_FIELD_NAME_CHARS} printable ASCII characters"),
            ));
        }
        if values[..i].contains(v) {
            return Err(Invalid::new(FIELD, "duplicate", format!("{v:?} is listed twice")));
        }
    }
    Ok(())
}

/// Price rules: a valid pattern and prices from 0 to 1000 USD per million tokens.
pub(crate) fn prices(rules: &[pg_core::PriceRule]) -> Result<(), Invalid> {
    const FIELD: &str = "prices";
    list_len(FIELD, rules.len())?;
    for r in rules {
        if !pg_core::glob::valid_glob(&r.pattern) {
            return Err(Invalid::new(
                FIELD,
                "bad_pattern",
                format!("{:?} must be 1 to 128 printable ASCII characters", r.pattern),
            ));
        }
        if [r.input, r.output, r.cache_read, r.cache_write].iter().any(|p| !(0..=MAX_PRICE_MICROS).contains(p)) {
            return Err(Invalid::new(
                FIELD,
                "out_of_range",
                format!("prices of {:?} must be 0 to {MAX_PRICE_MICROS} micro-USD per million tokens", r.pattern),
            ));
        }
    }
    Ok(())
}

/// Every list and map of an API-key account's configuration.
pub(crate) fn api_config(c: &pg_core::ApiKeyConfig) -> Result<(), Invalid> {
    upstream_base(&c.upstream_base)?;
    model_patterns("models", &c.models)?;
    model_patterns("direct_models", &c.direct_models)?;
    model_map(&c.model_map)?;
    strip_request_fields(&c.strip_request_fields)?;
    prices(&c.prices)
}

/// The port of a callback listener the caller runs itself: 1024 to 65535.
pub(crate) fn callback_port(value: u16) -> Result<(), Invalid> {
    if value >= pg_core::api::MIN_CALLBACK_PORT {
        Ok(())
    } else {
        Err(Invalid::new("callback", "out_of_range", "port must be between 1024 and 65535"))
    }
}

/// Whether a socket peer is on this machine. An IPv4 address mapped into IPv6 counts as
/// the IPv4 address it carries.
pub(crate) fn peer_is_loopback(peer: &std::net::SocketAddr) -> bool {
    peer.ip().to_canonical().is_loopback()
}

/// An http(s) URL with a host, no credentials, query, fragment or trailing slash.
pub(crate) fn public_url(value: &str) -> Result<(), Invalid> {
    const FIELD: &str = "public_url";
    if value.ends_with('/') {
        return Err(Invalid::new(FIELD, "trailing_slash", "must not end with a slash"));
    }
    let url = url::Url::parse(value).map_err(|e| Invalid::new(FIELD, "not_a_url", format!("is not a URL ({e})")))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(Invalid::new(FIELD, "bad_scheme", "must start with http:// or https://"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(Invalid::new(FIELD, "no_host", "must name a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Invalid::new(FIELD, "credentials", "must not carry credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Invalid::new(FIELD, "query_or_fragment", "must not carry a query or a fragment"));
    }
    Ok(())
}

/// A usage window of the admin API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub secs: i64,
    /// Series plan: bucket width and count, `bucket_secs * buckets == secs`.
    pub bucket_secs: i64,
    pub buckets: usize,
}

pub(crate) fn parse_window(value: Option<&str>) -> Result<Window, Invalid> {
    let w = |bucket_secs: i64, buckets: usize| Window { secs: bucket_secs * buckets as i64, bucket_secs, buckets };
    match value.unwrap_or("24h") {
        "1h" => Ok(w(300, 12)),
        "5h" => Ok(w(900, 20)),
        "24h" => Ok(w(3600, 24)),
        "7d" => Ok(w(6 * 3600, 28)),
        "30d" => Ok(w(86_400, 30)),
        other => Err(Invalid::new("window", "unknown_value", format!("{other:?} is not one of 1h, 5h, 24h, 7d, 30d"))),
    }
}

/// Most a local time is ahead of or behind UTC, in minutes.
const MAX_TZ_OFFSET_MIN: i64 = 14 * 60;

/// `tz_offset_min`: minutes east of UTC of the viewer's local time, UTC when absent.
pub(crate) fn parse_tz_offset(value: Option<&str>) -> Result<i64, Invalid> {
    match value {
        None => Ok(0),
        Some(v) => match v.trim().parse::<i64>() {
            Ok(m) if (-MAX_TZ_OFFSET_MIN..=MAX_TZ_OFFSET_MIN).contains(&m) => Ok(m),
            _ => Err(Invalid::new("tz_offset_min", "out_of_range", "must be minutes east of UTC, -840 to 840")),
        },
    }
}

/// Start of the first bucket, in unix milliseconds. Buckets fall on whole multiples of
/// their width in local time (`tz_offset_min` east of UTC): the last one is the one in
/// progress at `now_ms`. The usage summary of the same window starts there too.
pub(crate) fn series_start_ms(window: Window, now_ms: i64, tz_offset_min: i64) -> i64 {
    let offset = tz_offset_min * 60_000;
    let width = window.bucket_secs * 1000;
    let end = ((now_ms + offset).div_euclid(width) + 1) * width - offset;
    end - window.secs * 1000
}

pub(crate) fn parse_group_by(value: Option<&str>) -> Result<GroupBy, Invalid> {
    match value.unwrap_or("key") {
        "key" => Ok(GroupBy::Key),
        "owner" => Ok(GroupBy::Owner),
        "account" => Ok(GroupBy::Account),
        "model" => Ok(GroupBy::Model),
        "pool" => Ok(GroupBy::Pool),
        "provider" => Ok(GroupBy::Provider),
        other => Err(Invalid::new(
            "group_by",
            "unknown_value",
            format!("{other:?} is not one of key, owner, account, model, pool, provider"),
        )),
    }
}

pub(crate) fn parse_metric(value: Option<&str>) -> Result<Metric, Invalid> {
    match value.unwrap_or("tokens") {
        "tokens" => Ok(Metric::Tokens),
        "requests" => Ok(Metric::Requests),
        other => Err(Invalid::new("metric", "unknown_value", format!("{other:?} is not one of requests, tokens"))),
    }
}

pub(crate) fn parse_limit(value: Option<&str>) -> Result<u32, Invalid> {
    match value {
        None => Ok(100),
        Some(v) => match v.parse::<u32>() {
            Ok(n) if n >= 1 => Ok(n.min(500)),
            _ => Err(Invalid::new("limit", "not_positive", "must be a positive integer")),
        },
    }
}

/// `before` of `GET /api/requests`: `<ts_ms>.<id>`, the cursor a previous page handed out,
/// or a bare `<ts_ms>`, which reaches the rows older than that millisecond. Empty counts as
/// absent.
pub(crate) fn parse_before(value: Option<&str>) -> Result<Option<LedgerPosition>, Invalid> {
    let Some(value) = value.filter(|v| !v.is_empty()) else { return Ok(None) };
    let bad = || Invalid::new("before", "not_a_cursor", "must be a cursor handed out by a previous page, or unix ms");
    let number = |s: &str| s.parse::<i64>().ok().filter(|n| *n >= 0);
    match value.split_once('.') {
        Some((ts, id)) => match (number(ts), number(id)) {
            (Some(ts_ms), Some(id)) => Ok(Some(LedgerPosition { ts_ms, id })),
            _ => Err(bad()),
        },
        None => number(value).map(|ts| Some(LedgerPosition::start_of(ts))).ok_or_else(bad),
    }
}

/// The cursor `parse_before` reads back.
pub(crate) fn format_cursor(position: LedgerPosition) -> String {
    format!("{}.{}", position.ts_ms, position.id)
}

/// Format of the ledger export; CSV when absent or empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportFormat {
    Csv,
    Json,
}

pub(crate) fn parse_export_format(value: Option<&str>) -> Result<ExportFormat, Invalid> {
    match value.filter(|v| !v.is_empty()).unwrap_or("csv") {
        "csv" => Ok(ExportFormat::Csv),
        "json" => Ok(ExportFormat::Json),
        _ => Err(Invalid::new("format", "unknown_value", "must be csv or json")),
    }
}

/// The range `[from, to)` of the ledger export, unix ms. `from` defaults to 0 and `to` to
/// `default_to`; an empty value counts as absent.
pub(crate) fn parse_export_range(from: Option<&str>, to: Option<&str>, default_to: i64) -> Result<(i64, i64), Invalid> {
    let ms = |field: &'static str, v: &str| {
        v.parse::<i64>()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| Invalid::new(field, "not_unix_ms", "must be a time in unix milliseconds"))
    };
    let from = from.filter(|v| !v.is_empty()).map(|v| ms("from", v)).transpose()?.unwrap_or(0);
    let to = to.filter(|v| !v.is_empty()).map(|v| ms("to", v)).transpose()?.unwrap_or(default_to);
    if from > to {
        return Err(Invalid::new("to", "before_from", "must not be earlier than from"));
    }
    Ok((from, to))
}

/// `host[:port]` of a base URL, or the URL itself when it does not parse.
pub(crate) fn upstream_host(api_base: &str) -> String {
    match url::Url::parse(api_base) {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            _ => api_base.to_owned(),
        },
        Err(_) => api_base.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_routes() {
        let fwd = |presented, upstream_path, provider, inference| DataRoute::Forward {
            presented,
            pool: None,
            upstream_path,
            provider,
            inference,
        };
        assert_eq!(
            classify(&Method::POST, "/d/abc.def/v1/messages"),
            fwd("abc.def", "/v1/messages", Provider::Anthropic, true)
        );
        assert_eq!(
            classify(&Method::POST, "/d/k.s/v1/messages/count_tokens"),
            fwd("k.s", "/v1/messages/count_tokens", Provider::Anthropic, false)
        );
        assert_eq!(
            classify(&Method::POST, "/d/k.s/backend-api/codex/responses"),
            fwd("k.s", "/backend-api/codex/responses", Provider::Codex, true)
        );
        assert_eq!(
            classify(&Method::POST, "/d/k.s/backend-api/codex/responses/compact"),
            fwd("k.s", "/backend-api/codex/responses/compact", Provider::Codex, true)
        );
        assert_eq!(
            classify(&Method::GET, "/d/k.s/backend-api/codex/models"),
            fwd("k.s", "/backend-api/codex/models", Provider::Codex, false)
        );
        assert_eq!(classify(&Method::GET, "/d/k.s/api/hello"), DataRoute::HelloGet { presented: "k.s", pool: None });
        assert_eq!(classify(&Method::HEAD, "/d/anything/api/hello"), DataRoute::HelloHead);
        for (m, p) in [
            (Method::GET, "/d/k.s/backend-api/codex/responses"),
            (Method::POST, "/d/k.s/backend-api/codex/models"),
            (Method::POST, "/d/k.s/backend-api/codex/responses/"),
            (Method::POST, "/d/k.s/backend-api/codex"),
            (Method::GET, "/d/k.s/backend-api/wham/usage"),
            (Method::POST, "/d/k.s/backend-api/codex/../codex/responses"),
            (Method::GET, "/d/k.s/backend-api/codex/models/x"),
            (Method::GET, "/d/k.s/v1/messages"),
            (Method::POST, "/d/k.s/api/hello"),
            (Method::POST, "/d/k.s/v1/messages/"),
            (Method::POST, "/d/k.s/v1/models"),
            (Method::POST, "/d/k.s/v1/oauth/token"),
            (Method::POST, "/d/k.s/api/oauth/profile"),
            (Method::POST, "/d//v1/messages"),
            (Method::POST, "/d/k.s"),
            (Method::POST, "/v1/messages"),
            (Method::POST, "/d/k.s/../v1/messages"),
            (Method::GET, "/"),
        ] {
            assert_eq!(classify(&m, p), DataRoute::NotFound, "{m} {p}");
        }
    }

    #[test]
    fn a_pool_between_the_key_and_the_tail_is_carried_on_every_device_path() {
        for p in DEVICE_PATHS {
            let method = Method::from_bytes(p.method.as_bytes()).unwrap();
            let path = format!("/d/k.s/pool/red-team_2{}", p.tail);
            assert_eq!(
                classify(&method, &path),
                DataRoute::Forward {
                    presented: "k.s",
                    pool: Some("red-team_2"),
                    upstream_path: p.tail,
                    provider: p.provider,
                    inference: p.inference,
                },
                "{path}"
            );
        }
        assert_eq!(
            classify(&Method::GET, "/d/k.s/pool/redteam/api/hello"),
            DataRoute::HelloGet { presented: "k.s", pool: Some("redteam") }
        );
        assert_eq!(classify(&Method::HEAD, "/d/anything/pool/redteam/api/hello"), DataRoute::HelloHead);
        let longest = "a".repeat(32);
        assert_eq!(
            classify(&Method::POST, &format!("/d/k.s/pool/{longest}/v1/messages")),
            DataRoute::Forward {
                presented: "k.s",
                pool: Some(&longest),
                upstream_path: "/v1/messages",
                provider: Provider::Anthropic,
                inference: true,
            }
        );
    }

    #[test]
    fn a_pool_segment_of_any_other_shape_is_no_route() {
        let too_long = format!("/d/k.s/pool/{}/v1/messages", "a".repeat(33));
        for (m, p) in [
            (Method::POST, "/d/k.s/pool/Redteam/v1/messages"),
            (Method::POST, "/d/k.s/pool/red.team/v1/messages"),
            (Method::POST, "/d/k.s/pool/red%20team/v1/messages"),
            (Method::POST, too_long.as_str()),
            (Method::POST, "/d/k.s/pool//v1/messages"),
            (Method::POST, "/d/k.s/pool/a/pool/b/v1/messages"),
            (Method::GET, "/d/k.s/pool/a/pool/b/api/hello"),
            (Method::POST, "/d/k.s/pool/redteam"),
            (Method::POST, "/d/k.s/pool/redteam/"),
            (Method::GET, "/d/k.s/pool/redteam"),
            (Method::POST, "/d/k.s/pool/redteam/v1/models"),
            (Method::POST, "/d/k.s/pool/redteam/v1/messages/"),
            (Method::GET, "/d/k.s/pool/redteam/v1/messages"),
            (Method::POST, "/d/k.s/pool/redteam/backend-api/codex/other"),
            (Method::POST, "/d/k.s/pool/redteam/api/hello"),
            (Method::HEAD, "/d/k.s/pool/Redteam/api/hello"),
            (Method::GET, "/d/k.s/pool/../v1/messages"),
            (Method::POST, "/d/k.s/pool/redteam/../v1/messages"),
            (Method::POST, "/d//pool/redteam/v1/messages"),
            (Method::POST, "/d/k.s/pools/redteam/v1/messages"),
        ] {
            assert_eq!(classify(&m, p), DataRoute::NotFound, "{m} {p}");
        }
    }

    #[test]
    fn device_paths_split_into_key_pool_and_tail() {
        let parts = |presented, pool, tail| Some(DevicePathParts { presented, pool, tail });
        assert_eq!(device_path_parts("/d/k.s/v1/messages"), parts("k.s", None, "/v1/messages"));
        assert_eq!(device_path_parts("/d/k.s/pool/x/v1/messages"), parts("k.s", Some("x"), "/v1/messages"));
        assert_eq!(device_path_parts("/d/k.s/pool/X Y/v1"), parts("k.s", Some("X Y"), "/v1"));
        assert_eq!(device_path_parts("/d/k.s/pool//v1"), parts("k.s", Some(""), "/v1"));
        assert_eq!(device_path_parts("/d/k.s/pool/a/pool/b/v1"), parts("k.s", Some("a"), "/pool/b/v1"));
        assert_eq!(device_path_parts("/d/k.s/pool/x"), parts("k.s", None, "/pool/x"));
        assert_eq!(device_path_parts("/d/k.s"), None);
        assert_eq!(device_path_parts("/d//pool/x/v1"), None);
        assert_eq!(device_path_parts("/v1/messages"), None);
    }

    #[test]
    fn classify_key_requests() {
        assert_eq!(classify(&Method::POST, "/enroll"), DataRoute::Enroll);
        assert_eq!(
            classify(&Method::GET, "/enroll/0123456789abcdef"),
            DataRoute::EnrollPoll { id: "0123456789abcdef" }
        );
        assert_eq!(classify(&Method::GET, "/enroll/anything"), DataRoute::EnrollPoll { id: "anything" });
        for (m, p) in [
            (Method::GET, "/enroll"),
            (Method::PUT, "/enroll"),
            (Method::POST, "/enroll/"),
            (Method::GET, "/enroll/"),
            (Method::GET, "/enroll/a/b"),
            (Method::POST, "/enroll/0123456789abcdef"),
            (Method::DELETE, "/enroll/0123456789abcdef"),
            (Method::POST, "/enroll/x"),
            (Method::POST, "/enrollx"),
            (Method::POST, "/d/k.s/enroll"),
            (Method::GET, "/d/k.s/enroll/0123456789abcdef"),
            (Method::POST, "/api/enroll"),
        ] {
            assert_eq!(classify(&m, p), DataRoute::NotFound, "{m} {p}");
        }
    }

    #[test]
    fn a_key_requests_setting_is_a_mode_or_a_boolean() {
        for good in ["off", "window", "always"].map(serde_json::Value::from).into_iter().chain([
            serde_json::json!(true),
            serde_json::json!(false),
            serde_json::Value::Null,
        ]) {
            assert!(settings_shape(&serde_json::json!({ "key_requests": good })).is_ok(), "{good}");
        }
        for bad in [
            serde_json::json!("false"),
            serde_json::json!("SNEAKY"),
            serde_json::json!("Window"),
            serde_json::json!(0),
            serde_json::json!({}),
        ] {
            let e = settings_shape(&serde_json::json!({ "key_requests": bad })).unwrap_err();
            assert_eq!((e.field, e.code), ("key_requests", "unknown_value"));
            assert!(!e.message().contains("SNEAKY"));
        }
    }

    #[test]
    fn a_window_lasts_one_to_sixty_whole_minutes() {
        assert_eq!(window_minutes(&serde_json::json!({})), Ok(10));
        assert_eq!(window_minutes(&serde_json::json!({"minutes": null})), Ok(10));
        assert_eq!(window_minutes(&serde_json::json!({"minutes": 1})), Ok(1));
        assert_eq!(window_minutes(&serde_json::json!({"minutes": 60, "other": "ignored"})), Ok(60));
        for bad in [
            serde_json::json!({"minutes": 0}),
            serde_json::json!({"minutes": 61}),
            serde_json::json!({"minutes": -5}),
            serde_json::json!({"minutes": 10.5}),
            serde_json::json!({"minutes": "10"}),
        ] {
            let e = window_minutes(&bad).unwrap_err();
            assert_eq!((e.field, e.code), ("minutes", "out_of_range"), "{bad}");
        }
        let e = window_minutes(&serde_json::json!([10])).unwrap_err();
        assert_eq!((e.field, e.code), ("body", "not_an_object"));
    }

    #[test]
    fn upstream_addresses_that_reach_the_host_itself_or_nowhere_are_refused() {
        for bad in [
            "169.254.169.254",
            "169.254.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "239.255.255.250",
            "255.255.255.255",
            "::",
            "fe80::1",
            "febf::1",
            "ff02::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "100.100.100.200",
        ] {
            let ip: std::net::IpAddr = bad.parse().unwrap();
            assert!(forbidden_upstream_ip(ip), "{bad}");
        }
        for good in [
            "127.0.0.1",
            "::1",
            "10.0.0.5",
            "192.168.1.10",
            "172.16.0.1",
            "100.64.0.1",
            "fd12::1",
            "fec0::1",
            "203.0.113.8",
            "2606:4700::1111",
            "::ffff:192.168.1.10",
        ] {
            let ip: std::net::IpAddr = good.parse().unwrap();
            assert!(!forbidden_upstream_ip(ip), "{good}");
        }
    }

    #[test]
    fn upstream_base_literals_are_checked_without_a_lookup() {
        for bad in [
            "https://169.254.169.254/latest",
            "https://[fe80::1]/v1",
            "https://0.0.0.0/v1",
            "https://[::]/v1",
            "https://2852039166/v1",
            "https://0xa9.0xfe.0xa9.0xfe/v1",
            "https://[::ffff:a9fe:a9fe]/v1",
            "https://224.0.0.1/v1",
        ] {
            let e = upstream_base(bad).unwrap_err();
            assert_eq!((e.field, e.code), ("upstream_base", "forbidden_address"), "{bad}");
            assert!(!e.message().contains("169.254"), "{}", e.message());
        }
        assert_eq!(upstream_base("ftp://host/v1").unwrap_err().code, "bad_scheme");
        assert_eq!(upstream_base("file:///etc/passwd").unwrap_err().code, "no_host");
        for good in
            ["http://127.0.0.1:9/a", "http://localhost:9/a", "https://10.0.0.5/v1", "https://api.example.org/v1"]
        {
            assert!(upstream_base(good).is_ok(), "{good}");
        }
        assert_eq!(upstream_lookup_target("https://10.0.0.5/v1"), None, "a literal needs no lookup");
        assert_eq!(upstream_lookup_target("http://localhost:9/a"), None, "neither does this machine");
        assert_eq!(upstream_lookup_target("https://api.example.org/v1"), Some(("api.example.org".into(), 443)));
        assert_eq!(upstream_lookup_target("http://homeserver.lan:8000"), Some(("homeserver.lan".into(), 8000)));
    }

    #[test]
    fn names_and_pools() {
        assert_eq!(name("name", "  laptop ").as_deref(), Ok("laptop"));
        assert!(name("name", "  ").is_err());
        assert!(name("name", &"x".repeat(64)).is_ok());
        assert!(name("name", &"x".repeat(65)).is_err());
        assert!(name("name", "a\nb").is_err());
        assert_eq!(owner(""), Ok(None));
        assert_eq!(owner("bob"), Ok(Some("bob".into())));

        assert!(pool_name("pools", "team-a_1").is_ok());
        assert!(pool_name("pools", "").is_err());
        assert!(pool_name("pools", "Team").is_err());
        assert!(pool_name("pools", "a b").is_err());
        assert!(pool_name("pools", &"a".repeat(33)).is_err());

        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(pool_list("route", &v(&["default", "team"])).is_ok());
        assert!(pool_list("route", &[]).is_err());
        let dup = pool_list("route", &v(&["a", "b", "a"])).unwrap_err();
        assert_eq!((dup.field, dup.code), ("route", "duplicate"));
        assert_eq!(public_url("http://host/").unwrap_err().code, "trailing_slash");
    }

    #[test]
    fn settings_inputs() {
        assert!(switch_threshold(0.5).is_ok());
        assert!(switch_threshold(1.0).is_ok());
        assert!(switch_threshold(0.49).is_err());
        assert!(switch_threshold(1.01).is_err());
        assert!(switch_threshold(f64::NAN).is_err());
        assert!(session_ttl(60).is_ok());
        assert!(session_ttl(59).is_err());
        assert!(session_ttl(7 * 86_400 + 1).is_err());

        assert!(public_url("http://192.168.1.10:8080").is_ok());
        assert!(public_url("https://gateway.example.org/poolgate").is_ok());
        assert!(public_url("http://host:8080/").is_err());
        assert!(public_url("ftp://host").is_err());
        assert!(public_url("host:8080").is_err());
        assert!(public_url("http://u:p@host").is_err());
        assert!(public_url("http://host?x=1").is_err());
    }

    #[test]
    fn windows_and_series_plans() {
        let plans = [("1h", 300, 12), ("5h", 900, 20), ("24h", 3600, 24), ("7d", 21_600, 28), ("30d", 86_400, 30)];
        for (w, secs, n) in plans {
            let p = parse_window(Some(w)).unwrap();
            assert_eq!((p.bucket_secs, p.buckets), (secs, n), "{w}");
        }
        assert_eq!(parse_window(None).unwrap().secs, 86_400);
        assert_eq!(parse_window(Some("30d")).unwrap().secs, 30 * 86_400);
        assert!(parse_window(Some("2h")).is_err());

        // 2023-11-14 22:15:23.456 UTC.
        let now_ms = 1_700_000_123_456;
        let hour = 3_600_000;
        let w = parse_window(Some("1h")).unwrap();
        let start = series_start_ms(w, now_ms, 0);
        // Five-minute buckets: the last one is 22:15-22:20, in progress.
        assert_eq!(start % 300_000, 0);
        let end = start + w.bucket_secs * 1000 * w.buckets as i64;
        assert!(end > now_ms && end - now_ms <= 300_000);
        assert_eq!(end, 1_700_000_400_000);

        // Daily buckets end on local midnight: UTC+1 is at 23:15 on the 14th.
        let w = parse_window(Some("30d")).unwrap();
        let start = series_start_ms(w, now_ms, 60);
        let end = start + 30 * 24 * hour;
        assert_eq!((end + hour) % (24 * hour), 0, "local midnight");
        assert!(end > now_ms && end - now_ms <= 24 * hour);
        // UTC-5 is at 17:15 on the 14th: six-hour buckets end at 18:00 local.
        let w = parse_window(Some("7d")).unwrap();
        let end = series_start_ms(w, now_ms, -300) + 7 * 24 * hour;
        assert_eq!(end, now_ms - 23_456 + 45 * 60_000);

        assert_eq!(parse_tz_offset(None), Ok(0));
        assert_eq!(parse_tz_offset(Some("-300")), Ok(-300));
        assert!(parse_tz_offset(Some("900")).is_err());
        assert!(parse_tz_offset(Some("x")).is_err());

        assert_eq!(parse_group_by(None).unwrap(), GroupBy::Key);
        assert_eq!(parse_group_by(Some("pool")).unwrap(), GroupBy::Pool);
        assert!(parse_group_by(Some("device")).is_err());
        assert_eq!(parse_metric(None).unwrap(), Metric::Tokens);
        assert_eq!(parse_metric(Some("requests")).unwrap(), Metric::Requests);
        assert!(parse_metric(Some("cost")).is_err());

        assert_eq!(parse_limit(None), Ok(100));
        assert_eq!(parse_limit(Some("10")), Ok(10));
        assert_eq!(parse_limit(Some("9999")), Ok(500));
        assert!(parse_limit(Some("0")).is_err());
        assert!(parse_limit(Some("-1")).is_err());
    }

    #[test]
    fn ledger_cursor_and_export_parameters() {
        assert_eq!(parse_before(None), Ok(None));
        assert_eq!(parse_before(Some("")), Ok(None));
        let p = LedgerPosition { ts_ms: 1_733_580_000_000, id: 42 };
        assert_eq!(parse_before(Some(&format_cursor(p))), Ok(Some(p)));
        assert_eq!(parse_before(Some("1000")), Ok(Some(LedgerPosition::start_of(1000))));
        for bad in ["x", "1.", ".1", "1.2.3", "-1", "1.-2", "1e3", " 1", "cursorzz"] {
            let e = parse_before(Some(bad)).unwrap_err();
            assert_eq!((e.field, e.code), ("before", "not_a_cursor"), "{bad:?}");
        }
        assert!(!parse_before(Some("cursorzz")).unwrap_err().message().contains("zz"), "the value is not echoed");

        assert_eq!(parse_export_format(None), Ok(ExportFormat::Csv));
        assert_eq!(parse_export_format(Some("")), Ok(ExportFormat::Csv));
        assert_eq!(parse_export_format(Some("json")), Ok(ExportFormat::Json));
        assert_eq!(parse_export_format(Some("xml")).unwrap_err().field, "format");

        assert_eq!(parse_export_range(None, None, 5001), Ok((0, 5001)));
        assert_eq!(parse_export_range(Some(""), Some(""), 5001), Ok((0, 5001)));
        assert_eq!(parse_export_range(Some("10"), Some("20"), 5001), Ok((10, 20)));
        assert_eq!(parse_export_range(Some("10"), Some("10"), 5001), Ok((10, 10)));
        assert_eq!(parse_export_range(Some("9000"), None, 5001).unwrap_err().code, "before_from");
        assert_eq!(parse_export_range(Some("20"), Some("10"), 5001).unwrap_err().field, "to");
        assert_eq!(parse_export_range(Some("-1"), None, 5001).unwrap_err().field, "from");
        assert_eq!(parse_export_range(None, Some("soon"), 5001).unwrap_err().code, "not_unix_ms");
    }

    #[test]
    fn new_settings_and_callback_inputs() {
        for ok in [0, 60, 3600, 86_400] {
            assert!(quota_probe_secs(ok).is_ok(), "{ok}");
        }
        for bad in [1, 59, 86_401] {
            assert!(quota_probe_secs(bad).is_err(), "{bad}");
        }
        assert!(ledger_retention_days(0).is_ok());
        assert!(ledger_retention_days(3650).is_ok());
        assert!(ledger_retention_days(3651).is_err());
        assert!(callback_port(1024).is_ok());
        assert!(callback_port(65_535).is_ok());
        assert_eq!(callback_port(1023).unwrap_err().field, "callback");

        let peer = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
        assert!(peer_is_loopback(&peer("127.0.0.1:5000")));
        assert!(peer_is_loopback(&peer("127.8.9.1:5000")));
        assert!(peer_is_loopback(&peer("[::1]:5000")));
        assert!(peer_is_loopback(&peer("[::ffff:127.0.0.1]:5000")));
        assert!(!peer_is_loopback(&peer("192.168.1.10:5000")));
        assert!(!peer_is_loopback(&peer("[::ffff:10.0.0.1]:5000")));
    }

    #[test]
    fn usd_amounts() {
        assert_eq!(usd_amount("daily_cap_usd", 5.0, Some(MAX_ACCOUNT_CAP_USD)), Ok(5_000_000));
        assert_eq!(usd_amount("daily_cap_usd", 10_000.0, Some(MAX_ACCOUNT_CAP_USD)), Ok(10_000_000_000));
        assert_eq!(usd_amount("paid_daily_cap_usd", 0.000001, None), Ok(1));
        assert_eq!(usd_amount("daily_cap_usd", 10_000.5, Some(MAX_ACCOUNT_CAP_USD)).unwrap_err().code, "out_of_range");
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(usd_amount("paid_daily_cap_usd", bad, None).unwrap_err().code, "out_of_range", "{bad}");
        }
        assert_eq!(usd_amount("paid_daily_cap_usd", 1.0000001, None).unwrap_err().code, "too_precise");
    }

    #[test]
    fn api_key_account_inputs() {
        for ok in [
            "https://openrouter.ai/api",
            "http://localhost:8099/openrouter/api",
            "http://127.0.0.2:9",
            "http://[::1]:9/x",
        ] {
            assert_eq!(upstream_base(ok), Ok(()), "{ok}");
        }
        for (bad, code) in [
            ("http://openrouter.ai/api", "https_required"),
            ("http://192.168.1.10/api", "https_required"),
            ("https://openrouter.ai/api/", "trailing_slash"),
            ("ftp://host/x", "bad_scheme"),
            ("openrouter.ai/api", "not_a_url"),
            ("https://u:p@host/api", "credentials"),
            ("https://host/api?x=1", "query_or_fragment"),
            ("https://host/api#f", "query_or_fragment"),
        ] {
            assert_eq!(upstream_base(bad).unwrap_err().code, code, "{bad}");
        }

        assert!(api_key("sk-or-v1-abc").is_ok());
        for bad in ["", "a b", "é", &"k".repeat(513)] {
            let e = api_key(bad).unwrap_err();
            assert_eq!(e.field, "api_key");
            assert!(bad.is_empty() || !e.message().contains(bad), "the message never repeats the key");
        }

        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(model_patterns("models", &v(&["claude-*", "*/*"])).is_ok());
        assert_eq!(model_patterns("direct_models", &v(&["ok", ""])).unwrap_err().code, "bad_pattern");
        assert_eq!(model_patterns("models", &vec!["m".to_owned(); 65]).unwrap_err().code, "too_many");
        let map = |k: &str, val: &str| std::collections::BTreeMap::from([(k.to_owned(), val.to_owned())]);
        assert!(model_map(&map("claude-sonnet-5", "anthropic/claude-sonnet-5")).is_ok());
        assert_eq!(model_map(&map("claude", "")).unwrap_err().code, "bad_model");
        assert!(strip_request_fields(&v(&["metadata"])).is_ok());
        assert_eq!(strip_request_fields(&v(&["a", "a"])).unwrap_err().code, "duplicate");
        assert_eq!(strip_request_fields(&v(&["a b"])).unwrap_err().code, "bad_field");
        let rule = |pattern: &str, input| pg_core::PriceRule {
            pattern: pattern.into(),
            input,
            output: 0,
            cache_read: 0,
            cache_write: 0,
        };
        assert!(prices(&[rule("claude-*", 3_000_000)]).is_ok());
        assert_eq!(prices(&[rule("claude-*", -1)]).unwrap_err().code, "out_of_range");
        assert_eq!(prices(&[rule("", 1)]).unwrap_err().code, "bad_pattern");
    }

    #[test]
    fn codex_session_ids() {
        assert_eq!(codex_session_id("abc-1_2.3"), Some("abc-1_2.3"));
        assert_eq!(codex_session_id(&"a".repeat(128)).map(str::len), Some(128));
        for bad in ["", "a b", "a/b", "é", &"a".repeat(129)] {
            assert_eq!(codex_session_id(bad), None, "{bad}");
        }
        assert_eq!(parse_group_by(Some("provider")).unwrap(), GroupBy::Provider);
    }

    #[test]
    fn upstream_hosts() {
        assert_eq!(upstream_host("https://api.anthropic.com"), "api.anthropic.com");
        assert_eq!(upstream_host("http://127.0.0.1:8099"), "127.0.0.1:8099");
    }
}
