//! Reading the upstream's `anthropic-ratelimit-unified-*` response headers.

use std::collections::BTreeMap;

use http::HeaderMap;

use crate::model::QuotaWindow;

const PREFIX: &str = "anthropic-ratelimit-unified-";

/// What the rate-limit headers of one response say. Absent headers leave fields empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuotaUpdate {
    pub five_hour: Option<QuotaWindow>,
    pub seven_day: Option<QuotaWindow>,
    /// Any other `anthropic-ratelimit-unified-<bucket>-*` bucket, keyed by `<bucket>`.
    pub extra: BTreeMap<String, QuotaWindow>,
    /// `anthropic-ratelimit-unified-status`.
    pub unified_status: Option<String>,
    /// `anthropic-ratelimit-unified-representative-claim`: the bucket the status is about.
    pub representative_claim: Option<String>,
    /// `retry-after`, in seconds.
    pub retry_after_secs: Option<i64>,
    /// Some `anthropic-ratelimit-unified-5h-*` header was present, readable or not.
    pub five_hour_named: bool,
    /// Codex: `x-codex-plan-type`.
    pub plan_type: Option<String>,
    /// Codex: the named (`x-codex-<slug>-*`) families, keyed by slug. Their weekly windows
    /// are also in `extra` under `codex:<slug>`.
    pub named: BTreeMap<String, NamedFamily>,
}

/// The windows of one named Codex limit family.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NamedFamily {
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
    /// `x-codex-<slug>-limit-name`.
    pub limit_name: Option<String>,
}

/// Key in `QuotaState::extra` of a named Codex family's weekly window.
pub fn codex_extra_key(slug: &str) -> String {
    format!("codex:{slug}")
}

const CODEX_PREFIX: &str = "x-codex-";
const FIVE_HOUR_MINUTES: f64 = 300.0;
const WEEKLY_MINUTES: f64 = 10_080.0;
/// A stated window length counts as 5-hour or weekly within this share of it.
const WINDOW_TOLERANCE: f64 = 0.1;
/// Longest Codex limit slug kept.
const MAX_CODEX_SLUG_LEN: usize = 64;

/// The two window lengths a Codex limit is read as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexWindow {
    FiveHour,
    Weekly,
}

/// The window a stated length in minutes belongs to: within 10 % of 300 or of 10080.
/// Any other length, and a zero, negative or non-finite one, is neither.
pub fn codex_window(minutes: f64) -> Option<CodexWindow> {
    if !minutes.is_finite() || minutes <= 0.0 {
        return None;
    }
    let near = |target: f64| (minutes - target).abs() <= target * WINDOW_TOLERANCE;
    if near(FIVE_HOUR_MINUTES) {
        Some(CodexWindow::FiveHour)
    } else if near(WEEKLY_MINUTES) {
        Some(CodexWindow::Weekly)
    } else {
        None
    }
}

/// One `primary` or `secondary` window as stated, before classification.
#[derive(Debug, Clone, Copy, Default)]
struct RawCodexWindow {
    percent: Option<f64>,
    minutes: Option<f64>,
    /// Unix seconds.
    reset: Option<f64>,
}

impl RawCodexWindow {
    /// The window as a reading, with the bucket its length files it under. A window
    /// without a usable length or percentage is dropped: a zeroed window is how the
    /// backend says "not applicable", not "0 % used".
    fn reading(&self) -> Option<(CodexWindow, QuotaWindow)> {
        let bucket = codex_window(self.minutes?)?;
        let percent = self.percent.filter(|p| p.is_finite() && *p >= 0.0)?;
        let resets_at =
            self.reset.filter(|r| r.is_finite() && *r >= 1.0 && *r < i64::MAX as f64).map(|r| r.floor() as i64);
        Some((bucket, QuotaWindow { utilization: Some(percent / 100.0), resets_at, status: None }))
    }
}

/// The 5-hour and weekly readings of a family's windows, filed by stated length, never by
/// position. A later window of the same length replaces an earlier one.
fn classify_codex(windows: &[RawCodexWindow]) -> (Option<QuotaWindow>, Option<QuotaWindow>) {
    let (mut five_hour, mut weekly) = (None, None);
    for w in windows {
        match w.reading() {
            Some((CodexWindow::FiveHour, r)) => five_hour = Some(r),
            Some((CodexWindow::Weekly, r)) => weekly = Some(r),
            None => {}
        }
    }
    (five_hour, weekly)
}

