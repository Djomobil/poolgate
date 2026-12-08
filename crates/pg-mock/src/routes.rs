//! HTTP surface of the mock.

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Form, Path, Query, State};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_stream::wrappers::ReceiverStream;

use crate::state::MockState;
use crate::{MockAccount, MockAuthorize, MockControl, MockFault, SeenRequest, unix_now};

const SCOPE: &str = "user:inference user:profile";
const EXPIRES_IN: u64 = 28_800;

pub(crate) fn router(control: MockControl) -> Router {
    Router::new()
        .route("/oauth/authorize", get(authorize_page).post(authorize_choose))
        .route("/v1/oauth/token", post(token))
        .route("/api/oauth/profile", get(profile))
        .route("/api/oauth/usage", get(crate::usage::usage))
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/codex/oauth/authorize", get(crate::codex::authorize_page).post(crate::codex::authorize_choose))
        .route("/codex/oauth/token", post(crate::codex::token))
        .route("/backend-api/codex/responses", post(crate::codex::responses))
        .route("/backend-api/codex/responses/compact", post(crate::codex::compact))
        .route("/backend-api/codex/models", get(crate::codex::models))
        .route("/backend-api/wham/usage", get(crate::codex::usage))
        .route("/openrouter/api/v1/messages", post(crate::openrouter::messages))
        .route("/openrouter/api/v1/generation", get(crate::openrouter::generation))
        .route("/openrouter/api/v1/key", get(crate::openrouter::key))
        .route("/__mock/accounts", get(ctl_accounts).post(ctl_add_account))
        .route("/__mock/accounts/{name}/quota", post(ctl_quota))
        .route("/__mock/accounts/{name}/fault", post(ctl_fault))
        .route("/__mock/accounts/{name}/code", post(ctl_code))
        .route("/__mock/requests", get(ctl_requests).delete(ctl_clear_requests))
        .route("/__mock/usage/fault", post(ctl_usage_fault))
        .route("/__mock/codex/accounts", post(ctl_add_codex_account))
        .route("/__mock/codex/requests", get(ctl_codex_requests))
        .route("/__mock/openrouter/keys", post(ctl_add_openrouter_key))
        .with_state(control)
}

// ---------------------------------------------------------------- helpers

pub(crate) fn json_response(status: u16, headers: &[(String, String)], body: &Value) -> Response {
    let mut resp = Response::new(Body::from(body.to_string()));
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    resp.headers_mut().insert("content-type", HeaderValue::from_static("application/json"));
    put_headers(resp.headers_mut(), headers);
    resp
}

pub(crate) fn put_headers(map: &mut HeaderMap, headers: &[(String, String)]) {
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            map.insert(k, v);
        }
    }
}

pub(crate) fn error_body(kind: &str, message: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": message}})
}

fn oauth_error(description: &str) -> Response {
    json_response(400, &[], &json!({"error": "invalid_grant", "error_description": description}))
}

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get("authorization")?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

// ---------------------------------------------------------------- authorize page

const PAGE_STYLE: &str = "body{font-family:system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1rem;color:#1f2933}\
h1{font-size:1.4rem}.badge{display:inline-block;background:#fde68a;color:#78350f;border-radius:.3rem;padding:.1rem .5rem;font-size:.8rem}\
button{font:inherit;padding:.5rem 1rem;margin:.25rem 0;border:1px solid #9aa5b1;border-radius:.4rem;background:#f5f7fa;cursor:pointer}\
button:hover{background:#e4e7eb}input{font:inherit;width:100%;box-sizing:border-box;padding:.5rem;margin:.5rem 0}\
li{list-style:none;margin:0}ul{padding:0}p.hint{color:#52606d}";

pub(crate) fn page(title: &str, body: &str) -> Html<String> {
    Html(format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title}</title>\
<style>{PAGE_STYLE}</style></head><body><p><span class=\"badge\">poolgate mock</span></p>{body}</body></html>"
    ))
}

/// The code page of the real service: where the authorize page sends the browser to show
/// `code#state` for pasting.
const CODE_PAGE_REDIRECT: &str = "https://console.anthropic.com/oauth/code/callback";

/// Where an authorize request wants the browser sent once the user has chosen.
enum Redirect {
    /// No `redirect_uri`: the code page, with no check at the exchange.
    Unnamed,
    CodePage,
    /// `http://localhost:<port>/callback` or the same on `127.0.0.1`, as sent.
    Loopback(String),
}

