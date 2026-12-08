//! The ChatGPT (Codex) side of the mock: the sign-in under `/codex/oauth/`, the backend
//! under `/backend-api/codex/`, and the `wham/usage` reading.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Form, Query, State};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_stream::wrappers::ReceiverStream;

use crate::routes::{bearer, escape, json_response, page, put_headers, sse};
use crate::state::{MockState, stable_uuid};
use crate::{
    MockAuthorize, MockCodexAccount, MockCodexEnd, MockCodexFamily, MockCodexFault, MockControl, RawRequest, unix_now,
};

/// The OAuth client the real Codex sign-in uses; the mock accepts no other.
pub(crate) const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_CALLBACK_PATH: &str = "/auth/callback";
const DEFAULT_CALLBACK_PORT: u16 = 1455;
const EXPIRES_IN: i64 = 28_800;
const WEEK_SECS: i64 = 7 * 86_400;
const FIVE_HOURS_SECS: i64 = 5 * 3600;
/// Tokens of the cached prompt prefix a session's second and later requests read.
const CACHED_PREFIX_TOKENS: u64 = 2048;
/// Percent of each window one served request uses.
const PERCENT_PER_REQUEST: f64 = 1.0;

#[derive(Debug)]
pub(crate) struct CodexRec {
    pub acct: MockCodexAccount,
    pub access: Option<String>,
    pub refresh: Option<String>,
    pub fault: Option<(MockCodexFault, u32)>,
    pub seq: u64,
}

#[derive(Debug)]
pub(crate) struct CodexCodeRec {
    pub name: String,
    pub challenge: String,
    pub redirect_uri: String,
}

/// Everything the codex side of the mock holds.
#[derive(Debug, Default)]
pub(crate) struct CodexWorld {
    pub accounts: Vec<CodexRec>,
    pub codes: HashMap<String, CodexCodeRec>,
    pub by_access: HashMap<String, String>,
    pub by_refresh: HashMap<String, String>,
    /// The port of the one registered redirect; `None` is 1455.
    pub callback_port: Option<u16>,
    pub token_failures: u32,
    pub token_fail_status: u16,
    pub token_calls: u32,
    /// The User-Agent of every token call, `""` when absent.
    pub token_user_agents: Vec<String>,
    pub usage_failures: u32,
    pub usage_fail_status: u16,
    pub usage_calls: u32,
    pub end: MockCodexEnd,
    /// Every request the backend and the usage endpoint received.
    pub seen: Vec<RawRequest>,
    /// Session id to the account that served it last and how many requests in a row it served.
    pub cache_turns: HashMap<String, (String, u32)>,
}

