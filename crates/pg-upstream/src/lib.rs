//! Everything that talks to the upstream: the OAuth sign-ins and refreshes (Anthropic and
//! ChatGPT), the profile lookup, the quota and spend readings, and forwarding one request
//! with a pooled credential.
//!
//! Requests poolgate makes on its own behalf (token exchange, refresh, profile, quota probe,
//! spend readings) carry poolgate's own User-Agent. Forwarded requests carry the client's
//! headers.

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Method};
use pg_core::Credentials;
use pg_core::quota::UsageReport;

mod codex;
mod headers;
mod oauth;
mod openrouter;
mod rewrite;
mod target;
mod usage;

pub use codex::{
    CODEX_CALLBACK_PATH, CODEX_CALLBACK_PORT, CodexAuth, CodexEndpoints, CodexGrant, CodexIdentity, CodexUsage,
    codex_identity,
};
pub use openrouter::{
    OPENROUTER_TIMEOUT, openrouter_generation_url, openrouter_key_url, read_openrouter_generation_cost,
    read_openrouter_key,
};
pub use target::{UpstreamAuth, UpstreamTarget, outgoing_body};

const ANTHROPIC_API_BASE: &str = "https://api.anthropic.com";
const ANTHROPIC_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const ANTHROPIC_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const ANTHROPIC_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const ANTHROPIC_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Where the authorize page sends the browser to show `code#state` for pasting.
const MANUAL_REDIRECT_URI: &str = "https://console.anthropic.com/oauth/code/callback";
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const SCOPES: &[&str] = &[
    "org:create_api_key",
    "user:profile",
    "user:inference",
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
];
/// How long an idle pooled upstream connection is kept.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait for one OAuth call (token exchange, refresh, profile), body included.
pub const OAUTH_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for one quota probe, body included.
pub const USAGE_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest wait for the head of a forwarded response on an anthropic account (oauth or API key).
pub const RESPONSE_HEAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest wait for the head of a forwarded response on a codex account: the backend holds
/// the head while the model reasons.
pub const CODEX_RESPONSE_HEAD_TIMEOUT: Duration = Duration::from_secs(300);