#[derive(Debug, Default)]
struct RawCodexFamily {
    name: Option<String>,
    primary: RawCodexWindow,
    secondary: RawCodexWindow,
}

fn valid_codex_slug(slug: &str) -> bool {
    (1..=MAX_CODEX_SLUG_LEN).contains(&slug.len()) && slug.bytes().all(|b| b.is_ascii_graphic())
}

/// `<rest>` of `x-codex-<rest>` split into (slug, is_primary): `primary` and `secondary`
/// are the unnamed family, `<slug>-primary` and `<slug>-secondary` a named one.
fn codex_position(rest: &str) -> Option<(&str, bool)> {
    match rest {
        "primary" => return Some(("", true)),
        "secondary" => return Some(("", false)),
        _ => {}
    }
    if let Some(slug) = rest.strip_suffix("-primary") {
        return valid_codex_slug(slug).then_some((slug, true));
    }
    let slug = rest.strip_suffix("-secondary")?;
    valid_codex_slug(slug).then_some((slug, false))
}

fn parse_number(value: &str) -> Option<f64> {
    value.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Reads the `x-codex-*` rate-limit headers of a Codex response.
///
/// Families are `x-codex-[<slug>-](primary|secondary)-(used-percent|window-minutes|reset-at)`
/// plus `x-codex-<slug>-limit-name`; `primary` and `secondary` are positions, so each
/// window is filed by its stated length. The unnamed family gives `five_hour` and
/// `seven_day`; a named family goes to `named`, and its weekly window also to
/// `extra["codex:<slug>"]`. When the unnamed family states no 5-hour window, the tightest
/// named 5-hour window fills `five_hour`: on a subscription it is the account's session
/// window under a model's name. `x-codex-plan-type` and `retry-after` are read too.
pub fn parse_codex_headers(headers: &HeaderMap) -> QuotaUpdate {
    let mut update = QuotaUpdate::default();
    let mut families: BTreeMap<String, RawCodexFamily> = BTreeMap::new();
    for (name, value) in headers {
        let name = name.as_str();
        if name == "retry-after" {
            update.retry_after_secs = value.to_str().ok().and_then(parse_retry_after);
            continue;
        }
        let Some(rest) = name.strip_prefix(CODEX_PREFIX) else { continue };
        let Ok(value) = value.to_str() else { continue };
        if value.trim().is_empty() {
            continue;
        }
        if rest == "plan-type" {
            update.plan_type = parse_word(value);
            continue;
        }
        if let Some(slug) = rest.strip_suffix("-limit-name") {
            if valid_codex_slug(slug) {
                families.entry(slug.to_owned()).or_default().name =
                    parse_word(value).map(|v| v.chars().take(128).collect());
            }
            continue;
        }
        let (position, set): (&str, fn(&mut RawCodexWindow, f64)) = if let Some(p) = rest.strip_suffix("-used-percent")
        {
            (p, |w, v| w.percent = Some(v))
        } else if let Some(p) = rest.strip_suffix("-window-minutes") {
            (p, |w, v| w.minutes = Some(v))
        } else if let Some(p) = rest.strip_suffix("-reset-at") {
            (p, |w, v| w.reset = Some(v))
        } else {
            continue;
        };
        let Some((slug, primary)) = codex_position(position) else { continue };
        let Some(number) = parse_number(value) else { continue };
        let family = families.entry(slug.to_owned()).or_default();
        set(if primary { &mut family.primary } else { &mut family.secondary }, number);
    }

    let mut tightest_named_five: Option<QuotaWindow> = None;
    for (slug, family) in &families {
        let (five_hour, weekly) = classify_codex(&[family.primary, family.secondary]);
        if slug.is_empty() {
            update.five_hour = five_hour;
            update.seven_day = weekly;
            continue;
        }
        if let Some(w) = &five_hour
            && tightest_named_five.as_ref().is_none_or(|t| w.utilization > t.utilization)
        {
            tightest_named_five = Some(w.clone());
        }
        if let Some(w) = &weekly {
            update.extra.insert(codex_extra_key(slug), w.clone());
        }
        update.named.insert(slug.clone(), NamedFamily { five_hour, weekly, limit_name: family.name.clone() });
    }
    if update.five_hour.is_none() {
        update.five_hour = tightest_named_five;
    }
    update
}

/// A number of the usage payload: a JSON number or a numeric string, finite.
fn json_number(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        serde_json::Value::String(s) => parse_number(s),
        _ => None,
    }
}

