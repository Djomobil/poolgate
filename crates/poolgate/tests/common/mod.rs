//! The end-to-end harness shared by the test files of this directory: pg-mock as the
//! upstream, poolgate in-process, real HTTP on 127.0.0.1.

// Each test file compiles this module on its own and uses only part of it.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pg_mock::{MockUpstream, SeenRequest};
use pg_upstream::Endpoints;
use poolgate::{Limits, Running, ServerConfig};
use reqwest::StatusCode;
use serde_json::{Value, json};

pub const LAPTOP_UA: &str = "claude-cli/9.9.9 (external, cli)";
pub const LAPTOP_UUID: &str = "99999999-9999-4999-8999-999999999999";

pub struct Env {
    pub mock: MockUpstream,
    pub gate: Running,
    pub token: String,
    pub http: reqwest::Client,
}

pub fn config(mock: &MockUpstream, data_dir: Option<std::path::PathBuf>, limits: Limits) -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        admin_listen: "127.0.0.1:0".parse().unwrap(),
        data_dir,
        endpoints: Endpoints::mock(&mock.base_url),
        mock: true,
        public_url: None,
        trusted_proxies: Vec::new(),
        master_key_file: None,
        limits,
    }
}

impl Env {
    pub async fn start() -> Env {
        Self::start_with(Limits::default(), None).await
    }

    pub async fn start_with(limits: Limits, data_dir: Option<std::path::PathBuf>) -> Env {
        Self::start_full(limits, data_dir, &[]).await
    }

    /// A server that reads `X-Forwarded-For` from peers inside `trusted`, on an in-memory store.
    pub async fn start_trusting(limits: Limits, trusted: &[&str]) -> Env {
        Self::start_full(limits, None, trusted).await
    }

    async fn start_full(limits: Limits, data_dir: Option<std::path::PathBuf>, trusted: &[&str]) -> Env {
        let mock = pg_mock::start("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let mut config = config(&mock, data_dir, limits);
        config.trusted_proxies = trusted.iter().map(|r| r.parse().unwrap()).collect();
        let gate = poolgate::start(config).await.unwrap();
        let token = gate.new_admin_token.clone().expect("a fresh store issues an admin token");
        let http = pg_upstream::http_client("poolgate-e2e").unwrap();
        Env { mock, gate, token, http }
    }

    pub fn admin(&self, path: &str) -> String {
        format!("http://{}{path}", self.gate.admin_addr)
    }

    pub fn data(&self, path: &str) -> String {
        format!("http://{}{path}", self.gate.addr)
    }

    pub async fn api(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = self.http.request(method, self.admin(path)).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        let v = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap() };
        (status, v)
    }

    pub async fn get(&self, path: &str) -> Value {
        let (s, v) = self.api(reqwest::Method::GET, path, None).await;
        assert_eq!(s, StatusCode::OK, "GET {path}: {v}");
        v
    }

