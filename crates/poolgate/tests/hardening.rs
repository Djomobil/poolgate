//! The listeners against the network: client addresses behind trusted proxies, the lock
//! after failed authentications, connection bounds and clocks, the body budget, requests in
//! flight per key, the headers that never reach an upstream, and the admin answers' headers.

mod common;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::*;
use poolgate::Limits;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

// Log capture.

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// The lines naming `needle`.
    fn lines_with(&self, needle: &str) -> Vec<String> {
        self.text().lines().filter(|l| l.contains(needle)).map(str::to_owned).collect()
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

/// The log of this test binary. Every test of the file logs into it: a test looks only at
/// the lines naming the client addresses it alone uses.
fn logs() -> &'static Captured {
    static LOGS: OnceLock<Captured> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("only this file sets the subscriber");
        logs
    })
}

// Helpers.

/// A messages request with `presented` as the key, from `client` as a proxy would name it.
async fn send_from(env: &Env, client: &str, presented: &str) -> (StatusCode, String) {
    let r = env
        .http
        .post(env.data(&format!("/d/{presented}/v1/messages")))
        .header("x-forwarded-for", client)
        .header("content-type", "application/json")
        .body(Env::message_body("claude-sonnet-4-5", false, "s").to_string())
        .send()
        .await
        .unwrap();
    let status = r.status();
    (status, r.text().await.unwrap())
}

async fn admin_from(env: &Env, client: &str, path: &str, token: Option<&str>) -> reqwest::Response {
    let mut req = env.http.get(env.admin(path)).header("x-forwarded-for", client);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req.send().await.unwrap()
}

/// Wrong forms of `presented`: a wrong secret of its id, its secret under an unknown id, and
/// no key at all.
fn wrong_keys(key_id: &str, presented: &str) -> [String; 3] {
    let secret = presented.split_once('.').unwrap().1;
    [format!("{key_id}.{}", "0".repeat(secret.len())), format!("0123456789.{secret}"), "not-a-key".to_owned()]
}

fn retry_after(r: &reqwest::Response) -> u64 {
    r.headers()["retry-after"].to_str().unwrap().parse().unwrap()
}

/// Reads one answer off a raw connection: its head, and its body when it has a length.
async fn read_answer(tcp: &mut TcpStream) -> String {
    let mut got = Vec::new();
    let mut buf = [0u8; 8192];
    let read = async {
        loop {
            if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                if got.len() >= end + 4 + length {
                    break;
                }
            }
            match tcp.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.expect("an answer in time");
    String::from_utf8_lossy(&got).into_owned()
}

/// Waits until the server closes the connection; returns what it sent before.
async fn closed_within(tcp: &mut TcpStream, limit: Duration) -> Vec<u8> {
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    let read_all = async {
        loop {
            match tcp.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
            }
        }
    };
    tokio::time::timeout(limit, read_all).await.expect("the server kept the connection open");
    got
}

/// Sends a request on a raw connection and reads its answer: the connection is open and
/// served.
async fn served(tcp: &mut TcpStream, path: &str) -> String {
    tcp.write_all(format!("GET {path} HTTP/1.1\r\nhost: x\r\n\r\n").as_bytes()).await.unwrap();
    let answer = read_answer(tcp).await;
    assert!(answer.starts_with("HTTP/1.1 "), "{answer:?}");
    answer
}

async fn connect(addr: std::net::SocketAddr) -> TcpStream {
    TcpStream::connect(addr).await.unwrap()
}

// 1. Whose address.

/// A reverse proxy poolgate does not trust is named once in the log, so that the
/// misconfiguration shows from the first request on.
#[tokio::test]
async fn a_proxy_that_is_not_trusted_is_named_once_in_the_log() {
    let logs = logs();
    let env = Env::start().await;
    let on_this_server = |l: &String| l.contains(&format!("local={}", env.gate.addr));
    assert_eq!(send_from(&env, "203.0.113.60", "0123456789.x").await.0, StatusCode::BAD_REQUEST);
    for client in ["203.0.113.61", "203.0.113.62"] {
        send_from(&env, client, "0123456789.x").await;
    }
    let lines: Vec<String> = logs.lines_with("not a trusted proxy").into_iter().filter(on_this_server).collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains("WARN") && lines[0].contains("peer=127.0.0.1"), "{}", lines[0]);
    assert!(lines[0].contains("--trusted-proxy") && !lines[0].contains("203.0.113.6"), "{}", lines[0]);

    // Behind a trusted proxy the header is read, and nothing is said.
    let trusting = Env::start_trusting(Limits::default(), &["127.0.0.1/32"]).await;
    send_from(&trusting, "203.0.113.63", "0123456789.x").await;
    let local = format!("local={}", trusting.gate.addr);
    assert!(logs.lines_with("not a trusted proxy").iter().all(|l| !l.contains(&local)));
}