impl CodexWorld {
    pub fn rec_mut(&mut self, name: &str) -> Option<&mut CodexRec> {
        self.accounts.iter_mut().find(|r| r.acct.name == name)
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}{CODEX_CALLBACK_PATH}", self.callback_port.unwrap_or(DEFAULT_CALLBACK_PORT))
    }

    pub fn add_account(&mut self, name: &str, now: i64) -> MockCodexAccount {
        if let Some(r) = self.rec_mut(name) {
            return r.acct.clone();
        }
        let family = MockCodexFamily {
            limit_name: "GPT-5.3-Codex-Spark".into(),
            models: vec!["gpt-5.3-codex-spark".into()],
            five_hour_used_percent: 0.0,
            five_hour_reset_at: now + FIVE_HOURS_SECS,
            weekly_used_percent: 0.0,
            weekly_reset_at: now + WEEK_SECS,
        };
        let acct = MockCodexAccount {
            name: name.to_owned(),
            email: format!("{name}@chatgpt.mock.test"),
            chatgpt_account_id: stable_uuid("chatgpt", name),
            plan_type: "pro".into(),
            weekly_used_percent: 0.0,
            weekly_reset_at: now + WEEK_SECS,
            families: BTreeMap::from([("bengalfox".to_owned(), family)]),
            unsupported_models: Vec::new(),
        };
        self.accounts.push(CodexRec { acct: acct.clone(), access: None, refresh: None, fault: None, seq: 0 });
        acct
    }

    /// Issues a new token pair; the previous access and refresh tokens die.
    fn issue_pair(&mut self, name: &str) -> Option<(String, String, MockCodexAccount)> {
        let rec = self.accounts.iter_mut().find(|r| r.acct.name == name)?;
        rec.seq += 1;
        let at = format!("mock-cx-at-{name}-{}", rec.seq);
        let rt = format!("mock-cx-rt-{name}-{}", rec.seq);
        let old_at = rec.access.replace(at.clone());
        let old_rt = rec.refresh.replace(rt.clone());
        if matches!(rec.fault, Some((MockCodexFault::Unauthorized, _))) {
            rec.fault = None;
        }
        let acct = rec.acct.clone();
        if let Some(old) = old_at {
            self.by_access.remove(&old);
        }
        if let Some(old) = old_rt {
            self.by_refresh.remove(&old);
        }
        self.by_access.insert(at.clone(), name.to_owned());
        self.by_refresh.insert(rt.clone(), name.to_owned());
        Some((at, rt, acct))
    }

    pub fn revoke_refresh(&mut self, name: &str) {
        if let Some(rt) = self.rec_mut(name).and_then(|r| r.refresh.take()) {
            self.by_refresh.remove(&rt);
        }
    }

    /// A code for the account under the registered redirect, or `None` for an unknown account.
    pub fn issue_code(&mut self, name: &str, challenge: &str) -> Option<String> {
        if !self.accounts.iter().any(|r| r.acct.name == name) {
            return None;
        }
        let code = format!("mock-cx-code-{}", uuid::Uuid::new_v4().simple());
        let redirect_uri = self.redirect_uri();
        self.codes.insert(
            code.clone(),
            CodexCodeRec { name: name.to_owned(), challenge: challenge.to_owned(), redirect_uri },
        );
        Some(code)
    }
}

// ---------------------------------------------------------------- sign-in

fn bad_redirect(expected: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        page(
            "Redirect refused",
            &format!(
                "<h1>Redirect refused</h1><p>Only <code>{}</code> is registered for this client.</p>",
                escape(expected)
            ),
        ),
    )
        .into_response()
}

fn redirect_to(uri: &str, params: &[(&str, &str)]) -> Response {
    let Ok(mut u) = url::Url::parse(uri) else {
        return bad_redirect(uri);
    };
    u.query_pairs_mut().extend_pairs(params);
    match HeaderValue::from_str(u.as_str()) {
        Ok(location) => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            resp.headers_mut().insert(http::header::LOCATION, location);
            resp
        }
        Err(_) => bad_redirect(uri),
    }
}

/// Approves (`Some(name)`) or refuses (`None`) the sign-in: `302` to the registered redirect
/// with `code` and `state`, or with `error=access_denied` and `state`.
fn answer(ctl: &MockControl, choice: Option<&str>, state: &str, challenge: &str) -> Response {
    let mut st = ctl.lock();
    let redirect = st.codex.redirect_uri();
    let Some(name) = choice else {
        return redirect_to(
            &redirect,
            &[("error", "access_denied"), ("error_description", "The user denied access"), ("state", state)],
        );
    };
    match st.codex.issue_code(name, challenge) {
        Some(code) => redirect_to(&redirect, &[("code", &code), ("state", state)]),
        None => (
            StatusCode::NOT_FOUND,
            page("Unknown account", "<h1>Unknown account</h1><p>This test ChatGPT account does not exist.</p>"),
        )
            .into_response(),
    }
}

/// The authorize request's parameters, or the 400 it gets: the client must be the Codex
/// one, the redirect the registered one, and the challenge S256.
fn check_authorize(st: &MockState, q: &HashMap<String, String>) -> Result<(), Response> {
    let expected = st.codex.redirect_uri();
    if q.get("redirect_uri").map(String::as_str) != Some(expected.as_str()) {
        return Err(bad_redirect(&expected));
    }
    let param = |k: &str| q.get(k).map(String::as_str).unwrap_or("");
    if param("client_id") != CODEX_CLIENT_ID
        || param("response_type") != "code"
        || param("code_challenge_method") != "S256"
    {
        return Err((StatusCode::BAD_REQUEST, page("Request refused", "<h1>Invalid authorization request</h1>"))
            .into_response());
    }
    Ok(())
}

