use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{MockAuthorize, MockCodexEnd, MockCodexFault, MockOpenRouterFault, MockUpstream, start};

const UA: &str = "poolgate/9.9.9-test";

async fn boot() -> (MockUpstream, reqwest::Client) {
    let m = start("127.0.0.1:0".parse().unwrap()).await.unwrap();
    (m, pg_upstream::http_client(UA).unwrap())
}

fn codex_auth(m: &MockUpstream, port: u16) -> pg_upstream::CodexAuth {
    let mut ep = pg_upstream::CodexEndpoints::mock(&m.base_url);
    ep.callback_port = port;
    m.control.set_codex_callback_port(port);
    pg_upstream::CodexAuth::new(ep, pg_upstream::http_client(UA).unwrap())
}

fn query(url: &str) -> BTreeMap<String, String> {
    url::Url::parse(url).unwrap().query_pairs().into_owned().collect()
}

/// Signs `name` in through the authorize redirect and the exchange; returns the access token.
async fn sign_in(
    m: &MockUpstream,
    c: &reqwest::Client,
    auth: &pg_upstream::CodexAuth,
    name: &str,
) -> pg_upstream::CodexGrant {
    m.control.add_codex_account(name);
    let p = auth.begin();
    let r = c.get(format!("{}&account={name}", p.authorize_url)).send().await.unwrap();
    assert_eq!(r.status(), 302);
    let location = r.headers()["location"].to_str().unwrap().to_owned();
    let q = query(&location);
    assert_eq!(q["state"], p.state);
    auth.exchange(&p, &q["code"], 1_000).await.unwrap()
}

#[tokio::test]
async fn codex_sign_in_refresh_and_identity() {
    let (m, c) = boot().await;
    let auth = codex_auth(&m, 47_455);
    m.control.set_authorize(Some(MockAuthorize::Approve("cx".into())));
    m.control.add_codex_account("cx");
    let p = auth.begin();
    let r = c.get(&p.authorize_url).send().await.unwrap();
    assert_eq!(r.status(), 302);
    let location = r.headers()["location"].to_str().unwrap().to_owned();
    assert!(location.starts_with("http://localhost:47455/auth/callback?"), "{location}");
    let code = query(&location)["code"].clone();

    let wrong = pg_upstream::PendingLogin { verifier: "wrong-verifier".into(), ..p.clone() };
    assert!(matches!(auth.exchange(&wrong, &code, 0).await, Err(pg_upstream::Error::InvalidGrant(_))));
    let grant = auth.exchange(&p, &code, 1_000).await.unwrap();
    assert_eq!(grant.grant.credentials.expires_at, 1_000 + 28_800);
    assert_eq!(grant.grant.refresh_expires_at, None);
    let id = pg_upstream::codex_identity(grant.id_token.as_deref().unwrap()).unwrap();
    let acct = &m.control.codex_accounts()[0];
    assert_eq!(id.chatgpt_account_id, acct.chatgpt_account_id);
    assert_eq!((id.email.as_deref(), id.plan_type.as_deref()), (Some("cx@chatgpt.mock.test"), Some("pro")));
    assert!(
        matches!(auth.exchange(&p, &code, 0).await, Err(pg_upstream::Error::InvalidGrant(_))),
        "a code is exchanged once"
    );

    let rt = grant.grant.credentials.refresh_token.clone();
    let next = auth.refresh(&rt, 2_000).await.unwrap();
    assert_ne!(next.grant.credentials.refresh_token, rt);
    assert_eq!(
        m.control.current_codex_refresh_token("cx").as_deref(),
        Some(next.grant.credentials.refresh_token.as_str())
    );
    assert!(
        matches!(auth.refresh(&rt, 2_000).await, Err(pg_upstream::Error::InvalidGrant(_))),
        "a reused refresh token"
    );

    m.control.fail_codex_token(503, 1);
    assert!(matches!(
        auth.refresh(&next.grant.credentials.refresh_token, 0).await,
        Err(pg_upstream::Error::Status { status: 503, .. })
    ));
    assert!(m.control.codex_token_user_agents().iter().all(|ua| ua == UA));
    assert_eq!(m.control.codex_token_calls(), 6);
}