#[tokio::test]
async fn a_forwarded_for_from_an_untrusted_peer_is_ignored() {
    let env = Env::start().await;
    env.open_key_requests().await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;

    let r = env
        .http
        .post(env.data("/enroll"))
        .header("x-forwarded-for", "203.0.113.50")
        .json(&json!({"name": "laptop", "verifier_hash": "a".repeat(64)}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    assert_eq!(env.get("/api/enrollments").await[0]["remote"], "127.0.0.1");

    // Ten wrong keys, each claiming another address, lock the peer itself out.
    let wrong = wrong_keys(&key_id, &presented);
    for i in 0..10 {
        let (s, _) = send_from(&env, &format!("203.0.113.{i}"), &wrong[i % 3]).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
    let (s, body) = send_from(&env, "203.0.113.200", &presented).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(env.seen().is_empty());
}

#[tokio::test]
async fn a_forwarded_for_from_a_trusted_peer_names_the_client() {
    let env = Env::start_trusting(Limits::default(), &["127.0.0.0/8"]).await;
    env.open_key_requests().await;
    let file = |xff: &'static str| {
        env.http
            .post(env.data("/enroll"))
            .header("x-forwarded-for", xff)
            .json(&json!({"name": "laptop", "verifier_hash": "a".repeat(64)}))
            .send()
    };
    assert_eq!(file("203.0.113.7, 203.0.113.40, 127.0.0.9").await.unwrap().status(), StatusCode::CREATED);
    assert_eq!(file("2001:db8:0:7::1").await.unwrap().status(), StatusCode::CREATED);
    let listed = env.get("/api/enrollments").await;
    let remotes: Vec<&str> = listed.as_array().unwrap().iter().map(|e| e["remote"].as_str().unwrap()).collect();
    assert!(remotes.contains(&"203.0.113.40"), "{listed}");
    assert!(remotes.contains(&"2001:db8:0:7::1"), "{listed}");

    // The share of key requests per source goes by the client: one /64 holds three.
    for host in ["2001:db8:0:7::2", "2001:db8:0:7::3", "2001:db8:0:7::4"] {
        let r = env
            .http
            .post(env.data("/enroll"))
            .header("x-forwarded-for", host)
            .json(&json!({"name": "laptop", "verifier_hash": "a".repeat(64)}))
            .send()
            .await
            .unwrap();
        let status = r.status();
        assert_eq!(status, if host.ends_with("::4") { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::CREATED });
    }
}

// 2. Wrong keys and wrong tokens.

#[tokio::test]
async fn ten_wrong_keys_lock_the_source_out_until_the_lockout_ends() {
    let logs = logs();
    let limits = Limits { auth_lockout: Duration::from_secs(3), ..Limits::default() };
    let env = Env::start_trusting(limits, &["127.0.0.1/32"]).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;
    let wrong = wrong_keys(&key_id, &presented);

    for i in 0..10 {
        let (s, body) = send_from(&env, "203.0.113.10", &wrong[i % 3]).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    }
    // Locked out: even the right key is refused, before it is looked at.
    let r = env
        .http
        .post(env.data(&format!("/d/{presented}/v1/messages")))
        .header("x-forwarded-for", "203.0.113.10")
        .body(Env::message_body("claude-sonnet-4-5", false, "s").to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!((1..=3).contains(&retry_after(&r)));
    assert_eq!(r.headers()["cache-control"], "no-store");
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "poolgate: too many failed authentications from this address; try again later"}})
    );
    // A Codex path answers in the Codex shape; a key request is refused too.
    let r = env
        .http
        .post(env.data(&format!("/d/{presented}/backend-api/codex/responses")))
        .header("x-forwarded-for", "203.0.113.10")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert!(v.get("type").is_none(), "{v}");
    let r = env.http.post(env.data("/enroll")).header("x-forwarded-for", "203.0.113.10").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);

    // Another source is served; the admin listener is not locked.
    assert_eq!(send_from(&env, "203.0.113.11", &presented).await.0, StatusCode::OK);
    assert_eq!(admin_from(&env, "203.0.113.10", "/api/overview", Some(&env.token)).await.status(), StatusCode::OK);
    assert_eq!(env.seen().len(), 1);

    tokio::time::sleep(Duration::from_millis(3100)).await;
    assert_eq!(send_from(&env, "203.0.113.10", &presented).await.0, StatusCode::OK, "the lockout is over");

    // Within the log interval, the first failure and the start of the lock, each naming the
    // listener and the address, nothing presented.
    let lines = logs.lines_with("203.0.113.10");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert!(lines[0].contains("authentication failed") && !lines[0].contains("locked out"), "{}", lines[0]);
    assert!(lines[1].contains("authentication failed; the source is locked out"), "{}", lines[1]);
    let secret = presented.split_once('.').unwrap().1;
    for line in &lines {
        assert!(line.contains("WARN") && line.contains("device"), "{line}");
        for shown in [presented.as_str(), secret, key_id.as_str(), "not-a-key", "0123456789", "/d/", "v1/messages"] {
            assert!(!line.contains(shown), "{shown} in {line}");
        }
    }
}

