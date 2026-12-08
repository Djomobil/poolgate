//! PKCE sign-in, token refresh and profile lookup.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pg_core::Credentials;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{Error, OAuth, PendingLogin, Profile, RedirectKind, Result, TokenGrant, loopback_redirect_uri};

/// Lifetime assumed for an access token whose response states none: the next refresh
/// then simply comes early.
pub(crate) const DEFAULT_EXPIRES_IN: i64 = 3600;
/// Longest upstream error text carried in an `Error`.
const MAX_ERROR_BODY: usize = 500;
/// A run of token characters at least this long is treated as a secret and left out.
const TOKEN_RUN: usize = 24;
/// A stated refresh-token expiry further ahead than any refresh token lives is not one.
pub(crate) const MAX_REFRESH_AHEAD_SECS: i64 = 10 * 365 * 86_400;
/// A stated refresh-token expiry this long past is not one either.
const MAX_REFRESH_PAST_SECS: i64 = 86_400;

pub(crate) fn random_b64(len: usize) -> String {
    let mut buf = vec![0u8; len];
    rand::fill(&mut buf[..]);
    URL_SAFE_NO_PAD.encode(&buf)
}

pub(crate) fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Upstream text made safe to carry in an error: token-looking runs replaced, length bounded.
pub(crate) fn sanitize(text: &str) -> String {
    let is_token_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '/' | '=');
    let mut out = String::with_capacity(text.len().min(MAX_ERROR_BODY + 16));
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().count() >= TOKEN_RUN {
            out.push_str("<redacted>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if is_token_char(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(if c.is_control() { ' ' } else { c });
        }
    }
    flush(&mut run, &mut out);
    if out.chars().count() > MAX_ERROR_BODY {
        out = out.chars().take(MAX_ERROR_BODY).collect();
        out.push('…');
    }
    out
}

/// `code: description` of an OAuth error body, in the flat (`error` string) or nested
/// (`error` object) shape, or `None` when the body is not one.
fn oauth_error_summary(text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    let (code, desc) = match v.get("error")? {
        Value::String(code) => (code.clone(), v.get("error_description").and_then(Value::as_str).map(str::to_owned)),
        Value::Object(e) => (
            e.get("type").and_then(Value::as_str)?.to_owned(),
            e.get("error_description").or_else(|| e.get("message")).and_then(Value::as_str).map(str::to_owned),
        ),
        _ => return None,
    };
    Some(match desc {
        Some(d) if !d.is_empty() => sanitize(&format!("{code}: {d}")),
        _ => sanitize(&code),
    })
}

/// The OAuth error code of an error body (flat `error` string or nested `error.type`).
fn oauth_error_code(text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    match v.get("error")? {
        Value::String(code) => Some(code.clone()),
        Value::Object(e) => e.get("type").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    }
}

/// `retry-after` in seconds, when it is a plain number.
pub(crate) fn retry_after(headers: &http::HeaderMap) -> Option<i64> {
    headers.get(http::header::RETRY_AFTER)?.to_str().ok()?.trim().parse::<i64>().ok().filter(|s| *s >= 0)
}

pub(crate) fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Reads a token-endpoint success body. `previous_refresh` is kept when the answer carries no
/// new refresh token; without one, a missing refresh token is an error.
fn grant_from(data: &Value, previous_refresh: Option<&str>, now: i64) -> Result<TokenGrant> {
    let credentials = credentials_from(data, previous_refresh, now)?;
    Ok(TokenGrant { credentials, refresh_expires_at: stated_refresh_expiry(data, now) })
}

/// The refresh-token expiry a token response states, unix seconds: from
/// `refresh_token_expires_in` (seconds from now) or `refresh_token_expires_at` (epoch
/// seconds or milliseconds, or an RFC 3339 date). A date more than a day past or more than
/// ten years ahead is not one; with both fields stated, the sooner one counts.
fn stated_refresh_expiry(data: &Value, now: i64) -> Option<i64> {
    let in_secs = data
        .get("refresh_token_expires_in")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 1.0 && *n <= MAX_REFRESH_AHEAD_SECS as f64)
        .map(|n| now.saturating_add(n as i64));
    let at = data.get("refresh_token_expires_at").and_then(crate::usage::reset_secs);
    [in_secs, at]
        .into_iter()
        .flatten()
        .filter(|&t| t > now.saturating_sub(MAX_REFRESH_PAST_SECS) && t <= now.saturating_add(MAX_REFRESH_AHEAD_SECS))
        .min()
}

fn credentials_from(data: &Value, previous_refresh: Option<&str>, now: i64) -> Result<Credentials> {
    let access_token = str_field(data, "access_token")
        .ok_or_else(|| Error::Malformed("token response carries no access_token".into()))?
        .to_owned();
    let refresh_token = match (str_field(data, "refresh_token"), previous_refresh) {
        (Some(r), _) => r.to_owned(),
        (None, Some(prev)) => prev.to_owned(),
        (None, None) => return Err(Error::Malformed("token response carries no refresh_token".into())),
    };
    let expires_in = data
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as i64)
        .unwrap_or(DEFAULT_EXPIRES_IN);
    let scopes = data
        .get("scope")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    Ok(Credentials { access_token, refresh_token, expires_at: now.saturating_add(expires_in), scopes })
}

