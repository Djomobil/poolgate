use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{MockAuthorize, MockFault, MockUpstream, start};

const VERIFIER: &str = "verifier-0123456789-verifier-0123456789-abc";

fn challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()))
}

async fn boot() -> (MockUpstream, reqwest::Client) {
    let m = start("127.0.0.1:0".parse().unwrap()).await.unwrap();
    // pg-upstream's client installs the TLS provider the workspace build of reqwest needs.
    (m, pg_upstream::http_client("pg-mock-tests").unwrap())
}

async fn exchange(m: &MockUpstream, c: &reqwest::Client, name: &str) -> Value {
    m.control.add_account(name);
    let code = m.control.issue_code(name, "st", &challenge());
    let (code, state) = code.split_once('#').unwrap();
    let r = c
        .post(format!("{}/v1/oauth/token", m.base_url))
        .json(&json!({"grant_type": "authorization_code", "code": code, "state": state,
                      "client_id": "x", "redirect_uri": "y", "code_verifier": VERIFIER}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.json().await.unwrap()
}

async fn refresh(m: &MockUpstream, c: &reqwest::Client, rt: &str) -> reqwest::Response {
    c.post(format!("{}/v1/oauth/token", m.base_url))
        .json(&json!({"grant_type": "refresh_token", "refresh_token": rt, "client_id": "x"}))
        .send()
        .await
        .unwrap()
}

async fn msg(m: &MockUpstream, c: &reqwest::Client, at: &str, body: Value) -> reqwest::Response {
    c.post(format!("{}/v1/messages", m.base_url)).bearer_auth(at).json(&body).send().await.unwrap()
}

fn h(r: &reqwest::Response, k: &str) -> String {
    r.headers().get(k).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default()
}

#[tokio::test]
async fn sign_in_and_profile() {
    let (m, c) = boot().await;
    let t = exchange(&m, &c, "alpha").await;
    assert_eq!(t["access_token"], "mock-at-alpha-1");
    assert_eq!(t["refresh_token"], "mock-rt-alpha-1");
    assert_eq!(t["expires_in"], 28800);
    let p: Value = c
        .get(format!("{}/api/oauth/profile", m.base_url))
        .bearer_auth("mock-at-alpha-1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p["account"]["email"], "alpha@mock.test");
    assert_eq!(p["account"]["uuid"], m.control.accounts()[0].account_uuid);
    assert_eq!(p["organization"]["rate_limit_tier"], "default_claude_max_20x");
    let r = c.get(format!("{}/api/oauth/profile", m.base_url)).bearer_auth("nope").send().await.unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn wrong_verifier_state_and_reused_code_refused() {
    let (m, c) = boot().await;
    m.control.add_account("alpha");
    let url = format!("{}/v1/oauth/token", m.base_url);
    let code = m.control.issue_code("alpha", "st", &challenge());
    let (code, _) = code.split_once('#').unwrap();
    let try_ = |state: &'static str, verifier: &'static str| {
        let c = c.clone();
        let url = url.clone();
        let code = code.to_string();
        async move {
            c.post(url)
                .json(&json!({"grant_type": "authorization_code", "code": code, "state": state, "code_verifier": verifier}))
                .send()
                .await
                .unwrap()
        }
    };
    let r = try_("st", "wrong").await;
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["error"], "invalid_grant");
    assert_eq!(try_("other", VERIFIER).await.status(), 400);
    assert_eq!(try_("st", VERIFIER).await.status(), 200);
    assert_eq!(try_("st", VERIFIER).await.status(), 400);
}

#[tokio::test]
async fn refresh_rotates_tokens() {
    let (m, c) = boot().await;
    let t = exchange(&m, &c, "alpha").await;
    let r = refresh(&m, &c, t["refresh_token"].as_str().unwrap()).await;
    assert_eq!(r.status(), 200);
    let t2: Value = r.json().await.unwrap();
    assert_eq!(t2["access_token"], "mock-at-alpha-2");
    assert_eq!(refresh(&m, &c, "mock-rt-alpha-1").await.status(), 400);
    assert_eq!(msg(&m, &c, "mock-at-alpha-1", json!({})).await.status(), 401);
    assert_eq!(msg(&m, &c, "mock-at-alpha-2", json!({})).await.status(), 200);
    m.control.revoke_refresh_token("alpha");
    let r = refresh(&m, &c, "mock-rt-alpha-2").await;
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["error"], "invalid_grant");
}

#[tokio::test]
async fn non_streamed_message_and_quota_growth() {
    let (m, c) = boot().await;
    exchange(&m, &c, "alpha").await;
    let body = json!({"model": "claude-test", "messages": [{"role": "user", "content": "hello"}]});
    let len = body.to_string().len();
    let r = msg(&m, &c, "mock-at-alpha-1", body.clone()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-status"), "allowed");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-representative-claim"), "five_hour");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-5h-utilization"), "0.002");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-7d-utilization"), "0.0004");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-7d_oi-status"), "allowed");
    assert!(!h(&r, "request-id").is_empty());
    assert!(h(&r, "anthropic-ratelimit-unified-5h-reset").parse::<i64>().unwrap() > 0);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["model"], "claude-test");
    assert_eq!(v["usage"]["input_tokens"], len / 4);
    assert_eq!(v["usage"]["output_tokens"], 40);
    assert_eq!(v["usage"]["cache_read_input_tokens"], 0);
    msg(&m, &c, "mock-at-alpha-1", body).await;
    let a = &m.control.accounts()[0];
    assert!((a.utilization_5h - 0.004).abs() < 1e-9);
    assert!((a.utilization_7d - 0.0008).abs() < 1e-9);
}