#[tokio::test]
async fn codex_authorize_refuses_any_other_redirect_or_client() {
    let (m, c) = boot().await;
    let auth = codex_auth(&m, 47_456);
    m.control.add_codex_account("cx");
    let p = auth.begin();
    for (from, to) in [
        (
            "redirect_uri=http%3A%2F%2Flocalhost%3A47456%2Fauth%2Fcallback",
            "redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback",
        ),
        (
            "redirect_uri=http%3A%2F%2Flocalhost%3A47456%2Fauth%2Fcallback",
            "redirect_uri=http%3A%2F%2Fevil.test%2Fauth%2Fcallback",
        ),
        ("client_id=app_EMoamEEZ73f0CkXaXp7hrann", "client_id=other"),
        ("code_challenge_method=S256", "code_challenge_method=plain"),
    ] {
        assert!(p.authorize_url.contains(from), "{}", p.authorize_url);
        let r = c.get(format!("{}&account=cx", p.authorize_url.replace(from, to))).send().await.unwrap();
        assert_eq!(r.status(), 400, "{to}");
    }
    let page = c.get(&p.authorize_url).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("cx@chatgpt.mock.test"));
    let denied = c
        .post(format!("{}/codex/oauth/authorize", m.base_url))
        .form(&[("deny", "1"), ("state", p.state.as_str()), ("redirect_uri", "http://localhost:47456/auth/callback")])
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 302);
    let q = query(denied.headers()["location"].to_str().unwrap());
    assert_eq!((q["error"].as_str(), q["state"].as_str()), ("access_denied", p.state.as_str()));
}

#[tokio::test]
async fn codex_usage_reading_through_pg_upstream() {
    let (m, c) = boot().await;
    let auth = codex_auth(&m, 47_457);
    let grant = sign_in(&m, &c, &auth, "cx").await;
    let at = grant.grant.credentials.access_token;
    let acct = m.control.codex_accounts()[0].clone();
    m.control.set_codex_quota("cx", 42.0);
    m.control.set_codex_family_quota("cx", "bengalfox", 10.0, 30.0);

    let u = auth.fetch_usage(&at, &acct.chatgpt_account_id).await.unwrap();
    assert_eq!(u.plan_type.as_deref(), Some("pro"));
    let seven_day = u.report.seven_day.as_ref().and_then(|w| w.utilization).unwrap();
    let five_hour = u.report.five_hour.as_ref().and_then(|w| w.utilization).unwrap();
    assert!((seven_day - 0.42).abs() < 1e-9);
    assert!((five_hour - 0.10).abs() < 1e-9, "the named 5-hour window fills the shared one");
    assert!((u.report.scoped_weekly["codex:bengalfox"].utilization.unwrap() - 0.30).abs() < 1e-9);
    assert_eq!(u.report.seven_day.as_ref().unwrap().resets_at, Some(acct.weekly_reset_at));

    assert!(matches!(auth.fetch_usage(&at, "someone-else").await, Err(pg_upstream::Error::Status { status: 403, .. })));
    assert!(matches!(
        auth.fetch_usage("nope", &acct.chatgpt_account_id).await,
        Err(pg_upstream::Error::Status { status: 401, .. })
    ));
    m.control.fail_codex_usage(429, 1);
    assert!(matches!(
        auth.fetch_usage(&at, &acct.chatgpt_account_id).await,
        Err(pg_upstream::Error::Status { status: 429, .. })
    ));
    assert_eq!(m.control.codex_usage_calls(), 4);
    let seen = m.control.codex_seen();
    let first = &seen[0];
    assert_eq!((first.path.as_str(), first.status), ("/backend-api/wham/usage", 200));
    assert_eq!(first.header("user-agent"), Some(UA));
    assert_eq!(first.header("accept"), Some("application/json"));
    assert_eq!(first.header("chatgpt-account-id"), Some(acct.chatgpt_account_id.as_str()));
}

