//! The quota probe: `GET /api/oauth/usage`, read-only, under poolgate's own User-Agent.
//!
//! The answer is mapped onto the buckets the `anthropic-ratelimit-unified-*` headers use:
//! `five_hour` and `seven_day` as such, and every model-scoped weekly cap of the `limits`
//! enumeration under its header bucket name (`7d_oi` for the fable family).

use pg_core::model::QuotaWindow;
use pg_core::quota::{UsageReport, scoped_weekly_bucket};
use serde_json::Value;

use crate::oauth::{retry_after, sanitize};
use crate::{Error, OAuth, Result, USAGE_TIMEOUT};

/// `anthropic-beta` value the usage endpoint requires of an OAuth bearer.
const OAUTH_USAGE_BETA: &str = "oauth-2025-04-20";
/// A numeric reset at or above this is in milliseconds, below it in seconds.
const MILLIS_FLOOR: f64 = 1e12;

impl OAuth {
    pub(crate) async fn fetch_usage_impl(&self, access_token: &str) -> Result<UsageReport> {
        let res = self
            .client
            .get(&self.endpoints.usage_url)
            .bearer_auth(access_token)
            .header("anthropic-beta", OAUTH_USAGE_BETA)
            .header(http::header::ACCEPT, "application/json")
            .timeout(USAGE_TIMEOUT.min(self.timeout))
            .send()
            .await?;
        let status = res.status();
        let retry_after_secs = retry_after(res.headers());
        let text = res.text().await?;
        if !status.is_success() {
            return Err(Error::Status { status: status.as_u16(), body: refusal_body(&text), retry_after_secs });
        }
        let data: Value =
            serde_json::from_str(&text).map_err(|e| Error::Malformed(format!("usage answer is not JSON: {e}")))?;
        if !data.is_object() {
            return Err(Error::Malformed("usage answer is not a JSON object".into()));
        }
        Ok(usage_report(&data))
    }
}

/// The body of a refused probe as `Error::Status` carries it. An Anthropic error body is
/// rebuilt as `{"type":"error","error":{"type","message","details":{"error_code"}}}` with
/// the message sanitized and the error code kept when it is a plain snake_case word, so the
/// caller can tell why the upstream refused. Any other body is sanitized text.
fn refusal_body(text: &str) -> String {
    let Some(err) = serde_json::from_str::<Value>(text).ok().and_then(|v| v.get("error").cloned()) else {
        return sanitize(text);
    };
    let Some(obj) = err.as_object() else {
        return sanitize(text);
    };
    let word = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
            })
            .map(str::to_owned)
    };
    let mut out = serde_json::json!({"type": "error", "error": {}});
    if let Some(kind) = word(obj.get("type")) {
        out["error"]["type"] = kind.into();
    }
    if let Some(message) = obj.get("message").and_then(Value::as_str) {
        out["error"]["message"] = sanitize(message).into();
    }
    if let Some(code) = word(err.pointer("/details/error_code")) {
        out["error"]["details"] = serde_json::json!({"error_code": code});
    }
    out.to_string()
}

/// Maps a usage payload onto the header buckets. A bucket is present when the payload
/// carries it as an object, even with neither a utilization nor a reset in it.
pub(crate) fn usage_report(data: &Value) -> UsageReport {
    let limits = data.get("limits").and_then(Value::as_array);
    let mut scoped_weekly = std::collections::BTreeMap::new();
    for l in limits.into_iter().flatten() {
        if l.get("group").and_then(Value::as_str) != Some("weekly") {
            continue;
        }
        let Some(name) = l.pointer("/scope/model/display_name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let window = QuotaWindow {
            utilization: l.get("percent").and_then(percent),
            resets_at: l.get("resets_at").and_then(reset_secs),
            status: None,
        };
        scoped_weekly.insert(scoped_weekly_bucket(&name.to_lowercase()), window);
    }
    // The top-level sonnet slot wins over the enumeration when it carries a bucket.
    if let Some(sonnet) = bucket(data.get("seven_day_sonnet")) {
        scoped_weekly.insert(scoped_weekly_bucket("sonnet"), sonnet);
    }
    UsageReport {
        five_hour: bucket(data.get("five_hour")),
        seven_day: bucket(data.get("seven_day")),
        scoped_weekly,
        limits_listed: limits.is_some(),
        session_listed: limits
            .is_some_and(|ls| ls.iter().any(|l| l.get("kind").and_then(Value::as_str) == Some("session"))),
    }
}