#[tokio::test]
async fn a_success_does_not_erase_earlier_failures() {
    let env = Env::start_trusting(Limits::default(), &["127.0.0.1/32"]).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;
    let wrong = wrong_keys(&key_id, &presented);
    for i in 0..9 {
        assert_eq!(send_from(&env, "203.0.113.12", &wrong[i % 3]).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(send_from(&env, "203.0.113.12", &presented).await.0, StatusCode::OK);
    assert_eq!(send_from(&env, "203.0.113.12", &wrong[0]).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send_from(&env, "203.0.113.12", &presented).await.0, StatusCode::TOO_MANY_REQUESTS);

    // A disabled key presented with its right secret is not a guess.
    let (key2, presented2) = env.key("old laptop", None, &["default"]).await;
    env.patch(&format!("/api/keys/{key2}"), json!({"enabled": false})).await;
    for _ in 0..12 {
        assert_eq!(send_from(&env, "203.0.113.13", &presented2).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(send_from(&env, "203.0.113.13", &presented).await.0, StatusCode::OK);
}

#[tokio::test]
async fn failures_are_logged_at_most_once_per_interval_per_source() {
    let logs = logs();
    let limits = Limits { auth_failure_log_interval: Duration::from_secs(2), ..Limits::default() };
    let env = Env::start_trusting(limits, &["127.0.0.1/32"]).await;
    for _ in 0..3 {
        assert_eq!(send_from(&env, "203.0.113.14", "0123456789.x").await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(logs.lines_with("203.0.113.14").len(), 1);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_eq!(send_from(&env, "203.0.113.14", "0123456789.x").await.0, StatusCode::BAD_REQUEST);
    let lines = logs.lines_with("203.0.113.14");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert!(lines[1].contains("unlogged_failures=2"), "{}", lines[1]);
}

#[tokio::test]
async fn ten_wrong_admin_tokens_lock_the_source_out() {
    let logs = logs();
    let env = Env::start_trusting(Limits::default(), &["127.0.0.1/32"]).await;
    for _ in 0..10 {
        let r = admin_from(&env, "203.0.113.30", "/api/overview", Some("pga_wrong-token-value")).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    // Asking without a token is not a failure, and is not counted.
    assert_eq!(admin_from(&env, "203.0.113.31", "/api/keys", None).await.status(), StatusCode::UNAUTHORIZED);

    let r = admin_from(&env, "203.0.113.30", "/api/overview", Some(&env.token)).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let secs = retry_after(&r);
    assert!((59..=60).contains(&secs), "{secs}");
    assert_eq!(r.headers()["cache-control"], "no-store");
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v,
        json!({"error": {"code": "rate_limited", "message": "too many failed authentications from this address; try again later"}})
    );
    // The health answer stays, without the version for a locked-out source.
    for token in [Some(env.token.as_str()), None] {
        let r = admin_from(&env, "203.0.113.30", "/api/health", token).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.json::<Value>().await.unwrap(), json!({"ok": true}));
    }
    // The web UI needs no token; another source is served.
    assert_eq!(admin_from(&env, "203.0.113.30", "/", None).await.status(), StatusCode::OK);
    assert_eq!(admin_from(&env, "203.0.113.31", "/api/overview", Some(&env.token)).await.status(), StatusCode::OK);

    let lines = logs.lines_with("203.0.113.30");
    assert_eq!(lines.len(), 2, "the first failure and the start of the lock: {lines:#?}");
    assert!(lines[1].contains("locked out"), "{}", lines[1]);
    for line in &lines {
        assert!(line.contains("WARN") && line.contains("admin"), "{line}");
        assert!(!line.contains("pga_wrong") && !line.contains(&env.token), "{line}");
    }
}

#[tokio::test]
async fn health_gives_the_version_to_the_owner_only() {
    let env = Env::start().await;
    let get = |token: Option<&'static str>| {
        let mut req = env.http.get(env.admin("/api/health"));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        req.send()
    };
    assert_eq!(get(None).await.unwrap().json::<Value>().await.unwrap(), json!({"ok": true}));
    assert_eq!(get(Some("pga_wrong")).await.unwrap().json::<Value>().await.unwrap(), json!({"ok": true}));
    let r = env.http.get(env.admin("/api/health")).bearer_auth(&env.token).send().await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}));
    // The web UI's sidebar reads the version from the overview.
    assert_eq!(env.get("/api/overview").await["version"], env!("CARGO_PKG_VERSION"));
}

// 3. Connections.

#[tokio::test]
async fn a_source_over_its_share_of_connections_is_closed_at_once() {
    let limits = Limits { device_connections_per_source: 2, admin_connections_per_source: 1, ..Limits::default() };
    let env = Env::start_with(limits, None).await;

    let mut d1 = connect(env.gate.addr).await;
    let mut d2 = connect(env.gate.addr).await;
    served(&mut d1, "/nothing").await;
    served(&mut d2, "/nothing").await;
    let mut d3 = connect(env.gate.addr).await;
    assert!(closed_within(&mut d3, Duration::from_secs(2)).await.is_empty());

    let mut a1 = connect(env.gate.admin_addr).await;
    assert!(served(&mut a1, "/api/health").await.starts_with("HTTP/1.1 200"));
    let mut a2 = connect(env.gate.admin_addr).await;
    assert!(closed_within(&mut a2, Duration::from_secs(2)).await.is_empty());

    // A closed connection frees its place.
    drop(d1);
    drop(a1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut d4 = connect(env.gate.addr).await;
    served(&mut d4, "/nothing").await;
    let mut a3 = connect(env.gate.admin_addr).await;
    served(&mut a3, "/api/health").await;
    served(&mut d2, "/nothing").await;
}

#[tokio::test]
async fn each_listener_holds_its_own_total_of_connections() {
    let limits = Limits { max_connections: 2, admin_max_connections: 2, ..Limits::default() };
    let env = Env::start_with(limits, None).await;
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut c = connect(env.gate.addr).await;
        served(&mut c, "/nothing").await;
        held.push(c);
    }
    let mut extra = connect(env.gate.addr).await;
    assert!(closed_within(&mut extra, Duration::from_secs(2)).await.is_empty(), "the device listener is full");

    // A full device listener leaves the admin one its own room, up to its own total.
    let mut admin = Vec::new();
    for _ in 0..2 {
        let mut c = connect(env.gate.admin_addr).await;
        served(&mut c, "/api/health").await;
        admin.push(c);
    }
    let mut extra = connect(env.gate.admin_addr).await;
    assert!(closed_within(&mut extra, Duration::from_secs(2)).await.is_empty(), "the admin listener is full");

    held.pop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut again = connect(env.gate.addr).await;
    served(&mut again, "/nothing").await;
}

#[tokio::test]
async fn an_idle_kept_alive_connection_is_closed_after_the_idle_time() {
    let limits = Limits {
        idle_connection: Duration::from_millis(800),
        header_read: Duration::from_secs(5),
        ..Limits::default()
    };
    let env = Env::start_with(limits, None).await;
    let mut tcp = connect(env.gate.admin_addr).await;
    let first = served(&mut tcp, "/api/health").await;
    assert!(first.to_ascii_lowercase().contains("content-length: 11"), "{first}");
    // Each answer starts the idle time again.
    tokio::time::sleep(Duration::from_millis(500)).await;
    served(&mut tcp, "/api/health").await;
    let quiet = Instant::now();
    closed_within(&mut tcp, Duration::from_secs(4)).await;
    let waited = quiet.elapsed();
    assert!(waited >= Duration::from_millis(700), "closed after {waited:?}");
}

#[tokio::test]
async fn a_head_begun_on_a_kept_alive_connection_must_end_in_time() {
    let limits = Limits {
        header_read: Duration::from_millis(500),
        idle_connection: Duration::from_secs(60),
        ..Limits::default()
    };
    let env = Env::start_with(limits, None).await;
    let mut tcp = connect(env.gate.admin_addr).await;
    served(&mut tcp, "/api/health").await;
    // Idle past the head time: still open.
    tokio::time::sleep(Duration::from_millis(900)).await;
    served(&mut tcp, "/api/health").await;
    tcp.write_all(b"GET /api/health HTTP/1.1\r\nhost: x\r\n").await.unwrap();
    closed_within(&mut tcp, Duration::from_secs(3)).await;
}

#[tokio::test]
async fn a_long_answer_and_a_slow_body_are_not_cut() {
    let limits = Limits {
        header_read: Duration::from_millis(300),
        idle_connection: Duration::from_millis(300),
        ..Limits::default()
    };
    let mut env = Env::start_with(limits, None).await;
    // A pooled connection could be reused just as the server closes it for idleness.
    env.http = reqwest::Client::builder().pool_max_idle_per_host(0).build().unwrap();
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    env.mock.control.set_stream_pause(Duration::from_millis(400));
    let started = Instant::now();
    let r = env.send(&presented, "claude-sonnet-4-5", true, "slow").await;
    assert_eq!(r.status(), StatusCode::OK);
    let events = parse_sse(&r.text().await.unwrap());
    assert!(started.elapsed() > Duration::from_millis(700), "the answer was meant to outlast the clocks");
    assert_eq!(events.last().unwrap().0, "message_stop");
    env.mock.control.set_stream_pause(Duration::from_millis(15));

    let body = Env::message_body("claude-sonnet-4-5", false, "slow-body").to_string();
    let (a, b) = body.as_bytes().split_at(body.len() / 2);
    let mut tcp = connect(env.gate.addr).await;
    let head = format!(
        "POST /d/{presented}/v1/messages HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    tcp.write_all(head.as_bytes()).await.unwrap();
    tcp.write_all(a).await.unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    tcp.write_all(b).await.unwrap();
    let answer = read_answer(&mut tcp).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

// 4. Memory.

#[tokio::test]
async fn two_large_bodies_share_the_body_budget() {
    let limits =
        Limits { body_budget_bytes: 1 << 20, body_budget_wait: Duration::from_millis(500), ..Limits::default() };
    let env = Env::start_with(limits, None).await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let big = |session: &str, size: usize| {
        let mut body = Env::message_body("claude-sonnet-4-5", false, session);
        body["messages"][0]["content"] = json!("x".repeat(size));
        body.to_string().into_bytes()
    };
    let head = |len: usize| {
        format!(
            "POST /d/{presented}/v1/messages HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {len}\r\n\r\n"
        )
    };

    // The first request holds most of the 1 MiB budget while its body is still coming: its
    // buffer has grown to the 800 KiB it declared once 600 KiB came.
    let first = big("first", 800 << 10);
    let mut a = connect(env.gate.addr).await;
    a.write_all(head(first.len()).as_bytes()).await.unwrap();
    a.write_all(&first[..600 << 10]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    // The second finds no room for its 500 KiB within the wait.
    let second = big("second", 500 << 10);
    let (mut rd, mut wr) = connect(env.gate.addr).await.into_split();
    let to_send = [head(second.len()).into_bytes(), second.clone()].concat();
    let writer = tokio::spawn(async move {
        let _ = wr.write_all(&to_send).await;
        wr
    });
    let mut answer = Vec::new();
    let mut buf = [0u8; 4096];
    let read = async {
        while !answer.windows(4).any(|w| w == b"\r\n\r\n") || !answer.ends_with(b"}") {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => answer.extend_from_slice(&buf[..n]),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), read).await.expect("an answer to the second request");
    let answer = String::from_utf8_lossy(&answer).into_owned();
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    let json_start = answer.find("\r\n\r\n").unwrap() + 4;
    let v: Value = serde_json::from_str(&answer[json_start..]).unwrap();
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "poolgate: too many large requests at once"}})
    );
    drop(writer);

    // The first one completes; then the second goes through.
    a.write_all(&first[600 << 10..]).await.unwrap();
    let answer = read_answer(&mut a).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{}", &answer[..answer.len().min(300)]);
    let r = env.send_body(&presented, "second", String::from_utf8(second).unwrap()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let rows = env.ledger(3).await;
    assert!(rows.iter().any(|r| r["status"] == 503), "the refusal is booked");
}

#[tokio::test]
async fn one_key_has_at_most_its_share_of_requests_in_flight() {
    let limits = Limits { key_in_flight: 2, ..Limits::default() };
    let env = Env::start_with(limits, None).await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let (_, other) = env.key("desktop", None, &["default"]).await;
    env.mock.control.set_stream_pause(Duration::from_millis(300));

    let r1 = env.send(&presented, "claude-sonnet-4-5", true, "a").await;
    let r2 = env.send(&presented, "claude-sonnet-4-5", true, "b").await;
    assert_eq!((r1.status(), r2.status()), (StatusCode::OK, StatusCode::OK));
    let r3 = env.send(&presented, "claude-sonnet-4-5", false, "c").await;
    assert_eq!(r3.status(), StatusCode::TOO_MANY_REQUESTS);
    let v: Value = r3.json().await.unwrap();
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "poolgate: too many requests in flight for this key"}})
    );
    // Another key is not held back.
    assert_eq!(env.ok(&other, "claude-sonnet-4-5", "d").await, StatusCode::OK);

    r1.text().await.unwrap();
    r2.text().await.unwrap();
    env.mock.control.set_stream_pause(Duration::from_millis(15));
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "e").await, StatusCode::OK);
}

