//! The ChatGPT (Codex) subscription: PKCE sign-in, refresh, the identity carried by the
//! id_token, and the zero-spend usage reading.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pg_core::Credentials;
use pg_core::quota::{UsageReport, codex_usage_report};
use serde_json::{Value, json};

use crate::oauth::{
    DEFAULT_EXPIRES_IN, MAX_REFRESH_AHEAD_SECS, challenge_for, random_b64, retry_after, sanitize, str_field,
};
use crate::{Error, OAUTH_TIMEOUT, PendingLogin, Result, TokenGrant, USAGE_TIMEOUT};

const CODEX_API_BASE: &str = "https://chatgpt.com";
const CODEX_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_SCOPES: &str = "openid profile email offline_access";
/// The only redirect registered for the client: `http://localhost:1455/auth/callback`.
pub const CODEX_CALLBACK_PORT: u16 = 1455;
pub const CODEX_CALLBACK_PATH: &str = "/auth/callback";
/// The id_token claim set that carries the ChatGPT account.
const AUTH_CLAIM: &str = "https://api.openai.com/auth";
/// Token-endpoint error codes that mean the grant is dead and the account needs a new sign-in.
const DEAD_GRANT_CODES: [&str; 4] =
    ["invalid_grant", "refresh_token_expired", "refresh_token_reused", "refresh_token_invalidated"];
/// Longest ChatGPT account id accepted from an id_token.
const MAX_ACCOUNT_ID_LEN: usize = 128;

/// Where the ChatGPT backend and its sign-in live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexEndpoints {
    /// Base of the backend, no trailing slash: forwarded codex paths are appended to it.
    pub api_base: String,
    pub authorize_url: String,
    pub token_url: String,
    /// `GET` here reads the account's windows without spending any.
    pub usage_url: String,
    pub client_id: String,
    /// Space-separated.
    pub scopes: String,
    pub callback_port: u16,
    pub callback_path: String,
}

impl CodexEndpoints {
    pub fn chatgpt() -> Self {
        Self {
            api_base: CODEX_API_BASE.into(),
            authorize_url: CODEX_AUTHORIZE_URL.into(),
            token_url: CODEX_TOKEN_URL.into(),
            usage_url: CODEX_USAGE_URL.into(),
            client_id: CODEX_CLIENT_ID.into(),
            scopes: CODEX_SCOPES.into(),
            callback_port: CODEX_CALLBACK_PORT,
            callback_path: CODEX_CALLBACK_PATH.into(),
        }
    }

    /// Every endpoint on one pg-mock base URL (no trailing slash): the backend at the base,
    /// the sign-in under `/codex/oauth/`. Tests set `callback_port` to a free port.
    pub fn mock(base_url: &str) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            api_base: base.to_owned(),
            authorize_url: format!("{base}/codex/oauth/authorize"),
            token_url: format!("{base}/codex/oauth/token"),
            usage_url: format!("{base}/backend-api/wham/usage"),
            ..Self::chatgpt()
        }
    }

    /// `http://localhost:<callback_port><callback_path>`.
    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}{}", self.callback_port, self.callback_path)
    }
}

/// What the id_token says about the signed-in account. Its claims only label the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexIdentity {
    pub chatgpt_account_id: String,
    pub email: Option<String>,
    pub plan_type: Option<String>,
}

/// A usage reading of a codex account.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexUsage {
    /// The shared windows in `five_hour` and `seven_day`; the additional limits in
    /// `scoped_weekly` under `codex:<slug>`.
    pub report: UsageReport,
    pub plan_type: Option<String>,
}

/// The ChatGPT sign-in, refresh and usage calls. `client` must be `http_client(..)`:
/// poolgate's own User-Agent, and no redirect followed with a token.
#[derive(Debug, Clone)]
pub struct CodexAuth {
    endpoints: CodexEndpoints,
    client: reqwest::Client,
    timeout: Duration,
}