pub(crate) async fn authorize_page(
    State(ctl): State<MockControl>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let preset = {
        let st = ctl.lock();
        if let Err(resp) = check_authorize(&st, &q) {
            return resp;
        }
        st.authorize.clone()
    };
    let state = q.get("state").map(String::as_str).unwrap_or("");
    let challenge = q.get("code_challenge").map(String::as_str).unwrap_or("");
    match (q.get("account"), &preset) {
        (Some(name), _) => return answer(&ctl, Some(name), state, challenge),
        (None, Some(MockAuthorize::Approve(name))) => return answer(&ctl, Some(name), state, challenge),
        (None, Some(MockAuthorize::Deny)) => return answer(&ctl, None, state, challenge),
        (None, None) => {}
    }
    let accounts = ctl.codex_accounts();
    let mut list = String::new();
    for a in &accounts {
        let name = escape(&a.name);
        list.push_str(&format!(
            "<li><button type=\"submit\" name=\"account\" value=\"{name}\">{name} ({})</button></li>",
            escape(&a.email)
        ));
    }
    if accounts.is_empty() {
        list.push_str("<li><p class=\"hint\">No test ChatGPT account is defined.</p></li>");
    }
    page(
        "ChatGPT sign-in (mock)",
        &format!(
            "<h1>ChatGPT sign-in</h1>\
<p>This is poolgate's fake ChatGPT sign-in server (mock), not the real service. \
Choose the test account to sign in.</p>\
<form method=\"post\" action=\"/codex/oauth/authorize\">\
<input type=\"hidden\" name=\"state\" value=\"{}\">\
<input type=\"hidden\" name=\"code_challenge\" value=\"{}\">\
<input type=\"hidden\" name=\"redirect_uri\" value=\"{}\">\
<ul>{list}<li><button type=\"submit\" name=\"deny\" value=\"1\">Deny</button></li></ul></form>",
            escape(state),
            escape(challenge),
            escape(q.get("redirect_uri").map(String::as_str).unwrap_or("")),
        ),
    )
    .into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct ChooseForm {
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    deny: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    redirect_uri: String,
}

pub(crate) async fn authorize_choose(State(ctl): State<MockControl>, Form(f): Form<ChooseForm>) -> Response {
    let expected = ctl.lock().codex.redirect_uri();
    if f.redirect_uri != expected {
        return bad_redirect(&expected);
    }
    match (f.deny.is_some(), f.account.as_deref()) {
        (true, _) => answer(&ctl, None, &f.state, &f.code_challenge),
        (false, Some(name)) => answer(&ctl, Some(name), &f.state, &f.code_challenge),
        (false, None) => {
            (StatusCode::BAD_REQUEST, page("Missing choice", "<h1>No account chosen</h1>")).into_response()
        }
    }
}

/// An unsigned JWT (`alg: none`, empty signature) carrying `claims`.
fn unsigned_jwt(claims: &Value) -> String {
    format!(
        "{}.{}.",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

fn invalid_grant(description: &str) -> Response {
    json_response(400, &[], &json!({"error": "invalid_grant", "error_description": description}))
}

pub(crate) async fn token(State(ctl): State<MockControl>, headers: HeaderMap, body: Bytes) -> Response {
    let mut st = ctl.lock();
    let w = &mut st.codex;
    w.token_calls += 1;
    w.token_user_agents.push(headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned());
    if w.token_failures > 0 {
        w.token_failures -= 1;
        return json_response(w.token_fail_status, &[], &json!({"error": "temporarily_unavailable"}));
    }
    let is_json =
        headers.get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("application/json"));
    let Some(req) = serde_json::from_slice::<Value>(&body).ok().filter(|_| is_json) else {
        return json_response(
            400,
            &[],
            &json!({"error": "invalid_request", "error_description": "the body must be JSON"}),
        );
    };
    let field = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("");
    if field("client_id") != CODEX_CLIENT_ID {
        return json_response(401, &[], &json!({"error": "invalid_client"}));
    }
    let name = match field("grant_type") {
        "authorization_code" => {
            let code = field("code");
            let Some(rec) = w.codes.get(code) else {
                return invalid_grant("authorization code is unknown or already used");
            };
            if rec.redirect_uri != field("redirect_uri") {
                return invalid_grant("redirect_uri does not match the authorization request");
            }
            if URL_SAFE_NO_PAD.encode(Sha256::digest(field("code_verifier").as_bytes())) != rec.challenge {
                return invalid_grant("code_verifier does not match the code_challenge");
            }
            let name = rec.name.clone();
            w.codes.remove(code);
            name
        }
        "refresh_token" => match w.by_refresh.get(field("refresh_token")) {
            Some(name) => name.clone(),
            None => return invalid_grant("refresh token is unknown or was already used"),
        },
        other => {
            return json_response(
                400,
                &[],
                &json!({"error": "unsupported_grant_type", "error_description": format!("grant_type '{other}'")}),
            );
        }
    };
    let Some((at, rt, acct)) = w.issue_pair(&name) else {
        return invalid_grant("account no longer exists");
    };
    let now = unix_now();
    let id_token = unsigned_jwt(&json!({
        "iss": "https://auth.openai.com",
        "aud": [CODEX_CLIENT_ID],
        "iat": now,
        "exp": now + 3600,
        "email": acct.email,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": acct.chatgpt_account_id,
            "chatgpt_plan_type": acct.plan_type,
            "chatgpt_user_id": format!("user-{}", acct.name),
        },
    }));
    json_response(
        200,
        &[],
        &json!({"access_token": at, "refresh_token": rt, "id_token": id_token, "expires_in": EXPIRES_IN, "token_type": "Bearer"}),
    )
}

// ---------------------------------------------------------------- backend

/// The codex account a request authenticates as: its bearer must be a live codex access
/// token and its `chatgpt-account-id` that account's id.
fn authenticate(w: &CodexWorld, headers: &HeaderMap) -> Result<String, Response> {
    let Some(name) = bearer(headers).and_then(|t| w.by_access.get(t)) else {
        return Err(json_response(401, &[], &json!({"detail": "Could not validate your credentials"})));
    };
    let acct = w.accounts.iter().find(|r| &r.acct.name == name).map(|r| &r.acct);
    let id = headers.get("chatgpt-account-id").and_then(|v| v.to_str().ok());
    match acct {
        Some(a) if id == Some(a.chatgpt_account_id.as_str()) => Ok(name.clone()),
        _ => Err(json_response(403, &[], &json!({"detail": "chatgpt-account-id does not match the token"}))),
    }
}

fn record(
    w: &mut CodexWorld,
    account: Option<String>,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
    status: u16,
) {
    w.seen.push(RawRequest::new(account, method, uri, headers, body, status));
}

/// Rolls windows whose reset has passed.
fn roll(a: &mut MockCodexAccount, now: i64) {
    if now >= a.weekly_reset_at {
        a.weekly_used_percent = 0.0;
        a.weekly_reset_at = now + WEEK_SECS;
    }
    for f in a.families.values_mut() {
        if now >= f.five_hour_reset_at {
            f.five_hour_used_percent = 0.0;
            f.five_hour_reset_at = now + FIVE_HOURS_SECS;
        }
        if now >= f.weekly_reset_at {
            f.weekly_used_percent = 0.0;
            f.weekly_reset_at = now + WEEK_SECS;
        }
    }
}

/// The `x-codex-*` headers: the unnamed family states the weekly window in `primary` and a
/// zeroed `secondary`; each named family its 5-hour window in `primary`, its weekly one in
/// `secondary`, and its limit name.
fn quota_headers(a: &MockCodexAccount) -> Vec<(String, String)> {
    let mut h = vec![
        ("x-codex-plan-type".to_owned(), a.plan_type.clone()),
        ("x-codex-primary-used-percent".to_owned(), a.weekly_used_percent.to_string()),
        ("x-codex-primary-window-minutes".to_owned(), "10080".to_owned()),
        ("x-codex-primary-reset-at".to_owned(), a.weekly_reset_at.to_string()),
        ("x-codex-secondary-used-percent".to_owned(), "0".to_owned()),
        ("x-codex-secondary-window-minutes".to_owned(), "0".to_owned()),
        ("x-codex-secondary-reset-at".to_owned(), "0".to_owned()),
    ];
    for (slug, f) in &a.families {
        h.extend([
            (format!("x-codex-{slug}-primary-used-percent"), f.five_hour_used_percent.to_string()),
            (format!("x-codex-{slug}-primary-window-minutes"), "300".to_owned()),
            (format!("x-codex-{slug}-primary-reset-at"), f.five_hour_reset_at.to_string()),
            (format!("x-codex-{slug}-secondary-used-percent"), f.weekly_used_percent.to_string()),
            (format!("x-codex-{slug}-secondary-window-minutes"), "10080".to_owned()),
            (format!("x-codex-{slug}-secondary-reset-at"), f.weekly_reset_at.to_string()),
            (format!("x-codex-{slug}-limit-name"), f.limit_name.clone()),
        ]);
    }
    h
}

fn spent(p: f64) -> bool {
    p >= 100.0
}

/// A 429 with the account's quota headers and `retry-after` until `reset`. The body shape
/// is the mock's own; the real backend's was not observed.
fn quota_429(a: &MockCodexAccount, now: i64, reset: i64) -> Response {
    let mut headers = quota_headers(a);
    headers.push(("retry-after".into(), (reset - now).max(1).to_string()));
    json_response(
        429,
        &headers,
        &json!({"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached"}}),
    )
}

