//! Key requests: a laptop asks the device listener for a key with `POST /enroll`, the
//! owner approves or denies it through the admin API, the laptop reads the answer with
//! `GET /enroll/<id>`.

mod common;

use std::time::{Duration, Instant};

use common::{Env, TestDir, config};
use pg_core::keys::{KEY_REQUEST_CODE_ALPHABET, key_request_verifier_hash};
use poolgate::Limits;
use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const NOT_FOUND_MESSAGE: &str = "poolgate: unknown or expired key request";

/// Lifetimes short enough to see a request expire: 2 s to live, 1 s to collect.
fn short_lives() -> Limits {
    Limits {
        key_request_lifetime: Duration::from_secs(2),
        key_request_collect: Duration::from_secs(1),
        ..Limits::default()
    }
}

/// `env` once its owner opened key requests for 10 minutes, as "Add a computer" does.
async fn open(env: Env) -> Env {
    env.open_key_requests().await;
    env
}

const CLOSED_MESSAGE: &str = "poolgate: key requests are closed on this server: its owner opens them for a few minutes \
                              in the web UI (Keys, then Add a computer)";
const OFF_MESSAGE: &str = "poolgate: key requests are turned off on this server";

async fn window(env: &Env, method: Method, body: Option<Value>) -> (StatusCode, Value) {
    env.api(method, "/api/enrollments/window", body).await
}

/// `limits` where 127.0.0.1, the source of every request here, may hold all 8 places.
fn one_source(limits: Limits) -> Limits {
    Limits { key_requests_per_source: 8, ..limits }
}

/// Sends `request` on a new connection to the device listener; returns what came back
/// before the server closed it, 5 s at most.
async fn raw(env: &Env, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut tcp = tokio::net::TcpStream::connect(env.gate.addr).await.unwrap();
    tcp.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Ok(Ok(n)) = tokio::time::timeout_at(deadline.into(), tcp.read(&mut buf)).await {
        if n == 0 {
            break;
        }
        answer.extend_from_slice(&buf[..n]);
    }
    String::from_utf8_lossy(&answer).into_owned()
}

/// A data folder of the test's own, removed once its servers are gone.
fn temp_dir(tag: &str) -> TestDir {
    TestDir::new(&format!("enroll-{tag}"))
}

async fn read(resp: reqwest::Response) -> (StatusCode, Value, HeaderMap) {
    let (status, headers) = (resp.status(), resp.headers().clone());
    let text = resp.text().await.unwrap();
    let v = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
    (status, v, headers)
}

async fn enroll_raw(env: &Env, body: String) -> (StatusCode, Value, HeaderMap) {
    let resp =
        env.http.post(env.data("/enroll")).header("content-type", "application/json").body(body).send().await.unwrap();
    read(resp).await
}

/// Files a request named `name` whose verifier is `verifier`.
async fn enroll(env: &Env, name: &str, verifier: &str) -> (StatusCode, Value) {
    let body = json!({"name": name, "verifier_hash": key_request_verifier_hash(verifier)});
    let (s, v, _) = enroll_raw(env, body.to_string()).await;
    (s, v)
}

/// Files a request that must be accepted; returns its answer.
async fn filed(env: &Env, name: &str, verifier: &str) -> Value {
    let (s, v) = enroll(env, name, verifier).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    v
}

async fn poll(env: &Env, id: &str, verifier: Option<&str>) -> (StatusCode, Value, HeaderMap) {
    let mut req = env.http.get(env.data(&format!("/enroll/{id}")));
    if let Some(v) = verifier {
        req = req.bearer_auth(v);
    }
    read(req.send().await.unwrap()).await
}

async fn approve(env: &Env, id: &str, body: Value) -> (StatusCode, Value) {
    env.api(Method::POST, &format!("/api/enrollments/{id}/approve"), Some(body)).await
}

async fn deny(env: &Env, id: &str) -> (StatusCode, Value) {
    env.api(Method::POST, &format!("/api/enrollments/{id}/deny"), None).await
}

