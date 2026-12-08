//! End to end for the codex and paid paths of the data plane: Codex inference, API-key
//! accounts with their caps and costs, unknown device paths, the answer when every account
//! is out, and the hello answer.
//!
//! Anthropic subscription accounts live on pg-mock. The ChatGPT backend and the
//! OpenRouter-like backend are a small fake served by this file, and the codex and API-key
//! accounts are written into the store before poolgate starts on it.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use common::*;
use pg_core::{
    Account, AccountKind, AccountStatus, ApiKeyConfig, ApiVendor, AuthScheme, Credentials, PriceRule, Provider,
    QuotaState,
};
use pg_store::{MasterKey, Store};
use poolgate::Limits;
use reqwest::StatusCode;
use serde_json::{Value, json};

const OR_KEY: &str = "sk-or-test-key";
const CODEX_MODEL: &str = "gpt-5.5-codex";

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

// The fake upstream.

/// One request the fake received.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
    body: Bytes,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// An answer the fake gives instead of its normal one.
#[derive(Debug, Clone)]
struct Scripted {
    status: u16,
    headers: Vec<(String, String)>,
    /// Sent as `content-type` unless empty.
    content_type: &'static str,
    body: String,
}

impl Scripted {
    fn json(status: u16, body: Value) -> Self {
        Self { status, headers: Vec::new(), content_type: "application/json", body: body.to_string() }
    }
}

#[derive(Default)]
struct FakeState {
    seen: Vec<Seen>,
    /// Scripted answers per credential (API key, or ChatGPT account id), used in order.
    scripts: HashMap<String, VecDeque<Scripted>>,
    /// `usage.cost` the OpenRouter answers carry; none when `None`.
    cost: Option<f64>,
    /// Generation readings answered 404 before the record exists.
    generation_lag: u32,
    generation_calls: u32,
    generation_cost: f64,
    /// `data.usage_daily` of the key reading, credits.
    usage_daily: f64,
    /// ChatGPT account id to its valid access token.
    codex_tokens: HashMap<String, String>,
    /// Refresh token to ChatGPT account id.
    codex_refresh: HashMap<String, String>,
    codex_refreshes: u32,
    /// `x-codex-*` headers of served codex answers.
    codex_headers: Vec<(String, String)>,
    next_id: u32,
}

#[derive(Clone)]
struct Fake {
    base: String,
    state: Arc<Mutex<FakeState>>,
}

impl Fake {
    async fn start() -> Fake {
        let state = Arc::new(Mutex::new(FakeState { generation_cost: 0.0042, ..FakeState::default() }));
        let app = Router::new()
            .route("/openrouter/api/v1/messages", post(or_messages))
            .route("/openrouter/api/v1/generation", get(or_generation))
            .route("/openrouter/api/v1/key", get(or_key))
            .route("/backend-api/codex/responses", post(codex_responses))
            .route("/backend-api/codex/models", get(codex_models))
            .route("/codex/oauth/token", post(codex_token))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Fake { base, state }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }

    fn seen(&self) -> Vec<Seen> {
        self.st().seen.clone()
    }

    fn seen_at(&self, path: &str) -> Vec<Seen> {
        self.seen().into_iter().filter(|s| s.path == path).collect()
    }

    fn script(&self, credential: &str, reply: Scripted) {
        self.st().scripts.entry(credential.to_owned()).or_default().push_back(reply);
    }
}

type Shared = State<Arc<Mutex<FakeState>>>;

fn record(state: &Arc<Mutex<FakeState>>, uri: &Uri, headers: &HeaderMap, body: Bytes) {
    let headers = headers
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    state.lock().unwrap().seen.push(Seen { path: uri.path().to_owned(), headers, body });
}

fn reply(status: u16, headers: &[(String, String)], content_type: &str, body: String) -> Response {
    let mut b = Response::builder().status(status);
    if !content_type.is_empty() {
        b = b.header("content-type", content_type);
    }
    for (k, v) in headers {
        b = b.header(k.as_str(), v.as_str());
    }
    b.body(Body::from(body)).unwrap()
}

fn scripted(state: &Arc<Mutex<FakeState>>, credential: &str) -> Option<Response> {
    let s = state.lock().unwrap().scripts.get_mut(credential).and_then(VecDeque::pop_front)?;
    Some(reply(s.status, &s.headers, s.content_type, s.body))
}

/// The API key a request carries, by either scheme.
fn presented_key(headers: &HeaderMap) -> String {
    let bearer = headers.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    let x = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    bearer.or(x).unwrap_or_default().to_owned()
}

async fn or_messages(State(state): Shared, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    record(&state, &uri, &headers, body.clone());
    let key = presented_key(&headers);
    if let Some(r) = scripted(&state, &key) {
        return r;
    }
    if !key.starts_with(OR_KEY) {
        let e = json!({"error": {"type": "authentication_error", "message": "No auth credentials found"}});
        return reply(401, &[], "application/json", e.to_string());
    }
    let req: Value = serde_json::from_slice(&body).unwrap_or_default();
    let model = req["model"].as_str().unwrap_or("unknown").to_owned();
    let (cost, id) = {
        let mut s = state.lock().unwrap();
        s.next_id += 1;
        (s.cost, format!("gen-{}", s.next_id))
    };
    let mut usage = json!({"input_tokens": 1000, "output_tokens": 100});
    if let Some(c) = cost {
        usage["cost"] = json!(c);
    }
    if req["stream"].as_bool() == Some(true) {
        let start = json!({"type": "message_start", "message": {"id": id, "type": "message", "role": "assistant", "model": model, "content": [], "usage": {"input_tokens": 1000, "output_tokens": 1}}});
        let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "paid"}});
        let end = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": usage});
        let text = format!(
            "event: message_start\ndata: {start}\n\nevent: content_block_delta\ndata: {delta}\n\nevent: message_delta\ndata: {end}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        );
        reply(200, &[], "text/event-stream", text)
    } else {
        let v = json!({"id": id, "type": "message", "role": "assistant", "model": model, "content": [{"type": "text", "text": "paid"}], "usage": usage});
        reply(200, &[], "application/json", v.to_string())
    }
}