/// What a served request answers with: model, usage and whether to stream.
struct Served {
    model: String,
    usage: Value,
    headers: Vec<(String, String)>,
    pause: Duration,
    end: MockCodexEnd,
}

/// Faults, refusals and quota of one inference request; `Ok` when it is served.
fn serve(
    st: &mut MockState,
    name: &str,
    model: &str,
    session: Option<&str>,
    body_len: usize,
    now: i64,
) -> Result<Served, Response> {
    let pause = st.stream_pause.unwrap_or(Duration::from_millis(15));
    let w = &mut st.codex;
    let end = w.end;
    let Some(rec) = w.rec_mut(name) else {
        return Err(json_response(401, &[], &json!({"detail": "Could not validate your credentials"})));
    };
    roll(&mut rec.acct, now);
    if let Some((fault, n)) = rec.fault {
        rec.fault = (n > 1).then_some((fault, n - 1));
        match fault {
            MockCodexFault::Unauthorized => {
                if let Some(at) = rec.access.take() {
                    w.by_access.remove(&at);
                }
                return Err(json_response(401, &[], &json!({"detail": "Your authentication token has expired."})));
            }
            MockCodexFault::Burst => {
                let mut headers = quota_headers(&rec.acct);
                headers.push(("retry-after".into(), "2".into()));
                return Err(json_response(
                    429,
                    &headers,
                    &json!({"error": {"type": "rate_limit_exceeded", "message": "Rate limit reached, retry shortly"}}),
                ));
            }
            MockCodexFault::ServerError => {
                return Err(json_response(500, &[], &json!({"detail": "Internal server error"})));
            }
        }
    }
    let a = &mut rec.acct;
    if a.unsupported_models.iter().any(|m| m == model) {
        return Err(json_response(
            400,
            &[],
            &json!({"detail": format!("The '{model}' model is not supported when using Codex with a ChatGPT account.")}),
        ));
    }
    if spent(a.weekly_used_percent) {
        return Err(quota_429(a, now, a.weekly_reset_at));
    }
    let family = a.families.iter().find(|(_, f)| f.models.iter().any(|m| m == model)).map(|(s, _)| s.clone());
    if let Some(f) = family.as_ref().and_then(|s| a.families.get(s)) {
        let reset = match (spent(f.five_hour_used_percent), spent(f.weekly_used_percent)) {
            (_, true) => Some(f.weekly_reset_at),
            (true, false) => Some(f.five_hour_reset_at),
            _ => None,
        };
        if let Some(reset) = reset {
            return Err(quota_429(a, now, reset));
        }
    }
    a.weekly_used_percent += PERCENT_PER_REQUEST;
    if let Some(f) = family.as_ref().and_then(|s| a.families.get_mut(s)) {
        f.five_hour_used_percent += PERCENT_PER_REQUEST;
        f.weekly_used_percent += PERCENT_PER_REQUEST;
    }
    let headers = quota_headers(a);
    let cached = match session.filter(|s| !s.is_empty()) {
        None => 0,
        Some(s) => match w.cache_turns.get_mut(s) {
            Some((on, n)) if on == name => {
                *n += 1;
                CACHED_PREFIX_TOKENS
            }
            _ => {
                w.cache_turns.insert(s.to_owned(), (name.to_owned(), 0));
                0
            }
        },
    };
    let input = (body_len / 4) as u64 + CACHED_PREFIX_TOKENS;
    let usage = json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": cached},
        "output_tokens": 40,
        "output_tokens_details": {"reasoning_tokens": 12},
        "total_tokens": input + 40,
    });
    Ok(Served { model: model.to_owned(), usage, headers, pause, end })
}