async fn listed(env: &Env) -> Vec<Value> {
    env.get("/api/enrollments").await.as_array().unwrap().clone()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

/// The error a device-listener refusal carries: (`error.type`, `error.message`).
fn device_error(v: &Value) -> (&str, &str) {
    assert_eq!(v["type"], "error", "{v}");
    (s(&v["error"]["type"]), s(&v["error"]["message"]))
}

async fn key_ids(env: &Env) -> Vec<String> {
    env.get("/api/keys").await.as_array().unwrap().iter().map(|k| s(&k["id"]).to_owned()).collect()
}

/// Waits up to 5 s for the key to leave `/api/keys`.
async fn key_disappears(env: &Env, key_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !key_ids(env).await.iter().any(|k| k == key_id) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn a_request_is_answered_with_an_id_and_a_code_and_listed_for_the_owner() {
    let env = open(Env::start_with(one_source(Limits::default()), None).await).await;
    let (s0, v, headers) = enroll_raw(
        &env,
        json!({"name": "  laptop-anna  ", "verifier_hash": key_request_verifier_hash("v1")}).to_string(),
    )
    .await;
    assert_eq!(s0, StatusCode::CREATED, "{v}");
    assert_eq!(headers["cache-control"], "no-store");
    let obj = v.as_object().unwrap();
    let mut fields: Vec<&str> = obj.keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["code", "expires_in", "id", "interval"]);
    let id = s(&v["id"]);
    assert_eq!(id.len(), 16);
    assert!(id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{id}");
    let code = s(&v["code"]);
    assert_eq!((code.len(), &code[4..5]), (9, "-"), "{code}");
    assert!(code.bytes().filter(|&b| b != b'-').all(|b| KEY_REQUEST_CODE_ALPHABET.contains(&b)), "{code}");
    assert_eq!((v["expires_in"].as_u64(), v["interval"].as_u64()), (Some(600), Some(2)));

    let rows = listed(&env).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (s(&row["id"]), s(&row["name"]), s(&row["code"]), s(&row["state"])),
        (id, "laptop-anna", code, "pending")
    );
    assert_eq!(row["remote"], "127.0.0.1", "the device listener tells where the request came from");
    let (created, expires) = (row["created_at"].as_i64().unwrap(), row["expires_at"].as_i64().unwrap());
    assert!((599..=601).contains(&(expires - created)), "{row}");

    // Codes differ between the requests waiting.
    let mut codes = vec![code.to_owned()];
    for i in 0..7 {
        codes.push(s(&filed(&env, &format!("laptop-{i}"), "v").await["code"]).to_owned());
    }
    codes.sort_unstable();
    codes.dedup();
    assert_eq!(codes.len(), 8);
}

#[tokio::test]
async fn bad_requests_are_refused_without_repeating_what_was_sent() {
    let env = open(Env::start().await).await;
    let good_hash = key_request_verifier_hash("v");
    let cases = [
        json!({"name": "", "verifier_hash": good_hash}).to_string(),
        json!({"name": "   ", "verifier_hash": good_hash}).to_string(),
        json!({"name": "SNEAKY".repeat(11), "verifier_hash": good_hash}).to_string(),
        json!({"name": "SNEAKY\nline", "verifier_hash": good_hash}).to_string(),
        json!({"name": 7, "verifier_hash": good_hash}).to_string(),
        json!({"name": "laptop"}).to_string(),
        json!({"verifier_hash": good_hash}).to_string(),
        json!({"name": "laptop", "verifier_hash": "SNEAKY"}).to_string(),
        json!({"name": "laptop", "verifier_hash": good_hash.to_uppercase()}).to_string(),
        json!({"name": "laptop", "verifier_hash": &good_hash[..63]}).to_string(),
        json!({"name": "laptop", "verifier_hash": good_hash, "SNEAKY": true}).to_string(),
        json!(["laptop", good_hash]).to_string(),
        "SNEAKY not json".to_owned(),
        String::new(),
        json!({"name": "laptop", "verifier_hash": good_hash, "pad": "SNEAKY".repeat(800)}).to_string(),
    ];
    for body in cases {
        let (st, v, headers) = enroll_raw(&env, body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {v}");
        let (kind, message) = device_error(&v);
        assert_eq!(kind, "invalid_request_error", "{body}");
        assert!(message.starts_with("poolgate: "), "{message}");
        assert!(!message.contains("SNEAKY") && !message.contains(&good_hash[..16]), "{message}");
        assert_eq!(headers["cache-control"], "no-store");
    }
    assert!(listed(&env).await.is_empty());
}

#[tokio::test]
async fn key_requests_are_closed_until_the_owner_opens_them() {
    let env = Env::start().await;
    assert_eq!(env.get("/api/settings").await["key_requests"], "window", "the default");
    let (st, v) = window(&env, Method::GET, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v,
        json!({"key_requests": "window", "open": false, "open_until": null, "seconds_left": 0, "accepting": false})
    );
    let (st, v, headers) =
        enroll_raw(&env, json!({"name": "laptop", "verifier_hash": key_request_verifier_hash("v")}).to_string()).await;
    assert_eq!((st, device_error(&v)), (StatusCode::FORBIDDEN, ("permission_error", CLOSED_MESSAGE)));
    assert_eq!(headers["cache-control"], "no-store");
    assert!(listed(&env).await.is_empty());

    // Opened: 10 minutes when the body says nothing.
    let (st, v) = window(&env, Method::POST, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["key_requests"].as_str(), v["open"].as_bool(), v["accepting"].as_bool()),
        (Some("window"), Some(true), Some(true))
    );
    let left = v["seconds_left"].as_u64().unwrap();
    assert!((598..=600).contains(&left), "{v}");
    let until = v["open_until"].as_i64().unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    assert!((until - now - 600).abs() <= 2, "{v}");
    assert_eq!(window(&env, Method::GET, None).await.1["open"], true);
    filed(&env, "laptop", "v").await;

    // Extended, or brought nearer: the end moves to N minutes from now.
    let (_, v) = window(&env, Method::POST, Some(json!({"minutes": 60}))).await;
    assert!((3598..=3600).contains(&v["seconds_left"].as_u64().unwrap()), "{v}");
    let (_, v) = window(&env, Method::POST, Some(json!({"minutes": 2}))).await;
    assert!((118..=120).contains(&v["seconds_left"].as_u64().unwrap()), "{v}");
    let (_, v) = window(&env, Method::POST, Some(json!({"minutes": null}))).await;
    assert!((598..=600).contains(&v["seconds_left"].as_u64().unwrap()), "{v}");

    // Closed by hand, twice without harm.
    for _ in 0..2 {
        let (st, v) = window(&env, Method::DELETE, None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(
            (v["open"].as_bool(), v["seconds_left"].as_u64(), v["accepting"].as_bool()),
            (Some(false), Some(0), Some(false))
        );
        assert!(v["open_until"].is_null());
    }
    let (st, v) = enroll(&env, "other", "w").await;
    assert_eq!((st, device_error(&v)), (StatusCode::FORBIDDEN, ("permission_error", CLOSED_MESSAGE)));
    assert_eq!(listed(&env).await.len(), 1, "the request filed while open is still there");

    // A length outside 1 to 60 whole minutes, or a body that is not an object, is refused.
    for (bad, field) in [
        (json!({"minutes": 0}), "minutes"),
        (json!({"minutes": 61}), "minutes"),
        (json!({"minutes": 1.5}), "minutes"),
        (json!({"minutes": "SNEAKY"}), "minutes"),
        (json!(["SNEAKY"]), "body"),
    ] {
        let (st, v) = window(&env, Method::POST, Some(bad.clone())).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}: {v}");
        assert_eq!((s(&v["error"]["code"]), s(&v["error"]["field"])), ("invalid_request", field), "{bad}");
        assert!(!v.to_string().contains("SNEAKY"), "{v}");
    }
    assert_eq!(window(&env, Method::GET, None).await.1["open"], false, "a refused opening opens nothing");

    // The admin token is required.
    for method in [Method::GET, Method::POST, Method::DELETE] {
        let r = env
            .http
            .request(method.clone(), env.admin("/api/enrollments/window"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method}");
    }
}

#[tokio::test]
async fn a_request_filed_in_the_window_is_approved_after_it_closed() {
    let env = open(Env::start().await).await;
    let waiting = filed(&env, "laptop", "v").await;
    let id = s(&waiting["id"]).to_owned();
    assert_eq!(window(&env, Method::DELETE, None).await.0, StatusCode::OK);
    assert_eq!(enroll(&env, "late", "w").await.0, StatusCode::FORBIDDEN);

    assert_eq!(poll(&env, &id, Some("v")).await.1["status"], "pending");
    let (st, view) = approve(&env, &id, json!({})).await;
    assert_eq!(st, StatusCode::OK, "{view}");
    let (st, answer, _) = poll(&env, &id, Some("v")).await;
    assert_eq!((st, s(&answer["status"])), (StatusCode::OK, "approved"));
    let hello = env.http.get(env.data(&format!("/d/{}/api/hello", s(&answer["presented"])))).send().await.unwrap();
    assert_eq!(hello.status(), StatusCode::OK);
}

/// A key request whose head and first body byte are sent on a new connection, the rest of
/// its body held back; `rest` sends it and reads the answer.
struct SlowRequest {
    tcp: tokio::net::TcpStream,
    rest: Vec<u8>,
}

impl SlowRequest {
    async fn start(env: &Env, verifier: &str) -> SlowRequest {
        use tokio::io::AsyncWriteExt as _;
        let body = json!({"name": "slow", "verifier_hash": key_request_verifier_hash(verifier)}).to_string();
        let head = format!(
            "POST /enroll HTTP/1.1\r\nHost: gate\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut tcp = tokio::net::TcpStream::connect(env.gate.addr).await.unwrap();
        tcp.write_all(head.as_bytes()).await.unwrap();
        tcp.write_all(&body.as_bytes()[..1]).await.unwrap();
        SlowRequest { tcp, rest: body.as_bytes()[1..].to_vec() }
    }

    /// The status line and body of the answer, once the rest of the body is sent (when
    /// `send` is true) or without sending anything more.
    async fn answer(mut self, send: bool) -> (String, String) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        if send {
            self.tcp.write_all(&self.rest).await.unwrap();
        }
        let mut answer = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Ok(Ok(n)) = tokio::time::timeout_at(deadline.into(), self.tcp.read(&mut buf)).await {
            if n == 0 {
                break;
            }
            answer.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&answer);
            if let Some((head, body)) = text.split_once("\r\n\r\n")
                && head.lines().any(|l| l.eq_ignore_ascii_case(&format!("content-length: {}", body.len())))
            {
                break;
            }
        }
        let text = String::from_utf8_lossy(&answer).into_owned();
        let status = text.lines().next().unwrap_or_default().to_owned();
        let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_owned()).unwrap_or_default();
        (status, body)
    }
}