#[tokio::test]
async fn streamed_message_events() {
    let (m, c) = boot().await;
    exchange(&m, &c, "alpha").await;
    let r = msg(&m, &c, "mock-at-alpha-1", json!({"model": "claude-test", "stream": true})).await;
    assert_eq!(r.status(), 200);
    assert_eq!(h(&r, "content-type"), "text/event-stream");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-status"), "allowed");
    let text = r.text().await.unwrap();
    let events: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
    assert_eq!(events.first(), Some(&"message_start"));
    assert_eq!(events.last(), Some(&"message_stop"));
    assert!(events.contains(&"ping"));
    assert!(events.iter().filter(|e| **e == "content_block_delta").count() >= 3);
    for e in ["content_block_start", "content_block_stop", "message_delta"] {
        assert!(events.contains(&e), "missing {e}");
    }
    let start_line =
        text.lines().find(|l| l.starts_with("data: {\"message\"") || l.contains("\"message_start\"")).unwrap();
    let d: Value = serde_json::from_str(start_line.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(d["message"]["model"], "claude-test");
    assert_eq!(d["message"]["usage"]["cache_creation_input_tokens"], 0);
    let delta_line = text.lines().find(|l| l.contains("\"message_delta\"")).unwrap();
    let d: Value = serde_json::from_str(delta_line.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(d["usage"]["output_tokens"], 40);
}

#[tokio::test]
async fn exhaustion_gives_rejected_429() {
    let (m, c) = boot().await;
    exchange(&m, &c, "alpha").await;
    m.control.set_quota("alpha", 0.95, 0.1);
    let r = msg(&m, &c, "mock-at-alpha-1", json!({})).await;
    assert_eq!(r.status(), 200);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-5h-status"), "allowed_warning");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-status"), "allowed_warning");
    m.control.set_quota("alpha", 1.0, 0.1);
    let r = msg(&m, &c, "mock-at-alpha-1", json!({})).await;
    assert_eq!(r.status(), 429);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-5h-status"), "rejected");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-status"), "rejected");
    let retry: i64 = h(&r, "retry-after").parse().unwrap();
    assert!(retry > 17_000 && retry <= 18_000, "{retry}");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "rate_limit_error");
    m.control.set_quota("alpha", 0.1, 1.0);
    let r = msg(&m, &c, "mock-at-alpha-1", json!({})).await;
    assert_eq!(r.status(), 429);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-7d-status"), "rejected");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-5h-status"), "allowed");
}