const ANSWER_TEXT: &str = "Hello from the mock.";

fn response_object(id: &str, model: &str, status: &str, usage: Option<&Value>, now: i64) -> Value {
    let item = json!({"id": format!("msg_{id}"), "type": "message", "status": "completed", "role": "assistant",
        "content": [{"type": "output_text", "text": ANSWER_TEXT, "annotations": []}]});
    json!({
        "id": format!("resp_{id}"),
        "object": "response",
        "created_at": now,
        "status": status,
        "model": model,
        "output": if usage.is_some() { json!([item]) } else { json!([]) },
        "usage": usage.cloned().unwrap_or(Value::Null),
    })
}

/// The SSE lifecycle of one response: created, in progress, the text, then the terminal
/// event `end` names (none for `Cut`).
fn stream(served: Served) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(16);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let now = unix_now();
    let headers = served.headers.clone();
    tokio::spawn(async move {
        let mut seq = 0u64;
        let mut ev = |kind: &str, mut data: Value| {
            data["type"] = json!(kind);
            data["sequence_number"] = json!(seq);
            seq += 1;
            sse(kind, &data)
        };
        let started = response_object(&id, &served.model, "in_progress", None, now);
        let item_id = format!("msg_{id}");
        let mut chunks = vec![
            ev("response.created", json!({"response": started.clone()})),
            ev("response.in_progress", json!({"response": started})),
            ev(
                "response.output_item.added",
                json!({"output_index": 0,
                "item": {"id": item_id, "type": "message", "status": "in_progress", "role": "assistant", "content": []}}),
            ),
        ];
        for piece in ["Hello ", "from ", "the mock."] {
            chunks.push(ev(
                "response.output_text.delta",
                json!({"item_id": item_id, "output_index": 0, "content_index": 0, "delta": piece}),
            ));
        }
        chunks.push(ev(
            "response.output_item.done",
            json!({"output_index": 0,
            "item": {"id": item_id, "type": "message", "status": "completed", "role": "assistant",
                     "content": [{"type": "output_text", "text": ANSWER_TEXT, "annotations": []}]}}),
        ));
        let terminal = match served.end {
            MockCodexEnd::Completed => Some(("response.completed", "completed")),
            MockCodexEnd::Incomplete => Some(("response.incomplete", "incomplete")),
            MockCodexEnd::Failed => Some(("response.failed", "failed")),
            MockCodexEnd::Cut => None,
        };
        if let Some((kind, status)) = terminal {
            chunks.push(ev(
                kind,
                json!({"response": response_object(&id, &served.model, status, Some(&served.usage), now)}),
            ));
        }
        for (i, chunk) in chunks.into_iter().enumerate() {
            if i >= 3 {
                tokio::time::sleep(served.pause).await;
            }
            if tx.send(Ok(chunk)).await.is_err() {
                return;
            }
        }
    });
    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    resp.headers_mut().insert("content-type", HeaderValue::from_static("text/event-stream"));
    resp.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache"));
    put_headers(resp.headers_mut(), &headers);
    resp
}