async fn or_generation(
    State(state): Shared,
    uri: Uri,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    record(&state, &uri, &headers, Bytes::new());
    let mut s = state.lock().unwrap();
    s.generation_calls += 1;
    if s.generation_calls <= s.generation_lag || !presented_key(&headers).starts_with(OR_KEY) {
        return reply(
            404,
            &[],
            "application/json",
            json!({"error": {"code": 404, "message": "not found"}}).to_string(),
        );
    }
    let v = json!({"data": {"id": q.get("id"), "total_cost": s.generation_cost}});
    reply(200, &[], "application/json", v.to_string())
}

async fn or_key(State(state): Shared, uri: Uri, headers: HeaderMap) -> Response {
    record(&state, &uri, &headers, Bytes::new());
    let daily = state.lock().unwrap().usage_daily;
    let v = json!({"data": {"label": "test", "limit": 50.0, "limit_remaining": 49.0, "usage": 1.0, "usage_daily": daily, "is_free_tier": false}});
    reply(200, &[], "application/json", v.to_string())
}

async fn codex_responses(State(state): Shared, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    record(&state, &uri, &headers, body.clone());
    let account = headers.get("chatgpt-account-id").and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
    let token = presented_key(&headers);
    if state.lock().unwrap().codex_tokens.get(&account) != Some(&token) {
        return reply(401, &[], "application/json", json!({"detail": "Unauthorized"}).to_string());
    }
    if let Some(r) = scripted(&state, &account) {
        return r;
    }
    let mut extra = state.lock().unwrap().codex_headers.clone();
    extra.push(("x-fake-account".into(), account));
    let completed = json!({"type": "response.completed", "response": {"id": "resp_1", "object": "response", "model": CODEX_MODEL, "status": "completed", "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 800}, "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 20}, "total_tokens": 1050}}});
    let text = format!(
        "event: response.created\ndata: {}\n\nevent: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {completed}\n\n",
        json!({"type": "response.created", "response": {"id": "resp_1"}}),
        json!({"type": "response.output_text.delta", "delta": "Morning"}),
    );
    reply(200, &extra, "text/event-stream", text)
}

async fn codex_models(State(state): Shared, uri: Uri, headers: HeaderMap) -> Response {
    record(&state, &uri, &headers, Bytes::new());
    reply(200, &[], "application/json", json!({"models": [{"slug": CODEX_MODEL}]}).to_string())
}

async fn codex_token(State(state): Shared, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    record(&state, &uri, &headers, body.clone());
    let req: Value = serde_json::from_slice(&body).unwrap_or_default();
    let mut s = state.lock().unwrap();
    let Some(account) = req["refresh_token"].as_str().and_then(|rt| s.codex_refresh.remove(rt)) else {
        return reply(400, &[], "application/json", json!({"error": "invalid_grant"}).to_string());
    };
    s.codex_refreshes += 1;
    let (access, refresh) =
        (format!("at-{account}-{}", s.codex_refreshes), format!("rt-{account}-{}", s.codex_refreshes));
    s.codex_tokens.insert(account.clone(), access.clone());
    s.codex_refresh.insert(refresh.clone(), account);
    let v = json!({"access_token": access, "refresh_token": refresh, "expires_in": 3600, "token_type": "Bearer"});
    reply(200, &[], "application/json", v.to_string())
}

// Accounts written into the store before poolgate starts.

fn account(id: &str, pools: &[&str], provider: Provider, kind: AccountKind) -> Account {
    Account {
        id: id.to_owned(),
        name: id.to_owned(),
        email: None,
        account_uuid: id.to_owned(),
        org_uuid: None,
        org_name: None,
        tier: None,
        pools: pools.iter().map(|p| (*p).to_owned()).collect(),
        priority: 0,
        enabled: true,
        status: AccountStatus::Ready,
        quota: QuotaState::default(),
        token_expires_at: None,
        created_at: now(),
        last_used_at: None,
        refresh_expires_at: None,
        refresh_expiry_assumed: false,
        refusal: None,
        last_probe: None,
        provider,
        kind,
        api: None,
        spend: None,
    }
}

/// Stands for the fake's base in an `upstream_base` given to `world`.
const FAKE: &str = "http://fake.invalid";

/// An OpenRouter account on the fake.
fn openrouter(daily_cap_micros: i64) -> ApiKeyConfig {
    ApiKeyConfig {
        vendor: ApiVendor::Openrouter,
        upstream_base: format!("{FAKE}/openrouter/api"),
        auth_scheme: AuthScheme::Bearer,
        models: Vec::new(),
        direct_models: Vec::new(),
        model_map: Default::default(),
        strip_request_fields: vec!["metadata".into()],
        prices: Vec::new(),
        daily_cap_micros,
    }
}