// Limits of one device key.

/// Creates a key with `limits` merged into its request; returns (key id, presented).
async fn limited_key(env: &Env, name: &str, limits: Value) -> (String, String) {
    let mut body = json!({"name": name, "route": ["default"]});
    body.as_object_mut().unwrap().extend(limits.as_object().unwrap().clone());
    let (s, v) = env.api(Method::POST, "/api/keys", Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    (v["key"]["id"].as_str().unwrap().to_owned(), v["presented"].as_str().unwrap().to_owned())
}

/// The keys list entry of `key_id`.
async fn key_entry(env: &Env, key_id: &str) -> Value {
    let keys = env.get("/api/keys").await;
    keys.as_array().unwrap().iter().find(|k| k["id"] == key_id).cloned().expect("key listed")
}

fn no_unified_headers(r: &reqwest::Response) {
    for name in r.headers().keys() {
        assert!(!name.as_str().starts_with("anthropic-ratelimit-unified"), "{name}");
    }
}

#[tokio::test]
async fn a_key_is_refused_from_outside_its_allowed_sources() {
    let logs = logs();
    let limits = Limits { auth_failures: 4, auth_lockout: Duration::from_secs(60), ..Limits::default() };
    let env = Env::start_trusting(limits, &["127.0.0.1/32"]).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) =
        limited_key(&env, "laptop", json!({"allowed_sources": ["203.0.113.192/28", "2001:db8::1"]})).await;

    assert_eq!(send_from(&env, "203.0.113.200", &presented).await.0, StatusCode::OK);
    let (s, body) = send_from(&env, "203.0.113.220", &presented).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "permission_error", "message": "poolgate: this device key is not accepted from this address"}})
    );
    // Every path under the key: a Codex one in the Codex shape, the hello, an unknown path.
    let r = env
        .http
        .post(env.data(&format!("/d/{presented}/backend-api/codex/responses")))
        .header("x-forwarded-for", "203.0.113.220")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    no_unified_headers(&r);
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v,
        json!({"error": {"type": "permission_error", "message": "poolgate: this device key is not accepted from this address"}})
    );
    let r = env
        .http
        .get(env.data(&format!("/d/{presented}/hello")))
        .header("x-forwarded-for", "203.0.113.220")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    // The fourth failure from the address locks it out, as wrong keys do.
    let (s, _) = send_from(&env, "203.0.113.220", &presented).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send_from(&env, "203.0.113.220", &presented).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "locked out");
    assert_eq!(env.seen().len(), 1, "nothing refused went upstream");

    // The refusals on the forwarded paths are booked.
    let rows = env.ledger(4).await;
    let refused: Vec<&Value> = rows.iter().filter(|r| r["status"] == 403).collect();
    assert_eq!(refused.len(), 3, "{rows:#?}");
    assert_eq!(refused[0]["error"], "this device key is not accepted from this address");

    let lines = logs.lines_with("203.0.113.220");
    assert!(!lines.is_empty());
    assert!(
        lines[0].contains("WARN") && lines[0].contains("a device key was presented from outside its allowed sources")
    );
    assert!(lines[0].contains(&key_id), "{}", lines[0]);
    let secret = presented.split_once('.').unwrap().1;
    for line in &lines {
        for shown in [presented.as_str(), secret, "/d/", "v1/messages"] {
            assert!(!line.contains(shown), "{shown} in {line}");
        }
    }
    let entry = key_entry(&env, &key_id).await;
    assert_eq!(entry["allowed_sources"], json!(["203.0.113.192/28", "2001:db8::1/128"]));
}