#[tokio::test]
async fn faults_hit_once_then_normal() {
    let (m, c) = boot().await;
    exchange(&m, &c, "alpha").await;
    m.control.inject_fault("alpha", MockFault::QuotaExhausted, 1);
    let r = msg(&m, &c, "mock-at-alpha-1", json!({})).await;
    assert_eq!(r.status(), 429);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-5h-status"), "rejected");
    assert!(h(&r, "retry-after").parse::<i64>().unwrap() > 2);
    assert_eq!(msg(&m, &c, "mock-at-alpha-1", json!({})).await.status(), 200);

    m.control.inject_fault("alpha", MockFault::Burst, 1);
    let r = msg(&m, &c, "mock-at-alpha-1", json!({})).await;
    assert_eq!(r.status(), 429);
    assert_eq!(h(&r, "retry-after"), "2");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-5h-status"), "allowed");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-7d-status"), "allowed");
    assert_eq!(msg(&m, &c, "mock-at-alpha-1", json!({})).await.status(), 200);

    m.control.inject_fault("alpha", MockFault::Overloaded, 2);
    for _ in 0..2 {
        let r = msg(&m, &c, "mock-at-alpha-1", json!({})).await;
        assert_eq!(r.status(), 529);
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["type"], "overloaded_error");
    }
    assert_eq!(msg(&m, &c, "mock-at-alpha-1", json!({})).await.status(), 200);
}

#[tokio::test]
async fn unauthorized_fault_cured_by_refresh() {
    let (m, c) = boot().await;
    let t = exchange(&m, &c, "alpha").await;
    m.control.inject_fault("alpha", MockFault::Unauthorized, 1);
    let r = msg(&m, &c, "mock-at-alpha-1", json!({})).await;
    assert_eq!(r.status(), 401);
    assert_eq!(r.json::<Value>().await.unwrap()["error"]["type"], "authentication_error");
    assert_eq!(msg(&m, &c, "mock-at-alpha-1", json!({})).await.status(), 401);
    let t2: Value = refresh(&m, &c, t["refresh_token"].as_str().unwrap()).await.json().await.unwrap();
    let r = msg(&m, &c, t2["access_token"].as_str().unwrap(), json!({})).await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn buckets_reset_after_their_time() {
    let (m, c) = boot().await;
    exchange(&m, &c, "alpha").await;
    {
        let mut st = m.control.lock();
        let r = st.rec_mut("alpha").unwrap();
        r.acct.utilization_5h = 1.5;
        r.acct.resets_5h_at = crate::unix_now() - 1;
    }
    assert_eq!(msg(&m, &c, "mock-at-alpha-1", json!({})).await.status(), 200);
    assert!(m.control.accounts()[0].utilization_5h < 0.01);
}

#[tokio::test]
async fn seen_requests_and_count_tokens() {
    let (m, c) = boot().await;
    exchange(&m, &c, "alpha").await;
    let uid = json!({"account_uuid": "0".repeat(36), "session_id": "sess-in-body"}).to_string();
    let body = json!({"model": "claude-test", "metadata": {"user_id": uid}});
    let r = c
        .post(format!("{}/v1/messages", m.base_url))
        .bearer_auth("mock-at-alpha-1")
        .header("user-agent", "tester/1")
        .header("x-claude-code-session-id", "sess-header")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = msg(&m, &c, "bogus", json!({})).await;
    assert_eq!(r.status(), 401);
    let r = c
        .post(format!("{}/v1/messages/count_tokens", m.base_url))
        .bearer_auth("mock-at-alpha-1")
        .body("12345678")
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["input_tokens"], 2);

    let seen = m.control.seen_requests();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].account.as_deref(), Some("alpha"));
    assert_eq!(seen[0].path, "/v1/messages");
    assert_eq!(seen[0].model.as_deref(), Some("claude-test"));
    assert_eq!(seen[0].body_account_uuid.as_deref(), Some("0".repeat(36).as_str()));
    assert_eq!(seen[0].session_id.as_deref(), Some("sess-header"));
    assert_eq!(seen[0].user_agent.as_deref(), Some("tester/1"));
    assert!(seen[0].header_names.contains(&"authorization".to_string()));
    assert_eq!(seen[0].status, 200);
    assert_eq!((seen[1].account.clone(), seen[1].status), (None, 401));
    assert_eq!(seen[2].path, "/v1/messages/count_tokens");
    m.control.clear_seen_requests();
    assert!(m.control.seen_requests().is_empty());
}