impl CodexAuth {
    pub fn new(endpoints: CodexEndpoints, client: reqwest::Client) -> Self {
        Self { endpoints, client, timeout: OAUTH_TIMEOUT }
    }

    /// Bounds each call to `timeout` instead of `OAUTH_TIMEOUT`.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn endpoints(&self) -> &CodexEndpoints {
        &self.endpoints
    }

    /// Starts a PKCE (S256) sign-in whose redirect is `endpoints.redirect_uri()`. The
    /// authorize URL is in `authorize_url` and `browser_url`; `loopback_port` is
    /// `callback_port`.
    pub fn begin(&self) -> PendingLogin {
        let verifier = random_b64(32);
        let state = random_b64(32);
        let challenge = challenge_for(&verifier);
        let ep = &self.endpoints;
        let authorize_url = match url::Url::parse(&ep.authorize_url) {
            Ok(mut u) => {
                u.query_pairs_mut()
                    .append_pair("response_type", "code")
                    .append_pair("client_id", &ep.client_id)
                    .append_pair("redirect_uri", &ep.redirect_uri())
                    .append_pair("scope", &ep.scopes)
                    .append_pair("code_challenge", &challenge)
                    .append_pair("code_challenge_method", "S256")
                    .append_pair("state", &state)
                    .append_pair("id_token_add_organizations", "true");
                u.to_string()
            }
            Err(e) => {
                tracing::error!(authorize_url = %ep.authorize_url, error = %e, "the configured codex authorize URL does not parse");
                String::new()
            }
        };
        PendingLogin {
            browser_url: Some(authorize_url.clone()),
            authorize_url,
            loopback_port: Some(ep.callback_port),
            state,
            verifier,
        }
    }

    /// Exchanges a code whose state was already checked against `pending`, under
    /// `endpoints.redirect_uri()`. The grant's credentials keep the id_token out;
    /// `codex_identity` reads it from `CodexGrant`. A dead code is `InvalidGrant`.
    pub async fn exchange(&self, pending: &PendingLogin, code: &str, now: i64) -> Result<CodexGrant> {
        let body = json!({
            "grant_type": "authorization_code",
            "code": code,
            "client_id": self.endpoints.client_id,
            "redirect_uri": self.endpoints.redirect_uri(),
            "code_verifier": pending.verifier,
        });
        self.token_call(&body, None, now).await
    }

    /// Trades a refresh token for new credentials; an answer without a refresh token keeps
    /// the one passed in. A dead refresh token is `InvalidGrant`.
    pub async fn refresh(&self, refresh_token: &str, now: i64) -> Result<CodexGrant> {
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": self.endpoints.client_id,
        });
        self.token_call(&body, Some(refresh_token), now).await
    }

    async fn token_call(&self, body: &Value, previous_refresh: Option<&str>, now: i64) -> Result<CodexGrant> {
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
                .map_err(|e| Error::Malformed(format!("codex token response is not JSON: {e}")))?;
            return codex_grant(&data, previous_refresh, now);
        }
        let code = status.as_u16();
        if let Some(reason) = dead_grant_reason(code, &text) {
            return Err(Error::InvalidGrant(reason));
        }
        Err(Error::Status { status: code, body: sanitize(&text), retry_after_secs })
    }

    /// Reads the account's windows from `usage_url`, bounded by `USAGE_TIMEOUT`. A refusal
    /// is `Error::Status` with the upstream's status; the caller refreshes on a 401.
    pub async fn fetch_usage(&self, access_token: &str, chatgpt_account_id: &str) -> Result<CodexUsage> {
        let res = self
            .client
            .get(&self.endpoints.usage_url)
            .bearer_auth(access_token)
            .header("chatgpt-account-id", chatgpt_account_id)
            .header(http::header::ACCEPT, "application/json")
            .timeout(USAGE_TIMEOUT.min(self.timeout))
            .send()
            .await?;
        let status = res.status();
        let retry_after_secs = retry_after(res.headers());
        let text = res.text().await?;
        if !status.is_success() {
            return Err(Error::Status { status: status.as_u16(), body: sanitize(&text), retry_after_secs });
        }
        let data: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Malformed(format!("codex usage answer is not JSON: {e}")))?;
        if !data.is_object() {
            return Err(Error::Malformed("codex usage answer is not a JSON object".into()));
        }
        let (report, plan_type) = codex_usage_report(&data);
        Ok(CodexUsage { report, plan_type })
    }
}