async fn post_codex(
    c: &reqwest::Client,
    m: &MockUpstream,
    path: &str,
    at: &str,
    account_id: &str,
    body: &[u8],
) -> reqwest::Response {
    c.post(format!("{}{path}", m.base_url))
        .bearer_auth(at)
        .header("chatgpt-account-id", account_id)
        .header("session-id", "sess-1")
        .header("content-type", "application/json")
        .body(body.to_vec())
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn codex_backend_streams_reports_quota_and_records_bytes() {
    let (m, c) = boot().await;
    m.control.set_stream_pause(std::time::Duration::ZERO);
    let auth = codex_auth(&m, 47_458);
    let at = sign_in(&m, &c, &auth, "cx").await.grant.credentials.access_token;
    let id = m.control.codex_accounts()[0].chatgpt_account_id.clone();
    let body = br#"{"model":"gpt-5.3-codex","stream":true,"input":[{"role":"user","content":"hello"}]}"#;

    let r = post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, body).await;
    assert_eq!(r.status(), 200);
    let h = |k: &str| r.headers().get(k).map(|v| v.to_str().unwrap().to_owned());
    assert_eq!(h("x-codex-primary-window-minutes").as_deref(), Some("10080"));
    assert_eq!(h("x-codex-secondary-window-minutes").as_deref(), Some("0"));
    assert_eq!(h("x-codex-bengalfox-primary-window-minutes").as_deref(), Some("300"));
    assert_eq!(h("x-codex-bengalfox-limit-name").as_deref(), Some("GPT-5.3-Codex-Spark"));
    assert_eq!(h("x-codex-plan-type").as_deref(), Some("pro"));
    let text = r.text().await.unwrap();
    assert!(text.starts_with("event: response.created\n"), "{text}");
    let completed = text.split("\n\n").find(|e| e.starts_with("event: response.completed")).unwrap();
    let data: Value = serde_json::from_str(completed.split_once("data: ").unwrap().1).unwrap();
    assert_eq!(data["response"]["usage"]["input_tokens_details"]["cached_tokens"], 0);
    assert_eq!(data["response"]["usage"]["output_tokens_details"]["reasoning_tokens"], 12);

    let again = post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, br#"{"model":"gpt-5.3-codex"}"#).await;
    let v: Value = again.json().await.unwrap();
    assert_eq!((v["object"].as_str(), v["status"].as_str()), (Some("response"), Some("completed")));
    assert_eq!(
        v["usage"]["input_tokens_details"]["cached_tokens"], 2048,
        "the session's second request reads the cache"
    );

    let seen = m.control.codex_seen();
    assert_eq!(seen[0].body, body.to_vec());
    assert_eq!(seen[0].header("session-id"), Some("sess-1"));
    assert_eq!(seen[0].account.as_deref(), Some("cx"));

    let compact =
        post_codex(&c, &m, "/backend-api/codex/responses/compact", &at, &id, br#"{"model":"gpt-5.3-codex"}"#).await;
    assert_eq!(compact.status(), 200);
    let models = c
        .get(format!("{}/backend-api/codex/models", m.base_url))
        .bearer_auth(&at)
        .header("chatgpt-account-id", &id)
        .send()
        .await
        .unwrap();
    assert_eq!(models.status(), 200);
    let wrong = post_codex(&c, &m, "/backend-api/codex/responses", &at, "other-id", b"{}").await;
    assert_eq!(wrong.status(), 403);

    m.control.set_codex_stream_end(MockCodexEnd::Cut);
    let cut = post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, body).await.text().await.unwrap();
    assert!(!cut.contains("response.completed") && cut.contains("response.output_item.done"));
}