#[tokio::test]
async fn control_endpoints_and_authorize_page() {
    let (m, c) = boot().await;
    let b = &m.base_url;
    let r = c.post(format!("{b}/__mock/accounts")).json(&json!({"name": "beta"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["email"], "beta@mock.test");
    let list: Value = c.get(format!("{b}/__mock/accounts")).send().await.unwrap().json().await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);

    let r = c
        .post(format!("{b}/__mock/accounts/beta/quota"))
        .json(&json!({"utilization_5h": 0.5, "utilization_7d": 0.25}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(m.control.accounts()[0].utilization_5h, 0.5);
    let r = c
        .post(format!("{b}/__mock/accounts/beta/fault"))
        .json(&json!({"fault": "overloaded", "count": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let code: Value = c
        .post(format!("{b}/__mock/accounts/beta/code"))
        .json(&json!({"state": "s1", "code_challenge": challenge()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let code = code["code"].as_str().unwrap();
    assert!(code.ends_with("#s1"));
    let t: Value = c
        .post(format!("{b}/v1/oauth/token"))
        .json(&json!({"grant_type": "authorization_code", "code": code, "state": "s1", "code_verifier": VERIFIER}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let at = t["access_token"].as_str().unwrap();
    assert_eq!(msg(&m, &c, at, json!({})).await.status(), 529);

    for path in ["quota", "fault", "code"] {
        let r =
            c.post(format!("{b}/__mock/accounts/ghost/{path}")).json(&json!({"fault": "burst"})).send().await.unwrap();
        assert_eq!(r.status(), 404, "{path}");
    }
    let seen: Value = c.get(format!("{b}/__mock/requests")).send().await.unwrap().json().await.unwrap();
    assert_eq!(seen.as_array().unwrap().len(), 1);
    assert_eq!(c.delete(format!("{b}/__mock/requests")).send().await.unwrap().status(), 200);
    assert!(m.control.seen_requests().is_empty());

    let page =
        c.get(format!("{b}/oauth/authorize?state=zz&code_challenge=cc")).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("mock") && page.contains("beta"));
    let r = c
        .post(format!("{b}/oauth/authorize"))
        .form(&[("account", "beta"), ("state", "zz"), ("code_challenge", "cc")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("#zz"));
}

#[tokio::test]
async fn poisoned_mutex_is_recovered() {
    let (m, _c) = boot().await;
    let control = m.control.clone();
    let _ = std::thread::spawn(move || {
        let _g = control.lock();
        panic!("poison");
    })
    .join();
    assert_eq!(m.control.add_account("alpha").name, "alpha");
}

#[tokio::test]
async fn usage_reports_the_buckets_in_percent_and_can_fail() {
    let (m, c) = boot().await;
    let t = exchange(&m, &c, "alpha").await;
    m.control.set_quota("alpha", 0.25, 0.5);
    let get = |at: String| {
        let c = c.clone();
        let url = format!("{}/api/oauth/usage", m.base_url);
        async move { c.get(url).bearer_auth(at).send().await.unwrap() }
    };
    let at = t["access_token"].as_str().unwrap().to_string();
    let r = get(at.clone()).await;
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        (v["five_hour"]["utilization"].as_f64(), v["seven_day"]["utilization"].as_f64()),
        (Some(25.0), Some(50.0))
    );
    let acct = &m.control.accounts()[0];
    assert_eq!(v["seven_day"]["resets_at"].as_str(), Some(crate::usage::rfc3339(acct.resets_7d_at).as_str()));
    assert_eq!(get("nope".into()).await.status(), 401);

    m.control.fail_usage(403, 1);
    assert_eq!(get(at.clone()).await.status(), 403);
    assert_eq!(get(at.clone()).await.status(), 200);
    assert_eq!(m.control.usage_calls(), 4);

    // The same through the HTTP control.
    let fault = format!("{}/__mock/usage/fault", m.base_url);
    assert_eq!(c.post(&fault).json(&json!({"count": 2})).send().await.unwrap().status(), 200);
    assert_eq!(get(at.clone()).await.status(), 403);
    assert_eq!(get(at.clone()).await.status(), 403);
    assert_eq!(get(at.clone()).await.status(), 200);
    assert_eq!(c.post(&fault).json(&json!({"status": 200})).send().await.unwrap().status(), 400);
    assert_eq!(c.post(&fault).json(&json!({"status": 500})).send().await.unwrap().status(), 200);
    assert_eq!(get(at).await.status(), 500);
}

#[tokio::test]
async fn a_session_reads_its_prompt_cache_from_its_second_message_on() {
    let (m, c) = boot().await;
    let alpha = exchange(&m, &c, "alpha").await;
    let bravo = exchange(&m, &c, "bravo").await;
    let token = |t: &Value| t["access_token"].as_str().unwrap().to_string();
    let send = |at: String, session: Option<&'static str>, stream: bool| {
        let c = c.clone();
        let url = format!("{}/v1/messages", m.base_url);
        async move {
            let mut req = c.post(url).bearer_auth(at).json(&json!({"model": "claude-test", "stream": stream, "messages": [{"role": "user", "content": "x".repeat(4000)}]}));
            if let Some(s) = session {
                req = req.header("x-claude-code-session-id", s);
            }
            let text = req.send().await.unwrap().text().await.unwrap();
            let usage = if stream {
                let line = text.lines().find(|l| l.contains("\"message_start\"")).unwrap();
                serde_json::from_str::<Value>(line.strip_prefix("data: ").unwrap()).unwrap()["message"]["usage"].clone()
            } else {
                serde_json::from_str::<Value>(&text).unwrap()["usage"].clone()
            };
            let n = |k: &str| usage[k].as_u64().unwrap();
            (n("input_tokens"), n("cache_creation_input_tokens"), n("cache_read_input_tokens"))
        }
    };
    let ratio = |(input, creation, read): (u64, u64, u64)| read as f64 / (input + creation + read) as f64;
    let first = send(token(&alpha), Some("s1"), false).await;
    assert_eq!((first.2, first.1 > 0), (0, true), "the first message writes the cache: {first:?}");
    let second = send(token(&alpha), Some("s1"), true).await;
    assert!((0.5..0.9).contains(&ratio(second)), "partial: {second:?}");
    let third = send(token(&alpha), Some("s1"), false).await;
    assert!(ratio(third) >= 0.9, "hit: {third:?}");
    // On another account the session writes its cache again.
    let moved = send(token(&bravo), Some("s1"), false).await;
    assert_eq!(moved.2, 0, "{moved:?}");
    // No session id: no cache.
    let plain = send(token(&alpha), None, false).await;
    assert_eq!((plain.1, plain.2), (0, 0));
}

#[tokio::test]
async fn refresh_token_lifetime_is_stated_on_demand() {
    let (m, c) = boot().await;
    let t = exchange(&m, &c, "alpha").await;
    assert!(t.get("refresh_token_expires_in").is_none());
    m.control.set_refresh_token_lifetime(Some(7_776_000));
    let r: Value = refresh(&m, &c, t["refresh_token"].as_str().unwrap()).await.json().await.unwrap();
    assert_eq!(r["refresh_token_expires_in"], 7_776_000);
}

#[test]
fn rfc3339_formatting() {
    assert_eq!(crate::usage::rfc3339(0), "1970-01-01T00:00:00.000000+00:00");
    assert_eq!(crate::usage::rfc3339(951_782_400), "2000-02-29T00:00:00.000000+00:00");
    assert_eq!(crate::usage::rfc3339(1_796_742_000), "2026-12-08T15:00:00.000000+00:00");
}

fn upstream(m: &MockUpstream) -> pg_upstream::OAuth {
    pg_upstream::OAuth::new(
        pg_upstream::Endpoints::mock(&m.base_url),
        pg_upstream::http_client("pg-mock-tests").unwrap(),
    )
}

fn query(url: &str) -> std::collections::HashMap<String, String> {
    url::Url::parse(url).unwrap().query_pairs().into_owned().collect()
}

async fn follow(c: &reqwest::Client, url: &str) -> (u16, String, String) {
    let r = c.get(url).send().await.unwrap();
    let status = r.status().as_u16();
    let location = h(&r, "location");
    (status, location, r.text().await.unwrap())
}

#[tokio::test]
async fn loopback_sign_in_followed_by_a_plain_client() {
    let (m, c) = boot().await;
    m.control.add_account("alpha");
    m.control.set_authorize(Some(MockAuthorize::Approve("alpha".into())));
    let o = upstream(&m);
    let p = o.begin_loopback(47123);

    let (status, location, _) = follow(&c, p.browser_url.as_deref().unwrap()).await;
    assert_eq!(status, 302);
    assert!(location.starts_with("http://localhost:47123/callback?"), "{location}");
    let q = query(&location);
    assert_eq!(q["state"], p.state);
    let code = q["code"].clone();
    assert!(!code.contains('#'));

    let err = o.exchange(&p, &code, pg_upstream::RedirectKind::CodePage, 0).await.unwrap_err();
    assert!(matches!(&err, pg_upstream::Error::InvalidGrant(msg) if msg.contains("redirect_uri")), "{err:?}");
    let grant = o.exchange(&p, &code, pg_upstream::RedirectKind::Loopback, 0).await.unwrap();
    assert_eq!(grant.credentials.access_token, "mock-at-alpha-1");
    assert_eq!(grant.refresh_expires_at, None);
    let err = o.exchange(&p, &code, pg_upstream::RedirectKind::Loopback, 0).await.unwrap_err();
    assert!(matches!(err, pg_upstream::Error::InvalidGrant(_)), "a code is exchanged once");
}

#[tokio::test]
async fn code_page_sign_in_keeps_the_paste_flow() {
    let (m, c) = boot().await;
    m.control.add_account("alpha");
    m.control.set_refresh_token_lifetime(Some(86_400));
    let o = upstream(&m);
    let p = o.begin_loopback(47124);

    let (status, _, page) = follow(&c, &format!("{}&account=alpha", p.authorize_url)).await;
    assert_eq!(status, 200);
    let start = page.find("value=\"").unwrap() + 7;
    let pasted = &page[start..start + page[start..].find('"').unwrap()];
    assert!(pasted.ends_with(&format!("#{}", p.state)), "{pasted}");

    let (code, _) = pasted.split_once('#').unwrap();
    let err = o.exchange(&p, code, pg_upstream::RedirectKind::Loopback, 0).await.unwrap_err();
    assert!(matches!(err, pg_upstream::Error::InvalidGrant(_)), "{err:?}");
    let grant = o.finish(&p, pasted, 1000).await.unwrap();
    assert_eq!(grant.refresh_expires_at, Some(1000 + 86_400));
}

#[tokio::test]
async fn authorize_page_form_denial_and_bad_redirects() {
    let (m, c) = boot().await;
    m.control.add_account("alpha");
    let b = &m.base_url;
    let cb = "http://127.0.0.1:47125/callback";

    let (status, _, page) =
        follow(&c, &format!("{b}/oauth/authorize?state=s1&code_challenge=cc&redirect_uri={cb}")).await;
    assert_eq!(status, 200);
    assert!(page.contains(&format!("value=\"{cb}\"")) && page.contains(">Deny<"));
    let r = c
        .post(format!("{b}/oauth/authorize"))
        .form(&[("account", "alpha"), ("state", "s1"), ("code_challenge", "cc"), ("redirect_uri", cb)])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 302);
    let q = query(&h(&r, "location"));
    assert_eq!((q["state"].as_str(), q["code"].starts_with("mock-code-")), ("s1", true));

    let r = c
        .post(format!("{b}/oauth/authorize"))
        .form(&[("deny", "1"), ("state", "s1"), ("code_challenge", "cc"), ("redirect_uri", cb)])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 302);
    let q = query(&h(&r, "location"));
    assert_eq!((q["error"].as_str(), q["state"].as_str()), ("access_denied", "s1"));
    assert!(!q.contains_key("code"));

    m.control.set_authorize(Some(MockAuthorize::Deny));
    let (status, location, _) = follow(&c, &format!("{b}/oauth/authorize?state=s2&redirect_uri={cb}")).await;
    assert_eq!(status, 302);
    assert_eq!(query(&location)["error"], "access_denied");
    m.control.set_authorize(None);

    for bad in [
        "https://evil.test/callback",
        "http://localhost/callback",
        "http://localhost:1234/other",
        "http://evil.test:1234/callback",
        "https://localhost:1234/callback",
    ] {
        let (status, location, _) =
            follow(&c, &format!("{b}/oauth/authorize?state=s&account=alpha&redirect_uri={bad}")).await;
        assert_eq!((status, location.as_str()), (400, ""), "{bad}");
    }
    let code = m.control.issue_code_for("alpha", "s3", &challenge(), cb);
    let (code, _) = code.split_once('#').unwrap();
    let exchange = |redirect: &'static str| {
        let c = c.clone();
        let url = format!("{b}/v1/oauth/token");
        let code = code.to_string();
        async move {
            c.post(url)
                .json(&json!({"grant_type": "authorization_code", "code": code, "state": "s3",
                              "redirect_uri": redirect, "code_verifier": VERIFIER}))
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(exchange("http://localhost:47125/callback").await, 400);
    assert_eq!(exchange(cb).await, 200);
}

#[tokio::test]
async fn plans_with_and_without_a_session_window() {
    let (m, c) = boot().await;
    let t = exchange(&m, &c, "pro").await;
    let pro_at = t["access_token"].as_str().unwrap().to_string();
    let t = exchange(&m, &c, "max").await;
    let max_at = t["access_token"].as_str().unwrap().to_string();
    m.control.set_session_window("max", false);
    m.control.set_overage_rejected("max", true);
    m.control.set_quota("max", 0.0, 0.16);
    m.control.set_fable_quota("max", 0.4);
    m.control.set_resets("max", 0, 1_796_742_000 + 86_400 * 10_000);
    m.control.set_quota("pro", 0.55, 0.2);

    let r = msg(&m, &c, &max_at, json!({"model": "claude-opus-5-5"})).await;
    assert_eq!(r.status(), 200);
    assert!(r.headers().keys().all(|k| !k.as_str().starts_with("anthropic-ratelimit-unified-5h-")));
    assert_eq!(h(&r, "anthropic-ratelimit-unified-7d-status"), "allowed");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-status"), "allowed");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-overage-status"), "rejected");
    assert!(h(&r, "anthropic-ratelimit-unified-overage-utilization").is_empty());
    assert!(h(&r, "anthropic-ratelimit-unified-overage-reset").is_empty());
    let r = msg(&m, &c, &pro_at, json!({})).await;
    assert_eq!(h(&r, "anthropic-ratelimit-unified-5h-status"), "allowed");
    assert!(h(&r, "anthropic-ratelimit-unified-overage-status").is_empty());

    let o = upstream(&m);
    let max = o.fetch_usage(&max_at).await.unwrap();
    assert_eq!(max.five_hour, None);
    assert!(max.limits_listed && !max.session_listed);
    let fable = &max.scoped_weekly["7d_oi"];
    assert!((fable.utilization.unwrap() - 0.4).abs() < 1e-9);
    let acct = m.control.accounts().into_iter().find(|a| a.name == "max").unwrap();
    assert_eq!(max.seven_day.as_ref().unwrap().resets_at, Some(acct.resets_7d_at));
    assert!((max.seven_day.unwrap().utilization.unwrap() - acct.utilization_7d).abs() < 1e-9);

    let pro = o.fetch_usage(&pro_at).await.unwrap();
    let five = pro.five_hour.unwrap();
    assert!((five.utilization.unwrap() - 0.552).abs() < 1e-9, "{five:?}");
    assert!(five.resets_at.unwrap() > crate::unix_now());
    assert!(pro.session_listed);

    m.control.set_tier("pro", "default_claude_pro");
    assert_eq!(o.profile(&pro_at).await.unwrap().tier.as_deref(), Some("default_claude_pro"));

    m.control.fail_usage(403, 1);
    assert!(matches!(o.fetch_usage(&pro_at).await, Err(pg_upstream::Error::Status { status: 403, .. })));
    assert!(o.fetch_usage(&pro_at).await.is_ok());
}

#[tokio::test]
async fn the_fable_bucket_gates_fable_requests_only() {
    let (m, c) = boot().await;
    let t = exchange(&m, &c, "alpha").await;
    let at = t["access_token"].as_str().unwrap();
    m.control.set_fable_quota("alpha", 1.0);
    let r = msg(&m, &c, at, json!({"model": "claude-fable-1"})).await;
    assert_eq!(r.status(), 429);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-7d_oi-status"), "rejected");
    assert_eq!(h(&r, "anthropic-ratelimit-unified-status"), "rejected");
    let r = msg(&m, &c, at, json!({"model": "claude-opus-5-5"})).await;
    assert_eq!(r.status(), 200);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-status"), "allowed");

    m.control.set_session_window("alpha", false);
    m.control.inject_fault("alpha", MockFault::QuotaExhausted, 1);
    let r = msg(&m, &c, at, json!({"model": "claude-opus-5-5"})).await;
    assert_eq!(r.status(), 429);
    assert_eq!(h(&r, "anthropic-ratelimit-unified-7d-status"), "rejected");
    assert!(h(&r, "anthropic-ratelimit-unified-5h-status").is_empty());
}

#[tokio::test]
async fn control_endpoint_sets_the_plan_shape() {
    let (m, c) = boot().await;
    m.control.add_account("alpha");
    let r = c
        .post(format!("{}/__mock/accounts/alpha/quota", m.base_url))
        .json(&json!({"session_window": false, "overage_rejected": true, "utilization_7d_fable": 0.3,
                      "resets_5h_at": 10, "resets_7d_at": 20}))
        .send()
        .await
        .unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["session_window"], false);
    assert_eq!(v["overage_rejected"], true);
    assert_eq!(v["utilization_7d_fable"], 0.3);
    assert_eq!((v["resets_5h_at"].as_i64(), v["resets_7d_at"].as_i64()), (Some(10), Some(20)));
    let old: crate::MockAccount = serde_json::from_value(json!({
        "name": "x", "email": "x", "account_uuid": "u", "org_uuid": "o", "tier": "t",
        "utilization_5h": 0.0, "utilization_7d": 0.0, "resets_5h_at": 1, "resets_7d_at": 1, "cost_per_request": 0.0
    }))
    .unwrap();
    assert!(old.session_window && !old.overage_rejected);
}