#[tokio::test]
async fn a_key_has_at_most_its_own_requests_in_flight() {
    let env = Env::start_with(Limits::default(), None).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = limited_key(&env, "laptop", json!({"max_in_flight": 1})).await;
    env.mock.control.set_stream_pause(Duration::from_millis(300));

    let r1 = env.send(&presented, "claude-sonnet-4-5", true, "a").await;
    assert_eq!(r1.status(), StatusCode::OK);
    let entry = key_entry(&env, &key_id).await;
    assert_eq!(entry["in_flight"], 1, "{entry}");
    assert_eq!(entry["tokens_today"], Value::Null, "no budget, no count");
    let r2 = env.send(&presented, "claude-sonnet-4-5", false, "b").await;
    assert_eq!(r2.status(), StatusCode::TOO_MANY_REQUESTS);
    no_unified_headers(&r2);
    let v: Value = r2.json().await.unwrap();
    assert_eq!(v["error"]["message"], "poolgate: too many requests in flight for this key");
    r1.text().await.unwrap();
    env.mock.control.set_stream_pause(Duration::from_millis(15));
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "c").await, StatusCode::OK);
}

#[tokio::test]
async fn a_key_is_held_to_its_requests_per_minute() {
    let env = Env::start_with(Limits::default(), None).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = limited_key(&env, "laptop", json!({"requests_per_minute": 2})).await;

    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "a").await, StatusCode::OK);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "b").await, StatusCode::OK);
    let r = env.send(&presented, "claude-sonnet-4-5", false, "c").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    no_unified_headers(&r);
    assert!((1..=60).contains(&retry_after(&r)), "{:?}", r.headers().get("retry-after"));
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "poolgate: this device key is limited to 2 requests per minute"}})
    );
    // A path that is not an inference call is not counted.
    let r = env
        .http
        .post(env.data(&format!("/d/{presented}/v1/messages/count_tokens")))
        .header("content-type", "application/json")
        .body(Env::message_body("claude-sonnet-4-5", false, "d").to_string())
        .send()
        .await
        .unwrap();
    assert_ne!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let entry = key_entry(&env, &key_id).await;
    assert_eq!(entry["requests_last_minute"], 2, "{entry}");
    assert_eq!(entry["requests_per_minute"], 2);

    // Raised, the limit lets the next one through at once; cleared, it is gone from the list.
    env.patch(&format!("/api/keys/{key_id}"), json!({"requests_per_minute": 3})).await;
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "e").await, StatusCode::OK);
    let v = env.patch(&format!("/api/keys/{key_id}"), json!({"requests_per_minute": null})).await;
    assert_eq!((v["requests_per_minute"].clone(), v["requests_last_minute"].clone()), (Value::Null, Value::Null));
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "f").await, StatusCode::OK);
}