#[tokio::test]
async fn codex_backend_refusals() {
    let (m, c) = boot().await;
    let auth = codex_auth(&m, 47_459);
    let grant = sign_in(&m, &c, &auth, "cx").await;
    let at = grant.grant.credentials.access_token.clone();
    let id = m.control.codex_accounts()[0].chatgpt_account_id.clone();

    m.control.set_codex_unsupported_model("cx", "gpt-9");
    let r = post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, br#"{"model":"gpt-9"}"#).await;
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["detail"], "The 'gpt-9' model is not supported when using Codex with a ChatGPT account.");

    m.control.set_codex_family_quota("cx", "bengalfox", 100.0, 5.0);
    let r = post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, br#"{"model":"gpt-5.3-codex-spark"}"#).await;
    assert_eq!(r.status(), 429, "the family meters this model");
    assert_eq!(r.headers()["x-codex-bengalfox-primary-used-percent"], "100");
    let r = post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, br#"{"model":"gpt-5.3-codex"}"#).await;
    assert_eq!(r.status(), 200, "other models still serve");

    m.control.set_codex_quota("cx", 100.0);
    let r = post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, br#"{"model":"gpt-5.3-codex"}"#).await;
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["x-codex-primary-used-percent"], "100");
    assert!(r.headers().contains_key("retry-after"));
    m.control.set_codex_quota("cx", 0.0);

    m.control.inject_codex_fault("cx", MockCodexFault::Burst, 1);
    assert_eq!(post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, b"{}").await.status(), 429);
    m.control.inject_codex_fault("cx", MockCodexFault::Unauthorized, 1);
    assert_eq!(post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, b"{}").await.status(), 401);
    assert_eq!(
        post_codex(&c, &m, "/backend-api/codex/responses", &at, &id, b"{}").await.status(),
        401,
        "the token is dead"
    );
    let fresh = auth.refresh(&grant.grant.credentials.refresh_token, 0).await.unwrap();
    let r = post_codex(&c, &m, "/backend-api/codex/responses", &fresh.grant.credentials.access_token, &id, b"{}").await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn openrouter_messages_cost_generation_and_key() {
    let (m, c) = boot().await;
    m.control.set_stream_pause(std::time::Duration::ZERO);
    m.control.add_openrouter_key("sk-or-1");
    m.control.set_openrouter_cost("sk-or-1", 0.02, false);
    let url = format!("{}/v1/messages", m.openrouter_base());
    let send = |body: Value, key: &'static str| c.post(&url).bearer_auth(key).json(&body).send();

    let r = send(json!({"model": "anthropic/claude-sonnet-5", "max_tokens": 5}), "sk-or-1").await.unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["usage"]["cost"], 0.02);
    let id = v["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("gen-"));

    let streamed = send(json!({"model": "m", "stream": true}), "sk-or-1").await.unwrap().text().await.unwrap();
    assert!(!streamed.contains("\"cost\""), "{streamed}");
    m.control.set_openrouter_cost("sk-or-1", 0.02, true);
    let streamed = send(json!({"model": "m", "stream": true}), "sk-or-1").await.unwrap().text().await.unwrap();
    let delta = streamed.split("\n\n").find(|e| e.starts_with("event: message_delta")).unwrap();
    assert!(delta.contains("\"cost\":0.02"), "{delta}");
    let start = streamed.split("\n\n").find(|e| e.starts_with("event: message_start")).unwrap();
    assert!(start.contains("\"id\":\"gen-"), "{start}");

    assert_eq!(send(json!({}), "sk-unknown").await.unwrap().status(), 401);

    m.control.set_generation_lag(1);
    let base = m.openrouter_base();
    assert_eq!(pg_upstream::read_openrouter_generation_cost(&c, &base, "sk-or-1", &id).await.unwrap(), None, "lagging");
    assert_eq!(pg_upstream::read_openrouter_generation_cost(&c, &base, "sk-or-1", &id).await.unwrap(), Some(0.02));
    assert_eq!(pg_upstream::read_openrouter_generation_cost(&c, &base, "sk-or-1", "gen-none").await.unwrap(), None);
    assert!(matches!(
        pg_upstream::read_openrouter_generation_cost(&c, &base, "sk-other", &id).await,
        Err(pg_upstream::Error::Status { status: 401, .. })
    ));
    assert_eq!(m.control.generation_calls(), 4);

    m.control.set_openrouter_limit("sk-or-1", Some(1.0));
    let now = 1_796_400_000;
    let reading = pg_upstream::read_openrouter_key(&c, &base, "sk-or-1", now).await.unwrap();
    assert_eq!((reading.day, reading.at), (now / 86_400, now));
    assert_eq!(reading.usage_daily_micros, 60_000);
    assert_eq!(reading.limit_remaining_micros, Some(940_000));
    assert!(matches!(
        pg_upstream::read_openrouter_key(&c, &base, "sk-nope", now).await,
        Err(pg_upstream::Error::Status { status: 401, .. })
    ));
    assert_eq!(m.control.openrouter_key_calls(), 2);

    let seen = m.control.openrouter_seen();
    assert!(
        seen.iter()
            .filter(|r| r.path.ends_with("/v1/generation") || r.path.ends_with("/v1/key"))
            .all(|r| r.header("user-agent") == Some(UA))
    );
    assert_eq!(
        seen[0].body,
        serde_json::to_vec(&json!({"model": "anthropic/claude-sonnet-5", "max_tokens": 5})).unwrap()
    );
    assert_eq!(seen[0].header("authorization"), Some("Bearer sk-or-1"));
}