impl Redirect {
    fn parse(raw: Option<&str>) -> Option<Redirect> {
        let raw = match raw {
            None | Some("") => return Some(Redirect::Unnamed),
            Some(r) => r,
        };
        if raw == CODE_PAGE_REDIRECT {
            return Some(Redirect::CodePage);
        }
        let u = url::Url::parse(raw).ok()?;
        let loopback = u.scheme() == "http"
            && matches!(u.host_str(), Some("localhost" | "127.0.0.1"))
            && u.port().is_some()
            && u.path() == "/callback"
            && u.query().is_none()
            && u.fragment().is_none();
        loopback.then(|| Redirect::Loopback(raw.to_string()))
    }

    /// The `redirect_uri` a code issued under it must be exchanged with.
    fn recorded(&self) -> Option<&str> {
        match self {
            Redirect::Unnamed => None,
            Redirect::CodePage => Some(CODE_PAGE_REDIRECT),
            Redirect::Loopback(uri) => Some(uri),
        }
    }

    fn as_param(&self) -> &str {
        self.recorded().unwrap_or("")
    }
}

/// `302 Found` to a loopback `redirect_uri` with the given query parameters added.
fn loopback_redirect(uri: &str, params: &[(&str, &str)]) -> Response {
    let mut u = match url::Url::parse(uri) {
        Ok(u) => u,
        Err(_) => return bad_redirect(),
    };
    u.query_pairs_mut().extend_pairs(params);
    match HeaderValue::from_str(u.as_str()) {
        Ok(location) => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            resp.headers_mut().insert(http::header::LOCATION, location);
            resp
        }
        Err(_) => bad_redirect(),
    }
}

fn bad_redirect() -> Response {
    (
        StatusCode::BAD_REQUEST,
        page(
            "Redirect refused",
            "<h1>Redirect refused</h1><p>This <code>redirect_uri</code> is not allowed: \
only the code page and <code>http://localhost:&lt;port&gt;/callback</code> are.</p>",
        ),
    )
        .into_response()
}

/// What the user chose on the authorize page.
enum Choice<'a> {
    Approve(&'a str),
    Deny,
}

/// Answers a choice: the code page shows `code#state`, a loopback redirect gets `302` with
/// `code` and `state`, or `error=access_denied` and `state` on a refusal.
fn answer_choice(ctl: &MockControl, choice: Choice<'_>, state: &str, challenge: &str, redirect: &Redirect) -> Response {
    let name = match choice {
        Choice::Approve(name) => name,
        Choice::Deny => {
            return match redirect {
                Redirect::Loopback(uri) => loopback_redirect(
                    uri,
                    &[("error", "access_denied"), ("error_description", "The user denied access"), ("state", state)],
                ),
                _ => (
                    StatusCode::FORBIDDEN,
                    page("Access denied", "<h1>Access denied</h1><p>The sign-in was denied.</p>"),
                )
                    .into_response(),
            };
        }
    };
    let issued = ctl.lock().issue_code(name, state, challenge, redirect.recorded());
    let Some(code) = issued else {
        return (
            StatusCode::NOT_FOUND,
            page("Unknown account", "<h1>Unknown account</h1><p>This test account does not exist.</p>"),
        )
            .into_response();
    };
    if let Redirect::Loopback(uri) = redirect {
        return loopback_redirect(uri, &[("code", &code), ("state", state)]);
    }
    page(
        "Authorization code (mock)",
        &format!(
            "<h1>Authorization code</h1>\
<p>Copy this code and paste it into poolgate.</p>\
<input id=\"code\" type=\"text\" readonly value=\"{}\">\
<button type=\"button\" onclick=\"navigator.clipboard.writeText(document.getElementById('code').value)\">Copy</button>",
            escape(&format!("{code}#{state}"))
        ),
    )
    .into_response()
}