/// The first of `keys` the object carries with a non-null value.
fn first_present<'v>(obj: &'v serde_json::Value, keys: &[&str]) -> Option<&'v serde_json::Value> {
    keys.iter().find_map(|k| obj.get(*k).filter(|v| !v.is_null()))
}

/// The 5-hour and weekly readings of a `/wham/usage` rate-limit object, each window filed
/// by its `limit_window_seconds`, the first of each length winning.
fn classify_usage_limits(rate_limit: Option<&serde_json::Value>) -> (Option<QuotaWindow>, Option<QuotaWindow>) {
    let Some(serde_json::Value::Object(map)) = rate_limit else { return (None, None) };
    let (mut five_hour, mut weekly) = (None, None);
    for w in map.values().filter(|w| w.is_object()) {
        let raw = RawCodexWindow {
            percent: json_number(first_present(w, &["used_percent", "usedPercentage", "utilization"])),
            minutes: json_number(first_present(w, &["limit_window_seconds", "window_seconds"])).map(|s| s / 60.0),
            reset: json_number(first_present(w, &["reset_at", "resetAt"])),
        };
        match raw.reading() {
            Some((CodexWindow::FiveHour, r)) if five_hour.is_none() => five_hour = Some(r),
            Some((CodexWindow::Weekly, r)) if weekly.is_none() => weekly = Some(r),
            _ => {}
        }
    }
    (five_hour, weekly)
}

/// The extra limits of a `/wham/usage` payload as (slug, rate-limit object). The list form
/// names each entry by `metered_feature` without its `codex_` prefix (the slug of the
/// `x-codex-<slug>-*` headers), else by `limit_name`; the object form by its keys.
fn additional_usage_limits(additional: Option<&serde_json::Value>) -> Vec<(String, &serde_json::Value)> {
    match additional {
        Some(serde_json::Value::Array(entries)) => entries
            .iter()
            .filter(|e| e.is_object())
            .filter_map(|e| {
                let feature = e.get("metered_feature").and_then(serde_json::Value::as_str).unwrap_or_default();
                let feature = feature.strip_prefix("codex_").unwrap_or(feature);
                let label = e.get("limit_name").and_then(serde_json::Value::as_str).unwrap_or_default();
                let slug = if feature.is_empty() { label } else { feature };
                valid_codex_slug(slug).then(|| (slug.to_owned(), rate_limit_of(e)))
            })
            .collect(),
        Some(serde_json::Value::Object(map)) => {
            map.iter().filter(|(k, _)| valid_codex_slug(k)).map(|(k, v)| (k.clone(), rate_limit_of(v))).collect()
        }
        _ => Vec::new(),
    }
}

/// An extra limit's `rate_limit` object, or the entry itself when it has none.
fn rate_limit_of(entry: &serde_json::Value) -> &serde_json::Value {
    entry.get("rate_limit").filter(|r| r.is_object()).unwrap_or(entry)
}