/// One payload bucket: a percentage (`used_percentage`, `utilization` or `usedPercentage`)
/// turned into a 0-1 fraction, and a reset (`resets_at`, `resetsAt`, `reset_at` or `resetAt`)
/// in unix seconds. `None` unless the bucket is an object.
fn bucket(v: Option<&Value>) -> Option<QuotaWindow> {
    let b = v?.as_object()?;
    let first = |keys: &[&str]| keys.iter().find_map(|k| b.get(*k).filter(|v| !v.is_null()));
    Some(QuotaWindow {
        utilization: first(&["used_percentage", "utilization", "usedPercentage"]).and_then(percent),
        resets_at: first(&["resets_at", "resetsAt", "reset_at", "resetAt"]).and_then(reset_secs),
        status: None,
    })
}

/// A percentage, as a number or a numeric string, as a 0-1 fraction.
fn percent(v: &Value) -> Option<f64> {
    let p = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().trim_end_matches('%').trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (p.is_finite() && p >= 0.0).then_some(p / 100.0)
}

/// A reset as unix seconds: a number (seconds below 1e12, milliseconds above), a numeric
/// string read the same way, or an RFC 3339 date.
pub(crate) fn reset_secs(v: &Value) -> Option<i64> {
    let secs = match v {
        Value::Number(n) => epoch_number(n.as_f64()?)?,
        Value::String(s) => {
            let s = s.trim();
            match s.parse::<f64>() {
                Ok(n) => epoch_number(n)?,
                Err(_) => rfc3339_secs(s)?,
            }
        }
        _ => return None,
    };
    (secs > 0).then_some(secs)
}

fn epoch_number(n: f64) -> Option<i64> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let secs = if n < MILLIS_FLOOR { n } else { n / 1000.0 };
    (secs < i64::MAX as f64).then(|| secs.floor() as i64)
}