#[tokio::test]
async fn openrouter_refusals() {
    let (m, c) = boot().await;
    m.control.add_openrouter_key("sk-or-1");
    let url = format!("{}/v1/messages", m.openrouter_base());
    let send = || c.post(&url).bearer_auth("sk-or-1").json(&json!({"model": "m"})).send();
    let error = |v: &Value| {
        (v["error"]["type"].as_str().unwrap().to_owned(), v["error"]["message"].as_str().unwrap().to_lowercase())
    };

    for (fault, status, kind, budget) in [
        (MockOpenRouterFault::InsufficientCredits, 402, "billing_error", false),
        (MockOpenRouterFault::BudgetExceeded, 403, "permission_error", true),
        (MockOpenRouterFault::Guardrail, 403, "permission_error", false),
        (MockOpenRouterFault::RateLimited, 429, "rate_limit_error", false),
    ] {
        m.control.inject_openrouter_fault("sk-or-1", fault, 1);
        let r = send().await.unwrap();
        assert_eq!(r.status(), status, "{fault:?}");
        let (t, message) = error(&r.json().await.unwrap());
        assert_eq!(t, kind);
        if status == 403 {
            assert_eq!(message.contains("limit") || message.contains("budget"), budget, "{fault:?}: {message}");
        }
    }
    assert_eq!(send().await.unwrap().status(), 200, "a fault lasts its count");

    m.control.set_openrouter_usage("sk-or-1", 0.0, 5.0);
    m.control.set_openrouter_limit("sk-or-1", Some(5.0));
    let r = send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert!(error(&r.json().await.unwrap()).1.contains("limit"));
}

#[tokio::test]
async fn control_routes_add_codex_accounts_and_openrouter_keys() {
    let (m, c) = boot().await;
    let b = &m.base_url;
    let r = c
        .post(format!("{b}/__mock/codex/accounts"))
        .json(&json!({"name": "cx", "weekly_used_percent": 40.0}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["name"], "cx");
    assert_eq!(m.control.codex_accounts()[0].weekly_used_percent, 40.0);
    assert_eq!(c.post(format!("{b}/__mock/codex/accounts")).json(&json!({})).send().await.unwrap().status(), 400);
    let r = c.get(format!("{b}/backend-api/codex/models")).header("x-probe", "secret-value").send().await.unwrap();
    assert_eq!(r.status(), 401);
    let seen: Value = c.get(format!("{b}/__mock/codex/requests")).send().await.unwrap().json().await.unwrap();
    assert_eq!(seen[0]["path"], "/backend-api/codex/models");
    assert!(seen[0]["header_names"].as_array().unwrap().iter().any(|n| n == "x-probe"));
    assert!(!seen.to_string().contains("secret-value"), "no header value is shown");

    let r = c
        .post(format!("{b}/__mock/openrouter/keys"))
        .json(&json!({"key": "sk-or-x", "cost_per_request": 0.02, "cost_in_stream": true, "limit": 10.0, "usage_daily": 1.5}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let k = m.control.openrouter_key("sk-or-x").unwrap();
    assert_eq!(
        (k.cost_per_request, k.cost_in_stream, k.limit, k.usage_daily, k.usage),
        (0.02, true, Some(10.0), 1.5, 1.5)
    );
    assert_eq!(
        c.post(format!("{b}/__mock/openrouter/keys")).json(&json!({"key": ""})).send().await.unwrap().status(),
        400
    );
}