impl OAuth {
    /// The authorize URL for one redirect URI; every other parameter is shared by both URLs
    /// of a sign-in.
    fn authorize_url(&self, redirect_uri: &str, challenge: &str, state: &str) -> String {
        let ep = &self.endpoints;
        let scope = ep.scopes.join(" ");
        match url::Url::parse(&ep.authorize_url) {
            Ok(mut u) => {
                u.query_pairs_mut()
                    .append_pair("code", "true")
                    .append_pair("client_id", &ep.client_id)
                    .append_pair("response_type", "code")
                    .append_pair("redirect_uri", redirect_uri)
                    .append_pair("scope", &scope)
                    .append_pair("code_challenge", challenge)
                    .append_pair("code_challenge_method", "S256")
                    .append_pair("state", state);
                u.to_string()
            }
            Err(e) => {
                tracing::error!(authorize_url = %ep.authorize_url, error = %e, "the configured authorize URL does not parse");
                String::new()
            }
        }
    }

    pub(crate) fn begin_impl(&self, loopback_port: Option<u16>) -> PendingLogin {
        let verifier = random_b64(32);
        let state = random_b64(32);
        let challenge = challenge_for(&verifier);
        let authorize_url = self.authorize_url(&self.endpoints.redirect_uri, &challenge, &state);
        let browser_url =
            loopback_port.map(|port| self.authorize_url(&loopback_redirect_uri(port), &challenge, &state));
        PendingLogin { authorize_url, browser_url, loopback_port, state, verifier }
    }

    pub(crate) async fn finish_impl(&self, pending: &PendingLogin, pasted: &str, now: i64) -> Result<TokenGrant> {
        let trimmed = pasted.trim();
        let (code, state) = trimmed.split_once('#').map(|(c, s)| (c.trim(), s.trim())).ok_or_else(|| {
            Error::BadCode("expected code#state: paste everything the page shows, the part after # included".into())
        })?;
        if code.is_empty() || state.is_empty() {
            return Err(Error::BadCode("the code or the state part is empty".into()));
        }
        if state != pending.state {
            return Err(Error::BadCode(
                "the state does not match this sign-in: start a new one and paste its code".into(),
            ));
        }
        self.exchange_impl(pending, code, RedirectKind::CodePage, now).await
    }

    pub(crate) async fn exchange_impl(
        &self,
        pending: &PendingLogin,
        code: &str,
        redirect: RedirectKind,
        now: i64,
    ) -> Result<TokenGrant> {
        let ep = &self.endpoints;
        let redirect_uri = match redirect {
            RedirectKind::CodePage => ep.redirect_uri.clone(),
            RedirectKind::Loopback => match pending.loopback_port {
                Some(port) => loopback_redirect_uri(port),
                None => return Err(Error::BadCode("this sign-in has no loopback callback".into())),
            },
        };
        let body = json!({
            "grant_type": "authorization_code",
            "code": code,
            "state": pending.state,
            "client_id": ep.client_id,
            "redirect_uri": redirect_uri,
            "code_verifier": pending.verifier,
        });
        self.token_call(&body, None, now).await
    }

