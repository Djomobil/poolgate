//! Journeys across several parts at once, against pg-mock: a ChatGPT sign-in followed by
//! Codex requests streamed through, and Claude requests moving to a paid OpenRouter account
//! once the subscriptions are out, with costs booked and the daily caps enforced.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::{Env, id};
use poolgate::Limits;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// pg-mock and poolgate, the ChatGPT sign-in returning to a free port the mock registers.
async fn start(limits: Limits) -> Env {
    let mock = pg_mock::start("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let port = free_port();
    mock.control.set_codex_callback_port(port);
    let mut config = common::config(&mock, None, limits);
    config.endpoints.codex.callback_port = port;
    let gate = poolgate::start(config).await.unwrap();
    let token = gate.new_admin_token.clone().expect("a fresh store issues an admin token");
    let http = pg_upstream::http_client("poolgate-journeys-test").unwrap();
    Env { mock, gate, token, http }
}

fn query(url: &str) -> HashMap<String, String> {
    url::Url::parse(url).unwrap().query_pairs().into_owned().collect()
}

/// Signs the mock ChatGPT account `name` in by pasting the address the browser ends on.
async fn codex_sign_in(env: &Env, name: &str, pools: &[&str]) -> Value {
    env.mock.control.add_codex_account(name);
    let (s, start) =
        env.api(Method::POST, "/api/accounts/login/start", Some(json!({"provider": "codex", "pools": pools}))).await;
    assert_eq!(s, StatusCode::OK, "{start}");
    let page =
        env.http.get(format!("{}&account={name}", start["authorize_url"].as_str().unwrap())).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::FOUND);
    let location = page.headers()["location"].to_str().unwrap().to_owned();
    assert!(query(&location).contains_key("state"));
    let (s, v) = env
        .api(Method::POST, "/api/accounts/login/finish", Some(json!({"login_id": start["login_id"], "code": location})))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

/// A key with the paid fields; returns (key id, presented).
async fn paid_key(env: &Env, name: &str, route: &[&str], allow_paid: bool, cap_usd: Option<f64>) -> (String, String) {
    let mut body = json!({"name": name, "route": route, "allow_paid": allow_paid});
    if let Some(cap) = cap_usd {
        body["paid_daily_cap_usd"] = json!(cap);
    }
    let (s, v) = env.api(Method::POST, "/api/keys", Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    (v["key"]["id"].as_str().unwrap().to_owned(), v["presented"].as_str().unwrap().to_owned())
}

/// The ledger row of the request booked `n`-th from the latest, once at least `n + 1` rows exist.
async fn row(env: &Env, n: usize) -> Value {
    env.ledger(n + 1).await[n].clone()
}

/// Waits until `check` holds for the latest ledger row, up to 10 s.
async fn latest_row_until(env: &Env, check: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let r = row(env, 0).await;
        if check(&r) {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the latest ledger row never reached the expected state: {}", row(env, 0).await);
}

// Codex: a sign-in, then requests streamed through untouched.

/// A Responses request as the Codex CLI shapes it, with the layout a JSON re-encoding
/// would not keep: spaces, key order, escapes and non-ASCII text.
const CODEX_BODY: &str = "{ \"model\":\"gpt-5.5\" ,\"instructions\" : \"na\\u00efvely\",\n  \"input\":[{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Morning é ✓\"}]}],\"stream\":true,\"store\":false, \"zeta\":1,\"alpha\":2}";

async fn send_codex(env: &Env, presented: &str, session: &str) -> reqwest::Response {
    env.http
        .post(env.data(&format!("/d/{presented}/backend-api/codex/responses")))
        .header("authorization", "Bearer laptop-own-token")
        .header("chatgpt-account-id", "laptop-own-account")
        .header("session-id", session)
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(CODEX_BODY)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_chatgpt_sign_in_then_codex_requests_stream_through_untouched() {
    let env = start(Limits::default()).await;
    env.mock.control.add_account("claude-only");
    let signed = codex_sign_in(&env, "cx", &["default"]).await;
    assert_eq!(
        (signed["provider"].as_str(), signed["last_probe"]["outcome"].as_str()),
        (Some("codex"), Some("ok")),
        "{signed}"
    );
    let account = id(&signed);
    let uuid = env.mock.control.codex_accounts().into_iter().find(|a| a.name == "cx").unwrap().chatgpt_account_id;
    let (_, presented) = paid_key(&env, "laptop", &["default"], false, None).await;

    for round in 0..2 {
        let resp = send_codex(&env, &presented, "codex-session-1").await;
        assert_eq!(resp.status(), StatusCode::OK, "round {round}");
        assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
        let text = resp.text().await.unwrap();
        assert!(text.contains("response.output_text.delta") && text.contains("response.completed"), "{text}");
    }

    // The mock received the client's exact bytes, with poolgate's credential only.
    let seen: Vec<_> =
        env.mock.control.codex_seen().into_iter().filter(|r| r.path == "/backend-api/codex/responses").collect();
    assert_eq!(seen.len(), 2);
    for r in &seen {
        assert_eq!(r.body, CODEX_BODY.as_bytes(), "the body reaches the upstream byte for byte");
        assert_eq!(r.header_values("authorization").len(), 1);
        assert!(
            r.header("authorization").unwrap().starts_with("Bearer mock-cx-at-cx-"),
            "the pooled token, not the laptop's"
        );
        assert_eq!(r.header_values("chatgpt-account-id"), vec![uuid.as_str()]);
        assert_eq!(r.header("session-id"), Some("codex-session-1"));
        assert!(r.header("originator").is_none());
    }
    assert!(env.seen().is_empty(), "nothing went to the Anthropic side");

    // Usage is booked in the Anthropic shape, the cached part apart, on the Codex account.
    let rows = env.ledger(2).await;
    for r in &rows {
        assert_eq!(
            (r["provider"].as_str(), r["path"].as_str(), r["status"].as_u64()),
            (Some("codex"), Some("/backend-api/codex/responses"), Some(200)),
            "{r}"
        );
        assert_eq!(r["account_id"].as_str(), Some(account.as_str()));
        assert_eq!((r["paid"].as_bool(), r["error"].is_null()), (Some(false), true), "{r}");
        assert_eq!(r["usage"]["output_tokens"], 40, "{r}");
        assert_eq!(r["model"], "gpt-5.5");
    }
    let (second, first) = (&rows[0], &rows[1]);
    assert_eq!(first["usage"]["cache_read_input_tokens"], 0, "{first}");
    assert_eq!(second["usage"]["cache_read_input_tokens"], 2048, "{second}");
    assert_eq!(
        first["usage"]["input_tokens"].as_u64().unwrap(),
        second["usage"]["input_tokens"].as_u64().unwrap() + 2048,
        "cached tokens are not counted twice"
    );

    // The quota headers of the served responses land on the account.
    let a = env.account(&account).await;
    assert!(a["quota"]["seven_day"]["utilization"].as_f64().is_some(), "{a}");
    assert_eq!(a["tier"], "pro");
    assert!(a["quota"]["extra"].as_object().unwrap().keys().any(|k| k.starts_with("codex:")), "{a}");

    // A Claude request on the same key finds no Anthropic account in the route.
    let r = env.send(&presented, "claude-sonnet-4-5", false, "claude-s").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

// Paid fallback: subscriptions first, then the OpenRouter account, within its caps.

const OR_KEY: &str = "sk-or-v1-JOURNEY-SECRET-0001";

fn fast_limits() -> Limits {
    Limits {
        generation_retry_delays: [Duration::from_millis(100), Duration::from_millis(200), Duration::from_millis(400)],
        spend_reading_interval: Duration::from_secs(3600),
        ..Limits::default()
    }
}

#[tokio::test]
async fn subscriptions_run_out_then_the_paid_account_serves_within_its_caps() {
    let env = start(fast_limits()).await;
    env.sign_in("alpha", &["default"]).await;
    env.mock.control.add_openrouter_key(OR_KEY);
    env.mock.control.set_openrouter_cost(OR_KEY, 0.0125, false);
    let (s, paid) = env
        .api(
            Method::POST,
            "/api/accounts/apikey",
            Some(json!({
                "name": "OpenRouter",
                "vendor": "openrouter",
                "upstream_base": env.mock.openrouter_base(),
                "api_key": OR_KEY,
                "model_map": {"claude-sonnet-4-5": "anthropic/claude-sonnet-4.5"},
                "daily_cap_usd": 0.03,
                "pools": ["default", "paid"],
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{paid}");
    let paid_id = id(&paid);
    let (_, unpaid) = paid_key(&env, "no-paid", &["default"], false, None).await;
    let (paid_key_id, payer) = paid_key(&env, "payer", &["default"], true, None).await;

    // While the subscription has room, it serves even a key allowed to pay.
    assert_eq!(env.ok(&payer, "claude-sonnet-4-5", "s1").await, StatusCode::OK);
    assert!(env.mock.control.openrouter_seen().iter().all(|r| r.path != "/openrouter/api/v1/messages"));

    // The subscription runs out: a key without the paid switch gets the out-of-quota 429.
    env.mock.control.set_quota("alpha", 1.0, 0.5);
    let r = env.send(&unpaid, "claude-sonnet-4-5", false, "s2").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(r.text().await.unwrap().contains("is out of quota"));

    // The key allowed to pay is served by OpenRouter: model mapped, metadata stripped, the
    // account key as bearer, the cost reported in the body booked.
    assert_eq!(env.ok(&payer, "claude-sonnet-4-5", "s3").await, StatusCode::OK);
    let sent =
        env.mock.control.openrouter_seen().into_iter().rfind(|r| r.path == "/openrouter/api/v1/messages").unwrap();
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["model"], "anthropic/claude-sonnet-4.5");
    assert!(body.get("metadata").is_none(), "the laptop's metadata.user_id never reaches a third party");
    assert_eq!(sent.header_values("authorization"), vec![format!("Bearer {OR_KEY}").as_str()]);
    assert!(sent.header("x-api-key").is_none());
    let booked = latest_row_until(&env, |r| r["cost_source"] == "reported").await;
    assert_eq!(
        (booked["paid"].as_bool(), booked["account_id"].as_str()),
        (Some(true), Some(paid_id.as_str())),
        "{booked}"
    );
    assert_eq!(booked["cost_micros"], 12_500, "{booked}");

    // A streamed answer carries no cost: the generation record fills the row in once it exists.
    env.mock.control.set_generation_lag(1);
    let r = env.send(&payer, "claude-sonnet-4-5", true, "s4").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.text().await.unwrap().contains("message_stop"));
    let booked = latest_row_until(&env, |r| r["cost_source"] == "generation").await;
    assert_eq!(booked["cost_micros"], 12_500, "{booked}");
    assert!(env.mock.control.generation_calls() >= 2, "the first lookup lagged");

    // 0.025 spent of 0.03: one more request is admitted, then the account cap holds. With
    // the exhausted subscription in the route, the answer stays the out-of-quota one.
    assert_eq!(env.ok(&payer, "claude-sonnet-4-5", "s5").await, StatusCode::OK);
    latest_row_until(&env, |r| r["cost_source"] == "reported" && r["session_id"] == "s5").await;
    let r = env.send(&payer, "claude-sonnet-4-5", false, "s6").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(r.text().await.unwrap().contains("is out of quota"));

    // A key routed to the paid pool alone hears that the daily spend limit is the reason.
    let (_, paid_only) = paid_key(&env, "paid-only", &["paid"], true, None).await;
    let r = env.send(&paid_only, "claude-sonnet-4-5", false, "s7").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: i64 = r.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let midnight = (now / 86_400 + 1) * 86_400;
    assert!((retry - (midnight - now)).abs() <= 2, "retry-after {retry} runs to the next UTC midnight");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert_eq!(v["error"]["message"], "poolgate: daily spend limit reached (account)");

    // The views add it up.
    let a = env.account(&paid_id).await;
    assert!((a["spend"]["today_usd"].as_f64().unwrap() - 0.0375).abs() < 1e-9, "{a}");
    let keys = env.get("/api/keys").await;
    let k = keys.as_array().unwrap().iter().find(|k| k["id"] == paid_key_id.as_str()).unwrap();
    assert!((k["paid_spent_today_usd"].as_f64().unwrap() - 0.0375).abs() < 1e-9, "{k}");
    let overview = env.get("/api/overview").await;
    assert!((overview["spend_today_usd"].as_f64().unwrap() - 0.0375).abs() < 1e-9, "{overview}");
    let totals = env.get("/api/usage/summary?group_by=provider").await;
    assert!(totals.to_string().contains("paid_requests"), "{totals}");
}

#[tokio::test]
async fn a_key_cap_stops_that_key_alone() {
    let env = start(fast_limits()).await;
    env.mock.control.add_openrouter_key(OR_KEY);
    let (s, v) = env
        .api(
            Method::POST,
            "/api/accounts/apikey",
            Some(json!({
                "name": "OpenRouter",
                "vendor": "openrouter",
                "upstream_base": env.mock.openrouter_base(),
                "api_key": OR_KEY,
                "daily_cap_usd": 5,
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, capped) = paid_key(&env, "capped", &["default"], true, Some(0.01)).await;
    let (_, other) = paid_key(&env, "other", &["default"], true, None).await;

    assert_eq!(env.ok(&capped, "claude-sonnet-4-5", "k1").await, StatusCode::OK);
    latest_row_until(&env, |r| r["cost_source"] == "reported").await;
    let r = env.send(&capped, "claude-sonnet-4-5", false, "k2").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "poolgate: daily spend limit reached (key)");
    assert_eq!(env.ok(&other, "claude-sonnet-4-5", "k3").await, StatusCode::OK, "another key still pays");
}