/// Reads a Codex `GET /backend-api/wham/usage` answer into the buckets the headers use,
/// with the plan type it states.
///
/// - `rate_limit` (or `rate_limits`) gives `five_hour` and `seven_day`, each window filed by
///   its `limit_window_seconds`.
/// - Each extra limit's weekly window goes to `scoped_weekly["codex:<slug>"]`, the key the
///   header path uses; when `rate_limit` states no 5-hour window, the tightest extra
///   5-hour window fills it.
/// - `rate_limit_reset_credits` is never read.
pub fn codex_usage_report(data: &serde_json::Value) -> (UsageReport, Option<String>) {
    let rate_limit = first_present(data, &["rate_limit", "rate_limits"]);
    let (shared_five, seven_day) = classify_usage_limits(rate_limit);
    let mut report =
        UsageReport { seven_day, limits_listed: rate_limit.is_some_and(|r| r.is_object()), ..UsageReport::default() };
    let mut tightest_extra_five: Option<QuotaWindow> = None;
    for (slug, limits) in additional_usage_limits(data.get("additional_rate_limits")) {
        let (five_hour, weekly) = classify_usage_limits(Some(limits));
        if let Some(w) = five_hour
            && tightest_extra_five.as_ref().is_none_or(|t| w.utilization > t.utilization)
        {
            tightest_extra_five = Some(w);
        }
        if let Some(w) = weekly {
            report.scoped_weekly.insert(codex_extra_key(&slug), w);
        }
    }
    report.five_hour = shared_five.or(tightest_extra_five);
    report.session_listed = report.five_hour.is_some();
    let plan_type = data
        .get("plan_type")
        .and_then(serde_json::Value::as_str)
        .and_then(parse_word)
        .map(|p| p.chars().take(64).collect());
    (report, plan_type)
}

/// Whether a Codex 400 body says the account's plan does not serve `model`: its
/// `error.message` (or `detail`) is exactly `The '<model>' model is not supported when
/// using Codex with a ChatGPT account.`, `<model>` being 1 to 64 of `[A-Za-z0-9._:-]`.
pub fn codex_unsupported_model(body: &[u8], model: &str) -> bool {
    let valid = (1..=64).contains(&model.len())
        && model.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    if !valid {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else { return false };
    let message = v
        .pointer("/error/message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| v.get("detail").and_then(serde_json::Value::as_str));
    message == Some(format!("The '{model}' model is not supported when using Codex with a ChatGPT account.").as_str())
}

/// The fable family's model-scoped weekly bucket, as the headers name it.
pub const FABLE_WEEKLY_BUCKET: &str = "7d_oi";

/// What one `GET /api/oauth/usage` answer says, in the buckets the headers use.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageReport {
    pub five_hour: Option<QuotaWindow>,
    pub seven_day: Option<QuotaWindow>,
    /// Model-scoped weekly buckets keyed by their header bucket name: `7d_oi` for the fable
    /// family, `7d_<family>` for any other family the answer lists.
    pub scoped_weekly: BTreeMap<String, QuotaWindow>,
    /// The answer carried the `limits` enumeration.
    pub limits_listed: bool,
    /// That enumeration names a session (5-hour) limit.
    pub session_listed: bool,
}

/// Header bucket name of a model family's scoped weekly cap.
pub fn scoped_weekly_bucket(family: &str) -> String {
    if family == "fable" { FABLE_WEEKLY_BUCKET.to_owned() } else { format!("7d_{family}") }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// A quota bucket is spent: another account can serve.
    Quota,
    /// A short-term rate limit: another account would only move the burst.
    Burst,
}

enum Field {
    Utilization(f64),
    Reset(i64),
    Status(String),
}

pub fn parse_quota_headers(headers: &HeaderMap) -> QuotaUpdate {
    let mut update = QuotaUpdate::default();
    for (name, value) in headers {
        let name = name.as_str();
        if name == "retry-after" {
            update.retry_after_secs = value.to_str().ok().and_then(parse_retry_after);
            continue;
        }
        let Some(rest) = name.strip_prefix(PREFIX) else { continue };
        if rest.starts_with("5h-") {
            update.five_hour_named = true;
        }
        let Ok(value) = value.to_str() else { continue };
        match rest {
            "status" => update.unified_status = parse_word(value),
            "representative-claim" => update.representative_claim = parse_word(value),
            _ => {
                let Some((bucket, field)) = split_bucket(rest, value) else { continue };
                let window = match bucket {
                    "5h" => update.five_hour.get_or_insert_with(QuotaWindow::default),
                    "7d" => update.seven_day.get_or_insert_with(QuotaWindow::default),
                    other => update.extra.entry(other.to_string()).or_default(),
                };
                match field {
                    Field::Utilization(u) => window.utilization = Some(u),
                    Field::Reset(r) => window.resets_at = Some(r),
                    Field::Status(s) => window.status = Some(s),
                }
            }
        }
    }
    update
}

/// Splits `<bucket>-<field>` and parses the value; `None` when the header is not a bucket
/// field or its value does not parse.
fn split_bucket<'a>(rest: &'a str, value: &str) -> Option<(&'a str, Field)> {
    let (bucket, field) = if let Some(b) = rest.strip_suffix("-utilization") {
        (b, parse_utilization(value).map(Field::Utilization)?)
    } else if let Some(b) = rest.strip_suffix("-reset") {
        (b, parse_reset(value).map(Field::Reset)?)
    } else {
        let b = rest.strip_suffix("-status")?;
        (b, parse_word(value).map(Field::Status)?)
    };
    (!bucket.is_empty()).then_some((bucket, field))
}