async fn authorize_page(State(ctl): State<MockControl>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(redirect) = Redirect::parse(q.get("redirect_uri").map(String::as_str)) else {
        return bad_redirect();
    };
    let state_raw = q.get("state").map(String::as_str).unwrap_or("");
    let challenge_raw = q.get("code_challenge").map(String::as_str).unwrap_or("");
    let preset = ctl.lock().authorize.clone();
    let choice = match (&preset, q.get("account")) {
        (_, Some(name)) => Some(Choice::Approve(name)),
        (Some(MockAuthorize::Approve(name)), None) => Some(Choice::Approve(name)),
        (Some(MockAuthorize::Deny), None) => Some(Choice::Deny),
        (None, None) => None,
    };
    if let Some(choice) = choice {
        return answer_choice(&ctl, choice, state_raw, challenge_raw, &redirect);
    }
    let state = escape(state_raw);
    let challenge = escape(challenge_raw);
    let redirect_uri = escape(redirect.as_param());
    let accounts = ctl.accounts();
    let mut list = String::new();
    for a in &accounts {
        let name = escape(&a.name);
        list.push_str(&format!(
            "<li><button type=\"submit\" name=\"account\" value=\"{name}\">{name} ({})</button></li>",
            escape(&a.email)
        ));
    }
    if accounts.is_empty() {
        list.push_str("<li><p class=\"hint\">No test account is defined.</p></li>");
    }
    page(
        "Authorization (mock)",
        &format!(
            "<h1>Sign-in authorization</h1>\
<p>This is poolgate's fake authorization server (mock), not the real service. \
Choose the test account to sign in.</p>\
<form method=\"post\" action=\"/oauth/authorize\">\
<input type=\"hidden\" name=\"state\" value=\"{state}\">\
<input type=\"hidden\" name=\"code_challenge\" value=\"{challenge}\">\
<input type=\"hidden\" name=\"redirect_uri\" value=\"{redirect_uri}\">\
<ul>{list}<li><button type=\"submit\" name=\"deny\" value=\"1\">Deny</button></li></ul></form>"
        ),
    )
    .into_response()
}

#[derive(serde::Deserialize)]
struct ChooseForm {
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    deny: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    redirect_uri: Option<String>,
}

async fn authorize_choose(State(ctl): State<MockControl>, Form(f): Form<ChooseForm>) -> Response {
    let Some(redirect) = Redirect::parse(f.redirect_uri.as_deref()) else {
        return bad_redirect();
    };
    let choice = match (f.deny.is_some(), f.account.as_deref()) {
        (true, _) => Choice::Deny,
        (false, Some(name)) => Choice::Approve(name),
        (false, None) => {
            return (StatusCode::BAD_REQUEST, page("Missing choice", "<h1>No account chosen</h1>")).into_response();
        }
    };
    answer_choice(&ctl, choice, &f.state, &f.code_challenge, &redirect)
}

// ---------------------------------------------------------------- oauth token / profile

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

async fn token(State(ctl): State<MockControl>, body: Bytes) -> Response {
    let (resp, delay) = {
        let mut st = ctl.lock();
        st.token_calls += 1;
        let resp = if st.token_failures > 0 {
            st.token_failures -= 1;
            json_response(503, &[], &error_body("api_error", "token service unavailable"))
        } else {
            token_grant(&mut st, &body)
        };
        (resp, st.token_delay)
    };
    // The tokens are issued (and the previous ones dead) before the wait.
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    resp
}

fn token_grant(st: &mut MockState, body: &[u8]) -> Response {
    let Ok(req) = serde_json::from_slice::<Value>(body) else {
        return oauth_error("request body is not valid JSON");
    };
    let name = match str_field(&req, "grant_type") {
        "authorization_code" => {
            let raw = str_field(&req, "code");
            let code = raw.split('#').next().unwrap_or("");
            let Some(rec) = st.codes.get(code) else {
                return oauth_error("authorization code is unknown or already used");
            };
            if rec.state != str_field(&req, "state") {
                return oauth_error("state does not match the authorization request");
            }
            if rec.redirect_uri.as_deref().is_some_and(|r| r != str_field(&req, "redirect_uri")) {
                return oauth_error("redirect_uri does not match the authorization request");
            }
            let verifier = str_field(&req, "code_verifier");
            if URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) != rec.challenge {
                return oauth_error("code_verifier does not match the code_challenge");
            }
            let name = rec.name.clone();
            st.codes.remove(code);
            name
        }
        "refresh_token" => match st.by_refresh.get(str_field(&req, "refresh_token")) {
            Some(name) => name.clone(),
            None => return oauth_error("refresh token is not the current one"),
        },
        other => {
            return json_response(
                400,
                &[],
                &json!({"error": "unsupported_grant_type", "error_description": format!("grant_type '{other}' is not supported")}),
            );
        }
    };
    let Some((at, rt)) = st.issue_pair(&name) else {
        return oauth_error("account no longer exists");
    };
    let mut grant = json!({"access_token": at, "refresh_token": rt, "expires_in": EXPIRES_IN, "scope": SCOPE});
    if let Some(secs) = st.refresh_token_lifetime {
        grant["refresh_token_expires_in"] = json!(secs);
    }
    json_response(200, &[], &grant)
}