/// The response-head timeout of an attempt on `account`.
pub fn response_head_timeout(account: &pg_core::Account) -> Duration {
    match (account.kind, account.provider) {
        (pg_core::AccountKind::Oauth, pg_core::Provider::Codex) => CODEX_RESPONSE_HEAD_TIMEOUT,
        _ => RESPONSE_HEAD_TIMEOUT,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The token endpoint answered `invalid_grant` (bad or expired code, revoked refresh
    /// token): the account needs a new sign-in.
    #[error("the upstream refused the grant: {0}")]
    InvalidGrant(String),
    /// The pasted code is not of the `code#state` shape, or its state is not the one issued.
    #[error("the pasted code is not valid: {0}")]
    BadCode(String),
    #[error("upstream answered {status}: {body}")]
    Status {
        status: u16,
        body: String,
        /// `retry-after` of the answer, in seconds.
        retry_after_secs: Option<i64>,
    },
    #[error("the upstream answer could not be read: {0}")]
    Malformed(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where the upstream lives. `anthropic()` is the real service, `mock()` a pg-mock instance.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// Base of the API, no trailing slash, e.g. `https://api.anthropic.com`.
    pub api_base: String,
    pub authorize_url: String,
    pub token_url: String,
    pub profile_url: String,
    /// `GET` here reads the account's quota without spending any.
    pub usage_url: String,
    /// The code page: where the authorize page sends the browser to show `code#state`.
    pub redirect_uri: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub codex: CodexEndpoints,
}

impl Endpoints {
    pub fn anthropic() -> Self {
        Self {
            api_base: ANTHROPIC_API_BASE.into(),
            authorize_url: ANTHROPIC_AUTHORIZE_URL.into(),
            token_url: ANTHROPIC_TOKEN_URL.into(),
            profile_url: ANTHROPIC_PROFILE_URL.into(),
            usage_url: ANTHROPIC_USAGE_URL.into(),
            redirect_uri: MANUAL_REDIRECT_URI.into(),
            client_id: CLIENT_ID.into(),
            scopes: SCOPES.iter().map(|s| (*s).to_owned()).collect(),
            codex: CodexEndpoints::chatgpt(),
        }
    }

    /// Every endpoint on one pg-mock base URL (no trailing slash), codex ones included.
    pub fn mock(base_url: &str) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            api_base: base.to_owned(),
            authorize_url: format!("{base}/oauth/authorize"),
            token_url: format!("{base}/v1/oauth/token"),
            profile_url: format!("{base}/api/oauth/profile"),
            usage_url: format!("{base}/api/oauth/usage"),
            codex: CodexEndpoints::mock(base),
            ..Self::anthropic()
        }
    }
}

/// The HTTP client every upstream call uses: rustls with the ring provider, no proxy from
/// the environment or the system, no automatic decompression, no redirects.
pub fn http_client(user_agent: &str) -> Result<reqwest::Client> {
    Ok(client_builder().user_agent(user_agent).build()?)
}

/// `http_client` whose connection attempts give up after `connect` rather than the usual
/// bound, for short checks that tell a missing server from a slow one.
pub fn http_client_connecting_within(user_agent: &str, connect: std::time::Duration) -> Result<reqwest::Client> {
    Ok(client_builder().user_agent(user_agent).connect_timeout(connect).build()?)
}

/// The client `Forwarder` uses: like `http_client` but with no User-Agent of its own, so a
/// forwarded request carries only the client's.
pub fn forward_client() -> Result<reqwest::Client> {
    Ok(client_builder().build()?)
}

fn client_builder() -> reqwest::ClientBuilder {
    // ring keeps the build free of cmake and nasm; its lack of post-quantum key exchange is
    // what the deprecation flags. install_default fails only when a provider is already in.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.install_default();
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .http1_only()
        .tcp_nodelay(true)
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
}

/// The redirect URI a loopback sign-in uses: `http://localhost:<port>/callback`.
pub fn loopback_redirect_uri(port: u16) -> String {
    format!("http://localhost:{port}/callback")
}

/// A sign-in in progress: the operator opens `authorize_url`, then pastes the code shown,
/// or a browser on the same machine opens `browser_url` and lands on the loopback listener.
#[derive(Debug, Clone)]
pub struct PendingLogin {
    /// Redirects to the code page.
    pub authorize_url: String,
    /// Same challenge and state, redirecting to `loopback_redirect_uri(loopback_port)`.
    pub browser_url: Option<String>,
    pub loopback_port: Option<u16>,
    pub state: String,
    pub verifier: String,
}

/// Which redirect URI a code was issued under; the exchange must name the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectKind {
    /// `Endpoints::redirect_uri`, the code page.
    CodePage,
    /// `loopback_redirect_uri` of the sign-in's loopback port.
    Loopback,
}

/// What the token endpoint granted. Its `Debug` output shows no token: `Credentials` redacts them.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenGrant {
    pub credentials: Credentials,
    /// Unix seconds at which the refresh token expires, when the answer stated a positive
    /// `refresh_token_expires_in`.
    pub refresh_expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub account_uuid: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub org_uuid: Option<String>,
    pub org_name: Option<String>,
    /// Plan as the profile reports it, e.g. `default_claude_max_20x`.
    pub tier: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OAuth {
    endpoints: Endpoints,
    client: reqwest::Client,
    timeout: Duration,
}

impl OAuth {
    pub fn new(endpoints: Endpoints, client: reqwest::Client) -> Self {
        Self { endpoints, client, timeout: OAUTH_TIMEOUT }
    }

    /// Bounds each OAuth call to `timeout` instead of `OAUTH_TIMEOUT`.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Starts a PKCE (S256) authorization-code sign-in whose code is pasted from the code page.
    pub fn begin(&self) -> PendingLogin {
        self.begin_impl(None)
    }

    /// Starts a sign-in that also offers `browser_url`, redirecting to a listener on
    /// `http://localhost:<port>/callback`, with the same challenge and state.
    pub fn begin_loopback(&self, port: u16) -> PendingLogin {
        self.begin_impl(Some(port))
    }

    /// Exchanges the pasted `code#state` for credentials under the code-page redirect.
    /// `now` is unix seconds.
    pub async fn finish(&self, pending: &PendingLogin, pasted: &str, now: i64) -> Result<TokenGrant> {
        self.finish_impl(pending, pasted, now).await
    }

    /// Exchanges a code whose state was already checked against `pending`, under the
    /// redirect it was issued for. `Loopback` on a sign-in with no loopback port is `BadCode`.
    pub async fn exchange(
        &self,
        pending: &PendingLogin,
        code: &str,
        redirect: RedirectKind,
        now: i64,
    ) -> Result<TokenGrant> {
        self.exchange_impl(pending, code, redirect, now).await
    }