    pub(crate) async fn refresh_impl(&self, refresh_token: &str, now: i64) -> Result<TokenGrant> {
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": self.endpoints.client_id,
        });
        self.token_call(&body, Some(refresh_token), now).await
    }

    async fn token_call(&self, body: &Value, previous_refresh: Option<&str>, now: i64) -> Result<TokenGrant> {
        let res = self
            .client
            .post(&self.endpoints.token_url)
            .header(http::header::ACCEPT, "application/json")
            .timeout(self.timeout)
            .json(body)
            .send()
            .await?;
        let status = res.status();
        let retry_after_secs = retry_after(res.headers());
        let text = res.text().await?;
        if status.is_success() {
            let data: Value = serde_json::from_str(&text)
                .map_err(|e| Error::Malformed(format!("token response is not JSON: {e}")))?;
            return grant_from(&data, previous_refresh, now);
        }
        let code = status.as_u16();
        // Only the token endpoint's own refusal kills the grant: a 4xx page from something
        // in between (proxy, CDN, firewall) leaves the account signed in.
        if matches!(code, 400 | 401 | 403) && oauth_error_code(&text).as_deref() == Some("invalid_grant") {
            let reason = oauth_error_summary(&text).unwrap_or_else(|| format!("status {code}"));
            return Err(Error::InvalidGrant(reason));
        }
        Err(Error::Status { status: code, body: sanitize(&text), retry_after_secs })
    }

    pub(crate) async fn profile_impl(&self, access_token: &str) -> Result<Profile> {
        let res = self
            .client
            .get(&self.endpoints.profile_url)
            .bearer_auth(access_token)
            .header(http::header::ACCEPT, "application/json")
            .timeout(self.timeout)
            .send()
            .await?;
        let status = res.status();
        let text = res.text().await?;
        if !status.is_success() {
            return Err(Error::Status { status: status.as_u16(), body: sanitize(&text), retry_after_secs: None });
        }
        let data: Value =
            serde_json::from_str(&text).map_err(|e| Error::Malformed(format!("profile is not JSON: {e}")))?;
        let account = data.get("account");
        let org = data.get("organization");
        let field = |obj: Option<&Value>, key: &str| obj.and_then(|o| str_field(o, key)).map(str::to_owned);
        let account_uuid =
            field(account, "uuid").ok_or_else(|| Error::Malformed("profile carries no account uuid".into()))?;
        Ok(Profile {
            account_uuid,
            email: field(account, "email"),
            display_name: field(account, "display_name"),
            org_uuid: field(org, "uuid"),
            org_name: field(org, "name"),
            tier: field(org, "rate_limit_tier"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_hides_tokens_and_bounds_length() {
        let s = sanitize(r#"{"error":"x","access_token":"sk-ant-oat01-AAAAAAAAAAAAAAAAAAAAAAAAAAAA"}"#);
        assert!(!s.contains("AAAAAAAA"), "{s}");
        assert!(s.contains("<redacted>"));
        assert_eq!(sanitize(&"a b ".repeat(400)).chars().count(), MAX_ERROR_BODY + 1);
    }

    #[test]
    fn oauth_error_shapes() {
        assert_eq!(
            oauth_error_summary(r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#).as_deref(),
            Some("invalid_grant: Refresh token expired")
        );
        assert_eq!(
            oauth_error_summary(r#"{"type":"error","error":{"type":"invalid_grant","message":"nope"}}"#).as_deref(),
            Some("invalid_grant: nope")
        );
        assert_eq!(oauth_error_summary("<html>"), None);
    }

    #[test]
    fn credentials_defaults() {
        let c = credentials_from(&json!({"access_token":"a","expires_in":60}), Some("old"), 100).unwrap();
        assert_eq!((c.refresh_token.as_str(), c.expires_at), ("old", 160));
        assert!(credentials_from(&json!({"access_token":"a"}), None, 0).is_err());
        let c = credentials_from(&json!({"access_token":"a","refresh_token":"r"}), None, 0).unwrap();
        assert_eq!(c.expires_at, DEFAULT_EXPIRES_IN);
    }

    #[test]
    fn refresh_token_lifetime_only_when_stated_and_positive() {
        let base = json!({"access_token":"a","refresh_token":"r"});
        assert_eq!(grant_from(&base, None, 100).unwrap().refresh_expires_at, None);
        for (stated, want) in [(json!(3600), Some(3700)), (json!(0), None), (json!(-5), None), (json!("3600"), None)] {
            let mut v = base.clone();
            v["refresh_token_expires_in"] = stated;
            assert_eq!(grant_from(&v, None, 100).unwrap().refresh_expires_at, want, "{v}");
        }
    }

    #[test]
    fn a_stated_refresh_expiry_must_be_plausible() {
        let now = 1_800_000_000;
        let with = |pairs: Value| {
            let mut v = json!({"access_token":"a","refresh_token":"r"});
            for (k, x) in pairs.as_object().unwrap() {
                v[k] = x.clone();
            }
            grant_from(&v, None, now).unwrap().refresh_expires_at
        };
        // Further than ten years ahead is no date.
        assert_eq!(with(json!({"refresh_token_expires_in": 1e15})), None);
        assert_eq!(
            with(json!({"refresh_token_expires_in": MAX_REFRESH_AHEAD_SECS})),
            Some(now + MAX_REFRESH_AHEAD_SECS)
        );
        // `refresh_token_expires_at` in epoch seconds, milliseconds or RFC 3339.
        assert_eq!(with(json!({"refresh_token_expires_at": now + 600})), Some(now + 600));
        assert_eq!(with(json!({"refresh_token_expires_at": (now + 600) * 1000})), Some(now + 600));
        assert_eq!(with(json!({"refresh_token_expires_at": "2027-01-15T08:10:00Z"})), Some(now + 600));
        // Long past, or both fields: the sooner plausible one.
        assert_eq!(with(json!({"refresh_token_expires_at": now - 2 * 86_400})), None);
        assert_eq!(
            with(json!({"refresh_token_expires_in": 3600, "refresh_token_expires_at": now + 600})),
            Some(now + 600)
        );
        assert_eq!(
            with(json!({"refresh_token_expires_in": 3600, "refresh_token_expires_at": now + 7200})),
            Some(now + 3600)
        );
    }
}