/// `code: description` of a token-endpoint refusal that kills the grant: a 400 or 401 whose
/// `error` (a string) or `error.code` is one of `DEAD_GRANT_CODES`.
fn dead_grant_reason(status: u16, text: &str) -> Option<String> {
    if !matches!(status, 400 | 401) {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    let (code, desc) = match v.get("error")? {
        Value::String(code) => (code.as_str(), v.get("error_description").and_then(Value::as_str)),
        Value::Object(e) => (e.get("code").and_then(Value::as_str)?, e.get("message").and_then(Value::as_str)),
        _ => return None,
    };
    if !DEAD_GRANT_CODES.contains(&code) {
        return None;
    }
    Some(match desc {
        Some(d) if !d.is_empty() => sanitize(&format!("{code}: {d}")),
        _ => code.to_owned(),
    })
}

/// Reads a codex token-endpoint success body. The access token's lifetime comes from
/// `expires_in`, else from its own JWT `exp`, else one hour. The refresh token's expiry is
/// known only from `refresh_token_expires_in`.
fn codex_grant(data: &Value, previous_refresh: Option<&str>, now: i64) -> Result<CodexGrant> {
    let access_token = str_field(data, "access_token")
        .ok_or_else(|| Error::Malformed("codex token response carries no access_token".into()))?
        .to_owned();
    let refresh_token = match (str_field(data, "refresh_token"), previous_refresh) {
        (Some(r), _) => r.to_owned(),
        (None, Some(prev)) => prev.to_owned(),
        (None, None) => return Err(Error::Malformed("codex token response carries no refresh_token".into())),
    };
    let expires_in = data.get("expires_in").and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0);
    let expires_at = match expires_in {
        Some(n) => now.saturating_add(n as i64),
        None => jwt_exp(&access_token).unwrap_or_else(|| now.saturating_add(DEFAULT_EXPIRES_IN)),
    };
    let scopes = data
        .get("scope")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    let refresh_expires_at = data
        .get("refresh_token_expires_in")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 1.0 && *n <= MAX_REFRESH_AHEAD_SECS as f64)
        .map(|n| now.saturating_add(n as i64));
    Ok(CodexGrant {
        grant: TokenGrant {
            credentials: Credentials { access_token, refresh_token, expires_at, scopes },
            refresh_expires_at,
        },
        id_token: str_field(data, "id_token").map(str::to_owned),
    })
}

/// The claims of a JWT, decoded and not verified. `Malformed` unless the token has three
/// parts and its payload is a base64url JSON object.
fn jwt_claims(token: &str) -> Result<serde_json::Map<String, Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    let [_, payload, _] = parts.as_slice() else {
        return Err(Error::Malformed("the token is not a JWT (three dot-separated parts)".into()));
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|_| Error::Malformed("the JWT payload is not base64url".into()))?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(claims)) => Ok(claims),
        _ => Err(Error::Malformed("the JWT payload is not a JSON object".into())),
    }
}

/// The `exp` claim of a JWT access token, unix seconds.
fn jwt_exp(token: &str) -> Option<i64> {
    let exp = jwt_claims(token).ok()?.get("exp")?.as_f64()?;
    (exp.is_finite() && exp > 0.0 && exp < i64::MAX as f64).then_some(exp as i64)
}