#[tokio::test]
async fn the_refusals_of_a_key_book_a_bounded_number_of_rows() {
    let logs = logs();
    let limits = Limits { refusal_rows_per_minute: 2, ..Limits::default() };
    let env = Env::start_with(limits, None).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = limited_key(&env, "busy-laptop", json!({"requests_per_minute": 1})).await;
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "a").await, StatusCode::OK);
    for session in ["b", "c", "d", "e", "f"] {
        let r = env.send(&presented, "claude-sonnet-4-5", false, session).await;
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "every one is refused the same");
        assert!(r.headers().contains_key("retry-after"));
    }
    // A later request of another key is booked after them: the ledger holds all it will.
    let (_, other) = env.key("other", None, &["default"]).await;
    assert_eq!(env.ok(&other, "claude-sonnet-4-5", "g").await, StatusCode::OK);
    let rows = env.ledger(4).await;
    let mine: Vec<&Value> = rows.iter().filter(|r| r["key_id"] == key_id).collect();
    assert_eq!(mine.len(), 3, "one served and two refusals: {rows:#?}");
    assert_eq!(mine.iter().filter(|r| r["status"] == 429).count(), 2);
    let lines: Vec<String> =
        logs.lines_with(&key_id).into_iter().filter(|l| l.contains("without a ledger row")).collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
}

#[tokio::test]
async fn an_answer_left_before_its_end_counts_against_the_tokens_of_the_day() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = limited_key(&env, "laptop", json!({"tokens_per_day": 1_000_000})).await;
    env.mock.control.set_stream_pause(Duration::from_millis(300));
    let mut body = Env::message_body("claude-sonnet-4-5", true, "left");
    body["messages"][0]["content"] = json!("word ".repeat(8_000));
    let body = body.to_string();
    let mut r = env.send_body(&presented, "left", body).await;
    assert_eq!(r.status(), StatusCode::OK);
    let mut relayed = 0;
    while relayed < 400 {
        relayed += r.chunk().await.unwrap().expect("more of the answer").len() as u64;
    }
    drop(r);

    // The ledger row keeps the usage that was read; the day's count adds the answer's bytes
    // that were relayed without their usage.
    let row = env.ledger(1).await[0].clone();
    assert_eq!(row["error"], "client disconnected", "{row}");
    let input: u64 = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
        .iter()
        .map(|f| row["usage"][*f].as_u64().unwrap())
        .sum();
    let output = row["usage"]["output_tokens"].as_u64().unwrap();
    assert!(input > 0 && output < relayed / 4, "{row}");
    let counted = key_entry(&env, &key_id).await["tokens_today"].as_u64().unwrap();
    assert!(counted >= input + relayed / 4, "{counted} for {input} tokens read and {relayed} bytes relayed");
    env.mock.control.set_stream_pause(Duration::from_millis(15));
}

/// Signs a Codex account in through the web UI's flow, into the pool `default`.
async fn sign_in_codex(env: &Env, name: &str) {
    env.mock.control.add_codex_account(name);
    let (s, start) = env
        .api(Method::POST, "/api/accounts/login/start", Some(json!({"provider": "codex", "pools": ["default"]})))
        .await;
    assert_eq!(s, StatusCode::OK, "{start}");
    let page =
        env.http.get(format!("{}&account={name}", start["authorize_url"].as_str().unwrap())).send().await.unwrap();
    let location = page.headers()["location"].to_str().unwrap().to_owned();
    let (s, v) = env
        .api(Method::POST, "/api/accounts/login/finish", Some(json!({"login_id": start["login_id"], "code": location})))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

/// A streamed Codex request through the device listener.
async fn send_codex(env: &Env, presented: &str, body: &str) -> reqwest::Response {
    env.http
        .post(env.data(&format!("/d/{presented}/backend-api/codex/responses")))
        .header("content-type", "application/json")
        .header("user-agent", "codex_cli_rs/0.166.0")
        .body(body.to_owned())
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_codex_answer_left_before_its_end_counts_against_the_tokens_of_the_day() {
    let env = Env::start().await;
    sign_in_codex(&env, "cx").await;
    let (key_id, presented) = limited_key(&env, "laptop", json!({"tokens_per_day": 1_000_000})).await;
    env.mock.control.set_stream_pause(Duration::from_millis(300));
    let body = json!({
        "model": "gpt-5.5",
        "stream": true,
        "input": [{"role": "user", "content": "word ".repeat(2_000)}],
        "instructions": "x",
    })
    .to_string();
    let mut r = send_codex(&env, &presented, &body).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(!r.chunk().await.unwrap().expect("a first chunk").is_empty());
    drop(r);

    let row = env.ledger(1).await[0].clone();
    assert_eq!(row["error"], "client disconnected", "{row}");
    let counted = key_entry(&env, &key_id).await["tokens_today"].as_u64().unwrap();
    assert!(counted >= body.len() as u64 / 4, "{counted} for a body of {} bytes", body.len());
    env.mock.control.set_stream_pause(Duration::from_millis(15));
}

#[tokio::test]
async fn a_key_limited_per_minute_is_limited_on_the_codex_paths_too() {
    let env = Env::start().await;
    sign_in_codex(&env, "cx").await;
    let (_, presented) = limited_key(&env, "laptop", json!({"requests_per_minute": 1})).await;
    let body = r#"{"model":"gpt-5.5","stream":true,"input":[{"role":"user","content":"Morning"}],"instructions":"x"}"#;
    let r = send_codex(&env, &presented, body).await;
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();
    let r = send_codex(&env, &presented, body).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!((1..=60).contains(&retry_after(&r)));
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v,
        json!({"error": {"type": "rate_limit_error", "message": "poolgate: this device key is limited to 1 requests per minute"}})
    );
}

#[tokio::test]
async fn a_key_stops_at_its_tokens_of_the_day() {
    let dir = TestDir::new("key-tokens");
    let env = Env::start_with(Limits::default(), dir.data_dir()).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = limited_key(&env, "laptop", json!({"tokens_per_day": 1})).await;
    let day = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 86_400;
    let first_day = day();

    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "a").await, StatusCode::OK, "nothing used yet");
    let rows = env.ledger(1).await;
    let used: u64 = ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
        .iter()
        .map(|f| rows[0]["usage"][*f].as_u64().unwrap())
        .sum();
    assert!(used >= 1, "{}", rows[0]);
    let r = env.send(&presented, "claude-sonnet-4-5", false, "b").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    no_unified_headers(&r);
    assert!((1..=86_400).contains(&retry_after(&r)));
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v["error"]["message"],
        "poolgate: this device key has used its 1 tokens for today; the count starts again at 00:00 UTC"
    );
    let entry = key_entry(&env, &key_id).await;
    if day() == first_day {
        assert_eq!(entry["tokens_today"], used, "{entry}");
    }

    // A server started later reads the day from the ledger; raised, the budget lets it through.
    let Env { mock, gate, token, http } = env;
    gate.shutdown().await;
    let gate = poolgate::start(config(&mock, dir.data_dir(), Limits::default())).await.unwrap();
    let env = Env { mock, gate, token, http };
    let entry = key_entry(&env, &key_id).await;
    if day() == first_day {
        assert_eq!(entry["tokens_today"], used, "read from the ledger: {entry}");
        let r = env.send(&presented, "claude-sonnet-4-5", false, "c").await;
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    let v = env.patch(&format!("/api/keys/{key_id}"), json!({"tokens_per_day": 1_000_000_000_000u64})).await;
    assert_eq!(v["tokens_per_day"], 1_000_000_000_000u64);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "d").await, StatusCode::OK);
    let v = env.patch(&format!("/api/keys/{key_id}"), json!({"tokens_per_day": null})).await;
    assert_eq!((v["tokens_per_day"].clone(), v["tokens_today"].clone()), (Value::Null, Value::Null));
    let Env { gate, .. } = env;
    gate.shutdown().await;
}