fn parse_utilization(value: &str) -> Option<f64> {
    value.trim().parse::<f64>().ok().filter(|u| u.is_finite() && *u >= 0.0)
}

fn parse_reset(value: &str) -> Option<i64> {
    let v = value.trim();
    let secs = match v.parse::<i64>() {
        Ok(s) => s,
        Err(_) => {
            let f = v.parse::<f64>().ok().filter(|f| f.is_finite() && *f < i64::MAX as f64)?;
            f.floor() as i64
        }
    };
    (secs > 0).then_some(secs)
}

fn parse_word(value: &str) -> Option<String> {
    let v = value.trim();
    (!v.is_empty()).then(|| v.to_string())
}

fn parse_retry_after(value: &str) -> Option<i64> {
    value.trim().parse::<i64>().ok().filter(|s| *s >= 0)
}

pub(crate) fn is_rejected(window: Option<&QuotaWindow>) -> bool {
    window.and_then(|w| w.status.as_deref()).is_some_and(|s| s.eq_ignore_ascii_case("rejected"))
}

/// Tells a spent quota bucket from a short-term rate limit on a 429. Only the 5h, 7d and
/// 7d_oi buckets decide: any of them rejected means a spent quota.
pub fn classify_429(update: &QuotaUpdate) -> LimitKind {
    let spent = is_rejected(update.five_hour.as_ref())
        || is_rejected(update.seven_day.as_ref())
        || is_rejected(update.extra.get("7d_oi"));
    if spent { LimitKind::Quota } else { LimitKind::Burst }
}

