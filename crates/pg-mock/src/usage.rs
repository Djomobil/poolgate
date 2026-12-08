//! `GET /api/oauth/usage`: the account's buckets in the shape of the real payload, read
//! without spending any. Utilizations are percentages and resets RFC 3339 dates. A plan
//! with no session window has `five_hour: null` and no `session` entry in `limits`.

use axum::extract::State;
use axum::response::Response;
use http::HeaderMap;
use serde_json::{Value, json};

use crate::routes::{bearer, error_body, json_response};
use crate::{MockAccount, MockControl, unix_now};

pub(crate) async fn usage(State(ctl): State<MockControl>, headers: HeaderMap) -> Response {
    let mut st = ctl.lock();
    st.usage_calls += 1;
    if st.usage_failures > 0 {
        st.usage_failures -= 1;
        let status = st.usage_fail_status;
        let kind = match status {
            401 => "authentication_error",
            429 => "rate_limit_error",
            500..=599 => "api_error",
            _ => "permission_error",
        };
        return json_response(status, &[], &error_body(kind, "usage is not available to this client"));
    }
    let name = bearer(&headers).and_then(|t| st.by_access.get(t)).cloned();
    let now = unix_now();
    let acct = name.and_then(|n| st.rec_mut(&n)).map(|r| {
        r.roll(now);
        r.acct.clone()
    });
    let Some(a) = acct else {
        return json_response(401, &[], &error_body("authentication_error", "invalid bearer token"));
    };
    json_response(200, &[], &payload(&a))
}

fn payload(a: &MockAccount) -> Value {
    let week_reset = rfc3339(a.resets_7d_at);
    let mut limits = Vec::new();
    if a.session_window {
        limits.push(json!({"kind": "session", "group": "session", "percent": a.utilization_5h * 100.0}));
    }
    limits.push(
        json!({"kind": "weekly", "group": "weekly", "percent": a.utilization_7d * 100.0, "resets_at": week_reset}),
    );
    limits.push(json!({
        "kind": "weekly_scoped",
        "group": "weekly",
        "percent": a.utilization_7d_fable * 100.0,
        "resets_at": week_reset,
        "scope": {"model": {"display_name": "Fable"}},
    }));
    let five_hour = if a.session_window {
        json!({"utilization": a.utilization_5h * 100.0, "resets_at": rfc3339(a.resets_5h_at)})
    } else {
        Value::Null
    };
    json!({
        "five_hour": five_hour,
        "seven_day": {"utilization": a.utilization_7d * 100.0, "resets_at": week_reset},
        "seven_day_oauth_apps": null,
        "seven_day_opus": null,
        "seven_day_sonnet": null,
        "limits": limits,
        "extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null, "utilization": null},
    })
}

/// `YYYY-MM-DDTHH:MM:SS.000000+00:00` for unix seconds.
pub(crate) fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000000+00:00", tod / 3600, tod % 3600 / 60, tod % 60)
}

/// The proleptic Gregorian date `days` after 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}
