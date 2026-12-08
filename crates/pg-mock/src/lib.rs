//! A stand-in for the upstream, for tests and for running poolgate without touching a
//! real account. It serves, on one address:
//!
//! - `GET  /oauth/authorize`: a page listing the mock accounts. Choosing one shows the
//!   `code#state` to paste back when `redirect_uri` is the code page, or answers `302` to
//!   a loopback `redirect_uri` (`http://localhost:<port>/callback`) with `code` and `state`.
//!   `MockControl::set_authorize`, or an `account` query parameter, answers at once with
//!   no page, so a plain HTTP client can follow the sign-in.
//! - `POST /v1/oauth/token`: `authorization_code` and `refresh_token` grants, with
//!   refresh-token rotation. A code issued through the authorize page is only exchanged
//!   under the `redirect_uri` it was issued for.
//! - `GET  /api/oauth/profile`
//! - `GET  /api/oauth/usage`: the account's buckets in the shape of the real payload,
//!   read without spending any.
//! - `POST /v1/messages` (streamed and not) and `POST /v1/messages/count_tokens`, with
//!   `anthropic-ratelimit-unified-*` headers computed from the account's state.
//! - `/__mock/*`: the control endpoints behind `MockControl`, as JSON over HTTP, among
//!   them `POST /__mock/usage/fault` (`{"status": 403, "count": 1}`), which makes the next
//!   usage calls fail the way the real service refuses a caller.
//!
//! The ChatGPT (Codex) side, with its own accounts and tokens (`add_codex_account`):
//!
//! - `GET|POST /codex/oauth/authorize`: an account chooser that answers `302` to the one
//!   registered redirect, `http://localhost:<port>/auth/callback` (1455 unless
//!   `set_codex_callback_port`), with `code` and `state`; any other `redirect_uri`, client
//!   or challenge method is refused with 400. `set_authorize` and `?account=` answer at once.
//! - `POST /codex/oauth/token`: JSON `authorization_code` (PKCE and the redirect checked)
//!   and `refresh_token` (rotating; a reused or unknown one is 400 `invalid_grant`). It
//!   answers an unsigned id_token naming the email, `chatgpt_account_id` and
//!   `chatgpt_plan_type`.
//! - `POST /backend-api/codex/responses` (SSE lifecycle then `response.completed`, or JSON
//!   when `stream` is not true), `POST /backend-api/codex/responses/compact`,
//!   `GET /backend-api/codex/models`, and `GET /backend-api/wham/usage`. Each checks the
//!   bearer and `chatgpt-account-id`, and answers `x-codex-*` headers on inference.
//!
//! The OpenRouter-like paid backend, keyed by API key (`add_openrouter_key`), under
//! `/openrouter/api`: `POST /v1/messages` (`usage.cost` in JSON, and in `message_delta`
//! when the key says so), `GET /v1/generation?id=` (`data.total_cost`, 404 for the first
//! `set_generation_lag` lookups) and `GET /v1/key`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

mod codex;
mod openrouter;
mod routes;
mod state;
mod usage;

use state::MockState;

/// A mock account as created through `MockControl::add_account`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockAccount {
    /// Short handle used by the control API, e.g. `alpha`.
    pub name: String,
    pub email: String,
    pub account_uuid: String,
    pub org_uuid: String,
    pub tier: String,
    /// Utilization of the 5-hour bucket, 0.0 to 1.0. At 1.0 and above every request gets a quota 429.
    pub utilization_5h: f64,
    pub utilization_7d: f64,
    /// Unix seconds.
    pub resets_5h_at: i64,
    pub resets_7d_at: i64,
    /// How much each served request adds to `utilization_5h`.
    pub cost_per_request: f64,
    /// The plan has a 5-hour window. Without one, responses carry no
    /// `anthropic-ratelimit-unified-5h-*` header and the usage payload no `five_hour`
    /// bucket, as Max 20x plans send them.
    #[serde(default = "yes")]
    pub session_window: bool,
    /// Utilization of the fable family's weekly bucket (`7d_oi`), 0.0 to 1.0. It resets
    /// with `resets_7d_at`.
    #[serde(default)]
    pub utilization_7d_fable: f64,
    /// Responses carry an `overage` bucket whose status is `rejected`, with no utilization
    /// and no reset, as the real service sends on served requests.
    #[serde(default)]
    pub overage_rejected: bool,
}