/// Waits until every place of this source is held: a request with an unusable body is
/// refused with a 429 before its body is read, rather than with a 400 after.
async fn source_places_held(env: &Env) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (st, v, _) = enroll_raw(env, "{}".into()).await;
        if st == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(device_error(&v).1, "poolgate: too many key requests are waiting from this address");
            return;
        }
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert!(Instant::now() < deadline, "the places were never taken");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_request_whose_body_ends_after_the_window_closed_is_refused() {
    let env = open(Env::start_with(Limits { key_requests_per_source: 1, ..Limits::default() }, None).await).await;
    let slow = SlowRequest::start(&env, "v").await;
    source_places_held(&env).await;
    assert_eq!(window(&env, Method::DELETE, None).await.1["open"], false);

    let (status, body) = slow.answer(true).await;
    assert!(status.contains(" 403 "), "{status}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(device_error(&v), ("permission_error", CLOSED_MESSAGE));
    assert!(listed(&env).await.is_empty(), "nothing was filed");

    // Its place was given back.
    env.open_key_requests().await;
    filed(&env, "laptop", "w").await;
}

#[tokio::test]
async fn slow_bodies_hold_the_places_of_their_source_and_must_arrive_in_time() {
    let limits = Limits { key_request_body: Duration::from_millis(500), ..Limits::default() };
    let env = open(Env::start_with(limits, None).await).await;
    let mut slow = Vec::new();
    for i in 0..3 {
        slow.push(SlowRequest::start(&env, &format!("v{i}")).await);
    }
    // A fourth request from the same source is refused before its body is read.
    source_places_held(&env).await;

    // The bodies that never end are given up after key_request_body, not body_total.
    let started = Instant::now();
    for request in slow {
        let (status, body) = request.answer(false).await;
        assert!(status.contains(" 408 "), "{status} {body}");
    }
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    assert!(listed(&env).await.is_empty());
    filed(&env, "laptop", "w").await;
}

#[tokio::test]
async fn the_setting_takes_three_modes_and_the_boolean_forms() {
    let env = open(Env::start().await).await;
    let waiting = filed(&env, "laptop", "v").await;

    // off: every request is refused, the window cannot be opened, the waiting one stays.
    let v = env.patch("/api/settings", json!({"key_requests": "off"})).await;
    assert_eq!(v["key_requests"], "off");
    assert_eq!(env.get("/api/settings").await["key_requests"], "off");
    let (st, v) = enroll(&env, "other", "w").await;
    assert_eq!((st, device_error(&v)), (StatusCode::FORBIDDEN, ("permission_error", OFF_MESSAGE)));
    let (st, v) = window(&env, Method::POST, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        (s(&v["error"]["code"]), s(&v["error"]["field"]), s(&v["error"]["reason"])),
        ("conflict", "key_requests", "turned_off")
    );
    assert_eq!(window(&env, Method::GET, None).await.1["key_requests"], "off");
    assert_eq!(poll(&env, s(&waiting["id"]), Some("v")).await.1["status"], "pending");
    assert_eq!(approve(&env, s(&waiting["id"]), json!({})).await.0, StatusCode::OK);
    assert_eq!(poll(&env, s(&waiting["id"]), Some("v")).await.1["status"], "approved");

    // always: accepted with no window.
    assert_eq!(env.patch("/api/settings", json!({"key_requests": "always"})).await["key_requests"], "always");
    filed(&env, "other", "w").await;
    let v = window(&env, Method::GET, None).await.1;
    assert_eq!((v["open"].as_bool(), v["accepting"].as_bool()), (Some(false), Some(true)), "{v}");

    // window: a window opened before the setting changed does not come back.
    assert_eq!(env.patch("/api/settings", json!({"key_requests": "window"})).await["key_requests"], "window");
    assert_eq!(enroll(&env, "third", "x").await.0, StatusCode::FORBIDDEN);
    env.open_key_requests().await;
    filed(&env, "third", "x").await;
    env.patch("/api/settings", json!({"key_requests": "always"})).await;
    env.patch("/api/settings", json!({"key_requests": "window"})).await;
    assert_eq!(window(&env, Method::GET, None).await.1["open"], false, "the change of mode closed it");

    // The boolean forms: true is always, false is off.
    assert_eq!(env.patch("/api/settings", json!({"key_requests": true})).await["key_requests"], "always");
    assert_eq!(env.patch("/api/settings", json!({"key_requests": false})).await["key_requests"], "off");
    // null and other settings leave it as it is.
    assert_eq!(env.patch("/api/settings", json!({"key_requests": null})).await["key_requests"], "off");
    assert_eq!(env.patch("/api/settings", json!({"ledger_retention_days": 30})).await["key_requests"], "off");
    for bad in [json!("SNEAKY"), json!("true"), json!("Always"), json!(0), json!({"on": true})] {
        let (st, v) = env.api(Method::PATCH, "/api/settings", Some(json!({"key_requests": bad}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!((s(&v["error"]["field"]), s(&v["error"]["reason"])), ("key_requests", "unknown_value"));
        assert!(!s(&v["error"]["message"]).contains("SNEAKY"));
    }
    assert_eq!(env.get("/api/settings").await["key_requests"], "off", "a refused patch changes nothing");
}

#[tokio::test]
async fn the_setting_survives_a_restart_and_the_window_does_not() {
    let dir = temp_dir("setting");
    let env = open(Env::start_with(Limits::default(), dir.data_dir()).await).await;
    filed(&env, "laptop", "v").await;
    let restart = |env: Env| {
        let dir = dir.path().to_owned();
        async move {
            let Env { mock, gate, token, http } = env;
            gate.shutdown().await;
            let gate = poolgate::start(config(&mock, Some(dir), Limits::default())).await.unwrap();
            Env { mock, gate, token, http }
        }
    };

    // The window is in memory only: the server comes back closed.
    let env = restart(env).await;
    assert_eq!(env.get("/api/settings").await["key_requests"], "window");
    assert_eq!(window(&env, Method::GET, None).await.1["open"], false);
    let (st, v) = enroll(&env, "laptop", "v").await;
    assert_eq!((st, device_error(&v)), (StatusCode::FORBIDDEN, ("permission_error", CLOSED_MESSAGE)));

    env.patch("/api/settings", json!({"key_requests": "always"})).await;
    let mut env = restart(env).await;
    assert_eq!(env.get("/api/settings").await["key_requests"], "always");
    filed(&env, "laptop", "v").await;

    // A stored boolean reads as always (true) or off (false).
    for (stored, mode, status) in [("true", "always", StatusCode::CREATED), ("false", "off", StatusCode::FORBIDDEN)] {
        let Env { mock, gate, token, http } = env;
        gate.shutdown().await;
        let key = pg_store::MasterKey::load(&dir.path().join("master.key")).unwrap();
        pg_store::Store::open(&dir.path().join("poolgate.db"), key)
            .unwrap()
            .set_setting("key_requests", stored)
            .unwrap();
        let gate = poolgate::start(config(&mock, dir.data_dir(), Limits::default())).await.unwrap();
        let next = Env { mock, gate, token, http };
        assert_eq!(next.get("/api/settings").await["key_requests"], mode, "{stored}");
        assert_eq!(enroll(&next, "laptop", "v").await.0, status, "{stored}");
        env = next;
    }
    let Env { gate, .. } = env;
    gate.shutdown().await;
}

#[tokio::test]
async fn eight_requests_wait_at_most_and_a_denial_frees_a_place() {
    let env = open(Env::start_with(one_source(Limits::default()), None).await).await;
    let mut ids = Vec::new();
    for i in 0..8 {
        ids.push(s(&filed(&env, &format!("laptop-{i}"), "v").await["id"]).to_owned());
    }
    let (st, v) = enroll(&env, "ninth", "v").await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(device_error(&v), ("rate_limit_error", "poolgate: too many key requests are waiting"));
    // An approval not collected yet keeps its place.
    assert_eq!(approve(&env, &ids[0], json!({})).await.0, StatusCode::OK);
    assert_eq!(enroll(&env, "ninth", "v").await.0, StatusCode::TOO_MANY_REQUESTS);

    let (st, v) = deny(&env, &ids[1]).await;
    assert_eq!((st, v), (StatusCode::NO_CONTENT, Value::Null));
    filed(&env, "ninth", "v").await;
    assert_eq!(enroll(&env, "tenth", "v").await.0, StatusCode::TOO_MANY_REQUESTS);
    // Collecting the key frees the approval's place.
    assert_eq!(poll(&env, &ids[0], Some("v")).await.1["status"], "approved");
    filed(&env, "tenth", "v").await;
    assert_eq!(listed(&env).await.len(), 8);
}

#[tokio::test]
async fn an_expiry_frees_a_place_and_a_waiting_request_is_forgotten() {
    let env = open(Env::start_with(one_source(short_lives()), None).await).await;
    let first = filed(&env, "laptop", "v").await;
    assert_eq!(first["expires_in"], 2);
    for i in 1..8 {
        filed(&env, &format!("laptop-{i}"), "v").await;
    }
    let (st, _, headers) =
        enroll_raw(&env, json!({"name": "ninth", "verifier_hash": key_request_verifier_hash("v")}).to_string()).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers["retry-after"], "2");

    tokio::time::sleep(Duration::from_millis(2100)).await;
    let (st, v, _) = poll(&env, s(&first["id"]), Some("v")).await;
    assert_eq!((st, device_error(&v)), (StatusCode::NOT_FOUND, ("not_found_error", NOT_FOUND_MESSAGE)));
    assert!(listed(&env).await.is_empty());
    assert_eq!(approve(&env, s(&first["id"]), json!({})).await.0, StatusCode::NOT_FOUND);
    filed(&env, "ninth", "v").await;
}

#[tokio::test]
async fn only_the_right_verifier_reads_the_answer_and_every_refusal_looks_the_same() {
    let env = open(Env::start().await).await;
    let v = filed(&env, "laptop", "the-verifier").await;
    let id = s(&v["id"]);
    let (st, body, headers) = poll(&env, id, Some("the-verifier")).await;
    assert_eq!((st, body), (StatusCode::OK, json!({"status": "pending"})));
    assert_eq!(headers["cache-control"], "no-store");

    let long = "x".repeat(600);
    let refusals = [
        poll(&env, id, Some("wrong")).await,
        poll(&env, id, None).await,
        poll(&env, id, Some(&long)).await,
        poll(&env, "ffffffffffffffff", Some("the-verifier")).await,
        poll(&env, "not-an-id", Some("the-verifier")).await,
    ];
    for (st, body, _) in &refusals {
        assert_eq!(*st, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, &refusals[0].1);
    }
    assert_eq!(device_error(&refusals[0].1), ("not_found_error", NOT_FOUND_MESSAGE));
    let r = env
        .http
        .get(env.data(&format!("/enroll/{id}")))
        .header("authorization", "Basic the-verifier")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    // Still waiting: no refusal took it.
    assert_eq!(poll(&env, id, Some("the-verifier")).await.1["status"], "pending");
}

#[tokio::test]
async fn a_denial_is_told_once_then_forgotten() {
    let env = open(Env::start().await).await;
    let v = filed(&env, "laptop", "v").await;
    let id = s(&v["id"]);
    assert_eq!(deny(&env, id).await.0, StatusCode::NO_CONTENT);
    assert!(listed(&env).await.is_empty());
    assert_eq!(deny(&env, id).await.0, StatusCode::NOT_FOUND);
    assert_eq!(approve(&env, id, json!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(poll(&env, id, Some("wrong")).await.0, StatusCode::NOT_FOUND);
    let (st, body, headers) = poll(&env, id, Some("v")).await;
    assert_eq!((st, body), (StatusCode::OK, json!({"status": "denied"})));
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(poll(&env, id, Some("v")).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_approval_delivers_a_working_key_once() {
    let env = open(Env::start().await).await;
    let v = filed(&env, "laptop-anna", "v").await;
    let id = s(&v["id"]);
    let keys_before = key_ids(&env).await.len();

    let (st, view) = approve(&env, id, json!({})).await;
    assert_eq!(st, StatusCode::OK, "{view}");
    assert_eq!((s(&view["name"]), &view["owner"], &view["route"]), ("laptop-anna", &Value::Null, &json!(["default"])));
    assert_eq!((view["enabled"].as_bool(), view["allow_paid"].as_bool()), (Some(true), Some(false)));
    let key_id = s(&view["id"]).to_owned();
    let text = view.to_string();
    assert!(!text.contains("presented") && !text.contains("base_url"), "the owner never sees the secret: {text}");
    assert_eq!(key_ids(&env).await.len(), keys_before + 1);

    let rows = listed(&env).await;
    assert_eq!((rows.len(), s(&rows[0]["state"])), (1, "approved"));
    let (st, again) = approve(&env, id, json!({})).await;
    assert_eq!((st, s(&again["error"]["code"])), (StatusCode::CONFLICT, "conflict"));
    let (st, again) = deny(&env, id).await;
    assert_eq!((st, s(&again["error"]["code"])), (StatusCode::CONFLICT, "conflict"));
    assert_eq!(key_ids(&env).await.len(), keys_before + 1, "no second key");

    assert_eq!(poll(&env, id, Some("wrong")).await.0, StatusCode::NOT_FOUND);
    let (st, answer, headers) = poll(&env, id, Some("v")).await;
    assert_eq!(st, StatusCode::OK, "{answer}");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!((s(&answer["status"]), s(&answer["key"])), ("approved", "laptop-anna"));
    let presented = s(&answer["presented"]).to_owned();
    assert!(presented.starts_with(&format!("{key_id}.")));

    // Given once, then forgotten everywhere.
    assert_eq!(poll(&env, id, Some("v")).await.0, StatusCode::NOT_FOUND);
    assert!(listed(&env).await.is_empty());
    assert_eq!(approve(&env, id, json!({})).await.0, StatusCode::NOT_FOUND);

    // The key works on the device listener.
    let hello = env.http.get(env.data(&format!("/d/{presented}/api/hello"))).send().await.unwrap();
    assert_eq!(hello.status(), StatusCode::OK);
    assert_eq!(hello.json::<Value>().await.unwrap()["key"], "laptop-anna");
    env.sign_in("alpha", &["default"]).await;
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "enrolled").await, StatusCode::OK);
}

#[tokio::test]
async fn the_owner_sets_the_key_when_approving_and_a_bad_choice_leaves_the_request_waiting() {
    let env = open(Env::start().await).await;
    let v = filed(&env, "laptop", "v").await;
    let id = s(&v["id"]);
    for (body, field) in [
        (json!({"name": ""}), "name"),
        (json!({"route": ["Team"]}), "route"),
        (json!({"route": []}), "route"),
        (json!({"paid_daily_cap_usd": 0}), "paid_daily_cap_usd"),
    ] {
        let (st, e) = approve(&env, id, body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {e}");
        assert_eq!(s(&e["error"]["field"]), field, "{body}");
    }
    assert_eq!(s(&listed(&env).await[0]["state"]), "pending");

    let (st, view) = approve(
        &env,
        id,
        json!({"name": "  renamed ", "owner": "bob", "route": ["team", "default"], "allow_paid": true, "paid_daily_cap_usd": 2.5}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{view}");
    assert_eq!((s(&view["name"]), s(&view["owner"]), &view["route"]), ("renamed", "bob", &json!(["team", "default"])));
    assert_eq!((view["allow_paid"].as_bool(), view["paid_daily_cap_usd"].as_f64()), (Some(true), Some(2.5)));
    let (_, answer, _) = poll(&env, id, Some("v")).await;
    assert_eq!(answer["key"], "renamed");
}

#[tokio::test]
async fn approving_or_denying_an_unknown_request_is_404() {
    let env = open(Env::start().await).await;
    for path in ["/api/enrollments/ffffffffffffffff/approve", "/api/enrollments/ffffffffffffffff/deny"] {
        let (st, v) = env.api(Method::POST, path, Some(json!({}))).await;
        assert_eq!((st, s(&v["error"]["code"])), (StatusCode::NOT_FOUND, "not_found"), "{path}");
    }
    // The admin token is required.
    let r = env.http.get(env.admin("/api/enrollments")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_approval_nobody_collects_expires_with_its_key() {
    let env = open(Env::start_with(short_lives(), None).await).await;
    let v = filed(&env, "laptop", "v").await;
    let id = s(&v["id"]);
    let (st, view) = approve(&env, id, json!({})).await;
    assert_eq!(st, StatusCode::OK, "{view}");
    let key_id = s(&view["id"]).to_owned();
    assert!(key_ids(&env).await.contains(&key_id));
    // Nothing touches the requests meanwhile: the periodic sweep deletes the key.
    assert!(key_disappears(&env, &key_id).await, "the key of an uncollected approval is deleted");
    assert_eq!(poll(&env, id, Some("v")).await.0, StatusCode::NOT_FOUND);
    assert!(listed(&env).await.is_empty());
}

#[tokio::test]
async fn requests_do_not_survive_a_restart_and_an_uncollected_key_goes_with_them() {
    let dir = temp_dir("restart");
    let env = open(Env::start_with(Limits::default(), dir.data_dir()).await).await;
    let waiting = filed(&env, "waiting", "v").await;
    let approved = filed(&env, "approved", "v").await;
    let (_, view) = approve(&env, s(&approved["id"]), json!({})).await;
    let key_id = s(&view["id"]).to_owned();

    let Env { mock, gate, token, http } = env;
    gate.shutdown().await;
    let gate = poolgate::start(config(&mock, dir.data_dir(), Limits::default())).await.unwrap();
    let env = Env { mock, gate, token, http };
    assert!(listed(&env).await.is_empty());
    assert_eq!(poll(&env, s(&waiting["id"]), Some("v")).await.0, StatusCode::NOT_FOUND);
    assert!(!key_ids(&env).await.contains(&key_id), "nobody holds the secret of that key");
    let Env { gate, .. } = env;
    gate.shutdown().await;
}

#[tokio::test]
async fn the_admin_listener_sends_key_requests_to_the_device_listener() {
    let env = open(Env::start().await).await;
    let expected = json!({"error": {"code": "not_found", "message": "device requests go to the device listener"}});
    let body = json!({"name": "laptop", "verifier_hash": key_request_verifier_hash("v")});
    let answers = [
        env.http.post(env.admin("/enroll")).json(&body).send().await.unwrap(),
        env.http.get(env.admin("/enroll")).send().await.unwrap(),
        env.http.get(env.admin("/enroll/0123456789abcdef")).bearer_auth("v").send().await.unwrap(),
        env.http.get(env.admin("/d/k.s/api/hello")).send().await.unwrap(),
    ];
    for r in answers {
        let (st, v, _) = read(r).await;
        assert_eq!((st, v), (StatusCode::NOT_FOUND, expected.clone()));
    }
    assert!(listed(&env).await.is_empty());
}

#[tokio::test]
async fn a_key_request_is_declared_json() {
    let env = open(Env::start().await).await;
    let body = json!({"name": "laptop", "verifier_hash": key_request_verifier_hash("v")}).to_string();
    // What a web page can make a browser send without asking first, and a missing type.
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
        Some("multipart/form-data; boundary=x"),
        Some("application/jsonx"),
    ] {
        let mut req = env.http.post(env.data("/enroll")).body(body.clone());
        if let Some(ct) = content_type {
            req = req.header("content-type", ct);
        }
        let (st, v, headers) = read(req.send().await.unwrap()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{content_type:?}: {v}");
        assert_eq!(
            device_error(&v),
            ("invalid_request_error", "poolgate: a key request is sent with Content-Type: application/json")
        );
        assert_eq!(headers["cache-control"], "no-store");
    }
    assert!(listed(&env).await.is_empty());
    for content_type in ["application/json; charset=utf-8", "Application/JSON"] {
        let r = env
            .http
            .post(env.data("/enroll"))
            .header("content-type", content_type)
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED, "{content_type}");
    }
}

#[tokio::test]
async fn one_address_holds_three_places() {
    let env = open(Env::start().await).await;
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(s(&filed(&env, &format!("laptop-{i}"), "v").await["id"]).to_owned());
    }
    let (st, v, headers) =
        enroll_raw(&env, json!({"name": "fourth", "verifier_hash": key_request_verifier_hash("v")}).to_string()).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(device_error(&v), ("rate_limit_error", "poolgate: too many key requests are waiting from this address"));
    let retry: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((598..=600).contains(&retry), "{retry}");
    // An approval not collected keeps its place; a denial frees one.
    assert_eq!(approve(&env, &ids[0], json!({})).await.0, StatusCode::OK);
    assert_eq!(enroll(&env, "fourth", "v").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(deny(&env, &ids[1]).await.0, StatusCode::NO_CONTENT);
    filed(&env, "fourth", "v").await;
    assert_eq!(listed(&env).await.len(), 3);
}

#[tokio::test]
async fn an_approval_whose_key_changes_before_it_is_collected_is_withdrawn() {
    let limits = Limits {
        key_request_lifetime: Duration::from_secs(3),
        key_request_collect: Duration::from_secs(1),
        ..Limits::default()
    };
    let env = open(Env::start_with(one_source(limits), None).await).await;
    let mut held = Vec::new();
    for name in ["rotated", "disabled", "deleted", "renamed", "kept"] {
        let v = filed(&env, name, "v").await;
        let (st, view) = approve(&env, s(&v["id"]), json!({})).await;
        assert_eq!(st, StatusCode::OK, "{view}");
        held.push((s(&v["id"]).to_owned(), s(&view["id"]).to_owned()));
    }
    let [rotated, disabled, deleted, renamed, kept] = <[(String, String); 5]>::try_from(held).unwrap();
    assert_eq!(env.api(Method::POST, &format!("/api/keys/{}/rotate", rotated.1), None).await.0, StatusCode::OK);
    assert_eq!(
        env.api(Method::PATCH, &format!("/api/keys/{}", disabled.1), Some(json!({"enabled": false}))).await.0,
        StatusCode::OK
    );
    assert_eq!(env.api(Method::DELETE, &format!("/api/keys/{}", deleted.1), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        env.api(Method::PATCH, &format!("/api/keys/{}", renamed.1), Some(json!({"name": "renamed-2"}))).await.0,
        StatusCode::OK
    );

    // The secret they would hand out no longer works: the laptop is told nothing is there.
    for (id, _) in [&rotated, &disabled, &deleted] {
        let (st, v, _) = poll(&env, id, Some("v")).await;
        assert_eq!((st, device_error(&v)), (StatusCode::NOT_FOUND, ("not_found_error", NOT_FOUND_MESSAGE)));
    }
    let rows: Vec<String> = listed(&env).await.iter().map(|r| s(&r["id"]).to_owned()).collect();
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&renamed.0) && rows.contains(&kept.0), "{rows:?}");
    // A change that leaves the key working leaves the approval.
    assert_eq!(poll(&env, &renamed.0, Some("v")).await.1["status"], "approved");

    // The approval nobody collected expires with its key; the keys the owner dealt with stay.
    assert!(key_disappears(&env, &kept.1).await);
    let keys = key_ids(&env).await;
    assert!(keys.contains(&rotated.1) && keys.contains(&disabled.1) && keys.contains(&renamed.1), "{keys:?}");
}

#[tokio::test]
async fn approving_takes_an_empty_body_and_answers_in_order() {
    let env = open(Env::start().await).await;
    let first = s(&filed(&env, "laptop", "v").await["id"]).to_owned();
    let second = s(&filed(&env, "laptop-2", "w").await["id"]).to_owned();
    let third = s(&filed(&env, "laptop-3", "x").await["id"]).to_owned();

    // The admin token is required.
    for verb in ["approve", "deny"] {
        let r = env
            .http
            .post(env.admin(&format!("/api/enrollments/{first}/{verb}")))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{verb}");
    }
    // A body that is not JSON is refused first, without being repeated.
    let r = env
        .http
        .post(env.admin(&format!("/api/enrollments/{first}/approve")))
        .bearer_auth(&env.token)
        .header("content-type", "application/json")
        .body("SNEAKY")
        .send()
        .await
        .unwrap();
    let (st, v, _) = read(r).await;
    assert_eq!((st, s(&v["error"]["code"])), (StatusCode::BAD_REQUEST, "invalid_request"), "{v}");
    assert!(s(&v["error"]["message"]).starts_with("body is not valid") && !v.to_string().contains("SNEAKY"), "{v}");
    assert!(listed(&env).await.iter().all(|r| r["state"] == "pending"));

    // An empty body takes every default.
    let r = env
        .http
        .post(env.admin(&format!("/api/enrollments/{first}/approve")))
        .bearer_auth(&env.token)
        .send()
        .await
        .unwrap();
    let (st, view, _) = read(r).await;
    assert_eq!(st, StatusCode::OK, "{view}");
    assert_eq!((s(&view["name"]), &view["owner"], &view["route"]), ("laptop", &Value::Null, &json!(["default"])));
    // An empty owner is none, and unknown fields are ignored.
    let (st, view) = approve(&env, &second, json!({"owner": "", "SNEAKY": 1})).await;
    assert_eq!((st, &view["owner"]), (StatusCode::OK, &Value::Null), "{view}");
    // An approved request is a conflict, whatever the body; an unknown one is not found.
    let (st, v) = approve(&env, &first, json!({"name": ""})).await;
    assert_eq!((st, s(&v["error"]["code"])), (StatusCode::CONFLICT, "conflict"));
    let (st, v) = approve(&env, "ffffffffffffffff", json!({"name": ""})).await;
    assert_eq!((st, s(&v["error"]["code"])), (StatusCode::NOT_FOUND, "not_found"));
    // A pool listed twice is refused as when a key is created.
    let (st, v) = approve(&env, &third, json!({"route": ["default", "default"]})).await;
    assert_eq!(
        (st, s(&v["error"]["field"]), s(&v["error"]["reason"])),
        (StatusCode::BAD_REQUEST, "route", "duplicate")
    );
    assert_eq!(poll(&env, &third, Some("x")).await.1["status"], "pending");
}

#[tokio::test]
async fn two_clicks_at_once_settle_a_request_once() {
    let env = open(Env::start().await).await;
    let keys_before = key_ids(&env).await.len();
    let id = s(&filed(&env, "laptop", "v").await["id"]).to_owned();
    let (a, b) = tokio::join!(approve(&env, &id, json!({})), approve(&env, &id, json!({})));
    let mut statuses = [a.0, b.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT], "{} {}", a.1, b.1);
    assert_eq!(key_ids(&env).await.len(), keys_before + 1, "one key");

    let id = s(&filed(&env, "laptop-2", "w").await["id"]).to_owned();
    let (approved, denied) = tokio::join!(approve(&env, &id, json!({})), deny(&env, &id));
    let (status, keys) = match (approved.0, denied.0) {
        (StatusCode::OK, StatusCode::CONFLICT) => ("approved", keys_before + 2),
        (StatusCode::NOT_FOUND, StatusCode::NO_CONTENT) => ("denied", keys_before + 1),
        other => panic!("{other:?}: {} {}", approved.1, denied.1),
    };
    assert_eq!(poll(&env, &id, Some("w")).await.1["status"], status);
    assert_eq!(key_ids(&env).await.len(), keys);
}

#[tokio::test]
async fn an_approval_leaves_time_to_collect_past_the_requests_own_time() {
    let limits = Limits {
        key_request_lifetime: Duration::from_secs(2),
        key_request_collect: Duration::from_secs(10),
        ..Limits::default()
    };
    let env = open(Env::start_with(limits, None).await).await;
    let id = s(&filed(&env, "laptop", "v").await["id"]).to_owned();
    let row = listed(&env).await[0].clone();
    let created = row["created_at"].as_i64().unwrap();
    assert!(row["expires_at"].as_i64().unwrap() - created <= 2, "{row}");
    assert_eq!(approve(&env, &id, json!({})).await.0, StatusCode::OK);
    let row = listed(&env).await[0].clone();
    assert!(
        row["expires_at"].as_i64().unwrap() - created >= 9,
        "the key stays collectable 10 s from the approval: {row}"
    );
}

#[tokio::test]
async fn an_approval_is_collected_after_the_setting_is_turned_off() {
    let env = open(Env::start().await).await;
    let id = s(&filed(&env, "laptop", "v").await["id"]).to_owned();
    assert_eq!(approve(&env, &id, json!({})).await.0, StatusCode::OK);
    env.patch("/api/settings", json!({"key_requests": false})).await;
    let (st, answer, _) = poll(&env, &id, Some("v")).await;
    assert_eq!((st, s(&answer["status"])), (StatusCode::OK, "approved"));
}

#[tokio::test]
async fn names_are_counted_in_characters() {
    let env = open(Env::start_with(one_source(Limits::default()), None).await).await;
    let mut names = ["é".repeat(64), "\u{202E}tpo\u{202C}-laptop".to_owned(), "ノートPC".to_owned()];
    for name in &names {
        filed(&env, name, "v").await;
    }
    let mut listed: Vec<String> = listed(&env).await.iter().map(|r| s(&r["name"]).to_owned()).collect();
    listed.sort_unstable();
    names.sort_unstable();
    assert_eq!(listed, names);
    let (st, v) = enroll(&env, &"é".repeat(65), "v").await;
    assert_eq!(
        (st, device_error(&v)),
        (StatusCode::BAD_REQUEST, ("invalid_request_error", "poolgate: name: must be at most 64 characters"))
    );
}

#[tokio::test]
async fn a_body_of_4_kib_is_read_and_one_byte_more_is_not() {
    let env = open(Env::start().await).await;
    let json = json!({"name": "laptop", "verifier_hash": key_request_verifier_hash("v")}).to_string();
    let padded = |len: usize| format!("{json}{}", " ".repeat(len - json.len()));
    assert_eq!(enroll_raw(&env, padded(4096)).await.0, StatusCode::CREATED);
    let (st, v, _) = enroll_raw(&env, padded(4097)).await;
    assert_eq!(
        (st, device_error(&v)),
        (StatusCode::BAD_REQUEST, ("invalid_request_error", "poolgate: a key request is at most 4 KiB"))
    );

    // Without a declared length, the body is counted as it arrives.
    let chunked = |body: String| {
        format!(
            "POST /enroll HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        )
    };
    let answer = raw(&env, chunked(padded(4097)).as_bytes()).await;
    assert!(
        answer.starts_with("HTTP/1.1 400") && answer.contains("poolgate: a key request is at most 4 KiB"),
        "{answer}"
    );
    let answer = raw(&env, chunked(padded(4096)).as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 201"), "{answer}");
    assert_eq!(listed(&env).await.len(), 2);
}

/// What the server logs, kept in memory.
#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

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
async fn each_step_is_logged_without_the_verifier_or_the_key() {
    // A process-wide subscriber: the other tests of this file log into it too, so only the
    // lines naming this test's own requests are looked at.
    let logs = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("no other test sets a global subscriber");
    let env = open(Env::start_with(one_source(short_lives()), None).await).await;
    let verifier = "logged-test-verifier-7Q2xK9";
    let id = |v: &Value| s(&v["id"]).to_owned();

    let collected = id(&filed(&env, "collected", verifier).await);
    let (_, view) = approve(&env, &collected, json!({})).await;
    let collected_key = s(&view["id"]).to_owned();
    let (_, answer, _) = poll(&env, &collected, Some(verifier)).await;
    let presented = s(&answer["presented"]).to_owned();
    let denied = id(&filed(&env, "denied", verifier).await);
    deny(&env, &denied).await;
    poll(&env, &denied, Some(verifier)).await;
    let waiting = id(&filed(&env, "waiting", verifier).await);
    let uncollected = id(&filed(&env, "uncollected", verifier).await);
    let (_, view) = approve(&env, &uncollected, json!({})).await;
    let uncollected_key = s(&view["id"]).to_owned();
    assert!(key_disappears(&env, &uncollected_key).await);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !logs.text().lines().any(|l| l.contains(&waiting) && l.contains("key request expired"))
        && Instant::now() < deadline
    {
        listed(&env).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let text = logs.text();
    let lines =
        |id: &str| text.lines().filter(|l| l.contains(id) && l.contains("INFO")).map(str::to_owned).collect::<Vec<_>>();
    let has = |id: &str, what: &str| lines(id).iter().any(|l| l.contains(what));
    assert!(
        has(&collected, "key request received") && lines(&collected).iter().any(|l| l.contains("name=collected")),
        "{text}"
    );
    assert!(
        lines(&collected).iter().any(|l| l.contains("key request approved") && l.contains(&collected_key)),
        "{text}"
    );
    assert!(
        lines(&collected).iter().any(|l| l.contains("key request collected") && l.contains(&collected_key)),
        "{text}"
    );
    assert!(has(&denied, "key request denied"), "{text}");
    assert!(has(&waiting, "key request expired"), "{text}");
    let deleted = "key request expired before its key was collected; the key is deleted";
    assert!(lines(&uncollected).iter().any(|l| l.contains(deleted) && l.contains(&uncollected_key)), "{text}");

    let secret = presented.split_once('.').unwrap().1;
    for never in [verifier, &key_request_verifier_hash(verifier), &presented, secret] {
        assert!(!text.contains(never), "{never} in the logs:\n{text}");
    }
}

#[tokio::test]
async fn a_stalled_key_request_gets_408() {
    let limits = Limits { key_request_body: Duration::from_millis(500), ..Limits::default() };
    let env = open(Env::start_with(limits, None).await).await;
    let head = "POST /enroll HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{";
    let answer = raw(&env, head.as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
    assert!(answer.contains("poolgate: the request body did not arrive in time"), "{answer}");
    assert!(listed(&env).await.is_empty());
}
