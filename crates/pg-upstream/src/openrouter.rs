//! poolgate's own readings of an OpenRouter key: today's spend and remaining limit, and the
//! cost of one generation. Both are read-only and spend nothing.

use std::time::Duration;

use pg_core::SpendReading;
use pg_core::spend::{credits_to_micros, utc_day};
use serde_json::Value;

use crate::oauth::{retry_after, sanitize};
use crate::{Error, Result};

/// Longest wait for one reading, body included.
pub const OPENROUTER_TIMEOUT: Duration = Duration::from_secs(10);

/// `{upstream_base}/v1/key`.
pub fn openrouter_key_url(upstream_base: &str) -> String {
    format!("{}/v1/key", upstream_base.trim_end_matches('/'))
}

/// `{upstream_base}/v1/generation?id=<id>`, the id query-encoded.
pub fn openrouter_generation_url(upstream_base: &str, generation_id: &str) -> String {
    let id: String = url::form_urlencoded::byte_serialize(generation_id.as_bytes()).collect();
    format!("{}/v1/generation?id={id}", upstream_base.trim_end_matches('/'))
}

/// One authenticated GET: the status and the body text. `client` must be `http_client(..)`,
/// which carries poolgate's own User-Agent and follows no redirect with the key.
async fn get(client: &reqwest::Client, url: &str, api_key: &str) -> Result<(u16, Option<i64>, String)> {
    let res = client
        .get(url)
        .bearer_auth(api_key)
        .header(http::header::ACCEPT, "application/json")
        .timeout(OPENROUTER_TIMEOUT)
        .send()
        .await?;
    let status = res.status().as_u16();
    let retry_after_secs = retry_after(res.headers());
    Ok((status, retry_after_secs, res.text().await?))
}

fn json_data(text: &str, what: &str) -> Result<serde_json::Map<String, Value>> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| Error::Malformed(format!("the {what} answer is not JSON: {e}")))?;
    match v.get("data") {
        Some(Value::Object(data)) => Ok(data.clone()),
        _ => Err(Error::Malformed(format!("the {what} answer carries no data object"))),
    }
}

/// Reads `data.usage_daily` and `data.limit_remaining` (credits, counted as USD) of the
/// key, as the reading of the UTC day of `now`, with poolgate's own User-Agent (the
/// client's). A refusal is `Error::Status`.
pub async fn read_openrouter_key(
    client: &reqwest::Client,
    upstream_base: &str,
    api_key: &str,
    now: i64,
) -> Result<SpendReading> {
    let (status, retry_after_secs, text) = get(client, &openrouter_key_url(upstream_base), api_key).await?;
    if !(200..300).contains(&status) {
        return Err(Error::Status { status, body: sanitize(&text), retry_after_secs });
    }
    let data = json_data(&text, "key")?;
    let usage_daily = data
        .get("usage_daily")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::Malformed("the key answer carries no usage_daily".into()))?;
    Ok(SpendReading {
        day: utc_day(now),
        usage_daily_micros: credits_to_micros(usage_daily),
        limit_remaining_micros: data.get("limit_remaining").and_then(Value::as_f64).map(credits_to_micros),
        at: now,
    })
}

/// The cost in credits (USD) of one generation, `None` while OpenRouter does not know it
/// yet (a 404, or no `total_cost` in the answer).
pub async fn read_openrouter_generation_cost(
    client: &reqwest::Client,
    upstream_base: &str,
    api_key: &str,
    generation_id: &str,
) -> Result<Option<f64>> {
    let (status, retry_after_secs, text) =
        get(client, &openrouter_generation_url(upstream_base, generation_id), api_key).await?;
    if status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        return Err(Error::Status { status, body: sanitize(&text), retry_after_secs });
    }
    let data = json_data(&text, "generation")?;
    Ok(data.get("total_cost").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_urls() {
        assert_eq!(openrouter_key_url("https://openrouter.ai/api/"), "https://openrouter.ai/api/v1/key");
        assert_eq!(
            openrouter_generation_url("https://openrouter.ai/api", "gen-1&x=y"),
            "https://openrouter.ai/api/v1/generation?id=gen-1%26x%3Dy"
        );
    }
}