/// What the codex token endpoint granted: the tokens and, when the answer has one, the
/// id_token. Its `Debug` output shows no token.
#[derive(Clone, PartialEq)]
pub struct CodexGrant {
    pub grant: TokenGrant,
    pub id_token: Option<String>,
}

impl std::fmt::Debug for CodexGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexGrant")
            .field("grant", &self.grant)
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The identity claims of an id_token (payload decoded, signature not verified): `email`,
/// and `chatgpt_account_id` and `chatgpt_plan_type` of the `https://api.openai.com/auth`
/// claim. `Malformed` when the token does not decode or names no usable account id.
pub fn codex_identity(id_token: &str) -> Result<CodexIdentity> {
    let claims = jwt_claims(id_token)?;
    let auth = claims.get(AUTH_CLAIM);
    let text =
        |v: Option<&Value>| v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let chatgpt_account_id = text(auth.and_then(|a| a.get("chatgpt_account_id")))
        .filter(|id| id.len() <= MAX_ACCOUNT_ID_LEN && id.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| Error::Malformed("the id_token names no usable ChatGPT account id".into()))?;
    Ok(CodexIdentity {
        chatgpt_account_id,
        email: text(claims.get("email")),
        plan_type: text(auth.and_then(|a| a.get("chatgpt_plan_type"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_authorize_url_names_the_fixed_redirect_and_nothing_to_pass_as_the_cli() {
        let auth = CodexAuth::new(CodexEndpoints::chatgpt(), crate::http_client("poolgate-test").unwrap());
        let p = auth.begin();
        assert_eq!(p.browser_url.as_deref(), Some(p.authorize_url.as_str()));
        assert_eq!(p.loopback_port, Some(1455));
        let u = url::Url::parse(&p.authorize_url).unwrap();
        assert_eq!(u.origin().ascii_serialization(), "https://auth.openai.com");
        let q: std::collections::BTreeMap<String, String> = u.query_pairs().into_owned().collect();
        assert_eq!(q["redirect_uri"], "http://localhost:1455/auth/callback");
        assert_eq!(q["client_id"], CODEX_CLIENT_ID);
        assert_eq!(q["scope"], "openid profile email offline_access");
        assert_eq!(q["state"], p.state);
        assert_eq!(q["code_challenge"], challenge_for(&p.verifier));
        assert_eq!(q["id_token_add_organizations"], "true");
        assert!(!q.contains_key("originator") && !q.contains_key("codex_cli_simplified_flow"));
        assert_eq!(p.state.len(), 43);
        assert_eq!(p.verifier.len(), 43);
    }

    fn jwt(claims: &Value) -> String {
        format!("{}.{}.", URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#), URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    #[test]
    fn identity_from_the_id_token() {
        let id = codex_identity(&jwt(&json!({
            "email": "me@example.test",
            AUTH_CLAIM: {"chatgpt_account_id": "acct-123", "chatgpt_plan_type": "pro"}
        })))
        .unwrap();
        assert_eq!(
            id,
            CodexIdentity {
                chatgpt_account_id: "acct-123".into(),
                email: Some("me@example.test".into()),
                plan_type: Some("pro".into())
            }
        );
        let padded =
            format!("x.{}==.sig", URL_SAFE_NO_PAD.encode(json!({AUTH_CLAIM: {"chatgpt_account_id": "a"}}).to_string()));
        assert_eq!(codex_identity(&padded).unwrap().chatgpt_account_id, "a");
    }

    #[test]
    fn a_malformed_id_token_is_an_error_not_a_panic() {
        let b64 = |s: &[u8]| URL_SAFE_NO_PAD.encode(s);
        for bad in [
            String::new(),
            "a.b".into(),
            "a.b.c.d".into(),
            "a.!!!.c".into(),
            format!("a.{}.c", b64(b"not json")),
            format!("a.{}.c", b64(&[0xff, 0xfe])),
            format!("a.{}.c", b64(b"[1]")),
            jwt(&json!({"email": "x"})),
            jwt(&json!({AUTH_CLAIM: {"chatgpt_account_id": 5}})),
            jwt(&json!({AUTH_CLAIM: {"chatgpt_account_id": "has space"}})),
            jwt(&json!({AUTH_CLAIM: "x"})),
        ] {
            assert!(matches!(codex_identity(&bad), Err(Error::Malformed(_))), "{bad}");
        }
    }

    #[test]
    fn grant_lifetimes() {
        let now = 1_000;
        let g = codex_grant(
            &json!({"access_token": "a", "refresh_token": "r", "expires_in": 60, "id_token": "i"}),
            None,
            now,
        )
        .unwrap();
        assert_eq!((g.grant.credentials.expires_at, g.id_token.as_deref()), (1_060, Some("i")));
        assert_eq!(g.grant.refresh_expires_at, None);
        let with_exp = jwt(&json!({"exp": 5_000}));
        let g = codex_grant(&json!({"access_token": with_exp, "refresh_token": "r"}), None, now).unwrap();
        assert_eq!(g.grant.credentials.expires_at, 5_000);
        let g = codex_grant(&json!({"access_token": "opaque"}), Some("old"), now).unwrap();
        assert_eq!((g.grant.credentials.expires_at, g.grant.credentials.refresh_token.as_str()), (now + 3600, "old"));
        let g = codex_grant(
            &json!({"access_token": "a", "refresh_token": "r", "refresh_token_expires_in": 100, "refresh_token_expires_at": 2}),
            None,
            now,
        )
        .unwrap();
        assert_eq!(g.grant.refresh_expires_at, Some(1_100));
        let g = codex_grant(
            &json!({"access_token": "a", "refresh_token": "r", "refresh_token_expires_at": now + 50}),
            None,
            now,
        )
        .unwrap();
        assert_eq!(g.grant.refresh_expires_at, None, "only refresh_token_expires_in states a lifetime");
        assert!(matches!(codex_grant(&json!({"refresh_token": "r"}), None, now), Err(Error::Malformed(_))));
        assert!(matches!(codex_grant(&json!({"access_token": "a"}), None, now), Err(Error::Malformed(_))));
        assert!(!format!("{g:?}").contains("\"r\""));
    }

    #[test]
    fn dead_grants() {
        for code in DEAD_GRANT_CODES {
            for status in [400, 401] {
                assert!(dead_grant_reason(status, &json!({"error": code}).to_string()).is_some(), "{code} {status}");
                assert!(
                    dead_grant_reason(status, &json!({"error": {"code": code, "message": "m"}}).to_string()).is_some()
                );
            }
            assert_eq!(dead_grant_reason(403, &json!({"error": code}).to_string()), None);
            assert_eq!(dead_grant_reason(500, &json!({"error": code}).to_string()), None);
        }
        assert_eq!(
            dead_grant_reason(400, r#"{"error":"invalid_grant","error_description":"gone"}"#).as_deref(),
            Some("invalid_grant: gone")
        );
        assert_eq!(dead_grant_reason(400, r#"{"error":"invalid_request"}"#), None);
        assert_eq!(dead_grant_reason(400, r#"{"error":{"type":"invalid_grant"}}"#), None);
        assert_eq!(dead_grant_reason(400, "<html>invalid_grant</html>"), None);
    }

    #[test]
    fn mock_endpoints_share_one_base() {
        let mut ep = CodexEndpoints::mock("http://127.0.0.1:9/");
        assert_eq!(ep.api_base, "http://127.0.0.1:9");
        assert_eq!(ep.usage_url, "http://127.0.0.1:9/backend-api/wham/usage");
        ep.callback_port = 40_000;
        assert_eq!(ep.redirect_uri(), "http://localhost:40000/auth/callback");
    }
}
