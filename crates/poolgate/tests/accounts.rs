//! Adding accounts of every kind and reading them at once: the Claude and ChatGPT sign-ins
//! (by the server listener, by paste, by `poolgate login`), API-key accounts (creating,
//! editing, probing, a refused key), the paid fields of device keys, and the probe routes
//! for each kind of account. pg-mock plays every upstream; a plain HTTP client plays the
//! browser.

mod common;

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::{Env, id};
use poolgate::Limits;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

// Log capture: every line the servers of this test binary log, at every level.

#[derive(Clone)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn logs() -> &'static Captured {
    static LOGS: OnceLock<Captured> = OnceLock::new();
    LOGS.get_or_init(|| {
        let captured = Captured(Arc::default());
        let writer = captured.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .init();
        captured
    })
}

fn log_text() -> String {
    String::from_utf8_lossy(&logs().0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
}

/// A free port on 127.0.0.1, for a ChatGPT callback that must not be 1455.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// pg-mock and poolgate, the ChatGPT sign-in returning to `codex_port`.
async fn start(codex_port: u16) -> Env {
    logs();
    let mock = pg_mock::start("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let limits = Limits { sign_in_reading_retry: Duration::from_millis(200), ..Limits::default() };
    let mut config = common::config(&mock, None, limits);
    config.endpoints.codex.callback_port = codex_port;
    let gate = poolgate::start(config).await.unwrap();
    let token = gate.new_admin_token.clone().expect("a fresh store issues an admin token");
    let http = pg_upstream::http_client("poolgate-accounts-test").unwrap();
    Env { mock, gate, token, http }
}

fn query(url: &str) -> HashMap<String, String> {
    url::Url::parse(url).unwrap().query_pairs().into_owned().collect()
}

async fn post(env: &Env, path: &str, body: Value) -> (StatusCode, Value) {
    env.api(Method::POST, path, Some(body)).await
}

async fn start_login(env: &Env, body: Value) -> Value {
    let (s, v) = post(env, "/api/accounts/login/start", body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn finish(env: &Env, login_id: &Value, code: &str) -> (StatusCode, Value) {
    post(env, "/api/accounts/login/finish", json!({"login_id": login_id, "code": code})).await
}

async fn login_status(env: &Env, login_id: &Value) -> Value {
    env.get(&format!("/api/accounts/login/{}", login_id.as_str().unwrap())).await
}

/// Where the authorize page sends a browser that picks `account`.
async fn browse(env: &Env, url: &str, account: &str) -> String {
    let r = env.http.get(format!("{url}&account={account}")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FOUND, "the authorize page redirects");
    r.headers()["location"].to_str().unwrap().to_owned()
}

async fn land(env: &Env, location: &str) -> (StatusCode, String) {
    let r = env.http.get(location).send().await.unwrap();
    let s = r.status();
    (s, r.text().await.unwrap())
}

/// Whether nothing accepts connections on 127.0.0.1:`port` any more, waiting up to 3 s.
async fn closes(port: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn utilization(v: &Value, window: &str) -> Option<f64> {
    v["quota"][window]["utilization"].as_f64()
}

fn near(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 1e-9)
}

// Claude: the quota is read at sign-in.

#[tokio::test]
async fn a_claude_sign_in_answers_with_its_quota_already_read() {
    let env = start(free_port()).await;
    env.mock.control.add_account("alpha");
    env.mock.control.set_quota("alpha", 0.2, 0.35);

    // By paste: the answer of finish carries the reading.
    let start = start_login(&env, json!({})).await;
    let q = query(start["authorize_url"].as_str().unwrap());
    let code = env.mock.control.issue_code("alpha", &q["state"], &q["code_challenge"]);
    let (s, v) = finish(&env, &start["login_id"], &code).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["provider"], "anthropic");
    assert_eq!(v["kind"], "oauth");
    assert!(near(utilization(&v, "seven_day"), 0.35), "{v}");
    assert!(near(utilization(&v, "five_hour"), 0.2), "{v}");
    assert_eq!(v["quota"]["session_window"], true, "{v}");
    assert_eq!(v["last_probe"]["outcome"], "ok", "{v}");

    // A plan without a 5-hour window says so at once instead of "not measured yet".
    env.mock.control.add_account("bravo");
    env.mock.control.set_session_window("bravo", false);
    env.mock.control.set_quota("bravo", 0.0, 0.5);
    let start = start_login(&env, json!({"callback": "server"})).await;
    let location = browse(&env, start["browser_url"].as_str().unwrap(), "bravo").await;
    assert_eq!(land(&env, &location).await.0, StatusCode::OK);
    let st = login_status(&env, &start["login_id"]).await;
    assert_eq!(st["status"], "done", "{st}");
    let b = &st["account"];
    assert!(near(utilization(b, "seven_day"), 0.5), "{b}");
    assert_eq!(b["quota"]["session_window"], false, "{b}");
    assert_eq!(b["last_probe"]["outcome"], "ok", "{b}");
    assert_eq!(env.mock.control.usage_calls(), 2, "one reading per sign-in");
}

#[tokio::test]
async fn a_failed_reading_at_sign_in_is_recorded_and_the_sign_in_stands() {
    let env = start(free_port()).await;
    env.mock.control.add_account("alpha");
    env.mock.control.fail_usage(429, 1);
    let start = start_login(&env, json!({})).await;
    let q = query(start["authorize_url"].as_str().unwrap());
    let code = env.mock.control.issue_code("alpha", &q["state"], &q["code_challenge"]);
    let (s, v) = finish(&env, &start["login_id"], &code).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["last_probe"]["outcome"].as_str(), v["last_probe"]["http_status"].as_u64()),
        (Some("failed"), Some(429)),
        "{v}"
    );
    assert!(v["quota"]["seven_day"]["utilization"].is_null(), "{v}");

    // The reading is taken again in the background and the account shows its figures.
    let id = v["id"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(5);
    let account = loop {
        let list = env.get("/api/accounts").await;
        let a = list.as_array().unwrap().iter().find(|a| a["id"] == id.as_str()).cloned().unwrap();
        if a["last_probe"]["outcome"] == "ok" || Instant::now() > deadline {
            break a;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(account["last_probe"]["outcome"], "ok", "{account}");
    assert!(account["quota"]["seven_day"]["utilization"].is_number(), "{account}");
    assert_eq!(env.mock.control.usage_calls(), 2, "one failed reading, one taken again");
}

#[tokio::test]
async fn a_reading_that_keeps_failing_at_sign_in_is_tried_a_bounded_number_of_times() {
    let env = start(free_port()).await;
    env.mock.control.add_account("alpha");
    env.mock.control.fail_usage(503, 100);
    let start = start_login(&env, json!({})).await;
    let q = query(start["authorize_url"].as_str().unwrap());
    let code = env.mock.control.issue_code("alpha", &q["state"], &q["code_challenge"]);
    let (s, v) = finish(&env, &start["login_id"], &code).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(env.mock.control.usage_calls(), 4, "the first reading and three more");
}

#[tokio::test]
async fn a_refused_reading_at_sign_in_is_not_taken_again() {
    let env = start(free_port()).await;
    env.mock.control.add_account("alpha");
    env.mock.control.fail_usage(403, 1);
    let start = start_login(&env, json!({})).await;
    let q = query(start["authorize_url"].as_str().unwrap());
    let code = env.mock.control.issue_code("alpha", &q["state"], &q["code_challenge"]);
    let (s, v) = finish(&env, &start["login_id"], &code).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["last_probe"]["outcome"], "refused", "{v}");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(env.mock.control.usage_calls(), 1);
}

// Device keys: the paid fields.

#[tokio::test]
async fn keys_carry_the_paid_switch_and_cap() {
    let env = start(free_port()).await;
    let (s, v) =
        post(&env, "/api/keys", json!({"name": "laptop", "allow_paid": true, "paid_daily_cap_usd": 2.5})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["key"]["allow_paid"].as_bool(), v["key"]["paid_daily_cap_micros"].as_i64()),
        (Some(true), Some(2_500_000)),
        "{v}"
    );
    let presented = v["presented"].as_str().unwrap();
    assert_eq!(v["codex_base_url"].as_str().unwrap(), format!("{}/backend-api/codex", v["base_url"].as_str().unwrap()));
    let config = v["codex_config"].as_str().unwrap();
    assert!(config.contains(&format!("/d/{presented}/backend-api/codex\"")), "{config}");
    assert!(
        config.contains("wire_api = \"responses\"") && config.contains("model_provider = \"poolgate\""),
        "{config}"
    );
    let key_id = v["key"]["id"].as_str().unwrap().to_owned();

    let listed = env.get("/api/keys").await;
    let k = listed.as_array().unwrap().iter().find(|k| k["id"] == key_id.as_str()).unwrap().clone();
    assert_eq!((k["paid_daily_cap_usd"].as_f64(), k["paid_spent_today_usd"].as_f64()), (Some(2.5), Some(0.0)), "{k}");

    let path = format!("/api/keys/{key_id}");
    let v = env.patch(&path, json!({"paid_daily_cap_usd": 0.25})).await;
    assert_eq!(v["paid_daily_cap_micros"], 250_000, "{v}");
    let v = env.patch(&path, json!({"name": "renamed"})).await;
    assert_eq!(v["paid_daily_cap_micros"], 250_000, "an absent cap stays: {v}");
    let v = env.patch(&path, json!({"paid_daily_cap_usd": null, "allow_paid": false})).await;
    assert!(v["paid_daily_cap_micros"].is_null() && v["paid_daily_cap_usd"].is_null(), "null clears the cap: {v}");
    assert_eq!(v["allow_paid"], false);

    for (body, reason) in [
        (json!({"paid_daily_cap_usd": 0}), "out_of_range"),
        (json!({"paid_daily_cap_usd": -1}), "out_of_range"),
        (json!({"paid_daily_cap_usd": 1.0000001}), "too_precise"),
    ] {
        let (s, v) = env.api(Method::PATCH, &path, Some(body.clone())).await;
        assert_eq!(
            (s, v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some("paid_daily_cap_usd"), Some(reason)),
            "{body}: {v}"
        );
    }
    let (s, v) = post(&env, "/api/keys", json!({"name": "x", "paid_daily_cap_usd": 0.0000001})).await;
    assert_eq!((s, v["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("too_precise")), "{v}");
    let (s, v) = post(&env, "/api/keys", json!({"name": "plain"})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["key"]["allow_paid"].as_bool(), v["key"]["paid_daily_cap_micros"].is_null()),
        (Some(false), true),
        "paid is off by default: {v}"
    );
}

// API-key accounts.

const CUSTOM_KEY: &str = "sk-custom-SECRET-0123456789";

fn custom_account(name: &str) -> Value {
    json!({
        "name": name,
        "vendor": "custom",
        "upstream_base": "http://127.0.0.1:9/anthropic",
        "api_key": CUSTOM_KEY,
        "daily_cap_usd": 5,
        "models": ["claude-*"],
    })
}

#[tokio::test]
async fn a_custom_api_key_account_is_created_edited_and_never_shows_its_key() {
    let env = start(free_port()).await;
    let mut answers = String::new();
    let (s, v) = post(&env, "/api/accounts/apikey", custom_account("Backend")).await;
    answers.push_str(&v.to_string());
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        (v["provider"].as_str(), v["kind"].as_str(), v["name"].as_str()),
        (Some("anthropic"), Some("api_key"), Some("Backend"))
    );
    assert_eq!(v["api"]["vendor"], "custom");
    assert_eq!(v["api"]["auth_scheme"], "x_api_key", "custom defaults to x-api-key");
    assert_eq!(v["api"]["strip_request_fields"], json!([]));
    assert_eq!(v["api"]["models"], json!(["claude-*"]));
    assert_eq!(v["api"]["daily_cap_usd"], 5.0);
    assert_eq!((v["spend"]["today_usd"].as_f64(), v["spend"]["cap_usd"].as_f64()), (Some(0.0), Some(5.0)), "{v}");
    assert!(v["last_probe"].is_null(), "a custom upstream has no reading: {v}");
    assert_eq!(v["pools"], json!(["default"]));
    assert_eq!(v["account_uuid"], v["id"], "an API-key account is its own identity");
    let account = id(&v);

    // Editing the API fields.
    let path = format!("/api/accounts/{account}");
    let v = env
        .patch(&path, json!({"daily_cap_usd": 7.5, "direct_models": ["vendor/*"], "model_map": {"claude-x": "vendor/x"}, "priority": 3}))
        .await;
    answers.push_str(&v.to_string());
    assert_eq!((v["api"]["daily_cap_usd"].as_f64(), v["priority"].as_i64()), (Some(7.5), Some(3)), "{v}");
    assert_eq!(
        (v["api"]["direct_models"].clone(), v["api"]["model_map"].clone()),
        (json!(["vendor/*"]), json!({"claude-x": "vendor/x"}))
    );
    assert_eq!(v["api"]["models"], json!(["claude-*"]), "fields not named stay");
    let v = env.patch(&path, json!({"api_key": "sk-custom-NEWSECRET-9876"})).await;
    answers.push_str(&v.to_string());
    assert_eq!((v["state"].as_str(), v["status"].as_str()), (Some("ready"), Some("ready")), "{v}");
    for (body, field, reason) in [
        (json!({"daily_cap_usd": 0}), "daily_cap_usd", "out_of_range"),
        (json!({"daily_cap_usd": 10_000.5}), "daily_cap_usd", "out_of_range"),
        (json!({"upstream_base": "http://example.org/api"}), "upstream_base", "https_required"),
        (json!({"upstream_base": "https://elsewhere.example/api"}), "api_key", "key_required_for_new_base"),
        (
            json!({"upstream_base": "https://169.254.169.254/latest", "api_key": "sk-custom-OTHER-0123"}),
            "upstream_base",
            "forbidden_address",
        ),
        (json!({"models": [""]}), "models", "bad_pattern"),
        (json!({"api_key": "has space"}), "api_key", "bad_format"),
        (
            json!({"prices": [{"pattern": "claude-*", "input": -1, "output": 0, "cache_read": 0, "cache_write": 0}]}),
            "prices",
            "out_of_range",
        ),
    ] {
        let (s, e) = env.api(Method::PATCH, &path, Some(body.clone())).await;
        answers.push_str(&e.to_string());
        assert_eq!(
            (s, e["error"]["field"].as_str(), e["error"]["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some(field), Some(reason)),
            "{body}: {e}"
        );
    }
    assert_eq!(env.account(&account).await["api"]["daily_cap_usd"], 7.5, "a refused patch changes nothing");
    // The same host on another path keeps the key; another host takes one with it.
    let v = env.patch(&path, json!({"upstream_base": "http://127.0.0.1:9/other"})).await;
    assert_eq!(v["api"]["upstream_base"], "http://127.0.0.1:9/other", "{v}");
    let v = env
        .patch(&path, json!({"upstream_base": "http://localhost:9/anthropic", "api_key": "sk-custom-THIRD-0123"}))
        .await;
    answers.push_str(&v.to_string());
    assert_eq!(v["api"]["upstream_base"], "http://localhost:9/anthropic", "{v}");

    // A custom upstream has nothing to probe; the probe-all route skips it.
    let (s, e) = env.api(Method::POST, &format!("/api/accounts/{account}/probe"), None).await;
    answers.push_str(&e.to_string());
    assert_eq!((s, e["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("probe_unsupported")), "{e}");
    let (s, all) = env.api(Method::POST, "/api/accounts/probe", None).await;
    answers.push_str(&all.to_string());
    assert_eq!(s, StatusCode::OK, "{all}");
    assert!(all.as_array().unwrap()[0]["last_probe"].is_null(), "{all}");

    // An oauth account takes no API field.
    env.mock.control.add_account("alpha");
    let alpha = env.sign_in("alpha", &["default"]).await;
    let (s, e) = env.api(Method::PATCH, &format!("/api/accounts/{}", id(&alpha)), Some(json!({"models": ["x"]}))).await;
    assert_eq!((s, e["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("not_api_key")), "{e}");

    // The key is in no answer.
    let everything = format!("{answers}{}{}", env.get("/api/accounts").await, env.get("/api/overview").await);
    for secret in [CUSTOM_KEY, "NEWSECRET"] {
        assert!(!everything.contains(secret), "the key is never shown");
    }
}

#[tokio::test]
async fn api_key_account_creation_checks_its_inputs() {
    let env = start(free_port()).await;
    let with = |patch: Value| {
        let mut body = custom_account("x");
        for (k, v) in patch.as_object().unwrap() {
            if v.is_null() {
                body.as_object_mut().unwrap().remove(k);
            } else {
                body[k] = v.clone();
            }
        }
        body
    };
    for (body, field, reason) in [
        (with(json!({"upstream_base": null})), "upstream_base", "required"),
        (with(json!({"upstream_base": "http://10.0.0.1/api"})), "upstream_base", "https_required"),
        (with(json!({"upstream_base": "https://host/api/"})), "upstream_base", "trailing_slash"),
        (with(json!({"upstream_base": "https://169.254.169.254/latest"})), "upstream_base", "forbidden_address"),
        (with(json!({"upstream_base": "http://[fe80::1]:8000/v1"})), "upstream_base", "forbidden_address"),
        (with(json!({"upstream_base": "https://0.0.0.0/v1"})), "upstream_base", "forbidden_address"),
        (with(json!({"upstream_base": "https://[fd00:ec2::254]/v1"})), "upstream_base", "forbidden_address"),
        (with(json!({"upstream_base": "gopher://127.0.0.1/v1"})), "upstream_base", "bad_scheme"),
        (with(json!({"daily_cap_usd": 0})), "daily_cap_usd", "out_of_range"),
        (with(json!({"daily_cap_usd": 10_001})), "daily_cap_usd", "out_of_range"),
        (with(json!({"daily_cap_usd": 0.1234567})), "daily_cap_usd", "too_precise"),
        (with(json!({"api_key": ""})), "api_key", "empty"),
        (with(json!({"name": "  "})), "name", "empty"),
        (with(json!({"pools": ["Bad Pool"]})), "pools", "invalid_pool_name"),
        (with(json!({"strip_request_fields": ["metadata", "metadata"]})), "strip_request_fields", "duplicate"),
        (with(json!({"model_map": {"claude-x": ""}})), "model_map", "bad_model"),
        (with(json!({"provider": "codex"})), "provider", "unsupported_kind"),
    ] {
        let (s, v) = post(&env, "/api/accounts/apikey", body.clone()).await;
        assert_eq!(
            (s, v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some(field), Some(reason)),
            "{body}: {v}"
        );
        assert!(!v.to_string().contains(CUSTOM_KEY), "an error never repeats the key: {v}");
    }
    let (s, v) =
        post(&env, "/api/accounts/apikey", json!({"name": "x", "vendor": "acme", "api_key": "k", "daily_cap_usd": 1}))
            .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(env.get("/api/accounts").await, json!([]), "nothing was stored");
}

// ChatGPT (Codex) sign-in.

/// A server whose ChatGPT sign-in returns to a free port, which the mock registers.
async fn start_codex() -> (Env, u16) {
    let port = free_port();
    let env = start(port).await;
    env.mock.control.set_codex_callback_port(port);
    (env, port)
}

fn codex_uuid(env: &Env, name: &str) -> String {
    env.mock.control.codex_accounts().into_iter().find(|a| a.name == name).unwrap().chatgpt_account_id
}

/// Signs the mock ChatGPT account `name` in by paste; returns the account view.
async fn codex_sign_in(env: &Env, name: &str) -> Value {
    env.mock.control.add_codex_account(name);
    let start = start_login(env, json!({"provider": "codex"})).await;
    let location = browse(env, start["authorize_url"].as_str().unwrap(), name).await;
    let (s, v) = finish(env, &start["login_id"], &location).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

#[tokio::test]
async fn a_chatgpt_sign_in_finishes_through_the_server_listener_and_reads_the_quota() {
    let (env, port) = start_codex().await;
    env.mock.control.add_codex_account("cx");
    env.mock.control.set_codex_quota("cx", 30.0);
    let start = start_login(&env, json!({"provider": "codex", "callback": "server", "pools": ["team"]})).await;
    assert_eq!(
        (start["callback_port"].as_u64(), start["callback_path"].as_str()),
        (Some(u64::from(port)), Some("/auth/callback")),
        "{start}"
    );
    let authorize = start["authorize_url"].as_str().unwrap();
    assert_eq!(start["browser_url"].as_str(), Some(authorize), "one authorize URL");
    let q = query(authorize);
    assert_eq!(q["redirect_uri"], format!("http://localhost:{port}/auth/callback"));
    assert!(!q.contains_key("originator") && !q.contains_key("codex_cli_simplified_flow"), "{authorize}");
    assert_eq!(login_status(&env, &start["login_id"]).await["status"], "pending");

    let location = browse(&env, authorize, "cx").await;
    assert!(location.starts_with(&format!("http://localhost:{port}/auth/callback?")), "{location}");
    let (s, page) = land(&env, &location).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert!(page.contains("cx@chatgpt.mock.test"), "{page}");
    assert!(closes(port).await, "the listener closes once the sign-in is done");

    let st = login_status(&env, &start["login_id"]).await;
    assert_eq!((st["status"].as_str(), st["created"].as_bool()), (Some("done"), Some(true)), "{st}");
    let a = &st["account"];
    assert_eq!((a["provider"].as_str(), a["kind"].as_str()), (Some("codex"), Some("oauth")), "{a}");
    assert_eq!(a["name"], "cx@chatgpt.mock.test", "the name defaults to the email");
    assert_eq!(a["tier"], "pro");
    assert_eq!(a["pools"], json!(["team"]));
    assert_eq!(a["account_uuid"].as_str(), Some(codex_uuid(&env, "cx").as_str()));
    assert!(
        a["refresh_expires_at"].is_null() && a["refresh_expiry_assumed"] == false,
        "no estimated refresh expiry: {a}"
    );
    assert!(a["org_uuid"].is_null() && a["org_name"].is_null(), "{a}");
    // The quota is read at sign-in.
    assert!(near(utilization(a, "seven_day"), 0.30), "{a}");
    assert_eq!(a["last_probe"]["outcome"], "ok", "{a}");
    assert_eq!(env.mock.control.codex_usage_calls(), 1);

    // poolgate's own calls name poolgate, and the reading presents the account id.
    let agents = env.mock.control.codex_token_user_agents();
    assert_eq!(agents.len(), 1, "exactly one code exchange");
    assert!(agents.iter().all(|ua| ua.starts_with("poolgate/")), "{agents:?}");
    let reading = env.mock.control.codex_seen().into_iter().find(|r| r.path == "/backend-api/wham/usage").unwrap();
    assert!(reading.header("user-agent").unwrap().starts_with("poolgate/"));
    assert_eq!(reading.header("chatgpt-account-id"), Some(codex_uuid(&env, "cx").as_str()));
    assert!(reading.header("originator").is_none());
}

#[tokio::test]
async fn a_chatgpt_sign_in_by_paste_needs_the_whole_address() {
    let (env, port) = start_codex().await;
    env.mock.control.add_codex_account("cx");
    let start = start_login(&env, json!({"provider": "codex"})).await;
    assert_eq!(start["callback_port"].as_u64(), Some(u64::from(port)), "the fixed port is named even for a paste");
    let location = browse(&env, start["authorize_url"].as_str().unwrap(), "cx").await;
    let code = query(&location)["code"].clone();

    // A bare code cannot have its state checked: refused, nothing exchanged.
    let (s, v) = finish(&env, &start["login_id"], &code).await;
    assert_eq!(
        (s, v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("code"), Some("state_required")),
        "{v}"
    );
    let (s, v) = finish(&env, &start["login_id"], start["authorize_url"].as_str().unwrap()).await;
    assert_eq!((s, v["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("is_authorize_link")), "{v}");
    let other_state = location.replace(&query(&location)["state"], "not-this-one");
    let (s, v) = finish(&env, &start["login_id"], &other_state).await;
    assert_eq!((s, v["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("state_mismatch")), "{v}");
    assert_eq!(env.mock.control.codex_token_calls(), 0);
    assert_eq!(login_status(&env, &start["login_id"]).await["status"], "pending");

    // The address as the address bar shows it, scheme hidden.
    let shown = location.trim_start_matches("http://");
    let (s, v) = finish(&env, &start["login_id"], &format!("  {shown} ")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["provider"].as_str(), v["email"].as_str()), (Some("codex"), Some("cx@chatgpt.mock.test")), "{v}");
    assert_eq!(v["last_probe"]["outcome"], "ok", "{v}");

    // A caller-run listener must be on the registered port.
    let (s, v) = post(
        &env,
        "/api/accounts/login/start",
        json!({"provider": "codex", "callback": {"port": port.wrapping_add(1).max(1024)}}),
    )
    .await;
    assert_eq!(
        (s, v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("callback"), Some("fixed_redirect_port")),
        "{v}"
    );
    let v = start_login(&env, json!({"provider": "codex", "callback": {"port": port}})).await;
    assert_eq!(v["callback_path"], "/auth/callback");
    let (s, v) = post(&env, "/api/accounts/login/start", json!({"provider": "openai"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

#[tokio::test]
async fn the_chatgpt_listener_reports_a_taken_port_and_gives_way_to_a_newer_sign_in() {
    let (env, port) = start_codex().await;
    env.mock.control.add_codex_account("cx");
    {
        let _held = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let (s, v) = post(&env, "/api/accounts/login/start", json!({"provider": "codex", "callback": "server"})).await;
        assert_eq!(
            (s, v["error"]["code"].as_str(), v["error"]["field"].as_str()),
            (StatusCode::CONFLICT, Some("port_in_use"), Some("callback")),
            "{v}"
        );
        assert!(v["error"]["message"].as_str().unwrap().contains("codex login"), "{v}");
    }

    // A second "server" sign-in takes the port over; the first stays open for paste.
    let first = start_login(&env, json!({"provider": "codex", "callback": "server"})).await;
    let second = start_login(&env, json!({"provider": "codex", "callback": "server"})).await;
    assert_eq!(login_status(&env, &first["login_id"]).await["status"], "pending");
    let location = browse(&env, second["authorize_url"].as_str().unwrap(), "cx").await;
    assert_eq!(land(&env, &location).await.0, StatusCode::OK, "the port now serves the second sign-in");
    assert_eq!(login_status(&env, &second["login_id"]).await["status"], "done");
    let location = browse(&env, first["authorize_url"].as_str().unwrap(), "cx").await;
    let (s, v) = finish(&env, &first["login_id"], &location).await;
    assert_eq!((s, v["provider"].as_str()), (StatusCode::OK, Some("codex")), "{v}");
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 1, "the same ChatGPT account, renewed");
}

#[tokio::test]
async fn signing_a_chatgpt_account_in_again_follows_the_mismatch_rule() {
    let (env, port) = start_codex().await;
    let a = codex_sign_in(&env, "cx-a").await;
    let b = codex_sign_in(&env, "cx-b").await;
    env.mock.control.add_codex_account("cx-c");

    // The browser signed in to another known account: its credentials are renewed, 409.
    let start = start_login(&env, json!({"provider": "codex", "callback": "server", "account_id": id(&a)})).await;
    let location = browse(&env, start["authorize_url"].as_str().unwrap(), "cx-b").await;
    let (s, page) = land(&env, &location).await;
    assert_eq!(s, StatusCode::CONFLICT, "{page}");
    let st = login_status(&env, &start["login_id"]).await;
    assert_eq!(
        (st["status"].as_str(), st["error"]["code"].as_str()),
        (Some("failed"), Some("account_mismatch")),
        "{st}"
    );
    assert_eq!(st["error"]["signed_in_as"]["id"].as_str(), Some(id(&b).as_str()));
    assert!(closes(port).await);

    // An unknown account: 409, nothing stored, the sign-in open for the right account.
    let start = start_login(&env, json!({"provider": "codex", "account_id": id(&a)})).await;
    let location = browse(&env, start["authorize_url"].as_str().unwrap(), "cx-c").await;
    let (s, v) = finish(&env, &start["login_id"], &location).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("account_mismatch")), "{v}");
    assert!(v["error"].get("signed_in_as").is_none(), "{v}");
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 2);
    let location = browse(&env, start["authorize_url"].as_str().unwrap(), "cx-a").await;
    let (s, v) = finish(&env, &start["login_id"], &location).await;
    assert_eq!((s, id(&v)), (StatusCode::OK, id(&a)), "{v}");

    // A Claude account is not signed in again through ChatGPT, nor the other way round.
    let claude = env.sign_in("alpha", &["default"]).await;
    let (s, v) = post(&env, "/api/accounts/login/start", json!({"provider": "codex", "account_id": id(&claude)})).await;
    assert_eq!(
        (s, v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("account_id"), Some("wrong_provider")),
        "{v}"
    );
    let (s, v) = post(&env, "/api/accounts/login/start", json!({"account_id": id(&a)})).await;
    assert_eq!((s, v["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("wrong_provider")), "{v}");
}

#[tokio::test]
async fn a_refused_chatgpt_sign_in_fails_on_the_listener() {
    let (env, port) = start_codex().await;
    env.mock.control.set_authorize(Some(pg_mock::MockAuthorize::Deny));
    let start = start_login(&env, json!({"provider": "codex", "callback": "server"})).await;
    let r = env.http.get(start["authorize_url"].as_str().unwrap()).send().await.unwrap();
    let location = r.headers()["location"].to_str().unwrap().to_owned();
    let (s, page) = land(&env, &location).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{page}");
    let st = login_status(&env, &start["login_id"]).await;
    assert_eq!(
        (st["status"].as_str(), st["error"]["detail"].as_str()),
        (Some("failed"), Some("access_denied (The user denied access)")),
        "{st}"
    );
    assert!(closes(port).await);
    assert_eq!(env.mock.control.codex_token_calls(), 0);
}

// Probing each kind of account.

#[tokio::test]
async fn the_probe_routes_read_each_kind_of_account() {
    let (env, _) = start_codex().await;
    let cx = codex_sign_in(&env, "cx").await;
    env.mock.control.set_codex_quota("cx", 55.0);
    let path = format!("/api/accounts/{}/probe", id(&cx));
    let (s, v) = env.api(Method::POST, &path, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(near(utilization(&v, "seven_day"), 0.55), "{v}");
    assert_eq!(v["last_probe"]["outcome"], "ok");
    env.mock.control.fail_codex_usage(403, 1);
    let (_, v) = env.api(Method::POST, &path, None).await;
    assert_eq!(
        (v["last_probe"]["outcome"].as_str(), v["last_probe"]["http_status"].as_u64()),
        (Some("refused"), Some(403)),
        "{v}"
    );
    assert_eq!(v["state"], "ready", "a refused reading benches nothing");

    let key = "sk-or-v1-PROBE-SECRET";
    env.mock.control.add_openrouter_key(key);
    let (s, or) = post(&env, "/api/accounts/apikey", openrouter_account(&env, "OR", key)).await;
    assert_eq!(s, StatusCode::CREATED, "{or}");
    env.mock.control.set_openrouter_usage(key, 0.75, 2.0);
    let (s, v) = env.api(Method::POST, &format!("/api/accounts/{}/probe", id(&or)), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["last_probe"]["outcome"].as_str(), v["spend"]["today_usd"].as_f64()),
        (Some("ok"), Some(0.75)),
        "{v}"
    );

    let (s, custom) = post(&env, "/api/accounts/apikey", custom_account("custom")).await;
    assert_eq!(s, StatusCode::CREATED, "{custom}");
    let calls = (env.mock.control.codex_usage_calls(), env.mock.control.openrouter_key_calls());
    let (s, all) = env.api(Method::POST, "/api/accounts/probe", None).await;
    assert_eq!(s, StatusCode::OK, "{all}");
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert_eq!(
        (env.mock.control.codex_usage_calls(), env.mock.control.openrouter_key_calls()),
        (calls.0 + 1, calls.1 + 1),
        "the custom account is skipped"
    );
    assert!(all.as_array().unwrap().iter().find(|a| a["id"] == custom["id"]).unwrap()["last_probe"].is_null());
}

#[tokio::test]
async fn a_codex_probe_refused_with_401_refreshes_once_and_reads_again() {
    let (env, _) = start_codex().await;
    let cx = codex_sign_in(&env, "cx").await;
    env.mock.control.set_codex_quota("cx", 12.0);
    let (calls, refresh) = (env.mock.control.codex_token_calls(), env.mock.control.current_codex_refresh_token("cx"));
    env.mock.control.fail_codex_usage(401, 1);
    let (s, v) = env.api(Method::POST, &format!("/api/accounts/{}/probe", id(&cx)), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["last_probe"]["outcome"], "ok", "{v}");
    assert!(near(utilization(&v, "seven_day"), 0.12), "{v}");
    assert_eq!(env.mock.control.codex_token_calls(), calls + 1, "one refresh");
    assert_ne!(env.mock.control.current_codex_refresh_token("cx"), refresh, "the refresh token rotated");
    assert!(env.mock.control.codex_token_user_agents().iter().all(|ua| ua.starts_with("poolgate/")));
}

// OpenRouter accounts.

fn openrouter_account(env: &Env, name: &str, key: &str) -> Value {
    json!({"name": name, "vendor": "openrouter", "upstream_base": env.mock.openrouter_base(), "api_key": key, "daily_cap_usd": 5})
}

#[tokio::test]
async fn an_openrouter_account_reads_its_key_at_creation_and_refuses_a_bad_one() {
    let (env, _) = start_codex().await;
    let key = "sk-or-v1-GOOD-SECRET-0001";
    env.mock.control.add_openrouter_key(key);
    env.mock.control.set_openrouter_usage(key, 1.25, 3.0);
    env.mock.control.set_openrouter_limit(key, Some(10.0));

    let mut answers = String::new();
    let (s, v) = post(&env, "/api/accounts/apikey", openrouter_account(&env, "OpenRouter", key)).await;
    answers.push_str(&v.to_string());
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        (v["api"]["vendor"].as_str(), v["api"]["auth_scheme"].as_str()),
        (Some("openrouter"), Some("bearer")),
        "{v}"
    );
    assert_eq!(v["api"]["strip_request_fields"], json!(["metadata"]), "the preset strips metadata");
    assert_eq!((v["spend"]["today_usd"].as_f64(), v["spend"]["cap_usd"].as_f64()), (Some(1.25), Some(5.0)), "{v}");
    assert_eq!(v["spend"]["limit_remaining_usd"].as_f64(), Some(7.0), "{v}");
    assert!(v["spend"]["reading_at"].as_i64().is_some(), "{v}");
    assert_eq!(v["last_probe"]["outcome"], "ok", "{v}");
    let account = id(&v);
    let reading = env.mock.control.openrouter_seen().into_iter().find(|r| r.path == "/openrouter/api/v1/key").unwrap();
    assert!(reading.header("user-agent").unwrap().starts_with("poolgate/"));
    assert_eq!(reading.header("authorization"), Some(format!("Bearer {key}").as_str()));

    // A key the provider refuses is not stored, on creation or as a replacement.
    let bad = "sk-or-v1-BAD-SECRET-0002";
    let (s, e) = post(&env, "/api/accounts/apikey", openrouter_account(&env, "Bad", bad)).await;
    answers.push_str(&e.to_string());
    assert_eq!(
        (s, e["error"]["field"].as_str(), e["error"]["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("api_key"), Some("invalid_api_key")),
        "{e}"
    );
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 1);
    let path = format!("/api/accounts/{account}");
    let (s, e) = env.api(Method::PATCH, &path, Some(json!({"api_key": bad, "name": "renamed"}))).await;
    answers.push_str(&e.to_string());
    assert_eq!((s, e["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_api_key")), "{e}");
    assert_eq!(env.account(&account).await["name"], "OpenRouter", "a refused patch changes nothing");

    // A new good key replaces the old one and is read at once.
    let fresh = "sk-or-v1-FRESH-SECRET-0003";
    env.mock.control.add_openrouter_key(fresh);
    env.mock.control.set_openrouter_usage(fresh, 2.5, 2.5);
    let v = env.patch(&path, json!({"api_key": fresh})).await;
    answers.push_str(&v.to_string());
    assert_eq!((v["state"].as_str(), v["spend"]["today_usd"].as_f64()), (Some("ready"), Some(2.5)), "{v}");
    let (s, v) = env.api(Method::POST, &format!("{path}/probe"), None).await;
    answers.push_str(&v.to_string());
    assert_eq!(s, StatusCode::OK, "{v}");
    let last =
        env.mock.control.openrouter_seen().into_iter().rev().find(|r| r.path == "/openrouter/api/v1/key").unwrap();
    assert_eq!(last.header("authorization"), Some(format!("Bearer {fresh}").as_str()), "the probe uses the new key");

    // The keys appear in no answer and no log line.
    let everything = format!(
        "{answers}{}{}{}{}",
        env.get("/api/accounts").await,
        env.get("/api/overview").await,
        env.get("/api/requests").await,
        env.get("/api/usage/summary?group_by=account").await
    );
    let logged = log_text();
    for secret in [key, bad, fresh] {
        assert!(!everything.contains(secret), "a key is never shown");
        assert!(!logged.contains(secret), "a key is never logged");
    }
    assert!(logged.contains("API-key account added"), "the log capture works");
}

// `poolgate login --provider codex`.

fn spawn_login(env: &Env, extra: &[&str]) -> std::process::Child {
    std::process::Command::new(env!("CARGO_BIN_EXE_poolgate"))
        .args(["login", "--provider", "codex", "--server", &env.admin(""), "--no-browser"])
        .args(extra)
        .env("POOLGATE_ADMIN_TOKEN", &env.token)
        .env("RUST_LOG", "warn")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn poolgate_login_adds_a_chatgpt_account_on_the_port_the_server_names() {
    let (env, port) = start_codex().await;
    env.mock.control.add_codex_account("cx");
    let mut child = spawn_login(&env, &["--pool", "team"]);
    let (lines_tx, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = lines_tx.send(line);
        }
    });
    let mut printed = Vec::new();
    let browser_url = loop {
        let line =
            tokio::time::timeout(Duration::from_secs(30), lines.recv()).await.unwrap().expect("the CLI prints the URL");
        printed.push(line.clone());
        if let Some(url) = line.trim().strip_prefix("http") {
            break format!("http{url}");
        }
    };
    assert_eq!(query(&browser_url)["redirect_uri"], format!("http://localhost:{port}/auth/callback"));
    let location = browse(&env, &browser_url, "cx").await;
    let (s, page) = land(&env, &location).await;
    assert_eq!(s, StatusCode::OK, "{page}");

    let status = tokio::task::spawn_blocking(move || child.wait()).await.unwrap().unwrap();
    while let Ok(line) = lines.try_recv() {
        printed.push(line);
    }
    assert!(status.success(), "{printed:?}");
    assert!(printed.iter().any(|l| l.starts_with("Signed in: account")), "{printed:?}");
    let accounts = env.get("/api/accounts").await;
    let accounts = accounts.as_array().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!((accounts[0]["provider"].as_str(), accounts[0]["pools"].clone()), (Some("codex"), json!(["team"])));
    assert_eq!(accounts[0]["last_probe"]["outcome"], "ok");
}

#[tokio::test]
async fn poolgate_login_says_when_the_chatgpt_port_is_taken() {
    let (env, port) = start_codex().await;
    let _held = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let child = spawn_login(&env, &[]);
    let out = tokio::task::spawn_blocking(move || child.wait_with_output()).await.unwrap().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(&format!("port {port} is in use (a running `codex login` holds it)")), "{err}");
}