fn yes() -> bool {
    true
}

/// How the authorize page answers without waiting for a click.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockAuthorize {
    /// Signs in as the named account.
    Approve(String),
    /// The user refuses: a loopback redirect gets `error=access_denied`.
    Deny,
}

/// A fault the next request(s) of an account hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockFault {
    /// 429 from a spent quota bucket.
    QuotaExhausted,
    /// 429 from a short-term rate limit.
    Burst,
    /// 401: the access token is treated as expired until refreshed.
    Unauthorized,
    /// 529 overloaded.
    Overloaded,
    /// 401 whatever the token: a refresh does not cure it.
    TokenRejected,
    /// 403 "Request not allowed": the upstream refuses the account.
    Forbidden,
    /// 400 whose `error.details.error_code` is `account_on_hold`.
    AccountOnHold,
    /// 400 about the request itself.
    BadRequest,
}

/// A request the mock served, as tests assert on it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeenRequest {
    /// Name of the mock account whose token was presented. `None` when the token was unknown.
    pub account: Option<String>,
    pub path: String,
    pub model: Option<String>,
    /// The account uuid found in `metadata.user_id` of the body.
    pub body_account_uuid: Option<String>,
    pub session_id: Option<String>,
    /// Request header names, lowercase.
    pub header_names: Vec<String>,
    pub user_agent: Option<String>,
    pub status: u16,
}

/// A mock ChatGPT (Codex) account as created through `MockControl::add_codex_account`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MockCodexAccount {
    pub name: String,
    pub email: String,
    /// What the id_token names and the backend expects in `chatgpt-account-id`.
    pub chatgpt_account_id: String,
    /// `pro` by default.
    pub plan_type: String,
    /// The account-wide weekly window, percent used. At 100 every request gets a 429.
    pub weekly_used_percent: f64,
    /// Unix seconds.
    pub weekly_reset_at: i64,
    /// Model-scoped families by slug (`x-codex-<slug>-*`). By default one, `bengalfox`,
    /// metering `gpt-5.3-codex-spark`.
    pub families: BTreeMap<String, MockCodexFamily>,
    /// Request models answered with the "not supported when using Codex with a ChatGPT
    /// account" 400.
    pub unsupported_models: Vec<String>,
}

/// A model-scoped Codex limit: a 5-hour and a weekly window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MockCodexFamily {
    /// `x-codex-<slug>-limit-name`.
    pub limit_name: String,
    /// Request models the family meters. A request on one of them gets a 429 while either
    /// window is at 100.
    pub models: Vec<String>,
    pub five_hour_used_percent: f64,
    pub five_hour_reset_at: i64,
    pub weekly_used_percent: f64,
    pub weekly_reset_at: i64,
}

/// A fault the next codex inference request(s) of an account hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockCodexFault {
    /// 401: the access token dies until refreshed.
    Unauthorized,
    /// 429 with no spent window.
    Burst,
    /// 500.
    ServerError,
}

/// How a streamed codex response ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockCodexEnd {
    #[default]
    Completed,
    Incomplete,
    Failed,
    /// No terminal event: the stream stops after the text.
    Cut,
}

/// A key of the OpenRouter-like backend as created through `MockControl::add_openrouter_key`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MockOpenRouterKey {
    pub key: String,
    /// Charged per served request, in credits (USD). 0.0125 by default.
    pub cost_per_request: f64,
    /// Streamed answers carry `usage.cost` in `message_delta`.
    pub cost_in_stream: bool,
    /// The key's credit limit; at or past it every request gets the 403 "Key limit exceeded".
    pub limit: Option<f64>,
    pub usage: f64,
    pub usage_daily: f64,
}