    /// Trades a refresh token for new credentials. The upstream rotates refresh tokens:
    /// the returned one replaces the one passed in, which stops working.
    pub async fn refresh(&self, refresh_token: &str, now: i64) -> Result<TokenGrant> {
        self.refresh_impl(refresh_token, now).await
    }

    pub async fn profile(&self, access_token: &str) -> Result<Profile> {
        self.profile_impl(access_token).await
    }

    /// Reads the account's quota from the usage endpoint without spending any, bounded by
    /// `USAGE_TIMEOUT`. A refusal is `Error::Status` with the upstream's status.
    pub async fn fetch_usage(&self, access_token: &str) -> Result<UsageReport> {
        self.fetch_usage_impl(access_token).await
    }
}

/// The headers of a client request as they go upstream: the client's own credentials,
/// hop-by-hop headers, `accept-encoding`, `host`, `content-length` and the headers a proxy
/// or a CDN in front of poolgate adds (`forwarded`, `via`, `x-real-ip`, `true-client-ip`,
/// `cdn-loop`, `x-forwarded-*`, `cf-*`, `fly-*`, `x-vercel-*`) are dropped, everything else
/// is kept, and `accept-encoding: identity` and `authorization: Bearer <bearer>` are set.
pub fn upstream_request_headers(client: &HeaderMap, bearer: &str) -> HeaderMap {
    headers::upstream_request_headers(client, bearer)
}

/// The headers of a client request as they go to `auth`'s upstream: filtered as for
/// `upstream_request_headers`, a client `chatgpt-account-id` dropped too for a ChatGPT
/// target, then `accept-encoding: identity` and the credential set and nothing else added.
/// `Malformed` when the credential is not a valid header value.
pub fn target_request_headers(client: &HeaderMap, auth: &UpstreamAuth) -> Result<HeaderMap> {
    headers::target_request_headers(client, auth)
        .ok_or_else(|| Error::Malformed("the account credential is not a valid header value".into()))
}

/// The headers of an upstream response as they go back to the client: hop-by-hop headers
/// and `content-length` are dropped, everything else is kept, rate-limit headers included.
pub fn client_response_headers(upstream: &HeaderMap) -> HeaderMap {
    headers::client_response_headers(upstream)
}

#[derive(Debug, Clone)]
pub struct Forwarder {
    client: reqwest::Client,
}

impl Forwarder {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }

    /// Sends one attempt to `target` and returns as soon as the response head is in: the
    /// body is left unread so the caller can stream it. `path_and_query` is what follows
    /// the device prefix, e.g. `/v1/messages?beta=true`, appended to `target.base`.
    /// `headers` are the client's, unfiltered.
    pub async fn send(
        &self,
        method: Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
        target: &UpstreamTarget,
    ) -> Result<reqwest::Response> {
        let url = target_url(&target.base, path_and_query)?;
        let headers = target_request_headers(headers, &target.auth)?;
        let res = self.client.request(method, url).headers(headers).body(body).send().await?;
        Ok(res)
    }
}

/// `base` followed by `path_and_query`, refused unless it stays on the base's origin and
/// under its path, in normal form.
fn target_url(base_text: &str, path_and_query: &str) -> Result<url::Url> {
    if !path_and_query.starts_with('/') {
        return Err(Error::Malformed("the upstream path must start with /".into()));
    }
    let base = url::Url::parse(base_text)
        .map_err(|e| Error::Malformed(format!("the upstream base {base_text} does not parse: {e}")))?;
    let url = url::Url::parse(&format!("{}{}", base_text.trim_end_matches('/'), path_and_query))
        .map_err(|e| Error::Malformed(format!("the upstream path does not parse: {e}")))?;
    if url.origin() != base.origin() {
        return Err(Error::Malformed("the upstream path leaves the base origin".into()));
    }
    // The upstream must see the path the caller classified: anything URL parsing would
    // rewrite (dot segments, encoded dots, characters it escapes) is refused.
    let base_path = base.path().trim_end_matches('/');
    let sent = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    if sent.strip_prefix(base_path) != Some(path_and_query) {
        return Err(Error::Malformed("the upstream path is not in normal form".into()));
    }
    Ok(url)
}