/// The family a model id belongs to for per-model weekly caps, e.g. `claude-opus-5-5` gives
/// `opus`. `None` when the id names no known family.
pub fn model_family(model: &str) -> Option<&'static str> {
    let m = model.to_ascii_lowercase();
    ["fable", "opus", "sonnet", "haiku"].into_iter().find(|f| m.contains(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn parses_full_set() {
        let h = headers(&[
            ("anthropic-ratelimit-unified-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-representative-claim", "five_hour"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
            ("anthropic-ratelimit-unified-5h-reset", "1700000000"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.9"),
            ("anthropic-ratelimit-unified-7d-reset", "1700500000"),
            ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-7d_oi-utilization", "1.0"),
            ("anthropic-ratelimit-unified-7d_oi-reset", "1700600000"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
            ("anthropic-ratelimit-unified-overage-status", "rejected"),
            ("anthropic-ratelimit-unified-overage-disabled-reason", "org_level_disabled"),
            ("anthropic-ratelimit-unified-reset", "1700000000"),
            ("anthropic-ratelimit-unified-fallback-percentage", "0.5"),
            ("retry-after", "12"),
            ("content-type", "application/json"),
        ]);
        let u = parse_quota_headers(&h);
        assert_eq!(u.unified_status.as_deref(), Some("allowed_warning"));
        assert_eq!(u.representative_claim.as_deref(), Some("five_hour"));
        assert_eq!(
            u.five_hour,
            Some(QuotaWindow {
                utilization: Some(0.42),
                resets_at: Some(1_700_000_000),
                status: Some("allowed".into())
            })
        );
        assert_eq!(u.seven_day.as_ref().and_then(|w| w.utilization), Some(0.9));
        let oi = &u.extra["7d_oi"];
        assert_eq!(oi.utilization, Some(1.0));
        assert_eq!(oi.status.as_deref(), Some("rejected"));
        assert_eq!(u.extra["overage"].status.as_deref(), Some("rejected"));
        assert_eq!(u.extra.len(), 2, "{:?}", u.extra.keys().collect::<Vec<_>>());
        assert_eq!(u.retry_after_secs, Some(12));
    }

    #[test]
    fn tolerates_missing_and_malformed() {
        assert_eq!(parse_quota_headers(&HeaderMap::new()), QuotaUpdate::default());
        let h = headers(&[
            ("anthropic-ratelimit-unified-5h-utilization", "abc"),
            ("anthropic-ratelimit-unified-5h-reset", "1700000000"),
            ("anthropic-ratelimit-unified-7d-utilization", "NaN"),
            ("anthropic-ratelimit-unified-7d-reset", "-5"),
            ("anthropic-ratelimit-unified-7d-status", "  "),
            ("anthropic-ratelimit-unified--status", "rejected"),
            ("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT"),
        ]);
        let u = parse_quota_headers(&h);
        assert_eq!(u.five_hour, Some(QuotaWindow { utilization: None, resets_at: Some(1_700_000_000), status: None }));
        assert_eq!(u.seven_day, None);
        assert!(u.extra.is_empty());
        assert_eq!(u.retry_after_secs, None);
    }

    #[test]
    fn classify_table() {
        let cases: &[(&[(&str, &str)], LimitKind)] = &[
            (&[("anthropic-ratelimit-unified-5h-status", "rejected")], LimitKind::Quota),
            (&[("anthropic-ratelimit-unified-7d-status", "rejected")], LimitKind::Quota),
            (&[("anthropic-ratelimit-unified-7d_oi-status", "rejected")], LimitKind::Quota),
            (&[("anthropic-ratelimit-unified-status", "rejected")], LimitKind::Burst),
            (&[("anthropic-ratelimit-unified-overage-status", "rejected")], LimitKind::Burst),
            (&[("anthropic-ratelimit-unified-5h-status", "allowed"), ("retry-after", "3")], LimitKind::Burst),
            (&[], LimitKind::Burst),
        ];
        for (pairs, want) in cases {
            let h = headers(pairs);
            assert_eq!(classify_429(&parse_quota_headers(&h)), *want, "{pairs:?}");
        }
    }

    #[test]
    fn codex_unsupported_model_message() {
        let body = |m: &str| serde_json::json!({"error": {"message": m}}).to_string().into_bytes();
        let said = "The 'gpt-5.5-pro' model is not supported when using Codex with a ChatGPT account.";
        assert!(codex_unsupported_model(&body(said), "gpt-5.5-pro"));
        assert!(codex_unsupported_model(serde_json::json!({"detail": said}).to_string().as_bytes(), "gpt-5.5-pro"));
        assert!(!codex_unsupported_model(&body(said), "gpt-5"));
        assert!(!codex_unsupported_model(&body(&format!("{said} ")), "gpt-5.5-pro"));
        assert!(!codex_unsupported_model(
            &body("The 'a b' model is not supported when using Codex with a ChatGPT account."),
            "a b"
        ));
        assert!(!codex_unsupported_model(b"not json", "gpt-5"));
    }

    fn win(util: f64, reset: Option<i64>) -> QuotaWindow {
        QuotaWindow { utilization: Some(util), resets_at: reset, status: None }
    }

    #[test]
    fn codex_windows_are_filed_by_length_not_position() {
        // A subscription: the account-wide family puts the weekly window in primary and
        // zeroes secondary; a named family carries the 5-hour window in primary.
        let h = headers(&[
            ("x-codex-primary-used-percent", "42"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "1800500000"),
            ("x-codex-secondary-used-percent", "0"),
            ("x-codex-secondary-window-minutes", "0"),
            ("x-codex-bengalfox-primary-used-percent", "12.5"),
            ("x-codex-bengalfox-primary-window-minutes", "300"),
            ("x-codex-bengalfox-primary-reset-at", "1800010000"),
            ("x-codex-bengalfox-secondary-used-percent", "80"),
            ("x-codex-bengalfox-secondary-window-minutes", "10080"),
            ("x-codex-bengalfox-secondary-reset-at", "1800600000"),
            ("x-codex-bengalfox-limit-name", "GPT-5.3-Codex-Spark"),
            ("x-codex-plan-type", "pro"),
            ("x-codex-active-limit", "premium"),
            ("retry-after", "30"),
        ]);
        let u = parse_codex_headers(&h);
        assert_eq!(u.seven_day, Some(win(0.42, Some(1_800_500_000))));
        assert_eq!(u.five_hour, Some(win(0.125, Some(1_800_010_000))), "the named 5-hour window fills the shared one");
        assert_eq!(u.extra.len(), 1);
        assert_eq!(u.extra[&codex_extra_key("bengalfox")], win(0.8, Some(1_800_600_000)));
        let fam = &u.named["bengalfox"];
        assert_eq!(fam.five_hour, Some(win(0.125, Some(1_800_010_000))));
        assert_eq!(fam.weekly, Some(win(0.8, Some(1_800_600_000))));
        assert_eq!(fam.limit_name.as_deref(), Some("GPT-5.3-Codex-Spark"));
        assert_eq!(u.plan_type.as_deref(), Some("pro"));
        assert_eq!(u.retry_after_secs, Some(30));
        assert_eq!((u.unified_status, u.five_hour_named), (None, false));
    }

    #[test]
    fn a_stated_shared_five_hour_window_is_not_replaced() {
        let h = headers(&[
            ("x-codex-primary-used-percent", "10"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-secondary-used-percent", "20"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-a-primary-used-percent", "90"),
            ("x-codex-a-primary-window-minutes", "300"),
        ]);
        let u = parse_codex_headers(&h);
        assert_eq!(u.five_hour, Some(win(0.1, None)));
        assert_eq!(u.seven_day, Some(win(0.2, None)));
        assert!(u.extra.is_empty(), "a named family with no weekly window adds no bucket");
        assert_eq!(u.named["a"].five_hour, Some(win(0.9, None)));
    }

    #[test]
    fn the_tightest_named_five_hour_window_wins() {
        let h = headers(&[
            ("x-codex-a-primary-used-percent", "30"),
            ("x-codex-a-primary-window-minutes", "300"),
            ("x-codex-b-c-primary-used-percent", "70"),
            ("x-codex-b-c-primary-window-minutes", "300"),
        ]);
        let u = parse_codex_headers(&h);
        assert_eq!(u.five_hour, Some(win(0.7, None)));
        assert!(u.named.contains_key("b-c"), "a slug may hold a hyphen");
        assert_eq!(u.seven_day, None);
    }

    #[test]
    fn codex_window_tolerance_and_other_lengths() {
        assert_eq!(codex_window(300.0), Some(CodexWindow::FiveHour));
        assert_eq!(codex_window(330.0), Some(CodexWindow::FiveHour));
        assert_eq!(codex_window(270.0), Some(CodexWindow::FiveHour));
        assert_eq!(codex_window(331.0), None);
        assert_eq!(codex_window(269.0), None);
        assert_eq!(codex_window(10_080.0), Some(CodexWindow::Weekly));
        assert_eq!(codex_window(11_088.0), Some(CodexWindow::Weekly));
        assert_eq!(codex_window(11_089.0), None);
        assert_eq!(codex_window(43_200.0), None, "a monthly window is neither");
        assert_eq!(codex_window(60.0), None);
        assert_eq!(codex_window(0.0), None);
        assert_eq!(codex_window(-300.0), None);
        assert_eq!(codex_window(f64::NAN), None);

        let h = headers(&[
            ("x-codex-primary-used-percent", "50"),
            ("x-codex-primary-window-minutes", "43200"),
            ("x-codex-secondary-used-percent", "5"),
            ("x-codex-secondary-window-minutes", "331"),
        ]);
        assert_eq!(parse_codex_headers(&h), QuotaUpdate::default(), "monthly and out-of-tolerance windows are dropped");
    }

    #[test]
    fn codex_headers_tolerate_junk() {
        let h = headers(&[
            ("x-codex-primary-used-percent", "abc"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-secondary-used-percent", "NaN"),
            ("x-codex-secondary-window-minutes", "300"),
            ("x-codex--primary-used-percent", "5"),
            ("x-codex--primary-window-minutes", "300"),
            ("x-codex-tertiary-used-percent", "5"),
            ("x-codex-plan-type", "  "),
            ("anthropic-ratelimit-unified-5h-utilization", "0.5"),
        ]);
        assert_eq!(parse_codex_headers(&h), QuotaUpdate::default());
        // A window with a percentage and a length but no reset still reads; a negative reset is none.
        let h = headers(&[
            ("x-codex-primary-used-percent", "104"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "-5"),
        ]);
        assert_eq!(parse_codex_headers(&h).seven_day, Some(win(1.04, None)));
    }

    #[test]
    fn codex_usage_payload_list_form() {
        let data = serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {"used_percent": 42, "limit_window_seconds": 604800, "reset_after_seconds": 9, "reset_at": 1800500000},
                "secondary_window": null
            },
            "additional_rate_limits": [
                {"metered_feature": "codex_bengalfox", "limit_name": "GPT-5.3-Codex-Spark", "rate_limit": {
                    "primary_window": {"used_percent": 12, "limit_window_seconds": 18000, "reset_at": 1800010000},
                    "secondary_window": {"used_percent": 80, "limit_window_seconds": 604800, "reset_at": 1800600000}
                }},
                {"limit_name": "named_only", "rate_limit": {
                    "primary_window": {"used_percent": 3, "limit_window_seconds": 604800}
                }},
                {"metered_feature": "", "limit_name": ""},
                "not an object"
            ],
            "rate_limit_reset_credits": {"available_count": 2, "applicable_available_count": 1}
        });
        let (report, plan) = codex_usage_report(&data);
        assert_eq!(plan.as_deref(), Some("pro"));
        assert_eq!(report.seven_day, Some(win(0.42, Some(1_800_500_000))));
        assert_eq!(
            report.five_hour,
            Some(win(0.12, Some(1_800_010_000))),
            "the extra 5-hour window fills the shared one"
        );
        assert_eq!(report.scoped_weekly.len(), 2);
        assert_eq!(
            report.scoped_weekly["codex:bengalfox"],
            win(0.8, Some(1_800_600_000)),
            "the codex_ prefix is stripped"
        );
        assert_eq!(report.scoped_weekly["codex:named_only"], win(0.03, None));
        assert!(report.limits_listed && report.session_listed);

        let mut without_credits = data.clone();
        without_credits.as_object_mut().unwrap().remove("rate_limit_reset_credits");
        assert_eq!(codex_usage_report(&without_credits), (report, plan), "reset credits change nothing");
    }

    #[test]
    fn codex_usage_payload_object_form() {
        let data = serde_json::json!({
            "rate_limits": {
                "primary": {"used_percent": "10", "window_seconds": 18000, "resetAt": 1800010000},
                "secondary": {"used_percent": 20, "limit_window_seconds": 604800},
                "monthly": {"used_percent": 99, "limit_window_seconds": 2592000}
            },
            "additional_rate_limits": {
                "bengalfox": {"rate_limit": {"primary_window": {"used_percent": 50, "limit_window_seconds": 604800}}},
                "plain": {"primary_window": {"used_percent": 60, "limit_window_seconds": 604800}}
            }
        });
        let (report, plan) = codex_usage_report(&data);
        assert_eq!(plan, None);
        assert_eq!(report.five_hour, Some(win(0.1, Some(1_800_010_000))));
        assert_eq!(report.seven_day, Some(win(0.2, None)));
        assert_eq!(report.scoped_weekly["codex:bengalfox"], win(0.5, None));
        assert_eq!(report.scoped_weekly["codex:plain"], win(0.6, None));

        let (empty, plan) = codex_usage_report(&serde_json::json!({"rate_limit": {"primary_window": null}}));
        assert_eq!(plan, None);
        assert!(empty.limits_listed && !empty.session_listed);
        assert_eq!((empty.five_hour, empty.seven_day), (None, None));
        assert_eq!(codex_usage_report(&serde_json::json!("nope")).0, UsageReport::default());
    }

    #[test]
    fn families() {
        assert_eq!(model_family("claude-opus-5-5"), Some("opus"));
        assert_eq!(model_family("claude-Sonnet-4-5-20250929"), Some("sonnet"));
        assert_eq!(model_family("claude-haiku-4-5"), Some("haiku"));
        assert_eq!(model_family("CLAUDE-FABLE-1"), Some("fable"));
        assert_eq!(model_family("gpt-5"), None);
        assert_eq!(model_family(""), None);
    }
}