/// A refusal the next request(s) of an OpenRouter key get.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockOpenRouterFault {
    /// 402 `billing_error`: negative balance.
    InsufficientCredits,
    /// 403 `permission_error` whose message names a limit and a budget.
    BudgetExceeded,
    /// 403 `permission_error` about the request, naming neither a limit nor a budget.
    Guardrail,
    /// 429 with `retry-after: 3`.
    RateLimited,
}

/// One request the codex or OpenRouter-like backend received, as sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawRequest {
    /// The codex account name, or the OpenRouter key, the credential belonged to.
    pub account: Option<String>,
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    /// Every header in order, names lowercase, repeated ones repeated.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub status: u16,
}

impl RawRequest {
    pub(crate) fn new(
        account: Option<String>,
        method: &http::Method,
        uri: &http::Uri,
        headers: &http::HeaderMap,
        body: &[u8],
        status: u16,
    ) -> Self {
        Self {
            account,
            method: method.as_str().to_owned(),
            path: uri.path().to_owned(),
            query: uri.query().map(str::to_owned),
            headers: headers
                .iter()
                .map(|(k, v)| (k.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
                .collect(),
            body: body.to_vec(),
            status,
        }
    }

    /// Every value of header `name` (lowercase).
    pub fn header_values(&self, name: &str) -> Vec<&str> {
        self.headers.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str()).collect()
    }

    /// The single value of header `name`, `None` when absent or repeated.
    pub fn header(&self, name: &str) -> Option<&str> {
        match self.header_values(name).as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }
}

/// Handle on the mock's state, usable from tests while the server runs.
#[derive(Debug, Clone, Default)]
pub struct MockControl {
    state: Arc<Mutex<MockState>>,
}

/// Current unix time in seconds.
pub(crate) fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl MockControl {
    /// Locks the state; a mutex poisoned by a panicking holder is recovered, not propagated.
    pub(crate) fn lock(&self) -> MutexGuard<'_, MockState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds an account with sensible defaults (20x tier, empty buckets) and returns it.
    /// An existing name returns the existing account.
    pub fn add_account(&self, name: &str) -> MockAccount {
        self.lock().add_account(name, unix_now())
    }

    pub fn accounts(&self) -> Vec<MockAccount> {
        self.lock().accounts.iter().map(|r| r.acct.clone()).collect()
    }

    pub fn set_quota(&self, name: &str, utilization_5h: f64, utilization_7d: f64) {
        if let Some(r) = self.lock().rec_mut(name) {
            r.acct.utilization_5h = utilization_5h;
            r.acct.utilization_7d = utilization_7d;
        }
    }

    /// Unix seconds at which the 5-hour and the weekly buckets reset.
    pub fn set_resets(&self, name: &str, resets_5h_at: i64, resets_7d_at: i64) {
        if let Some(r) = self.lock().rec_mut(name) {
            r.acct.resets_5h_at = resets_5h_at;
            r.acct.resets_7d_at = resets_7d_at;
        }
    }

    /// Whether the account's plan has a 5-hour window.
    pub fn set_session_window(&self, name: &str, on: bool) {
        if let Some(r) = self.lock().rec_mut(name) {
            r.acct.session_window = on;
        }
    }

    /// Utilization of the account's fable weekly bucket, 0.0 to 1.0.
    pub fn set_fable_quota(&self, name: &str, utilization: f64) {
        if let Some(r) = self.lock().rec_mut(name) {
            r.acct.utilization_7d_fable = utilization;
        }
    }

    /// Whether responses carry an `overage` bucket with status `rejected`.
    pub fn set_overage_rejected(&self, name: &str, on: bool) {
        if let Some(r) = self.lock().rec_mut(name) {
            r.acct.overage_rejected = on;
        }
    }

    /// Plan tier the profile reports, e.g. `default_claude_max_5x`.
    pub fn set_tier(&self, name: &str, tier: &str) {
        if let Some(r) = self.lock().rec_mut(name) {
            r.acct.tier = tier.to_string();
        }
    }

    /// Makes the authorize page answer at once (`Some`) or show its page (`None`).
    pub fn set_authorize(&self, choice: Option<MockAuthorize>) {
        self.lock().authorize = choice;
    }

    /// The next `count` requests of the account hit `fault`.
    pub fn inject_fault(&self, name: &str, fault: MockFault, count: u32) {
        if let Some(r) = self.lock().rec_mut(name) {
            r.fault = if count == 0 { None } else { Some((fault, count)) };
        }
    }

    /// Makes the account's current refresh token invalid: the next refresh gets `invalid_grant`.
    pub fn revoke_refresh_token(&self, name: &str) {
        self.lock().revoke_refresh(name);
    }

    /// A one-time code for the account, as the authorize page would show it after a click.
    /// `state` and `code_challenge` are the ones from the authorize URL.
    /// Returns `<code>#<state>`; an unknown account yields a code that no exchange accepts.
    /// The code is exchanged under any `redirect_uri`.
    pub fn issue_code(&self, name: &str, state: &str, code_challenge: &str) -> String {
        self.lock()
            .issue_code(name, state, code_challenge, None)
            .map(|code| format!("{code}#{state}"))
            .unwrap_or_else(|| format!("mock-code-unknown#{state}"))
    }

    /// Like `issue_code`, for a code issued under `redirect_uri`: the token endpoint then
    /// refuses to exchange it under any other.
    pub fn issue_code_for(&self, name: &str, state: &str, code_challenge: &str, redirect_uri: &str) -> String {
        self.lock()
            .issue_code(name, state, code_challenge, Some(redirect_uri))
            .map(|code| format!("{code}#{state}"))
            .unwrap_or_else(|| format!("mock-code-unknown#{state}"))
    }

    /// The token endpoint answers 503 to the next `count` calls.
    pub fn fail_token_endpoint(&self, count: u32) {
        self.lock().token_failures = count;
    }

    /// The token endpoint issues its tokens at once, then waits `delay` before answering.
    pub fn set_token_delay(&self, delay: std::time::Duration) {
        self.lock().token_delay = delay;
    }

    /// Calls the token endpoint received so far.
    pub fn token_calls(&self) -> u32 {
        self.lock().token_calls
    }

    /// `refresh_token_expires_in` the token endpoint states from now on; `None` omits it.
    pub fn set_refresh_token_lifetime(&self, secs: Option<i64>) {
        self.lock().refresh_token_lifetime = secs;
    }

    /// The usage endpoint answers `status` to the next `count` calls.
    pub fn fail_usage(&self, status: u16, count: u32) {
        let mut st = self.lock();
        st.usage_failures = count;
        st.usage_fail_status = status;
    }

    /// Calls the usage endpoint received so far.
    pub fn usage_calls(&self) -> u32 {
        self.lock().usage_calls
    }

    /// Pause between the text pieces of a streamed answer (15 ms by default).
    pub fn set_stream_pause(&self, pause: std::time::Duration) {
        self.lock().stream_pause = Some(pause);
    }

    /// The refresh token the mock currently accepts for the account.
    pub fn current_refresh_token(&self, name: &str) -> Option<String> {
        self.lock().rec_mut(name).and_then(|r| r.refresh.clone())
    }

    pub fn seen_requests(&self) -> Vec<SeenRequest> {
        self.lock().seen.clone()
    }

    /// Forgets the requests recorded by every backend (Anthropic, codex, OpenRouter-like).
    pub fn clear_seen_requests(&self) {
        let mut st = self.lock();
        st.seen.clear();
        st.codex.seen.clear();
        st.openrouter.seen.clear();
    }

    // ------------------------------------------------------------ codex

    /// Adds a ChatGPT account with a `pro` plan, empty windows and the `bengalfox` family,
    /// and returns it. An existing name returns the existing account.
    pub fn add_codex_account(&self, name: &str) -> MockCodexAccount {
        self.lock().codex.add_account(name, unix_now())
    }

    pub fn codex_accounts(&self) -> Vec<MockCodexAccount> {
        self.lock().codex.accounts.iter().map(|r| r.acct.clone()).collect()
    }

    /// Percent used of the account-wide weekly window (100 or more: every request is a 429).
    pub fn set_codex_quota(&self, name: &str, weekly_used_percent: f64) {
        if let Some(r) = self.lock().codex.rec_mut(name) {
            r.acct.weekly_used_percent = weekly_used_percent;
        }
    }

    /// Unix seconds at which the account-wide weekly window resets.
    pub fn set_codex_weekly_reset(&self, name: &str, at: i64) {
        if let Some(r) = self.lock().codex.rec_mut(name) {
            r.acct.weekly_reset_at = at;
        }
    }

    /// Sets (or adds) the model-scoped family `slug` of the account.
    pub fn set_codex_family(&self, name: &str, slug: &str, family: MockCodexFamily) {
        if let Some(r) = self.lock().codex.rec_mut(name) {
            r.acct.families.insert(slug.to_owned(), family);
        }
    }

    /// Percent used of the 5-hour and weekly windows of the account's family `slug`.
    pub fn set_codex_family_quota(
        &self,
        name: &str,
        slug: &str,
        five_hour_used_percent: f64,
        weekly_used_percent: f64,
    ) {
        if let Some(f) = self.lock().codex.rec_mut(name).and_then(|r| r.acct.families.get_mut(slug)) {
            f.five_hour_used_percent = five_hour_used_percent;
            f.weekly_used_percent = weekly_used_percent;
        }
    }

    /// The plan the id_token, the headers and the usage reading name.
    pub fn set_codex_plan(&self, name: &str, plan_type: &str) {
        if let Some(r) = self.lock().codex.rec_mut(name) {
            r.acct.plan_type = plan_type.to_owned();
        }
    }

    /// Requests on `model` get the "not supported when using Codex with a ChatGPT account" 400.
    pub fn set_codex_unsupported_model(&self, name: &str, model: &str) {
        if let Some(r) = self.lock().codex.rec_mut(name)
            && !r.acct.unsupported_models.iter().any(|m| m == model)
        {
            r.acct.unsupported_models.push(model.to_owned());
        }
    }

    /// The next `count` inference requests of the account hit `fault`.
    pub fn inject_codex_fault(&self, name: &str, fault: MockCodexFault, count: u32) {
        if let Some(r) = self.lock().codex.rec_mut(name) {
            r.fault = (count > 0).then_some((fault, count));
        }
    }

    /// How streamed codex responses end from now on.
    pub fn set_codex_stream_end(&self, end: MockCodexEnd) {
        self.lock().codex.end = end;
    }

    /// The port of the registered redirect `http://localhost:<port>/auth/callback` (1455 by default).
    pub fn set_codex_callback_port(&self, port: u16) {
        self.lock().codex.callback_port = Some(port);
    }

    /// A one-time code for the account under the registered redirect, as the authorize page
    /// would send it; `code_challenge` is the one of the authorize URL. `None` for an
    /// unknown account.
    pub fn issue_codex_code(&self, name: &str, code_challenge: &str) -> Option<String> {
        self.lock().codex.issue_code(name, code_challenge)
    }

    /// The codex token endpoint answers `status` to the next `count` calls.
    pub fn fail_codex_token(&self, status: u16, count: u32) {
        let mut st = self.lock();
        st.codex.token_failures = count;
        st.codex.token_fail_status = status;
    }

    /// Calls the codex token endpoint received so far.
    pub fn codex_token_calls(&self) -> u32 {
        self.lock().codex.token_calls
    }

    /// The User-Agent of each codex token call so far, `""` when absent.
    pub fn codex_token_user_agents(&self) -> Vec<String> {
        self.lock().codex.token_user_agents.clone()
    }

    /// Makes the account's current codex refresh token invalid.
    pub fn revoke_codex_refresh_token(&self, name: &str) {
        self.lock().codex.revoke_refresh(name);
    }

    /// The codex refresh token the mock currently accepts for the account.
    pub fn current_codex_refresh_token(&self, name: &str) -> Option<String> {
        self.lock().codex.rec_mut(name).and_then(|r| r.refresh.clone())
    }

    /// `wham/usage` answers `status` to the next `count` calls.
    pub fn fail_codex_usage(&self, status: u16, count: u32) {
        let mut st = self.lock();
        st.codex.usage_failures = count;
        st.codex.usage_fail_status = status;
    }

    /// Calls `wham/usage` received so far.
    pub fn codex_usage_calls(&self) -> u32 {
        self.lock().codex.usage_calls
    }

    /// Requests the codex backend and `wham/usage` received, headers and body bytes as sent.
    pub fn codex_seen(&self) -> Vec<RawRequest> {
        self.lock().codex.seen.clone()
    }

    // ------------------------------------------------------------ OpenRouter-like

    /// Adds an API key to the OpenRouter-like backend (0.0125 credits per request, cost not
    /// in the stream, no limit) and returns it. An existing key returns the existing one.
    pub fn add_openrouter_key(&self, key: &str) -> MockOpenRouterKey {
        self.lock().openrouter.add_key(key)
    }

    pub fn openrouter_key(&self, key: &str) -> Option<MockOpenRouterKey> {
        self.lock().openrouter.rec_mut(key).map(|r| r.key.clone())
    }

    /// What each served request costs, in credits (USD), and whether a streamed answer
    /// states it in `message_delta`.
    pub fn set_openrouter_cost(&self, key: &str, cost_per_request: f64, cost_in_stream: bool) {
        if let Some(r) = self.lock().openrouter.rec_mut(key) {
            r.key.cost_per_request = cost_per_request;
            r.key.cost_in_stream = cost_in_stream;
        }
    }

    /// The key's credit limit (`None`: no limit).
    pub fn set_openrouter_limit(&self, key: &str, limit: Option<f64>) {
        if let Some(r) = self.lock().openrouter.rec_mut(key) {
            r.key.limit = limit;
        }
    }

    /// The key's spend today and overall, in credits.
    pub fn set_openrouter_usage(&self, key: &str, usage_daily: f64, usage: f64) {
        if let Some(r) = self.lock().openrouter.rec_mut(key) {
            r.key.usage_daily = usage_daily;
            r.key.usage = usage;
        }
    }

    /// The next `count` messages requests of the key get `fault`.
    pub fn inject_openrouter_fault(&self, key: &str, fault: MockOpenRouterFault, count: u32) {
        if let Some(r) = self.lock().openrouter.rec_mut(key) {
            r.fault = (count > 0).then_some((fault, count));
        }
    }

    /// Each generation answers 404 to its first `lookups` lookups before stating its cost.
    pub fn set_generation_lag(&self, lookups: u32) {
        self.lock().openrouter.generation_lag = lookups;
    }

    /// Calls `GET /openrouter/api/v1/generation` received so far.
    pub fn generation_calls(&self) -> u32 {
        self.lock().openrouter.generation_calls
    }

    /// Calls `GET /openrouter/api/v1/key` received so far.
    pub fn openrouter_key_calls(&self) -> u32 {
        self.lock().openrouter.key_calls
    }

    /// Requests the OpenRouter-like backend received, headers and body bytes as sent.
    pub fn openrouter_seen(&self) -> Vec<RawRequest> {
        self.lock().openrouter.seen.clone()
    }
}

/// A running mock. Dropping it stops the server.
#[derive(Debug)]
pub struct MockUpstream {
    pub addr: SocketAddr,
    /// `http://<addr>`, no trailing slash.
    pub base_url: String,
    pub control: MockControl,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl MockUpstream {
    /// The `upstream_base` of an API-key account served by the OpenRouter-like backend.
    pub fn openrouter_base(&self) -> String {
        format!("{}/openrouter/api", self.base_url)
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Binds `listen` (port 0 picks a free one) and serves in the background.
pub async fn start(listen: SocketAddr) -> anyhow::Result<MockUpstream> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let control = MockControl::default();
    let app = routes::router(control.clone());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let served = axum::serve(listener, app).with_graceful_shutdown(async {
            let _ = rx.await;
        });
        if let Err(e) = served.await {
            tracing::warn!(error = %e, "mock upstream stopped");
        }
    });
    Ok(MockUpstream { addr, base_url: format!("http://{addr}"), control, shutdown: Some(tx) })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod provider_tests;