async fn profile(State(ctl): State<MockControl>, headers: HeaderMap) -> Response {
    let st = ctl.lock();
    let acct = bearer(&headers)
        .and_then(|t| st.by_access.get(t))
        .and_then(|name| st.accounts.iter().find(|r| &r.acct.name == name))
        .map(|r| r.acct.clone());
    let Some(a) = acct else {
        return json_response(401, &[], &error_body("authentication_error", "invalid bearer token"));
    };
    json_response(
        200,
        &[],
        &json!({
            "account": {"uuid": a.account_uuid, "email": a.email, "display_name": a.name},
            "organization": {
                "uuid": a.org_uuid,
                "name": format!("{} org", a.name),
                "organization_type": "claude_max",
                "rate_limit_tier": a.tier,
            },
        }),
    )
}

// ---------------------------------------------------------------- messages

pub(crate) enum ReplyBody {
    Json(Value),
    /// A Messages SSE stream: `message_start` carries `id`, `model` and `usage`;
    /// `message_delta` carries `delta_usage`.
    Stream {
        id: String,
        model: String,
        usage: Value,
        delta_usage: Value,
        pause: Duration,
    },
}

pub(crate) struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: ReplyBody,
}

impl Reply {
    pub(crate) fn error(status: u16, kind: &str, message: &str) -> Reply {
        Reply { status, headers: Vec::new(), body: ReplyBody::Json(error_body(kind, message)) }
    }
}

fn bucket_status(u: f64) -> &'static str {
    if u >= 1.0 {
        "rejected"
    } else if u >= 0.9 {
        "allowed_warning"
    } else {
        "allowed"
    }
}

fn severity(status: &str) -> u8 {
    match status {
        "rejected" => 2,
        "allowed_warning" => 1,
        _ => 0,
    }
}

/// Which bucket a quota 429 is about.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spent {
    None,
    FiveHour,
    Week,
    Fable,
}

/// The quota headers of an account; `spent` forces that bucket to `rejected`. An account
/// with no session window gets no 5-hour header. The `7d_oi` bucket counts towards the
/// overall status only on a fable request.
fn quota_headers(a: &MockAccount, spent: Spent, fable: bool) -> Vec<(String, String)> {
    let forced = |b: Spent, u: f64| if spent == b { "rejected" } else { bucket_status(u) };
    let s5 = forced(Spent::FiveHour, a.utilization_5h);
    let s7 = forced(Spent::Week, a.utilization_7d);
    let soi = forced(Spent::Fable, a.utilization_7d_fable);
    let mut unified = s7;
    let mut claim = "seven_day";
    if a.session_window
        && (severity(s5) > severity(unified)
            || (severity(s5) == severity(unified) && a.utilization_5h >= a.utilization_7d))
    {
        unified = s5;
        claim = "five_hour";
    }
    if fable && severity(soi) > severity(unified) {
        unified = soi;
        claim = "seven_day_oi";
    }
    let p = "anthropic-ratelimit-unified";
    let mut headers =
        vec![(format!("{p}-status"), unified.to_string()), (format!("{p}-representative-claim"), claim.to_string())];
    if a.session_window {
        headers.extend([
            (format!("{p}-5h-utilization"), a.utilization_5h.to_string()),
            (format!("{p}-5h-reset"), a.resets_5h_at.to_string()),
            (format!("{p}-5h-status"), s5.to_string()),
        ]);
    }
    headers.extend([
        (format!("{p}-7d-utilization"), a.utilization_7d.to_string()),
        (format!("{p}-7d-reset"), a.resets_7d_at.to_string()),
        (format!("{p}-7d-status"), s7.to_string()),
        (format!("{p}-7d_oi-utilization"), a.utilization_7d_fable.to_string()),
        (format!("{p}-7d_oi-reset"), a.resets_7d_at.to_string()),
        (format!("{p}-7d_oi-status"), soi.to_string()),
    ]);
    if a.overage_rejected {
        headers.extend([
            (format!("{p}-overage-status"), "rejected".to_string()),
            (format!("{p}-overage-disabled-reason"), "org_level_disabled".to_string()),
        ]);
    }
    headers
}