#[tokio::test]
async fn key_limits_are_checked_set_and_cleared_through_the_api() {
    let env = Env::start_with(Limits::default(), None).await;
    for (body, field, message) in [
        (
            json!({"allowed_sources": ["10.0.0.0/8", "nowhere-value"]}),
            "allowed_sources",
            "allowed_sources: entry 2 is not",
        ),
        (json!({"allowed_sources": "10.0.0.0/8"}), "allowed_sources", "allowed_sources: must be a list"),
        (
            json!({"allowed_sources": ["10.0.0.0/8", "10.0.0.0/8"]}),
            "allowed_sources",
            "allowed_sources: entry 2 repeats",
        ),
        (json!({"allowed_sources": vec!["10.0.0.1"; 17]}), "allowed_sources", "allowed_sources: must have at most 16"),
        (json!({"max_in_flight": 0}), "max_in_flight", "max_in_flight: must be a whole number from 1 to 1024"),
        (json!({"max_in_flight": 1025}), "max_in_flight", "max_in_flight: must be a whole number from 1 to 1024"),
        (json!({"max_in_flight": "8"}), "max_in_flight", "max_in_flight: must be a whole number"),
        (
            json!({"requests_per_minute": 1.5}),
            "requests_per_minute",
            "requests_per_minute: must be a whole number from 1 to 100000",
        ),
        (
            json!({"tokens_per_day": 1_000_000_000_001u64}),
            "tokens_per_day",
            "tokens_per_day: must be a whole number from 1 to 1000000000000",
        ),
    ] {
        let mut req = json!({"name": "laptop"});
        req.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        let (s, v) = env.api(Method::POST, "/api/keys", Some(req)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {v}");
        let text = v["error"]["message"].as_str().unwrap();
        assert!(text.starts_with(message), "{text}");
        assert!(!text.contains("nowhere-value"), "{text}");
        assert_eq!(v["error"]["code"], "invalid_request", "{field}");
    }

    let (key_id, _) = limited_key(
        &env,
        "laptop",
        json!({"allowed_sources": ["192.168.1.10"], "max_in_flight": 4, "requests_per_minute": 100000, "tokens_per_day": 5000}),
    )
    .await;
    let entry = key_entry(&env, &key_id).await;
    let key = &entry;
    assert_eq!(key["allowed_sources"], json!(["192.168.1.10/32"]));
    assert_eq!((key["max_in_flight"].clone(), key["tokens_per_day"].clone()), (json!(4), json!(5000)));
    assert_eq!((entry["in_flight"].clone(), entry["tokens_today"].clone()), (json!(0), json!(0)));

    // Absent leaves, null and [] clear, a value sets; a rotation keeps them.
    let path = format!("/api/keys/{key_id}");
    let v = env.patch(&path, json!({"name": "renamed"})).await;
    assert_eq!(v["max_in_flight"], 4);
    let v = env.patch(&path, json!({"allowed_sources": [], "max_in_flight": null, "requests_per_minute": 7})).await;
    assert_eq!(v["allowed_sources"], json!([]));
    assert_eq!((v["max_in_flight"].clone(), v["requests_per_minute"].clone()), (Value::Null, json!(7)));
    let (s, v) = env.api(Method::PATCH, &path, Some(json!({"tokens_per_day": 0}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = env.api(Method::POST, &format!("{path}/rotate"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["key"]["requests_per_minute"].clone(), v["key"]["tokens_per_day"].clone()), (json!(7), json!(5000)));
    let entry = key_entry(&env, &key_id).await;
    assert_eq!(entry["requests_per_minute"], 7, "the stored key keeps them too");
}

#[tokio::test]
async fn with_the_lockout_off_no_number_of_wrong_keys_locks_a_source() {
    let limits = Limits { auth_failures: 0, ..Limits::default() };
    let env = Env::start_trusting(limits, &["127.0.0.1/32"]).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;
    let wrong = wrong_keys(&key_id, &presented);
    for i in 0..30 {
        assert_eq!(send_from(&env, "203.0.113.230", &wrong[i % 3]).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(send_from(&env, "203.0.113.230", &presented).await.0, StatusCode::OK);
}

// 5. What goes upstream.

/// Headers a proxy or a CDN in front of poolgate adds.
const PROXY_HEADERS: [(&str, &str); 12] = [
    ("x-forwarded-for", "203.0.113.60"),
    ("x-forwarded-proto", "https"),
    ("x-forwarded-host", "gate.example.org"),
    ("forwarded", "for=203.0.113.60;proto=https"),
    ("x-real-ip", "203.0.113.60"),
    ("via", "1.1 proxy"),
    ("true-client-ip", "203.0.113.60"),
    ("cdn-loop", "cloudflare"),
    ("cf-connecting-ip", "203.0.113.60"),
    ("cf-ray", "abc-CDG"),
    ("fly-client-ip", "203.0.113.60"),
    ("x-vercel-id", "cdg1::abc"),
];

fn with_proxy_headers(mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    for (name, value) in PROXY_HEADERS {
        req = req.header(name, value);
    }
    req
}

#[tokio::test]
async fn the_headers_of_proxies_in_front_never_reach_the_upstream() {
    let env = Env::start_trusting(Limits::default(), &["127.0.0.1/32"]).await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    let r = with_proxy_headers(env.http.post(env.data(&format!("/d/{presented}/v1/messages"))))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "claude-code-20250219")
        .header("content-type", "application/json")
        .body(Env::message_body("claude-sonnet-4-5", false, "proxied").to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen = env.seen();
    let names = &seen.last().unwrap().header_names;
    for (name, _) in PROXY_HEADERS {
        assert!(!names.iter().any(|n| n == name), "{name} reached the upstream: {names:?}");
    }
    assert!(names.iter().any(|n| n == "anthropic-beta"), "{names:?}");

    // The same on the Codex path.
    env.mock.control.add_codex_account("cx");
    let (s, start) = env
        .api(Method::POST, "/api/accounts/login/start", Some(json!({"provider": "codex", "pools": ["default"]})))
        .await;
    assert_eq!(s, StatusCode::OK, "{start}");
    let page = env.http.get(format!("{}&account=cx", start["authorize_url"].as_str().unwrap())).send().await.unwrap();
    let location = page.headers()["location"].to_str().unwrap().to_owned();
    let (s, v) = env
        .api(Method::POST, "/api/accounts/login/finish", Some(json!({"login_id": start["login_id"], "code": location})))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let body = r#"{"model":"gpt-5.5","stream":true,"input":[{"role":"user","content":"Morning"}],"instructions":"x"}"#;
    let r = with_proxy_headers(env.http.post(env.data(&format!("/d/{presented}/backend-api/codex/responses"))))
        .header("content-type", "application/json")
        .header("user-agent", "codex_cli_rs/0.166.0")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK, "{}", r.text().await.unwrap());
    r.bytes().await.unwrap();
    let seen = env.mock.control.codex_seen();
    let sent = seen.iter().rev().find(|q| q.path.ends_with("/responses")).expect("the codex request");
    for (name, _) in PROXY_HEADERS {
        assert!(sent.header_values(name).is_empty(), "{name} reached the codex backend");
    }
    assert_eq!(sent.header("user-agent"), Some("codex_cli_rs/0.166.0"));
}

// 6. Admin answers.

fn assert_admin_headers(r: &reqwest::Response, what: &str) {
    let h = r.headers();
    assert_eq!(h["x-content-type-options"], "nosniff", "{what}");
    assert_eq!(h["referrer-policy"], "no-referrer", "{what}");
    assert_eq!(h["cross-origin-opener-policy"], "same-origin", "{what}");
    assert_eq!(h["x-frame-options"], "DENY", "{what}");
    assert!(h["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"), "{what}");
}

#[tokio::test]
async fn every_admin_answer_carries_the_security_headers() {
    let env = Env::start().await;
    let cases: [(Method, &str, bool, StatusCode); 7] = [
        (Method::GET, "/api/overview", true, StatusCode::OK),
        (Method::GET, "/api/overview", false, StatusCode::UNAUTHORIZED),
        (Method::GET, "/api/health", false, StatusCode::OK),
        (Method::POST, "/api/health", false, StatusCode::METHOD_NOT_ALLOWED),
        (Method::GET, "/api/nothing-here", true, StatusCode::NOT_FOUND),
        (Method::GET, "/api/requests/export", true, StatusCode::OK),
        (Method::GET, "/d/x.y/v1/messages", false, StatusCode::NOT_FOUND),
    ];
    for (method, path, token, status) in cases {
        let mut req = env.http.request(method.clone(), env.admin(path));
        if token {
            req = req.bearer_auth(&env.token);
        }
        let r = req.send().await.unwrap();
        let what = format!("{method} {path}");
        assert_eq!(r.status(), status, "{what}");
        assert_admin_headers(&r, &what);
        if path.starts_with("/api/") {
            assert_eq!(r.headers()["cache-control"], "no-store", "{what}");
            assert_eq!(r.headers().get_all("cache-control").iter().count(), 1, "{what}");
            assert_eq!(r.headers()["content-security-policy"], "default-src 'none'; frame-ancestors 'none'", "{what}");
        }
    }
    // A page of the web UI keeps its own policy.
    let r = env.http.get(env.admin("/")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_admin_headers(&r, "GET /");
    assert!(r.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'self'"));
}