/// Authenticates, serves or refuses, and records one inference request.
fn inference(
    ctl: &MockControl,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &Bytes,
    compact: bool,
) -> Response {
    let mut st = ctl.lock();
    let now = unix_now();
    let name = match authenticate(&st.codex, headers) {
        Ok(name) => name,
        Err(resp) => {
            record(&mut st.codex, None, method, uri, headers, body, resp.status().as_u16());
            return resp;
        }
    };
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let model = parsed.get("model").and_then(Value::as_str).unwrap_or("gpt-5.3-codex").to_owned();
    let session = headers.get("session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
    let resp = match serve(&mut st, &name, &model, session.as_deref(), body.len(), now) {
        Err(resp) => resp,
        Ok(served) if !compact && parsed.get("stream").and_then(Value::as_bool) == Some(true) => stream(served),
        Ok(served) => {
            let id = uuid::Uuid::new_v4().simple().to_string();
            json_response(
                200,
                &served.headers,
                &response_object(&id, &served.model, "completed", Some(&served.usage), now),
            )
        }
    };
    record(&mut st.codex, Some(name), method, uri, headers, body, resp.status().as_u16());
    resp
}

pub(crate) async fn responses(
    State(ctl): State<MockControl>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    inference(&ctl, &method, &uri, &headers, &body, false)
}

pub(crate) async fn compact(
    State(ctl): State<MockControl>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    inference(&ctl, &method, &uri, &headers, &body, true)
}

pub(crate) async fn models(State(ctl): State<MockControl>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let mut st = ctl.lock();
    let (name, resp) = match authenticate(&st.codex, &headers) {
        Ok(name) => (
            Some(name),
            json_response(
                200,
                &[],
                &json!({"models": [
                    {"slug": "gpt-5.3-codex", "display_name": "GPT-5.3-Codex"},
                    {"slug": "gpt-5.3-codex-spark", "display_name": "GPT-5.3-Codex-Spark"},
                ]}),
            ),
        ),
        Err(resp) => (None, resp),
    };
    record(&mut st.codex, name, &method, &uri, &headers, &[], resp.status().as_u16());
    resp
}

fn window(used: f64, seconds: i64, reset_at: i64, now: i64) -> Value {
    json!({"used_percent": used, "limit_window_seconds": seconds, "reset_after_seconds": (reset_at - now).max(0), "reset_at": reset_at})
}

/// The `wham/usage` payload: the weekly window as the shared limit, each named family as an
/// additional limit (5-hour primary, weekly secondary), and a reset-credit block.
fn usage_payload(a: &MockCodexAccount, now: i64) -> Value {
    let additional: Vec<Value> = a
        .families
        .iter()
        .map(|(slug, f)| {
            json!({
                "limit_name": f.limit_name,
                "metered_feature": format!("codex_{slug}"),
                "rate_limit": {
                    "allowed": !spent(f.five_hour_used_percent) && !spent(f.weekly_used_percent),
                    "limit_reached": spent(f.five_hour_used_percent) || spent(f.weekly_used_percent),
                    "primary_window": window(f.five_hour_used_percent, FIVE_HOURS_SECS, f.five_hour_reset_at, now),
                    "secondary_window": window(f.weekly_used_percent, WEEK_SECS, f.weekly_reset_at, now),
                },
            })
        })
        .collect();
    json!({
        "plan_type": a.plan_type,
        "rate_limit": {
            "allowed": !spent(a.weekly_used_percent),
            "limit_reached": spent(a.weekly_used_percent),
            "primary_window": window(a.weekly_used_percent, WEEK_SECS, a.weekly_reset_at, now),
            "secondary_window": null,
        },
        "additional_rate_limits": additional,
        "rate_limit_reset_credits": {"available_count": 2, "applicable_available_count": 1},
    })
}

pub(crate) async fn usage(State(ctl): State<MockControl>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let mut st = ctl.lock();
    let now = unix_now();
    st.codex.usage_calls += 1;
    let (name, resp) = if st.codex.usage_failures > 0 {
        st.codex.usage_failures -= 1;
        let status = st.codex.usage_fail_status;
        (None, json_response(status, &[], &json!({"detail": "usage is not available"})))
    } else {
        match authenticate(&st.codex, &headers) {
            Err(resp) => (None, resp),
            Ok(name) => {
                let acct = st.codex.rec_mut(&name).map(|r| {
                    roll(&mut r.acct, now);
                    r.acct.clone()
                });
                match acct {
                    Some(a) => (Some(name), json_response(200, &[], &usage_payload(&a, now))),
                    None => (None, json_response(401, &[], &json!({"detail": "Could not validate your credentials"}))),
                }
            }
        }
    };
    record(&mut st.codex, name, &method, &uri, &headers, &[], resp.status().as_u16());
    resp
}