fn quota_429(a: &MockAccount, now: i64, spent: Spent, fable: bool, reset: i64) -> Reply {
    let mut headers = quota_headers(a, spent, fable);
    headers.push(("retry-after".into(), (reset - now).max(1).to_string()));
    Reply { status: 429, headers, body: ReplyBody::Json(error_body("rate_limit_error", "quota exhausted")) }
}

/// Account uuid and session id carried by `metadata.user_id` of a request body.
fn identity(body: &Value) -> (Option<String>, Option<String>) {
    let Some(uid) = body.pointer("/metadata/user_id").and_then(Value::as_str) else {
        return (None, None);
    };
    if let Ok(inner) = serde_json::from_str::<Value>(uid) {
        let get = |k: &str| inner.get(k).and_then(Value::as_str).map(str::to_string);
        return (get("account_uuid"), get("session_id"));
    }
    let after = |marker: &str| {
        let rest = &uid[uid.find(marker)? + marker.len()..];
        rest.get(..36).map(str::to_string)
    };
    (after("_account_"), after("_session_"))
}

/// Authenticates, applies faults and quota, and records the request.
fn handle_v1(st: &mut MockState, now: i64, path: &str, headers: &HeaderMap, raw: &[u8], count_only: bool) -> Reply {
    let parsed: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    let model = parsed.get("model").and_then(Value::as_str).map(str::to_string);
    let (body_account_uuid, mut session_id) = identity(&parsed);
    if let Some(h) = headers.get("x-claude-code-session-id").and_then(|v| v.to_str().ok()) {
        session_id = Some(h.to_string());
    }
    let account = bearer(headers).and_then(|t| st.by_access.get(t)).cloned();

    let reply = match &account {
        None => Reply::error(401, "authentication_error", "invalid bearer token"),
        Some(name) => serve(st, name, now, &parsed, model.as_deref(), session_id.as_deref(), raw.len(), count_only),
    };

    st.seen.push(SeenRequest {
        account,
        path: path.to_string(),
        model,
        body_account_uuid,
        session_id,
        header_names: headers.keys().map(|k| k.as_str().to_ascii_lowercase()).collect(),
        user_agent: headers.get("user-agent").and_then(|v| v.to_str().ok()).map(str::to_string),
        status: reply.status,
    });
    reply
}