/// What is put into the store before the start.
enum Seed {
    /// An API-key account with its key.
    Paid { id: &'static str, pools: &'static [&'static str], priority: i32, api: ApiKeyConfig, key: String },
    /// A codex account whose access token the fake accepts.
    Codex { id: &'static str, pools: &'static [&'static str], priority: i32 },
    /// An anthropic subscription account that is out of quota as stored.
    Spent { id: &'static str, pools: &'static [&'static str], quota: QuotaState },
}

struct World {
    env: Env,
    fake: Fake,
    /// The server's data folder, removed once the server is gone.
    _dir: TestDir,
}

async fn world(limits: Limits, seeds: Vec<Seed>) -> World {
    let fake = Fake::start().await;
    let dir = TestDir::new("providers");
    {
        let store = Store::open(
            &dir.path().join("poolgate.db"),
            MasterKey::load_or_create(&dir.path().join("master.key")).unwrap(),
        )
        .unwrap();
        for seed in seeds {
            match seed {
                Seed::Paid { id, pools, priority, mut api, key } => {
                    let mut a = account(id, pools, Provider::Anthropic, AccountKind::ApiKey);
                    a.priority = priority;
                    if let Some(path) = api.upstream_base.strip_prefix(FAKE) {
                        api.upstream_base = format!("{}{path}", fake.base);
                    }
                    a.api = Some(api);
                    let creds = Credentials {
                        access_token: key,
                        refresh_token: String::new(),
                        expires_at: i64::MAX,
                        scopes: Vec::new(),
                    };
                    store.insert_account(&a, &creds).unwrap();
                }
                Seed::Codex { id, pools, priority } => {
                    let mut a = account(id, pools, Provider::Codex, AccountKind::Oauth);
                    a.priority = priority;
                    a.account_uuid = format!("chatgpt-{id}");
                    let access = format!("at-{}-0", a.account_uuid);
                    let refresh = format!("rt-{}-0", a.account_uuid);
                    {
                        let mut s = fake.st();
                        s.codex_tokens.insert(a.account_uuid.clone(), access.clone());
                        s.codex_refresh.insert(refresh.clone(), a.account_uuid.clone());
                    }
                    a.token_expires_at = Some(now() + 3600);
                    let creds = Credentials {
                        access_token: access,
                        refresh_token: refresh,
                        expires_at: now() + 3600,
                        scopes: Vec::new(),
                    };
                    store.insert_account(&a, &creds).unwrap();
                }
                Seed::Spent { id, pools, quota } => {
                    let mut a = account(id, pools, Provider::Anthropic, AccountKind::Oauth);
                    a.quota = quota;
                    a.token_expires_at = Some(now() + 3600);
                    let creds = Credentials {
                        access_token: "unused".into(),
                        refresh_token: "unused".into(),
                        expires_at: now() + 3600,
                        scopes: Vec::new(),
                    };
                    store.insert_account(&a, &creds).unwrap();
                }
            }
        }
    }
    let mock = pg_mock::start("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let mut cfg = config(&mock, dir.data_dir(), limits);
    cfg.endpoints.codex.api_base = fake.base.clone();
    cfg.endpoints.codex.token_url = format!("{}/codex/oauth/token", fake.base);
    let gate = poolgate::start(cfg).await.unwrap();
    let token = gate.new_admin_token.clone().expect("a fresh store issues an admin token");
    let http = pg_upstream::http_client("poolgate-e2e").unwrap();
    World { env: Env { mock, gate, token, http }, fake, _dir: dir }
}

fn key_of(id: &str) -> String {
    format!("{OR_KEY}-{id}")
}

/// A subscription account benched until `until`.
fn benched(id: &'static str, until: i64) -> Seed {
    Seed::Spent { id, pools: &["default"], quota: QuotaState { blocked_until: Some(until), ..QuotaState::default() } }
}

/// Creates a key; returns its presented form.
async fn key(env: &Env, name: &str, route: &[&str], allow_paid: bool, cap_usd: Option<f64>) -> String {
    let body = json!({"name": name, "route": route, "allow_paid": allow_paid, "paid_daily_cap_usd": cap_usd});
    let (s, v) = env.api(reqwest::Method::POST, "/api/keys", Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["key"]["allow_paid"], allow_paid, "{v}");
    v["presented"].as_str().unwrap().to_owned()
}

/// The ledger row matching `pred` once it is there.
async fn row_where(env: &Env, pred: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..250 {
        let rows = env.get("/api/requests?limit=500").await;
        if let Some(r) = rows.as_array().unwrap().iter().find(|r| pred(r)) {
            return r.clone();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no ledger row matched; rows: {}", env.get("/api/requests?limit=500").await);
}

fn header<'a>(r: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    r.headers().get(name).and_then(|v| v.to_str().ok())
}

async fn codex_send(env: &Env, presented: &str, body: &[u8], session: Option<&str>) -> reqwest::Response {
    let mut req = env
        .http
        .post(env.data(&format!("/d/{presented}/backend-api/codex/responses")))
        .header("authorization", "Bearer laptop-own-chatgpt-token")
        .header("chatgpt-account-id", "laptop-own-account")
        .header("content-type", "application/json")
        .header("user-agent", "codex_cli_rs/0.166.0")
        .header("accept-encoding", "gzip, deflate, br, zstd")
        .body(body.to_vec());
    if let Some(s) = session {
        req = req.header("session-id", s);
    }
    req.send().await.unwrap()
}

fn codex_body(model: &str) -> Vec<u8> {
    // Spacing and key order the client chose, which a re-serialization would lose.
    format!("{{ \"model\" : \"{model}\",\"stream\":true,  \"input\":[{{\"role\":\"user\",\"content\":\"Morning\"}}],\"instructions\":\"x\" }}")
        .into_bytes()
}

// The hello answer.

#[tokio::test]
async fn hello_names_the_server_and_the_key() {
    let env = Env::start().await;
    let (_, presented) = env.key("desk-pc", None, &["default"]).await;

    let r = env.http.get(env.data(&format!("/d/{presented}/api/hello"))).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v, json!({"ok": true, "poolgate": env!("CARGO_PKG_VERSION"), "key": "desk-pc"}));

    let r = env.http.head(env.data(&format!("/d/{presented}/api/hello"))).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.bytes().await.unwrap().is_empty());

    let r = env.http.get(env.data("/d/0123456789.nope/api/hello")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "invalid_request_error");
}

// Unknown device paths.

#[tokio::test]
async fn unknown_backend_api_paths_are_404_in_the_codex_shape() {
    let w = world(Limits::default(), vec![Seed::Codex { id: "cx1", pools: &["default"], priority: 0 }]).await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    for (method, path) in [
        (reqwest::Method::POST, "/backend-api/codex/other"),
        (reqwest::Method::GET, "/backend-api/wham/usage"),
        (reqwest::Method::GET, "/backend-api/codex/responses"),
        (reqwest::Method::POST, "/backend-api/codex/models"),
    ] {
        let r = env.http.request(method, env.data(&format!("/d/{presented}{path}"))).body("{}").send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
        let v: Value = r.json().await.unwrap();
        assert!(v.get("type").is_none(), "{v}");
        assert_eq!(v["error"]["type"], "not_found_error", "{path}");
    }
    assert!(w.fake.seen().is_empty(), "nothing reached the backend");

    // The listed codex paths are forwarded, the query string included.
    let r = env
        .http
        .get(env.data(&format!("/d/{presented}/backend-api/codex/models?client_version=0.166.0")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen = w.fake.seen_at("/backend-api/codex/models");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].header("chatgpt-account-id"), Some("chatgpt-cx1"));
}

// The answer when every account is out.

#[tokio::test]
async fn the_exhausted_answer_names_the_return_time() {
    let until = now() + 7200;
    let w = world(Limits::default(), vec![benched("alpha", until)]).await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    let r = env.send(&presented, "claude-sonnet-4-5", true, "s1").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: i64 = header(&r, "retry-after").unwrap().parse().unwrap();
    assert!((7190..=7200).contains(&retry), "{retry}");
    assert_eq!(header(&r, "anthropic-ratelimit-unified-status"), Some("rejected"));
    let reset: i64 = header(&r, "anthropic-ratelimit-unified-reset").unwrap().parse().unwrap();
    assert!((until - 1..=until + 1).contains(&reset), "{reset} vs {until}");
    assert_eq!(header(&r, "anthropic-ratelimit-unified-representative-claim"), Some("seven_day"));
    // A bench names no window: the claim is the default one, and no window's own headers
    // are sent.
    for h in ["anthropic-ratelimit-unified-7d-status", "anthropic-ratelimit-unified-5h-status"] {
        assert!(header(&r, h).is_none(), "{h}");
    }
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "rate_limit_error");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("poolgate: every account of pools [default] is out of quota; the first one is back at 20"),
        "{message}"
    );
    assert!(message.ends_with('Z'), "{message}");
    assert!(env.seen().is_empty(), "no upstream call");
}

#[tokio::test]
async fn the_exhausted_answer_without_a_known_return_time() {
    let mut quota = QuotaState::default();
    quota.seven_day.utilization = Some(1.0);
    quota.seven_day.status = Some("rejected".into());
    let w = world(Limits::default(), vec![Seed::Spent { id: "alpha", pools: &["default"], quota }]).await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    let r = env.send(&presented, "claude-sonnet-4-5", false, "s1").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    for h in [
        "retry-after",
        "anthropic-ratelimit-unified-status",
        "anthropic-ratelimit-unified-reset",
        "anthropic-ratelimit-unified-7d-status",
        "anthropic-ratelimit-unified-7d-reset",
    ] {
        assert!(header(&r, h).is_none(), "{h}");
    }
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "poolgate: every account of pools [default] is out of quota");
}

#[tokio::test]
async fn a_codex_client_gets_the_exhausted_answer_in_its_own_shape() {
    let until = now() + 600;
    let w = world(Limits::default(), vec![Seed::Codex { id: "cx1", pools: &["default"], priority: 0 }]).await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    // Bench the account through a spent weekly window.
    w.fake.script(
        "chatgpt-cx1",
        Scripted {
            status: 429,
            headers: vec![
                ("x-codex-primary-used-percent".into(), "100".into()),
                ("x-codex-primary-window-minutes".into(), "10080".into()),
                ("x-codex-primary-reset-at".into(), until.to_string()),
            ],
            content_type: "application/json",
            body: json!({"error": {"type": "usage_limit_reached", "message": "limit"}}).to_string(),
        },
    );
    let r = codex_send(env, &presented, &codex_body(CODEX_MODEL), None).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: i64 = header(&r, "retry-after").unwrap().parse().unwrap();
    assert!((590..=600).contains(&retry), "{retry}");
    assert!(header(&r, "anthropic-ratelimit-unified-status").is_none());
    let v: Value = r.json().await.unwrap();
    assert!(v.get("type").is_none(), "{v}");
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert!((until - 1..=until + 1).contains(&v["error"]["resets_at"].as_i64().unwrap()), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("is out of quota; the first one is back at"), "{v}");
}

// Codex inference.

#[tokio::test]
async fn codex_inference_streams_untouched_and_books_cached_tokens() {
    let w = world(
        Limits::default(),
        vec![
            Seed::Codex { id: "cx1", pools: &["default"], priority: 0 },
            Seed::Codex { id: "cx2", pools: &["default"], priority: 0 },
        ],
    )
    .await;
    let env = &w.env;
    let reset = now() + 5 * 86_400;
    w.fake.st().codex_headers = vec![
        ("x-codex-primary-used-percent".into(), "25".into()),
        ("x-codex-primary-window-minutes".into(), "10080".into()),
        ("x-codex-primary-reset-at".into(), reset.to_string()),
        ("x-codex-secondary-used-percent".into(), "0".into()),
        ("x-codex-secondary-window-minutes".into(), "0".into()),
        ("x-codex-plan-type".into(), "pro".into()),
    ];
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;

    let body = codex_body(CODEX_MODEL);
    let r = codex_send(env, &presented, &body, Some("sess-1")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(header(&r, "content-type").unwrap().starts_with("text/event-stream"));
    let served_by = header(&r, "x-fake-account").unwrap().to_owned();
    let text = r.text().await.unwrap();
    assert!(text.contains("response.completed"), "{text}");

    let seen = w.fake.seen_at("/backend-api/codex/responses");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body.as_ref(), body.as_slice(), "the body is forwarded byte for byte");
    assert_eq!(seen[0].header("chatgpt-account-id"), Some(served_by.as_str()));
    assert_eq!(seen[0].header("authorization"), Some(format!("Bearer at-{served_by}-0").as_str()));
    assert_eq!(seen[0].header("session-id"), Some("sess-1"));
    assert_eq!(seen[0].header("user-agent"), Some("codex_cli_rs/0.166.0"));
    assert_eq!(seen[0].header("accept-encoding"), Some("identity"), "the answer comes uncompressed");

    let row = row_where(env, |r| r["key_id"] == key_id.as_str()).await;
    assert_eq!(row["provider"], "codex");
    assert_eq!(row["path"], "/backend-api/codex/responses");
    assert_eq!(row["status"], 200);
    assert_eq!(row["paid"], false);
    assert!(row["error"].is_null(), "{row}");
    assert_eq!(row["model"], CODEX_MODEL);
    assert_eq!(row["session_id"], "sess-1");
    assert_eq!(
        row["usage"],
        json!({"input_tokens": 200, "output_tokens": 50, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 800})
    );

    // The quota the headers carried is kept on the account.
    let id = served_by.strip_prefix("chatgpt-").unwrap();
    let view = env.account(id).await;
    assert_eq!(view["provider"], "codex");
    assert_eq!(view["tier"], "pro", "{view}");
    assert_eq!(view["quota"]["session_window"], false, "{view}");
    assert_eq!(view["quota"]["seven_day"]["utilization"], 0.25, "{view}");
    assert_eq!(view["quota"]["seven_day"]["resets_at"], reset);

    // The session stays on its account.
    for _ in 0..4 {
        let r = codex_send(env, &presented, &body, Some("sess-1")).await;
        assert_eq!(header(&r, "x-fake-account"), Some(served_by.as_str()));
        r.bytes().await.unwrap();
    }
}

/// Codex answers whose usage the tap has to look for: an event stream sent with no content
/// type whose terminal event is `response.done`, the usage on the terminal event itself, a
/// non-streamed body above 1 MiB, and an answer with no usage at all, which books 0 tokens.
#[tokio::test]
async fn codex_usage_is_read_from_every_form_of_answer() {
    let w = world(Limits::default(), vec![Seed::Codex { id: "cx1", pools: &["default"], priority: 0 }]).await;
    let env = &w.env;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;
    let usage = json!({"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 800}, "output_tokens": 50,
        "output_tokens_details": {"reasoning_tokens": 20}, "total_tokens": 1050});
    let booked = json!({"input_tokens": 200, "output_tokens": 50, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 800});
    let sse = |terminal: Value| {
        let delta = json!({"type": "response.output_text.delta", "delta": "Morning"});
        format!(
            "event: response.output_text.delta
data: {delta}

event: {}
data: {terminal}

",
            terminal["type"].as_str().unwrap()
        )
    };
    let answers = [
        Scripted {
            status: 200,
            headers: Vec::new(),
            content_type: "",
            body: sse(json!({"type": "response.done", "response": {"model": CODEX_MODEL, "usage": usage}})),
        },
        Scripted {
            status: 200,
            headers: Vec::new(),
            content_type: "text/event-stream; charset=utf-8",
            body: sse(json!({"type": "response.completed", "model": CODEX_MODEL, "usage": usage})),
        },
        Scripted::json(
            200,
            json!({"object": "response", "model": CODEX_MODEL, "output": [{"text": "x".repeat(2 << 20)}], "usage": usage}),
        ),
        Scripted {
            status: 200,
            headers: Vec::new(),
            content_type: "text/event-stream",
            body: sse(json!({"type": "response.completed", "response": {"model": CODEX_MODEL, "usage": null}})),
        },
    ];
    let count = answers.len();
    for (i, answer) in answers.into_iter().enumerate() {
        w.fake.script("chatgpt-cx1", answer);
        let r = codex_send(env, &presented, &codex_body(CODEX_MODEL), Some(&format!("form-{i}"))).await;
        assert_eq!(r.status(), StatusCode::OK, "answer {i}");
        r.bytes().await.unwrap();
        let row =
            row_where(env, |r| r["key_id"] == key_id.as_str() && r["session_id"] == format!("form-{i}").as_str()).await;
        assert_eq!(row["status"], 200, "answer {i}: {row}");
        assert!(row["error"].is_null(), "answer {i}: {row}");
        let want = if i + 1 == count {
            json!({"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0})
        } else {
            booked.clone()
        };
        assert_eq!(row["usage"], want, "answer {i}: {row}");
    }
}

#[tokio::test]
async fn a_codex_429_on_a_spent_window_benches_and_fails_over() {
    let w = world(
        Limits::default(),
        vec![
            Seed::Codex { id: "cx1", pools: &["default"], priority: 0 },
            Seed::Codex { id: "cx2", pools: &["default"], priority: 1 },
        ],
    )
    .await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let reset = now() + 3 * 86_400;
    w.fake.script(
        "chatgpt-cx1",
        Scripted {
            status: 429,
            headers: vec![
                ("x-codex-primary-used-percent".into(), "100".into()),
                ("x-codex-primary-window-minutes".into(), "10080".into()),
                ("x-codex-primary-reset-at".into(), reset.to_string()),
            ],
            content_type: "application/json",
            body: json!({"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached"}})
                .to_string(),
        },
    );
    let r = codex_send(env, &presented, &codex_body(CODEX_MODEL), Some("s")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header(&r, "x-fake-account"), Some("chatgpt-cx2"));
    r.bytes().await.unwrap();

    let cx1 = env.account("cx1").await;
    assert_eq!(cx1["state"], "exhausted", "{cx1}");
    assert_eq!(cx1["state_until"], reset);
}

#[tokio::test]
async fn a_model_the_plan_does_not_serve_is_denied_and_relayed() {
    let w = world(Limits::default(), vec![Seed::Codex { id: "cx1", pools: &["default"], priority: 0 }]).await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let refusal = json!({"detail": "The 'gpt-x' model is not supported when using Codex with a ChatGPT account."});
    w.fake.script("chatgpt-cx1", Scripted::json(400, refusal.clone()));

    let r = codex_send(env, &presented, &codex_body("gpt-x"), None).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v, refusal, "the backend's own answer is relayed");
    let view = env.account("cx1").await;
    assert!(view["model_denied"]["gpt-x"].as_i64().is_some(), "{view}");

    // The account now sits the model out; other models still go to it.
    let r = codex_send(env, &presented, &codex_body("gpt-x"), None).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "The 'gpt-x' model is not supported when using Codex with a ChatGPT account.");
    assert_eq!(w.fake.seen_at("/backend-api/codex/responses").len(), 1);
    let r = codex_send(env, &presented, &codex_body(CODEX_MODEL), None).await;
    assert_eq!(r.status(), StatusCode::OK);

    // Another 400 is the request's own and is relayed as it is.
    w.fake.script("chatgpt-cx1", Scripted::json(400, json!({"detail": "Unsupported parameter: foo"})));
    let r = codex_send(env, &presented, &codex_body(CODEX_MODEL), None).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(env.account("cx1").await["state"], "ready");
}

#[tokio::test]
async fn a_denied_model_fails_over_to_another_codex_account() {
    let w = world(
        Limits::default(),
        vec![
            Seed::Codex { id: "cx1", pools: &["default"], priority: 0 },
            Seed::Codex { id: "cx2", pools: &["default"], priority: 1 },
        ],
    )
    .await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let refusal = json!({"error": {"type": "invalid_request_error", "message": "The 'gpt-x' model is not supported when using Codex with a ChatGPT account."}});
    w.fake.script("chatgpt-cx1", Scripted::json(400, refusal));
    let r = codex_send(env, &presented, &codex_body("gpt-x"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header(&r, "x-fake-account"), Some("chatgpt-cx2"));
}

#[tokio::test]
async fn a_codex_401_refreshes_the_token_and_retries() {
    let limits = Limits { forced_refresh_floor: Duration::ZERO, ..Limits::default() };
    let w = world(limits, vec![Seed::Codex { id: "cx1", pools: &["default"], priority: 0 }]).await;
    let env = &w.env;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    // The backend stops taking the stored token.
    w.fake.st().codex_tokens.insert("chatgpt-cx1".into(), "revoked".into());

    let r = codex_send(env, &presented, &codex_body(CODEX_MODEL), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();
    let seen = w.fake.seen();
    let paths: Vec<&str> = seen.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths, ["/backend-api/codex/responses", "/codex/oauth/token", "/backend-api/codex/responses"]);
    let token_call = &seen[1];
    assert!(token_call.header("user-agent").unwrap().starts_with("poolgate/"), "{token_call:?}");
    assert_eq!(token_call.json()["grant_type"], "refresh_token");
    assert_eq!(seen[2].header("authorization"), Some("Bearer at-chatgpt-cx1-1"));
    assert_eq!(env.account("cx1").await["state"], "ready");
}

// Paid accounts.

#[tokio::test]
async fn paid_accounts_serve_only_keys_that_allow_them() {
    let mut api = openrouter(50_000_000);
    api.model_map.insert("claude-sonnet-5".into(), "anthropic/claude-sonnet-5".into());
    let w = world(
        Limits::default(),
        vec![
            benched("alpha", now() + 3600),
            Seed::Paid { id: "or1", pools: &["default"], priority: 0, api, key: key_of("or1") },
        ],
    )
    .await;
    let env = &w.env;
    w.fake.st().cost = Some(0.0123);

    let free = key(env, "free", &["default"], false, None).await;
    let r = env.send(&free, "claude-sonnet-5", true, "s1").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "a key without allow_paid stays on the subscriptions");
    assert_eq!(header(&r, "anthropic-ratelimit-unified-status"), Some("rejected"));
    assert!(w.fake.seen_at("/openrouter/api/v1/messages").is_empty());

    let paying = key(env, "paying", &["default"], true, None).await;
    let r = env.send(&paying, "claude-sonnet-5", true, "s2").await;
    assert_eq!(r.status(), StatusCode::OK);
    let text = r.text().await.unwrap();
    assert!(text.contains("message_stop"), "{text}");

    let seen = w.fake.seen_at("/openrouter/api/v1/messages");
    assert_eq!(seen.len(), 1);
    let sent = seen[0].json();
    assert_eq!(sent["model"], "anthropic/claude-sonnet-5", "the model map applies");
    assert!(sent.get("metadata").is_none(), "metadata is stripped: {sent}");
    assert_eq!(seen[0].header("authorization"), Some(format!("Bearer {}", key_of("or1")).as_str()));
    assert!(seen[0].header("x-api-key").is_none());

    let row = row_where(env, |r| r["account_id"] == "or1" && r["status"] == 200).await;
    assert_eq!(row["paid"], true);
    assert_eq!(row["provider"], "anthropic");
    assert_eq!(row["cost_source"], "reported");
    assert_eq!(row["cost_micros"], 12_300);
    assert_eq!(row["cost_usd"], 0.0123);
    assert_eq!(row["model"], "anthropic/claude-sonnet-5");

    // count_tokens never goes to a paid account.
    let r = env
        .http
        .post(env.data(&format!("/d/{paying}/v1/messages/count_tokens")))
        .header("content-type", "application/json")
        .body(json!({"model": "claude-sonnet-5", "messages": []}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(w.fake.seen_at("/openrouter/api/v1/messages").len(), 1);
}

#[tokio::test]
async fn a_custom_backend_gets_the_body_as_sent_and_its_own_key_header() {
    let api = ApiKeyConfig {
        vendor: ApiVendor::Custom,
        upstream_base: format!("{FAKE}/openrouter/api"),
        auth_scheme: AuthScheme::XApiKey,
        models: vec!["claude-*".into()],
        direct_models: Vec::new(),
        model_map: Default::default(),
        strip_request_fields: Vec::new(),
        prices: vec![PriceRule {
            pattern: "claude-*".into(),
            input: 3_000_000,
            output: 15_000_000,
            cache_read: 0,
            cache_write: 0,
        }],
        daily_cap_micros: 50_000_000,
    };
    let w = world(
        Limits::default(),
        vec![
            benched("alpha", now() + 3600),
            Seed::Paid { id: "cu1", pools: &["default"], priority: 0, api, key: key_of("cu1") },
        ],
    )
    .await;
    let env = &w.env;
    let paying = key(env, "paying", &["default"], true, None).await;

    let body = Env::message_body("claude-sonnet-5", false, "s1").to_string();
    let r = env.send_body(&paying, "s1", body.clone()).await;
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();
    let seen = w.fake.seen_at("/openrouter/api/v1/messages");
    assert_eq!(seen[0].body.as_ref(), body.as_bytes(), "no uuid rewrite reaches a third party");
    assert_eq!(seen[0].header("x-api-key"), Some(key_of("cu1").as_str()));
    assert!(seen[0].header("authorization").is_none());

    // Priced from the tokens: 1000 in at 3 USD/M plus 100 out at 15 USD/M.
    let row = row_where(env, |r| r["account_id"] == "cu1").await;
    assert_eq!((row["cost_source"].as_str(), row["cost_micros"].as_i64()), (Some("priced"), Some(4_500)));

    // A model the account does not serve stays off it.
    let r = env.send(&paying, "gpt-5", false, "s2").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn the_cost_comes_from_the_generation_record_after_a_lag() {
    let limits = Limits {
        generation_retry_delays: [Duration::from_millis(100), Duration::from_millis(300), Duration::from_millis(600)],
        ..Limits::default()
    };
    let w = paid_world(limits, 50_000_000).await;
    let env = &w.env;
    {
        let mut s = w.fake.st();
        s.cost = None;
        s.generation_lag = 1;
        s.generation_cost = 0.0042;
    }
    let paying = key(env, "paying", &["default"], true, None).await;
    let r = env.send(&paying, "claude-sonnet-5", true, "s1").await;
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();

    let row = row_where(env, |r| r["account_id"] == "or1" && r["cost_source"] == "generation").await;
    assert_eq!(row["cost_micros"], 4_200);
    let calls = w.fake.seen_at("/openrouter/api/v1/generation");
    assert_eq!(calls.len(), 2, "one lagging reading, then the record");
    for c in &calls {
        assert!(c.header("user-agent").unwrap().starts_with("poolgate/"), "{c:?}");
        assert_eq!(c.header("authorization"), Some(format!("Bearer {}", key_of("or1")).as_str()));
    }
    // The cost counts towards the key's spend today.
    let keys = env.get("/api/keys").await;
    let k = keys.as_array().unwrap().iter().find(|k| k["name"] == "paying").unwrap();
    assert_eq!(k["paid_spent_today_usd"], 0.0042, "{k}");
}

/// A world with the subscription `alpha` benched for an hour in pool `default`, and the
/// OpenRouter account `or1` in pools `default` and `paid`.
async fn paid_world(limits: Limits, account_cap_micros: i64) -> World {
    let api = ApiKeyConfig { direct_models: vec!["openai/*".into()], ..openrouter(account_cap_micros) };
    world(
        limits,
        vec![
            benched("alpha", now() + 3600),
            Seed::Paid { id: "or1", pools: &["default", "paid"], priority: 0, api, key: key_of("or1") },
        ],
    )
    .await
}

fn assert_spend_limit(r: &reqwest::Response, now: i64) {
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let midnight = (now / 86_400 + 1) * 86_400;
    let retry: i64 = header(r, "retry-after").unwrap().parse().unwrap();
    assert!((midnight - now - 2..=midnight - now).contains(&retry), "{retry}");
    assert_eq!(header(r, "anthropic-ratelimit-unified-status"), Some("rejected"));
    assert_eq!(header(r, "anthropic-ratelimit-unified-reset"), Some(midnight.to_string().as_str()));
}

#[tokio::test]
async fn the_account_cap_stops_paid_requests_until_utc_midnight() {
    let w = paid_world(Limits::default(), 10_000).await;
    let env = &w.env;
    w.fake.st().cost = Some(0.02);
    let paying = key(env, "paying", &["paid"], true, None).await;
    assert_eq!(env.ok(&paying, "claude-sonnet-5", "s1").await, StatusCode::OK);
    row_where(env, |r| r["account_id"] == "or1" && r["cost_micros"] == 20_000).await;

    // Only the cap keeps the request from the paid account.
    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_spend_limit(&r, now());
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert_eq!(v["error"]["message"], "poolgate: daily spend limit reached (account)");
    assert_eq!(w.fake.seen_at("/openrouter/api/v1/messages").len(), 1);

    // With the subscriptions out too, the answer is theirs: back when the first one is.
    let both = key(env, "both", &["default"], true, None).await;
    let r = env.send(&both, "claude-sonnet-5", false, "s2").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: i64 = header(&r, "retry-after").unwrap().parse().unwrap();
    assert!((3590..=3600).contains(&retry), "{retry}");
    let v: Value = r.json().await.unwrap();
    assert!(v["error"]["message"].as_str().unwrap().contains("is out of quota"), "{v}");
}

#[tokio::test]
async fn the_key_cap_stops_paid_requests_until_utc_midnight() {
    let w = paid_world(Limits::default(), 50_000_000).await;
    let env = &w.env;
    w.fake.st().cost = Some(0.02);
    let paying = key(env, "paying", &["paid"], true, Some(0.01)).await;
    let other = key(env, "other", &["paid"], true, None).await;
    assert_eq!(env.ok(&paying, "claude-sonnet-5", "s1").await, StatusCode::OK);
    row_where(env, |r| r["account_id"] == "or1" && r["cost_micros"] == 20_000).await;

    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_spend_limit(&r, now());
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "poolgate: daily spend limit reached (key)");
    // Another key still has its own budget.
    assert_eq!(env.ok(&other, "claude-sonnet-5", "s2").await, StatusCode::OK);
}

#[tokio::test]
async fn direct_models_go_straight_to_the_paid_account() {
    let w = paid_world(Limits::default(), 50_000_000).await;
    let env = &w.env;
    env.sign_in("bravo", &["default"]).await;
    let paying = key(env, "paying", &["default"], true, None).await;

    assert_eq!(env.ok(&paying, "openai/gpt-5", "s1").await, StatusCode::OK);
    assert_eq!(w.fake.seen_at("/openrouter/api/v1/messages").len(), 1);
    assert!(env.seen().is_empty(), "the subscription was not tried");
    // Other models stay on the subscription.
    assert_eq!(env.ok(&paying, "claude-sonnet-4-5", "s2").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["bravo"]);
    assert_eq!(w.fake.seen_at("/openrouter/api/v1/messages").len(), 1);
    // A key that does not allow paid accounts sends the slug to the subscriptions.
    let free = key(env, "free", &["default"], false, None).await;
    env.ok(&free, "openai/gpt-5", "s3").await;
    assert_eq!(w.fake.seen_at("/openrouter/api/v1/messages").len(), 1);
}

#[tokio::test]
async fn a_402_benches_the_paid_account_until_utc_midnight() {
    let w = paid_world(Limits::default(), 50_000_000).await;
    let env = &w.env;
    let paying = key(env, "paying", &["default"], true, None).await;
    w.fake.script(
        &key_of("or1"),
        Scripted::json(402, json!({"error": {"code": 402, "message": "Insufficient credits"}})),
    );

    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY, "nothing else could serve");
    let view = env.account("or1").await;
    assert_eq!(view["state"], "exhausted", "{view}");
    assert_eq!(view["state_until"], (now() / 86_400 + 1) * 86_400);
    assert_eq!(view["refusal"]["code"], "http_402");
    // poolgate answered, after a refusal nobody bills: the row is not a paid one.
    let row = row_where(env, |r| r["status"] == 502).await;
    assert_eq!((row["paid"].as_bool(), row["cost_usd"].is_null()), (Some(false), true), "{row}");
}

#[tokio::test]
async fn a_403_budget_benches_and_a_403_guardrail_is_relayed() {
    let w = paid_world(Limits::default(), 50_000_000).await;
    let env = &w.env;
    let paying = key(env, "paying", &["default"], true, None).await;

    let guardrail = json!({"error": {"type": "permission_error", "message": "Request blocked by the content policy"}});
    w.fake.script(&key_of("or1"), Scripted::json(403, guardrail.clone()));
    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(r.json::<Value>().await.unwrap(), guardrail);
    assert_eq!(env.account("or1").await["state"], "ready");

    let budget = json!({"error": {"type": "permission_error", "message": "Key budget limit exceeded"}});
    w.fake.script(&key_of("or1"), Scripted::json(403, budget));
    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let view = env.account("or1").await;
    assert_eq!(view["state"], "exhausted", "{view}");
    assert_eq!(view["state_until"], (now() / 86_400 + 1) * 86_400);
}

#[tokio::test]
async fn a_401_marks_the_key_refused_without_a_refresh() {
    let w = paid_world(Limits::default(), 50_000_000).await;
    let env = &w.env;
    let paying = key(env, "paying", &["default"], true, None).await;
    w.fake.script(&key_of("or1"), Scripted::json(401, json!({"error": {"code": 401, "message": "User not found."}})));

    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let view = env.account("or1").await;
    assert_eq!(view["state"], "needs_login", "{view}");
    assert_eq!(view["refusal"]["code"], "invalid_api_key");
    assert_eq!(view["refusal"]["message"], "User not found.");
    assert_eq!(w.fake.seen_at("/openrouter/api/v1/messages").len(), 1, "a key is never retried");
    assert_eq!(env.mock.control.token_calls(), 0, "no token endpoint is called");
}

#[tokio::test]
async fn a_paid_429_is_relayed_and_the_account_stays() {
    let w = paid_world(Limits::default(), 50_000_000).await;
    let env = &w.env;
    let paying = key(env, "paying", &["default"], true, None).await;
    w.fake.script(
        &key_of("or1"),
        Scripted {
            status: 429,
            headers: vec![
                ("retry-after".into(), "3".into()),
                ("anthropic-ratelimit-unified-status".into(), "rejected".into()),
            ],
            content_type: "application/json",
            body: json!({"error": {"code": 429, "message": "Rate limit exceeded"}}).to_string(),
        },
    );
    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&r, "retry-after"), Some("3"));
    assert_eq!(env.account("or1").await["state"], "ready");
    assert_eq!(env.ok(&paying, "claude-sonnet-5", "s1").await, StatusCode::OK);
}

#[tokio::test]
async fn the_spend_is_read_at_start_and_after_paid_requests() {
    let w = paid_world(Limits::default(), 50_000_000).await;
    let env = &w.env;
    let readings = || w.fake.seen_at("/openrouter/api/v1/key");
    for _ in 0..250 {
        if !readings().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first = readings();
    assert_eq!(first.len(), 1, "one reading at start");
    assert!(first[0].header("user-agent").unwrap().starts_with("poolgate/"), "{:?}", first[0]);
    assert_eq!(first[0].header("authorization"), Some(format!("Bearer {}", key_of("or1")).as_str()));

    // After a paid request, once per interval whatever the number of requests.
    let paying = key(env, "paying", &["paid"], true, None).await;
    for s in ["s1", "s2", "s3"] {
        assert_eq!(env.ok(&paying, "claude-sonnet-5", s).await, StatusCode::OK);
    }
    for _ in 0..250 {
        if readings().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(readings().len(), 2);
}

#[tokio::test]
async fn a_provider_reading_above_the_cap_keeps_the_account_out() {
    let w = paid_world(Limits::default(), 400_000).await;
    let env = &w.env;
    w.fake.st().usage_daily = 0.5;
    // The reading at start may have run before the figure was set: read again on demand.
    let (s, v) = env.api(reqwest::Method::POST, "/api/accounts/or1/probe", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let paying = key(env, "paying", &["paid"], true, None).await;
    let r = env.send(&paying, "claude-sonnet-5", false, "s1").await;
    assert_spend_limit(&r, now());
    assert!(w.fake.seen_at("/openrouter/api/v1/messages").is_empty());
}

/// Collects what a tracing subscriber writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn an_unknown_backend_api_path_logs_one_line() {
    // A process-wide subscriber: the other tests of this file log into it too, so only the
    // lines naming this test's own path are looked at.
    let logs = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("no other test sets a global subscriber");
    let env = Env::start().await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;

    let r = env
        .http
        .post(env.data(&format!("/d/{presented}/backend-api/codex/unserved-log?secret=yes")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("/backend-api/codex/unserved-log")).collect();
    assert_eq!(lines.len(), 1, "{text}");
    let line = lines[0];
    assert!(
        line.contains("INFO") && line.contains("POST") && line.contains("404") && line.contains("does not serve"),
        "{line}"
    );
    assert!(!line.contains("secret") && !line.contains(&presented) && !line.contains(&key_id), "{line}");
}