    /// Opens the window in which laptops may file key requests, for 10 minutes.
    pub async fn open_key_requests(&self) -> Value {
        let (s, v) = self.api(reqwest::Method::POST, "/api/enrollments/window", Some(json!({}))).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["accepting"], true, "{v}");
        v
    }

    pub async fn patch(&self, path: &str, body: Value) -> Value {
        let (s, v) = self.api(reqwest::Method::PATCH, path, Some(body)).await;
        assert_eq!(s, StatusCode::OK, "PATCH {path}: {v}");
        v
    }

    /// Signs the mock account in exactly as the UI does; returns the account view.
    pub async fn sign_in(&self, name: &str, pools: &[&str]) -> Value {
        self.mock.control.add_account(name);
        let (s, start) = self.api(reqwest::Method::POST, "/api/accounts/login/start", Some(json!({}))).await;
        assert_eq!(s, StatusCode::OK, "{start}");
        let url = url::Url::parse(start["authorize_url"].as_str().unwrap()).unwrap();
        let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
        let code = self.mock.control.issue_code(name, &q["state"], &q["code_challenge"]);
        let (s, view) = self
            .api(
                reqwest::Method::POST,
                "/api/accounts/login/finish",
                Some(json!({"login_id": start["login_id"], "code": code, "pools": pools})),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{view}");
        view
    }

    /// Creates a key; returns (key id, presented).
    pub async fn key(&self, name: &str, owner: Option<&str>, route: &[&str]) -> (String, String) {
        let (s, v) = self
            .api(reqwest::Method::POST, "/api/keys", Some(json!({"name": name, "owner": owner, "route": route})))
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let presented = v["presented"].as_str().unwrap().to_owned();
        assert!(v["base_url"].as_str().unwrap().ends_with(&format!("/d/{presented}")));
        (v["key"]["id"].as_str().unwrap().to_owned(), presented)
    }

    pub fn message_body(model: &str, stream: bool, session: &str) -> Value {
        let user_id =
            json!({"device_id": "laptop-device", "account_uuid": LAPTOP_UUID, "session_id": session}).to_string();
        json!({
            "model": model,
            "max_tokens": 1024,
            "stream": stream,
            "messages": [{"role": "user", "content": "Morning"}],
            "metadata": {"user_id": user_id},
        })
    }

    /// A Claude-Code-shaped request through the device listener.
    pub async fn send(&self, presented: &str, model: &str, stream: bool, session: &str) -> reqwest::Response {
        self.send_body(presented, session, Self::message_body(model, stream, session).to_string()).await
    }

    pub async fn send_body(&self, presented: &str, session: &str, body: String) -> reqwest::Response {
        self.http
            .post(self.data(&format!("/d/{presented}/v1/messages?beta=true")))
            .header("authorization", "Bearer laptop-own-oauth-token")
            .header("x-api-key", "laptop-own-api-key")
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "claude-code-20250219,oauth-2025-04-20")
            .header("user-agent", LAPTOP_UA)
            .header("x-claude-code-session-id", session)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// Sends and reads the whole answer; returns the status.
    pub async fn ok(&self, presented: &str, model: &str, session: &str) -> StatusCode {
        let r = self.send(presented, model, false, session).await;
        let s = r.status();
        r.bytes().await.unwrap();
        s
    }

    /// The ledger once it holds at least `n` rows, most recent first.
    pub async fn ledger(&self, n: usize) -> Vec<Value> {
        for _ in 0..100 {
            let rows = self.get("/api/requests?limit=500").await;
            let rows = rows.as_array().unwrap().clone();
            if rows.len() >= n {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the ledger never reached {n} rows");
    }

    pub async fn account(&self, id: &str) -> Value {
        let all = self.get("/api/accounts").await;
        all.as_array().unwrap().iter().find(|a| a["id"] == id).cloned().expect("account listed")
    }

    pub fn seen(&self) -> Vec<SeenRequest> {
        self.mock.control.seen_requests()
    }

    pub fn mock_uuid(&self, name: &str) -> String {
        self.mock.control.accounts().into_iter().find(|a| a.name == name).unwrap().account_uuid
    }
}

/// A folder of the test's own in the temp directory, `poolgate-<tag>-<random>`, removed with
/// everything in it when the guard is dropped.
///
/// A server started on the folder keeps its database files open until the test's runtime is
/// gone, which happens after the test body, so on Windows the folder often cannot be removed
/// when the guard is dropped. It is then removed when the test's thread ends: libtest waits for
/// that before it reports the test, so no folder outlives the run.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(tag: &str) -> TestDir {
        let path = std::env::temp_dir().join(format!("poolgate-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&path).unwrap();
        TestDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The path, for a `ServerConfig::data_dir`.
    pub fn data_dir(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        remove_dir_now_or_later(&self.path);
    }
}

/// Longest wait, once the test's thread ends, for files that are still open in a folder.
const LATE_REMOVAL_WAIT: Duration = Duration::from_secs(10);

/// Folders whose removal waits for the end of the thread, removed by the destructor.
struct LateRemovals(RefCell<Vec<PathBuf>>);

impl Drop for LateRemovals {
    fn drop(&mut self) {
        for path in self.0.take() {
            remove_with_retries(&path);
        }
    }
}

thread_local! {
    static LATE_REMOVALS: LateRemovals = const { LateRemovals(RefCell::new(Vec::new())) };
}

/// Removes `path` now, or when the current thread ends if something still holds a file in it.
pub fn remove_dir_now_or_later(path: &Path) {
    if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
        return;
    }
    let queued = LATE_REMOVALS.try_with(|late| late.0.borrow_mut().push(path.to_owned())).is_ok();
    if !queued {
        remove_with_retries(path);
    }
}

/// Tries to remove `path` until it is gone, for at most `LATE_REMOVAL_WAIT`.
fn remove_with_retries(path: &Path) {
    let started = Instant::now();
    while std::fs::remove_dir_all(path).is_err() && path.exists() && started.elapsed() < LATE_REMOVAL_WAIT {
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_owned()
}

/// Accounts named by the mock for the requests it served, in order.
pub fn served_by(seen: &[SeenRequest]) -> Vec<String> {
    seen.iter().filter(|r| r.status == 200).map(|r| r.account.clone().unwrap_or_default()).collect()
}

pub fn parse_sse(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .map(|block| {
            let mut event = String::new();
            let mut data = String::new();
            for line in block.lines() {
                if let Some(e) = line.strip_prefix("event: ") {
                    event = e.to_owned();
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data.push_str(d);
                }
            }
            (event, serde_json::from_str(&data).unwrap())
        })
        .collect()
}