#[allow(clippy::too_many_arguments)]
fn serve(
    st: &mut MockState,
    name: &str,
    now: i64,
    parsed: &Value,
    model: Option<&str>,
    session: Option<&str>,
    body_len: usize,
    count_only: bool,
) -> Reply {
    let input_tokens = (body_len / 4) as u64;
    let pause = st.stream_pause.unwrap_or(Duration::from_millis(15));
    let Some(rec) = st.rec_mut(name) else {
        return Reply::error(401, "authentication_error", "invalid bearer token");
    };

    let pending = rec.fault.map(|(f, _)| f);
    if pending == Some(MockFault::TokenRejected) {
        rec.spend_fault();
        return Reply::error(401, "authentication_error", "invalid authentication credentials");
    }
    if pending == Some(MockFault::Unauthorized) {
        rec.spend_fault();
        let dead = rec.access.take();
        if let Some(at) = dead {
            st.by_access.remove(&at);
        }
        return Reply::error(401, "authentication_error", "access token expired");
    }

    if count_only {
        return Reply {
            status: 200,
            headers: Vec::new(),
            body: ReplyBody::Json(json!({"input_tokens": input_tokens})),
        };
    }

    rec.roll(now);
    let fable = model.is_some_and(|m| m.to_ascii_lowercase().contains("fable"));
    if let Some(fault) = pending {
        rec.spend_fault();
        match fault {
            MockFault::QuotaExhausted => {
                return if rec.acct.session_window {
                    quota_429(&rec.acct, now, Spent::FiveHour, fable, rec.acct.resets_5h_at)
                } else {
                    quota_429(&rec.acct, now, Spent::Week, fable, rec.acct.resets_7d_at)
                };
            }
            MockFault::Burst => {
                let mut headers = quota_headers(&rec.acct, Spent::None, fable);
                headers.push(("retry-after".into(), "2".into()));
                return Reply {
                    status: 429,
                    headers,
                    body: ReplyBody::Json(error_body("rate_limit_error", "rate limited, retry shortly")),
                };
            }
            MockFault::Overloaded => {
                return Reply::error(529, "overloaded_error", "Overloaded");
            }
            MockFault::Forbidden => {
                return Reply::error(403, "permission_error", "Request not allowed");
            }
            MockFault::AccountOnHold => {
                return Reply {
                    status: 400,
                    headers: Vec::new(),
                    body: ReplyBody::Json(json!({"type": "error", "error": {
                        "type": "invalid_request_error",
                        "message": "This account is on hold.",
                        "details": {"error_code": "account_on_hold"}}})),
                };
            }
            MockFault::BadRequest => {
                return Reply::error(400, "invalid_request_error", "max_tokens: must be at most 64000");
            }
            MockFault::Unauthorized | MockFault::TokenRejected => {}
        }
    }
    if rec.acct.session_window && rec.acct.utilization_5h >= 1.0 {
        return quota_429(&rec.acct, now, Spent::None, fable, rec.acct.resets_5h_at);
    }
    if rec.acct.utilization_7d >= 1.0 {
        return quota_429(&rec.acct, now, Spent::None, fable, rec.acct.resets_7d_at);
    }
    if fable && rec.acct.utilization_7d_fable >= 1.0 {
        return quota_429(&rec.acct, now, Spent::None, fable, rec.acct.resets_7d_at);
    }

    if rec.acct.session_window {
        rec.acct.utilization_5h += rec.acct.cost_per_request;
    }
    rec.acct.utilization_7d += rec.acct.cost_per_request / 5.0;
    if fable {
        rec.acct.utilization_7d_fable += rec.acct.cost_per_request / 5.0;
    }
    let mut headers = quota_headers(&rec.acct, Spent::None, fable);
    headers.push(("request-id".into(), format!("req_{}", uuid::Uuid::new_v4().simple())));
    let model = model.unwrap_or("mock-model").to_string();
    let usage = usage(cached_prompt(st, session, name, input_tokens));
    let body = if parsed.get("stream").and_then(Value::as_bool) == Some(true) {
        ReplyBody::Stream {
            id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            model,
            usage,
            delta_usage: json!({"output_tokens": 40}),
            pause,
        }
    } else {
        ReplyBody::Json(json!({
            "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [{"type": "text", "text": "Hello from the mock."}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": usage,
        }))
    };
    Reply { status: 200, headers, body }
}

/// The token figures of a prompt: fresh input, cache writes and cache reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PromptTokens {
    pub input: u64,
    pub creation: u64,
    pub read: u64,
}

/// How much larger than a message's fresh input the cached part of a session's prompt
/// (system prompt, tools, earlier turns) is taken to be.
const CACHED_PREFIX_FACTOR: u64 = 12;

/// The prompt-cache figures of one served message whose fresh input is `input` tokens, as
/// the real service gives them to a Claude Code session: its first message on an account
/// writes the cached prefix (a miss), the second reads two thirds of it (partial), later
/// ones read all of it (hit). A session that moves to another account starts over there.
/// A message with no session id uses no cache.
fn cached_prompt(st: &mut MockState, session: Option<&str>, account: &str, input: u64) -> PromptTokens {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return PromptTokens { input, creation: 0, read: 0 };
    };
    let turn = match st.cache_turns.get_mut(session) {
        Some((on, n)) if on == account => {
            *n = n.saturating_add(1);
            *n
        }
        _ => {
            st.cache_turns.insert(session.to_string(), (account.to_string(), 0));
            0
        }
    };
    let prefix = input.saturating_mul(CACHED_PREFIX_FACTOR);
    let (read, creation) = match turn {
        0 => (0, prefix),
        1 => (prefix / 3 * 2, prefix - prefix / 3 * 2),
        _ => (prefix, 0),
    };
    PromptTokens { input, creation, read }
}

pub(crate) fn usage(p: PromptTokens) -> Value {
    json!({
        "input_tokens": p.input,
        "cache_creation_input_tokens": p.creation,
        "cache_read_input_tokens": p.read,
        "output_tokens": 40,
    })
}