/// Unix seconds of `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)`; the fraction is dropped.
fn rfc3339_secs(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        let part = s.get(from..to)?;
        part.bytes().all(|c| c.is_ascii_digit()).then(|| part.parse().ok())?
    };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &frac[digits..];
    }
    let offset = match rest.as_bytes() {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let digits = [*h1, *h2, *m1, *m2];
            if !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let d = |c: u8| i64::from(c - b'0');
            let (h, m) = (d(digits[0]) * 10 + d(digits[1]), d(digits[2]) * 10 + d(digits[3]));
            if h > 23 || m > 59 {
                return None;
            }
            let secs = h * 3600 + m * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// Days from 1970-01-01 to the given proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn w(utilization: Option<f64>, resets_at: Option<i64>) -> QuotaWindow {
        QuotaWindow { utilization, resets_at, status: None }
    }

    #[test]
    fn refusal_bodies_keep_the_error_code_and_no_token() {
        let body = refusal_body(
            r#"{"type":"error","error":{"type":"permission_error","message":"nope sk-ant-oat01-AAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "details":{"error_code":"oauth_scope_insufficient","extra":"x"}}}"#,
        );
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["error"]["details"]["error_code"], "oauth_scope_insufficient");
        assert_eq!(v["error"]["type"], "permission_error");
        assert!(v["error"]["message"].as_str().unwrap().starts_with("nope "));
        assert!(!body.contains("AAAAAAAA") && !body.contains("extra"), "{body}");

        let v: Value =
            serde_json::from_str(&refusal_body(r#"{"error":{"type":"x","details":{"error_code":"Bearer-AbC123"}}}"#))
                .unwrap();
        assert!(v["error"].get("details").is_none());
        assert_eq!(refusal_body("<html>blocked</html>"), "<html>blocked</html>");
        assert_eq!(refusal_body(r#"{"error":"invalid_grant"}"#), r#"{"error":"invalid_grant"}"#);
    }

    #[test]
    fn rfc3339_dates() {
        assert_eq!(rfc3339_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_secs("2026-12-04T10:15:26Z"), Some(1_796_379_326));
        assert_eq!(rfc3339_secs("2026-12-04T11:15:26.943648+01:00"), Some(1_796_379_326));
        assert_eq!(rfc3339_secs("2026-12-04 05:15:26-05:00"), Some(1_796_379_326));
        assert_eq!(rfc3339_secs("2000-02-29T00:00:00Z"), Some(951_782_400));
        for bad in [
            "2026-12-04",
            "2026-12-04T10:15:26",
            "2026-13-04T10:15:26Z",
            "2026-12-04T10:15:26.Z",
            "x026-12-04T10:15:26Z",
            "2026-12-04T10:15:26+0100",
        ] {
            assert_eq!(rfc3339_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn resets_in_every_form() {
        for (v, want) in [
            (json!(1_796_742_000), Some(1_796_742_000)),
            (json!(1_796_742_000_500i64), Some(1_796_742_000)),
            (json!(1_796_742_000.9), Some(1_796_742_000)),
            (json!("1796742000"), Some(1_796_742_000)),
            (json!(" 1796742000123 "), Some(1_796_742_000)),
            (json!("2026-12-04T10:15:26+00:00"), Some(1_796_379_326)),
            (json!(0), None),
            (json!(-5), None),
            (json!(""), None),
            (json!("soon"), None),
            (json!(true), None),
        ] {
            assert_eq!(reset_secs(&v), want, "{v}");
        }
    }

    #[test]
    fn percentages_become_fractions() {
        for (v, want) in [
            (json!(16), Some(0.16)),
            (json!(29.5), Some(0.295)),
            (json!("42"), Some(0.42)),
            (json!("7%"), Some(0.07)),
            (json!(-1), None),
            (json!("n/a"), None),
            (json!(null), None),
        ] {
            let got = percent(&v);
            assert!(
                match (got, want) {
                    (Some(a), Some(b)) => (a - b).abs() < 1e-12,
                    (a, b) => a == b,
                },
                "{v}: {got:?}"
            );
        }
    }

    #[test]
    fn bucket_aliases_and_presence() {
        assert_eq!(
            bucket(Some(&json!({"used_percentage": 10, "utilization": 90, "resetAt": 1000}))),
            Some(w(Some(0.1), Some(1000)))
        );
        assert_eq!(
            bucket(Some(&json!({"utilization": null, "usedPercentage": 50, "reset_at": "2000"}))),
            Some(w(Some(0.5), Some(2000)))
        );
        assert_eq!(bucket(Some(&json!({}))), Some(w(None, None)));
        assert_eq!(bucket(Some(&json!(null))), None);
        assert_eq!(bucket(Some(&json!(12))), None);
        assert_eq!(bucket(None), None);
    }

    #[test]
    fn plan_with_a_session_window() {
        let r = usage_report(&json!({
            "five_hour": {"utilization": 6.0, "resets_at": "2026-12-04T15:00:00.123+00:00"},
            "seven_day": {"utilization": 35.0, "resets_at": "2026-12-07T04:00:00+00:00"},
            "seven_day_opus": null,
            "seven_day_sonnet": null,
            "limits": [
                {"kind": "session", "group": "session", "percent": 6},
                {"kind": "weekly", "group": "weekly", "percent": 35, "resets_at": "2026-12-07T04:00:00+00:00"},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 12.5,
                 "resets_at": "2026-12-08T04:00:00+00:00", "scope": {"model": {"display_name": " Fable "}}},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 3,
                 "resets_at": "2026-12-08T04:00:00+00:00", "scope": {"model": {"display_name": "Opus"}}},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 3, "scope": {"model": {"display_name": "  "}}},
                {"kind": "monthly", "group": "monthly", "percent": 3, "scope": {"model": {"display_name": "Haiku"}}},
                "junk"
            ],
            "extra_usage": {"is_enabled": false}
        }));
        assert_eq!(r.five_hour, Some(w(Some(0.06), Some(1_796_396_400))));
        assert_eq!(r.seven_day, Some(w(Some(0.35), Some(1_796_616_000))));
        assert_eq!(r.scoped_weekly.keys().collect::<Vec<_>>(), vec!["7d_oi", "7d_opus"]);
        assert_eq!(r.scoped_weekly["7d_oi"], w(Some(0.125), Some(1_796_702_400)));
        assert!(r.limits_listed && r.session_listed);
    }

    #[test]
    fn plan_without_a_session_window() {
        let r = usage_report(&json!({
            "five_hour": null,
            "seven_day": {"utilization": 16, "resets_at": 1_796_742_000},
            "limits": [{"kind": "weekly", "group": "weekly", "percent": 16, "resets_at": 1_796_742_000}]
        }));
        assert_eq!(r.five_hour, None);
        assert_eq!(r.seven_day, Some(w(Some(0.16), Some(1_796_742_000))));
        assert!(r.scoped_weekly.is_empty());
        assert!(r.limits_listed && !r.session_listed);

        let bare = usage_report(&json!({"seven_day": {"utilization": 1}}));
        assert!(!bare.limits_listed && !bare.session_listed && bare.five_hour.is_none());
    }

    #[test]
    fn the_sonnet_slot_wins_over_the_enumeration() {
        let r = usage_report(&json!({
            "seven_day_sonnet": {"utilization": 40, "resets_at": 5000},
            "limits": [{"group": "weekly", "percent": 10, "resets_at": 6000, "scope": {"model": {"display_name": "Sonnet"}}}]
        }));
        assert_eq!(r.scoped_weekly["7d_sonnet"], w(Some(0.4), Some(5000)));
        let r = usage_report(&json!({
            "seven_day_sonnet": null,
            "limits": [{"group": "weekly", "percent": 10, "resets_at": 6000, "scope": {"model": {"display_name": "Sonnet"}}}]
        }));
        assert_eq!(r.scoped_weekly["7d_sonnet"], w(Some(0.1), Some(6000)));
    }
}