pub(crate) fn sse(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

pub(crate) fn into_response(reply: Reply) -> Response {
    match reply.body {
        ReplyBody::Json(v) => json_response(reply.status, &reply.headers, &v),
        ReplyBody::Stream { id, model, usage, delta_usage, pause } => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(16);
            tokio::spawn(async move {
                let mut start_usage = usage;
                start_usage["output_tokens"] = json!(1);
                let head = [
                    sse(
                        "message_start",
                        &json!({"type": "message_start", "message": {
                            "id": id,
                            "type": "message", "role": "assistant", "model": model,
                            "content": [], "stop_reason": null, "stop_sequence": null,
                            "usage": start_usage}}),
                    ),
                    sse(
                        "content_block_start",
                        &json!({"type": "content_block_start", "index": 0,
                                "content_block": {"type": "text", "text": ""}}),
                    ),
                    sse("ping", &json!({"type": "ping"})),
                ];
                for chunk in head {
                    if tx.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                }
                for piece in ["Hello ", "from ", "the mock."] {
                    tokio::time::sleep(pause).await;
                    let ev = sse(
                        "content_block_delta",
                        &json!({"type": "content_block_delta", "index": 0,
                                "delta": {"type": "text_delta", "text": piece}}),
                    );
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                }
                let tail = [
                    sse("content_block_stop", &json!({"type": "content_block_stop", "index": 0})),
                    sse(
                        "message_delta",
                        &json!({"type": "message_delta",
                                "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                                "usage": delta_usage}),
                    ),
                    sse("message_stop", &json!({"type": "message_stop"})),
                ];
                for chunk in tail {
                    if tx.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                }
            });
            let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert("content-type", HeaderValue::from_static("text/event-stream"));
            resp.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache"));
            put_headers(resp.headers_mut(), &reply.headers);
            resp
        }
    }
}

async fn messages(State(ctl): State<MockControl>, headers: HeaderMap, body: Bytes) -> Response {
    let reply = handle_v1(&mut ctl.lock(), unix_now(), "/v1/messages", &headers, &body, false);
    into_response(reply)
}

async fn count_tokens(State(ctl): State<MockControl>, headers: HeaderMap, body: Bytes) -> Response {
    let reply = handle_v1(&mut ctl.lock(), unix_now(), "/v1/messages/count_tokens", &headers, &body, true);
    into_response(reply)
}

// ---------------------------------------------------------------- control

fn not_found(name: &str) -> Response {
    json_response(404, &[], &error_body("not_found_error", &format!("unknown mock account '{name}'")))
}

async fn ctl_accounts(State(ctl): State<MockControl>) -> Response {
    json_response(200, &[], &json!(ctl.accounts()))
}

async fn ctl_add_account(State(ctl): State<MockControl>, body: Bytes) -> Response {
    let name = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
        .filter(|n| !n.is_empty());
    match name {
        Some(n) => json_response(200, &[], &json!(ctl.add_account(&n))),
        None => json_response(400, &[], &error_body("invalid_request_error", "body must be {\"name\": \"<account>\"}")),
    }
}

async fn ctl_quota(State(ctl): State<MockControl>, Path(name): Path<String>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut st = ctl.lock();
    let Some(rec) = st.rec_mut(&name) else {
        return not_found(&name);
    };
    if let Some(u) = v.get("utilization_5h").and_then(Value::as_f64) {
        rec.acct.utilization_5h = u;
    }
    if let Some(u) = v.get("utilization_7d").and_then(Value::as_f64) {
        rec.acct.utilization_7d = u;
    }
    if let Some(u) = v.get("utilization_7d_fable").and_then(Value::as_f64) {
        rec.acct.utilization_7d_fable = u;
    }
    if let Some(t) = v.get("resets_5h_at").and_then(Value::as_i64) {
        rec.acct.resets_5h_at = t;
    }
    if let Some(t) = v.get("resets_7d_at").and_then(Value::as_i64) {
        rec.acct.resets_7d_at = t;
    }
    if let Some(on) = v.get("session_window").and_then(Value::as_bool) {
        rec.acct.session_window = on;
    }
    if let Some(on) = v.get("overage_rejected").and_then(Value::as_bool) {
        rec.acct.overage_rejected = on;
    }
    json_response(200, &[], &json!(rec.acct))
}

async fn ctl_fault(State(ctl): State<MockControl>, Path(name): Path<String>, body: Bytes) -> Response {
    #[derive(serde::Deserialize)]
    struct Req {
        fault: MockFault,
        #[serde(default = "one")]
        count: u32,
    }
    fn one() -> u32 {
        1
    }
    if !ctl.lock().has(&name) {
        return not_found(&name);
    }
    match serde_json::from_slice::<Req>(&body) {
        Ok(r) => {
            ctl.inject_fault(&name, r.fault, r.count);
            json_response(200, &[], &json!({"ok": true}))
        }
        Err(e) => json_response(400, &[], &error_body("invalid_request_error", &e.to_string())),
    }
}

async fn ctl_code(State(ctl): State<MockControl>, Path(name): Path<String>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let issued = ctl.lock().issue_code(
        &name,
        str_field(&v, "state"),
        str_field(&v, "code_challenge"),
        v.get("redirect_uri").and_then(Value::as_str),
    );
    match issued {
        Some(code) => json_response(200, &[], &json!({"code": format!("{code}#{}", str_field(&v, "state"))})),
        None => not_found(&name),
    }
}

/// `{"status": 403, "count": 1}`: the next `count` calls of `/api/oauth/usage` answer
/// `status` (an error status, 403 by default) instead of the buckets.
async fn ctl_usage_fault(State(ctl): State<MockControl>, body: Bytes) -> Response {
    #[derive(serde::Deserialize)]
    struct Req {
        #[serde(default = "forbidden")]
        status: u16,
        #[serde(default = "one")]
        count: u32,
    }
    fn forbidden() -> u16 {
        403
    }
    fn one() -> u32 {
        1
    }
    match serde_json::from_slice::<Req>(if body.is_empty() { b"{}" } else { &body }) {
        Ok(r) if (400..=599).contains(&r.status) => {
            ctl.fail_usage(r.status, r.count);
            json_response(200, &[], &json!({"ok": true}))
        }
        Ok(_) => {
            json_response(400, &[], &error_body("invalid_request_error", "status must be an error status (400 to 599)"))
        }
        Err(e) => json_response(400, &[], &error_body("invalid_request_error", &e.to_string())),
    }
}

async fn ctl_requests(State(ctl): State<MockControl>) -> Response {
    json_response(200, &[], &json!(ctl.seen_requests()))
}

async fn ctl_clear_requests(State(ctl): State<MockControl>) -> Response {
    ctl.clear_seen_requests();
    json_response(200, &[], &json!({"ok": true}))
}

/// The requests the ChatGPT backend received: method, path, status and header names, never
/// a header value or a body.
async fn ctl_codex_requests(State(ctl): State<MockControl>) -> Response {
    let seen: Vec<Value> = ctl
        .codex_seen()
        .iter()
        .map(|r| {
            let names: Vec<&str> = r.headers.iter().map(|(n, _)| n.as_str()).collect();
            json!({"method": r.method, "path": r.path, "status": r.status, "header_names": names})
        })
        .collect();
    json_response(200, &[], &json!(seen))
}

/// `{"name", "weekly_used_percent"?}`: adds the ChatGPT account (or keeps the existing one)
/// and sets its weekly window when given.
async fn ctl_add_codex_account(State(ctl): State<MockControl>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(name) = v.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else {
        return json_response(400, &[], &error_body("invalid_request_error", "body must be {\"name\": \"<account>\"}"));
    };
    ctl.add_codex_account(name);
    if let Some(pct) = v.get("weekly_used_percent").and_then(Value::as_f64) {
        ctl.set_codex_quota(name, pct);
    }
    let account = ctl.codex_accounts().into_iter().find(|a| a.name == name);
    json_response(200, &[], &json!(account))
}

/// `{"key", "cost_per_request"?, "cost_in_stream"?, "limit"?, "usage_daily"?}`: adds the
/// OpenRouter-like key (or keeps the existing one) and applies the fields given.
async fn ctl_add_openrouter_key(State(ctl): State<MockControl>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(key) = v.get("key").and_then(Value::as_str).filter(|k| !k.is_empty()) else {
        return json_response(400, &[], &error_body("invalid_request_error", "body must be {\"key\": \"<key>\"}"));
    };
    let current = ctl.add_openrouter_key(key);
    let cost = v.get("cost_per_request").and_then(Value::as_f64).unwrap_or(current.cost_per_request);
    let in_stream = v.get("cost_in_stream").and_then(Value::as_bool).unwrap_or(current.cost_in_stream);
    ctl.set_openrouter_cost(key, cost, in_stream);
    if let Some(limit) = v.get("limit") {
        ctl.set_openrouter_limit(key, limit.as_f64());
    }
    if let Some(daily) = v.get("usage_daily").and_then(Value::as_f64) {
        let total = current.usage.max(daily);
        ctl.set_openrouter_usage(key, daily, total);
    }
    json_response(200, &[], &json!({"ok": true}))
}
