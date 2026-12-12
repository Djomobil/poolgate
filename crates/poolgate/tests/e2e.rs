//! End to end: pg-mock as the upstream, poolgate in-process, real HTTP on 127.0.0.1.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::*;
use pg_mock::MockFault;
use poolgate::Limits;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn a_streamed_request_is_relayed_and_booked() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    assert_eq!(alpha["name"], "alpha");
    assert_eq!(alpha["state"], "ready");
    let (key_id, presented) = env.key("laptop", Some("home"), &["default"]).await;

    let body = Env::message_body("claude-sonnet-4-5", true, "sess-a").to_string();
    let resp = env.send_body(&presented, "sess-a", body.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
    assert!(resp.headers().contains_key("anthropic-ratelimit-unified-5h-utilization"));
    assert!(resp.headers().contains_key("request-id"));
    let text = resp.text().await.unwrap();

    let events = parse_sse(&text);
    let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(
        names,
        [
            "message_start",
            "content_block_start",
            "ping",
            "content_block_delta",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop"
        ]
    );
    let joined: String = events
        .iter()
        .filter(|(e, _)| e == "content_block_delta")
        .map(|(_, d)| d["delta"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(joined, "Hello from the mock.");
    for (e, d) in &events {
        assert_eq!(&d["type"], e, "the data of each event names the event");
    }
    let start_usage = &events[0].1["message"]["usage"];
    let output = events[7].1["usage"]["output_tokens"].as_u64().unwrap();

    let seen = env.seen();
    assert_eq!(seen.len(), 1);
    let r = &seen[0];
    assert_eq!(r.account.as_deref(), Some("alpha"), "the mock saw the pooled bearer");
    assert_eq!(r.body_account_uuid.as_deref(), Some(env.mock_uuid("alpha").as_str()));
    assert_eq!(r.session_id.as_deref(), Some("sess-a"));
    assert_eq!(r.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(r.user_agent.as_deref(), Some(LAPTOP_UA));
    assert!(!r.header_names.iter().any(|h| h == "x-api-key"), "{:?}", r.header_names);
    for h in ["anthropic-version", "anthropic-beta", "x-claude-code-session-id", "authorization"] {
        assert!(r.header_names.iter().any(|n| n == h), "{h} missing: {:?}", r.header_names);
    }

    let rows = env.ledger(1).await;
    let row = &rows[0];
    assert_eq!(row["key_id"], key_id.as_str());
    assert_eq!(row["key_name"], "laptop");
    assert_eq!(row["owner"], "home");
    assert_eq!(row["account_id"], id(&alpha).as_str());
    assert_eq!(row["account_name"], "alpha");
    assert_eq!(row["pool"], "default");
    assert_eq!(row["model"], "claude-sonnet-4-5");
    assert_eq!(row["session_id"], "sess-a");
    assert_eq!(row["path"], "/v1/messages");
    assert_eq!(row["status"], 200);
    assert_eq!(row["attempts"], 1);
    assert!(row["error"].is_null(), "{row}");
    assert_eq!(row["usage"]["input_tokens"], start_usage["input_tokens"]);
    assert_eq!(row["usage"]["input_tokens"].as_u64().unwrap(), body.len() as u64 / 4);
    assert_eq!(row["usage"]["cache_creation_input_tokens"], start_usage["cache_creation_input_tokens"]);
    assert_eq!(row["usage"]["cache_read_input_tokens"], start_usage["cache_read_input_tokens"]);
    assert_eq!(row["usage"]["output_tokens"].as_u64().unwrap(), output);

    // A non-streamed answer is booked from its JSON usage.
    let resp = env.send(&presented, "claude-opus-4-1", false, "sess-a").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value = resp.json().await.unwrap();
    let rows = env.ledger(2).await;
    assert_eq!(rows[0]["model"], "claude-opus-4-1");
    assert_eq!(rows[0]["usage"]["output_tokens"], v["usage"]["output_tokens"]);
    assert_eq!(rows[0]["usage"]["input_tokens"], v["usage"]["input_tokens"]);
}

#[tokio::test]
async fn rotation_moves_new_sessions_past_the_threshold() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    let settings = env.patch("/api/settings", json!({"switch_threshold": 0.95, "distribute_sessions": "off"})).await;
    assert_eq!(settings["distribute_sessions"], "off");
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    for s in ["s1", "s2", "s3"] {
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", s).await, StatusCode::OK);
    }
    assert_eq!(
        served_by(&env.seen()),
        ["alpha", "alpha", "alpha"],
        "off mode keeps new sessions on the current account"
    );

    env.mock.control.set_quota("alpha", 0.96, 0.2);
    // The next answer from alpha carries the new utilization.
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "s1").await, StatusCode::OK);
    env.mock.control.clear_seen_requests();
    for s in ["s4", "s5", "s1"] {
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", s).await, StatusCode::OK);
    }
    // New sessions go to bravo; s1 stays on alpha, still usable, for its prompt cache.
    assert_eq!(served_by(&env.seen()), ["bravo", "bravo", "alpha"]);

    assert_eq!(env.account(&id(&alpha)).await["state"], "near_limit");
    assert_eq!(env.account(&id(&bravo)).await["state"], "ready");
}

#[tokio::test]
async fn a_quota_429_is_invisible_to_the_client() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    env.mock.control.inject_fault("alpha", MockFault::QuotaExhausted, 1);
    let resp = env.send(&presented, "claude-sonnet-4-5", true, "q1").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.text().await.unwrap().contains("message_stop"));

    let seen = env.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!((seen[0].account.as_deref(), seen[0].status), (Some("alpha"), 429));
    assert_eq!((seen[1].account.as_deref(), seen[1].status), (Some("bravo"), 200));

    let rows = env.ledger(1).await;
    assert_eq!(rows[0]["attempts"], 2);
    assert_eq!(rows[0]["account_id"], id(&bravo).as_str());
    assert_eq!(rows[0]["status"], 200);

    let a = env.account(&id(&alpha)).await;
    assert_eq!(a["state"], "exhausted", "{a}");
    assert!(a["state_until"].as_i64().unwrap() > 0);

    // The benched account is not tried again.
    env.mock.control.clear_seen_requests();
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "q2").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["bravo"]);
    assert_eq!(env.seen().len(), 1);
}

#[tokio::test]
async fn a_burst_429_is_relayed_and_the_account_stays_ready() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    env.mock.control.inject_fault("alpha", MockFault::Burst, 1);
    let resp = env.send(&presented, "claude-sonnet-4-5", false, "b1").await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp.headers()["retry-after"], "2");
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert_eq!(v["error"]["message"], "rate limited, retry shortly", "the upstream's own answer is relayed");
    assert_eq!(env.seen().len(), 1, "a burst is not retried on another account");

    assert_eq!(env.account(&id(&alpha)).await["state"], "ready");
    let rows = env.ledger(1).await;
    assert_eq!(rows[0]["status"], 429);
    assert_eq!(rows[0]["attempts"], 1);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "b1").await, StatusCode::OK);
    assert_eq!(env.seen()[1].account.as_deref(), Some("alpha"));
}

#[tokio::test]
async fn a_401_is_cured_by_a_refresh_and_the_rotated_token_is_kept() {
    let env = Env::start_with(no_refresh_floor(), None).await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    for round in 0..2 {
        env.mock.control.clear_seen_requests();
        env.mock.control.inject_fault("alpha", MockFault::Unauthorized, 1);
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "u1").await, StatusCode::OK, "round {round}");
        let seen = env.seen();
        assert_eq!(seen.iter().map(|r| r.status).collect::<Vec<_>>(), [401, 200], "round {round}");
        assert!(seen.iter().all(|r| r.account.as_deref() == Some("alpha")));
    }
    let rows = env.ledger(2).await;
    assert!(rows.iter().all(|r| r["attempts"] == 1 && r["status"] == 200));
    assert_eq!(env.account(&id(&alpha)).await["state"], "ready");
}

#[tokio::test]
async fn a_revoked_refresh_token_needs_a_new_sign_in() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    env.mock.control.revoke_refresh_token("alpha");
    env.mock.control.inject_fault("alpha", MockFault::Unauthorized, 1);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "r1").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["bravo"]);
    let rows = env.ledger(1).await;
    assert_eq!(rows[0]["attempts"], 2);
    assert_eq!(rows[0]["account_id"], id(&bravo).as_str());
    assert_eq!(env.account(&id(&alpha)).await["state"], "needs_login");

    // Signing in again restores the same account.
    let again = env.sign_in("alpha", &["default"]).await;
    assert_eq!(id(&again), id(&alpha));
    assert_eq!(again["state"], "ready");
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn strict_routing_never_leaves_the_route() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    env.sign_in("redteam", &["redteam"]).await;
    let (red_key, red) = env.key("redteam-pc", Some("redteam"), &["redteam"]).await;
    let (_, blue) = env.key("laptop", Some("home"), &["default"]).await;

    for i in 0..4 {
        assert_eq!(env.ok(&red, "claude-sonnet-4-5", &format!("red-{i}")).await, StatusCode::OK);
    }
    assert_eq!(served_by(&env.seen()), ["redteam"; 4]);
    env.mock.control.clear_seen_requests();
    for i in 0..6 {
        assert_eq!(env.ok(&blue, "claude-sonnet-4-5", &format!("blue-{i}")).await, StatusCode::OK);
    }
    assert!(served_by(&env.seen()).iter().all(|a| a != "redteam"), "{:?}", served_by(&env.seen()));

    // The redteam account runs out: its key gets poolgate's 429, the idle default pool is untouched.
    env.mock.control.set_quota("redteam", 1.0, 0.5);
    env.mock.control.clear_seen_requests();
    for round in 0..2 {
        let resp = env.send(&red, "claude-sonnet-4-5", false, "red-x").await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: i64 = resp.headers()["retry-after"].to_str().unwrap().parse().unwrap();
        assert!(retry > 0);
        // The pool's own condition, in the words an Anthropic client reads a usage limit from.
        let h = |name: &str| resp.headers().get(name).map(|v| v.to_str().unwrap().to_owned());
        assert_eq!(h("anthropic-ratelimit-unified-status").as_deref(), Some("rejected"));
        let reset: i64 = h("anthropic-ratelimit-unified-reset").unwrap().parse().unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!((reset - now - retry).abs() <= 2, "reset {reset}, retry-after {retry}");
        let claim = h("anthropic-ratelimit-unified-representative-claim").unwrap();
        assert_eq!(claim, "five_hour", "round {round}: the window holding the accounts out is named");
        assert_eq!(h("anthropic-ratelimit-unified-5h-status").as_deref(), Some("rejected"));
        assert_eq!(h("anthropic-ratelimit-unified-5h-reset"), Some(reset.to_string()));
        assert_eq!(h("anthropic-ratelimit-unified-7d-status"), None);
        let v: Value = resp.json().await.unwrap();
        assert_eq!(v["error"]["type"], "rate_limit_error");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(
            message
                .starts_with("poolgate: every account of pools [redteam] is out of quota; the first one is back at "),
            "{v}"
        );
    }
    let seen = env.seen();
    assert_eq!(seen.len(), 1, "the benched account is asked once, then poolgate answers alone");
    assert_eq!(seen[0].account.as_deref(), Some("redteam"));

    let rows = env.ledger(12).await;
    let red_rows: Vec<&Value> = rows.iter().filter(|r| r["key_id"] == red_key.as_str()).collect();
    assert_eq!(red_rows.len(), 6);
    // The last refusal was answered by poolgate alone: no account, no pool.
    assert!(red_rows[0]["account_id"].is_null() && red_rows[0]["pool"].is_null(), "{:?}", red_rows[0]);
    assert!(red_rows[1..].iter().all(|r| r["pool"] == "redteam" && r["account_name"] == "redteam"), "{red_rows:?}");
    let blue_rows = rows.iter().filter(|r| r["key_id"] != red_key.as_str());
    assert!(blue_rows.into_iter().all(|r| r["pool"] == "default" && r["account_name"] != "redteam"));
}

#[tokio::test]
async fn a_two_pool_route_falls_to_the_second_only_without_room() {
    let env = Env::start().await;
    env.sign_in("alpha", &["first"]).await;
    env.sign_in("bravo", &["second"]).await;
    let (_, presented) = env.key("ci-runner", None, &["first", "second"]).await;

    for i in 0..3 {
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", &format!("h{i}")).await, StatusCode::OK);
    }
    assert_eq!(served_by(&env.seen()), ["alpha"; 3]);

    env.mock.control.set_quota("alpha", 0.97, 0.1);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "h0").await, StatusCode::OK);
    env.mock.control.clear_seen_requests();
    // New sessions go to the second pool; a pinned one stays on alpha, still usable.
    for s in ["n0", "n1", "h1"] {
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", s).await, StatusCode::OK);
    }
    assert_eq!(served_by(&env.seen()), ["bravo", "bravo", "alpha"]);
    let rows = env.ledger(7).await;
    assert_eq!((rows[0]["pool"].as_str(), rows[1]["pool"].as_str()), (Some("first"), Some("second")));

    let pools = env.get("/api/pools").await;
    let names: Vec<&str> = pools.as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["first", "second"]);
    assert!(pools.as_array().unwrap().iter().all(|p| p["key_ids"].as_array().unwrap().len() == 1));
}

#[tokio::test]
async fn refused_keys_get_one_and_the_same_400() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;
    let (_, other) = env.key("other", None, &["default"]).await;
    let other_secret = other.split_once('.').unwrap().1;

    async fn refusal(env: &Env, presented: &str) -> (StatusCode, String) {
        let r = env.send(presented, "claude-sonnet-4-5", false, "k").await;
        (r.status(), r.text().await.unwrap())
    }
    let unknown = refusal(&env, &format!("0123456789.{other_secret}")).await;
    let wrong = refusal(&env, &format!("{key_id}.{other_secret}")).await;
    let garbage = refusal(&env, "not-a-key").await;
    assert_eq!(unknown.0, StatusCode::BAD_REQUEST);
    assert_eq!(wrong, unknown);
    assert_eq!(garbage, unknown);

    env.patch(&format!("/api/keys/{key_id}"), json!({"enabled": false})).await;
    assert_eq!(refusal(&env, &presented).await, unknown);
    env.patch(&format!("/api/keys/{key_id}"), json!({"enabled": true})).await;
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "k").await, StatusCode::OK);

    let (s, rotated) = env.api(reqwest::Method::POST, &format!("/api/keys/{key_id}/rotate"), None).await;
    assert_eq!(s, StatusCode::OK);
    let fresh = rotated["presented"].as_str().unwrap();
    assert_ne!(fresh, presented);
    assert_eq!(refusal(&env, &presented).await, unknown);
    assert_eq!(env.ok(fresh, "claude-sonnet-4-5", "k").await, StatusCode::OK);
    assert_eq!(env.seen().len(), 2, "refused requests never reach the upstream");
}

#[tokio::test]
async fn hello_answers_and_other_paths_are_404() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    let r = env.http.get(env.data(&format!("/d/{presented}/api/hello"))).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    for path in ["/v1/models", "/v1/oauth/token", "/api/oauth/profile", "/v1/messages/batches"] {
        let r = env
            .http
            .post(env.data(&format!("/d/{presented}{path}")))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let r = env.http.post(env.data("/v1/messages")).body("{}").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // count_tokens is on the list.
    let r = env
        .http
        .post(env.data(&format!("/d/{presented}/v1/messages/count_tokens")))
        .header("content-type", "application/json")
        .body(json!({"model": "claude-sonnet-4-5", "messages": []}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen = env.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages/count_tokens");
}

#[tokio::test]
async fn usage_is_attributed_per_key_and_owner() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (k1, p1) = env.key("laptop-home", Some("alice"), &["default"]).await;
    let (k2, p2) = env.key("laptop-work", Some("bob"), &["default"]).await;
    let (k3, p3) = env.key("ci-runner", None, &["default"]).await;

    for i in 0..3 {
        assert_eq!(env.ok(&p1, "claude-sonnet-4-5", &format!("a{i}")).await, StatusCode::OK);
    }
    for i in 0..5 {
        assert_eq!(env.ok(&p2, "claude-haiku-4-5", &format!("b{i}")).await, StatusCode::OK);
    }
    assert_eq!(env.ok(&p3, "claude-haiku-4-5", "c").await, StatusCode::OK);
    let rows = env.ledger(9).await;
    let sum_of = |key: &str, fields: &[&str]| -> u64 {
        rows.iter()
            .filter(|r| r["key_id"] == key)
            .map(|r| fields.iter().map(|f| r["usage"][f].as_u64().unwrap()).sum::<u64>())
            .sum()
    };
    let tokens_of = |key: &str| sum_of(key, &["input_tokens", "output_tokens"]);
    // A key's 24-hour token count takes every kind, cache reads and writes included.
    let all_tokens_of = |key: &str| {
        sum_of(key, &["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"])
    };

    let by_key = env.get("/api/usage/summary?window=1h&group_by=key").await;
    let by_key: HashMap<String, Value> =
        by_key.as_array().unwrap().iter().map(|r| (r["group"].as_str().unwrap().to_owned(), r.clone())).collect();
    assert_eq!(by_key.len(), 3);
    assert_eq!((by_key[&k1]["requests"].as_u64(), by_key[&k1]["label"].as_str()), (Some(3), Some("laptop-home")));
    assert_eq!((by_key[&k2]["requests"].as_u64(), by_key[&k2]["label"].as_str()), (Some(5), Some("laptop-work")));
    assert_eq!(by_key[&k3]["requests"], 1);
    for k in [&k1, &k2, &k3] {
        let r = &by_key[k];
        assert_eq!(r["input_tokens"].as_u64().unwrap() + r["output_tokens"].as_u64().unwrap(), tokens_of(k));
        assert_eq!(r["errors"], 0);
    }

    let by_owner = env.get("/api/usage/summary?window=24h&group_by=owner").await;
    let by_owner: HashMap<String, u64> = by_owner
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["group"].as_str().unwrap().to_owned(), r["requests"].as_u64().unwrap()))
        .collect();
    assert_eq!(by_owner, HashMap::from([("alice".into(), 3), ("bob".into(), 5), (String::new(), 1)]));

    let series = env.get("/api/usage/series?window=1h&group_by=owner&metric=requests").await;
    assert_eq!(series["bucket_secs"], 300);
    let groups = series["groups"].as_array().unwrap();
    assert!(groups.iter().all(|g| g["points"].as_array().unwrap().len() == 12));
    let total: u64 = groups.iter().flat_map(|g| g["points"].as_array().unwrap()).map(|p| p.as_u64().unwrap()).sum();
    assert_eq!(total, 9);

    let keys = env.get("/api/keys").await;
    let k2_view = keys.as_array().unwrap().iter().find(|k| k["id"] == k2.as_str()).unwrap();
    assert_eq!(k2_view["requests_24h"], 5);
    assert_eq!(k2_view["tokens_24h"].as_u64().unwrap(), all_tokens_of(&k2));

    let overview = env.get("/api/overview").await;
    assert_eq!(overview["mock"], true);
    assert_eq!(overview["keys_total"], 3);
    assert_eq!(overview["totals_24h"]["requests"], 9);
    assert_eq!(overview["totals_24h"]["active_keys"], 3);
}

#[tokio::test]
async fn admin_routes_need_the_token_and_listeners_stay_apart() {
    // More wrong tokens are sent here than lock a source out (tests/hardening.rs).
    let env = Env::start_with(Limits { auth_failures: 100, ..Limits::default() }, None).await;
    env.sign_in("alpha", &["default"]).await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;
    let account_id = id(&env.get("/api/accounts").await[0]);

    let routes: Vec<(reqwest::Method, String)> = vec![
        (reqwest::Method::GET, "/api/overview".into()),
        (reqwest::Method::GET, "/api/accounts".into()),
        (reqwest::Method::PATCH, format!("/api/accounts/{account_id}")),
        (reqwest::Method::DELETE, format!("/api/accounts/{account_id}")),
        (reqwest::Method::POST, "/api/accounts/login/start".into()),
        (reqwest::Method::POST, "/api/accounts/login/finish".into()),
        (reqwest::Method::GET, "/api/keys".into()),
        (reqwest::Method::POST, "/api/keys".into()),
        (reqwest::Method::PATCH, format!("/api/keys/{key_id}")),
        (reqwest::Method::POST, format!("/api/keys/{key_id}/rotate")),
        (reqwest::Method::DELETE, format!("/api/keys/{key_id}")),
        (reqwest::Method::GET, "/api/pools".into()),
        (reqwest::Method::GET, "/api/usage/summary".into()),
        (reqwest::Method::GET, "/api/usage/series".into()),
        (reqwest::Method::GET, "/api/requests".into()),
        (reqwest::Method::GET, "/api/settings".into()),
        (reqwest::Method::PATCH, "/api/settings".into()),
        (reqwest::Method::GET, "/api/nothing-here".into()),
    ];
    for (method, path) in &routes {
        for auth in [None, Some("Bearer pga_wrong")] {
            let mut req = env.http.request(method.clone(), env.admin(path)).header("content-type", "application/json");
            if let Some(a) = auth {
                req = req.header("authorization", a);
            }
            let r = req.body("{}").send().await.unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {path} with {auth:?}");
            let v: Value = r.json().await.unwrap();
            assert_eq!(v["error"]["code"], "unauthorized");
        }
    }
    // The token without its scheme is refused too.
    let r = env.http.get(env.admin("/api/overview")).header("authorization", &env.token).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // Nothing was changed by the refused calls.
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 1);
    assert_eq!(env.get("/api/keys").await.as_array().unwrap().len(), 1);

    let health: Value = env.http.get(env.admin("/api/health")).send().await.unwrap().json().await.unwrap();
    assert_eq!(health, json!({"ok": true}), "no version without the token");
    let health: Value =
        env.http.get(env.admin("/api/health")).bearer_auth(&env.token).send().await.unwrap().json().await.unwrap();
    assert_eq!(health, json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}));

    // The device listener serves no admin route, the admin listener no device route.
    for path in ["/api/overview", "/api/health", "/"] {
        let r = env.http.get(env.data(path)).bearer_auth(&env.token).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "data listener {path}");
    }
    for method in [reqwest::Method::GET, reqwest::Method::POST] {
        let r = env
            .http
            .request(method.clone(), env.admin(&format!("/d/{presented}/v1/messages")))
            .bearer_auth(&env.token)
            .body(Env::message_body("claude-sonnet-4-5", false, "x").to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "admin listener {method} /d/...");
    }
    assert!(env.seen().is_empty());

    // The UI is served without a token, with its security headers.
    let r = env.http.get(env.admin("/")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'self'"));
    assert_eq!(r.headers()["x-frame-options"], "DENY");
    assert!(r.text().await.unwrap().contains("<html"));
    let r = env.http.get(env.admin("/app.js")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers()["content-type"].to_str().unwrap().contains("javascript"));
}

#[tokio::test]
async fn an_oversized_body_gets_413() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    let mut tcp = tokio::net::TcpStream::connect(env.gate.addr).await.unwrap();
    let head = format!(
        "POST /d/{presented}/v1/messages HTTP/1.1\r\nhost: {}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\n\r\n",
        env.gate.addr,
        (64u64 << 20) + 1
    );
    tcp.write_all(head.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(10), tcp.read(&mut buf)).await.unwrap().unwrap();
    let answer = String::from_utf8_lossy(&buf[..n]);
    assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
    assert!(env.seen().is_empty());
    let rows = env.ledger(1).await;
    assert_eq!(rows[0]["status"], 413);

    // A body just under the cap is forwarded.
    let mut body = Env::message_body("claude-sonnet-4-5", false, "big");
    body["messages"][0]["content"] = json!("x".repeat(1 << 20));
    let r = env.send_body(&presented, "big", body.to_string()).await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn session_affinity_holds_past_the_threshold() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    // Even spread: two new sessions land on two accounts, then each stays where it is.
    for _ in 0..3 {
        for s in ["sa", "sb"] {
            assert_eq!(env.ok(&presented, "claude-sonnet-4-5", s).await, StatusCode::OK);
        }
    }
    let seen = env.seen();
    let of = |s: &str| -> Vec<String> {
        seen.iter().filter(|r| r.session_id.as_deref() == Some(s)).map(|r| r.account.clone().unwrap()).collect()
    };
    let (a, b) = (of("sa"), of("sb"));
    assert_eq!(a.len(), 3);
    assert!(a.iter().all(|x| x == &a[0]), "{a:?}");
    assert!(b.iter().all(|x| x == &b[0]), "{b:?}");
    assert_ne!(a[0], b[0]);

    let overview = env.get("/api/overview").await;
    let sessions = overview["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|s| s["requests"] == 3));
    assert_eq!(env.account(&id(&alpha)).await["active_sessions"], 1);
    assert_eq!(env.account(&id(&bravo)).await["active_sessions"], 1);

    // Past the threshold the session stays on its account, which is still usable; the
    // threshold only keeps new sessions away from it.
    let (sa_account, other) = if a[0] == "alpha" { ("alpha", "bravo") } else { ("bravo", "alpha") };
    env.mock.control.set_quota(sa_account, 0.99, 0.1);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "sa").await, StatusCode::OK);
    env.mock.control.clear_seen_requests();
    for s in ["sa", "sc", "sa"] {
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", s).await, StatusCode::OK);
    }
    assert_eq!(served_by(&env.seen()), [sa_account, other, sa_account]);
    let rows = env.ledger(9).await;
    assert!(rows.iter().all(|r| r["switched"] == false), "no request changed account");
}

#[tokio::test]
async fn admin_crud_round_trip() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let aid = id(&alpha);
    let v = env
        .patch(&format!("/api/accounts/{aid}"), json!({"name": "Alpha", "pools": ["default", "team"], "priority": 2}))
        .await;
    assert_eq!((v["name"].as_str(), v["priority"].as_i64()), (Some("Alpha"), Some(2)));
    assert_eq!(v["pools"], json!(["default", "team"]));
    let v = env.patch(&format!("/api/accounts/{aid}"), json!({"enabled": false})).await;
    assert_eq!(v["state"], "disabled");

    let (s, e) =
        env.api(reqwest::Method::PATCH, &format!("/api/accounts/{aid}"), Some(json!({"pools": ["Bad Name"]}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(e["error"]["code"], "invalid_request");
    let (s, _) = env.api(reqwest::Method::PATCH, "/api/accounts/nope", Some(json!({}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (kid, presented) = env.key("laptop", Some("home"), &["team"]).await;
    let (s, _) = env.api(reqwest::Method::GET, "/api/requests?limit=0", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Disabled account: the key's route has no signed-in account.
    let r = env.send(&presented, "claude-sonnet-4-5", false, "z").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    env.patch(&format!("/api/accounts/{aid}"), json!({"enabled": true})).await;
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "z").await, StatusCode::OK);

    let v = env.patch(&format!("/api/keys/{kid}"), json!({"owner": "", "name": "renamed"})).await;
    assert!(v["owner"].is_null());
    assert_eq!(v["name"], "renamed");

    let s =
        env.patch("/api/settings", json!({"public_url": "http://192.168.1.10:8080", "session_ttl_secs": 600})).await;
    assert_eq!(s["public_url"], "http://192.168.1.10:8080");
    assert_eq!(s["session_ttl_secs"], 600);
    let (st, _) = env.api(reqwest::Method::PATCH, "/api/settings", Some(json!({"switch_threshold": 0.2}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, created) = env.api(reqwest::Method::POST, "/api/keys", Some(json!({"name": "x"}))).await;
    assert_eq!(st, StatusCode::OK);
    assert!(created["base_url"].as_str().unwrap().starts_with("http://192.168.1.10:8080/d/"));
    assert_eq!(created["key"]["route"], json!(["default"]));

    let (s, _) = env.api(reqwest::Method::DELETE, &format!("/api/keys/{kid}"), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = env.api(reqwest::Method::DELETE, &format!("/api/keys/{kid}"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = env.api(reqwest::Method::DELETE, &format!("/api/accounts/{aid}"), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(env.get("/api/accounts").await.as_array().unwrap().is_empty());
    // The ledger keeps the names of what was deleted.
    let rows = env.ledger(2).await;
    assert!(rows.iter().any(|r| r["account_name"] == "Alpha"));
}

/// Waits until `cond` holds, for at most ten seconds.
async fn until(what: &str, mut cond: impl AsyncFnMut() -> bool) {
    for _ in 0..500 {
        if cond().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Reads from a raw connection until it is closed; panics if it stays open `limit`.
async fn closed_within(tcp: &mut tokio::net::TcpStream, limit: Duration) -> Vec<u8> {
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

fn no_refresh_floor() -> Limits {
    Limits { forced_refresh_floor: Duration::ZERO, ..Limits::default() }
}

/// A data folder of the test's own, removed once its servers are gone.
fn temp_dir(tag: &str) -> TestDir {
    TestDir::new(&format!("e2e-{tag}"))
}

#[tokio::test]
async fn a_second_401_fails_over_and_keeps_the_account_signed_in() {
    let env = Env::start_with(no_refresh_floor(), None).await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    // 401, refresh, 401 again on the fresh token.
    env.mock.control.inject_fault("alpha", MockFault::TokenRejected, 2);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "t1").await, StatusCode::OK);
    let seen = env.seen();
    assert_eq!(
        seen.iter().map(|r| (r.account.clone().unwrap(), r.status)).collect::<Vec<_>>(),
        [("alpha".to_owned(), 401), ("alpha".to_owned(), 401), ("bravo".to_owned(), 200)]
    );
    assert_eq!(env.mock.control.token_calls(), 3, "two sign-ins and one forced refresh");
    assert_eq!(env.account(&id(&alpha)).await["state"], "ready");
    let rows = env.ledger(1).await;
    assert_eq!((rows[0]["attempts"].as_u64(), rows[0]["account_id"].as_str()), (Some(2), Some(id(&bravo).as_str())));

    // With no other account the device gets poolgate's 502, never a 401.
    env.patch(&format!("/api/accounts/{}", id(&bravo)), json!({"enabled": false})).await;
    env.mock.control.inject_fault("alpha", MockFault::TokenRejected, 2);
    let r = env.send(&presented, "claude-sonnet-4-5", false, "t2").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(env.account(&id(&alpha)).await["state"], "ready");
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "t3").await, StatusCode::OK);
}

#[tokio::test]
async fn a_403_is_never_relayed_and_the_account_leaves_rotation() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    env.mock.control.inject_fault("alpha", MockFault::Forbidden, 1);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "f1").await, StatusCode::OK);
    assert_eq!(env.seen().iter().map(|r| r.status).collect::<Vec<_>>(), [403, 200]);
    let a = env.account(&id(&alpha)).await;
    assert_eq!(a["state"], "exhausted", "{a}");
    assert_eq!(a["status"], "ready", "a refusal without a code keeps the sign-in");
    env.mock.control.clear_seen_requests();
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "f1").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["bravo"]);

    // The only account refuses: a 502 from poolgate, not the 403.
    env.mock.control.inject_fault("bravo", MockFault::Forbidden, 1);
    let r = env.send(&presented, "claude-sonnet-4-5", false, "f2").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let v: Value = r.json().await.unwrap();
    assert!(v["error"]["message"].as_str().unwrap().starts_with("poolgate:"), "{v}");
    assert_eq!(env.account(&id(&bravo)).await["state"], "exhausted");
}

#[tokio::test]
async fn an_account_refusal_400_fails_over_and_needs_a_sign_in() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    env.mock.control.inject_fault("alpha", MockFault::AccountOnHold, 1);
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "h1").await, StatusCode::OK);
    assert_eq!(env.seen().iter().map(|r| r.status).collect::<Vec<_>>(), [400, 200]);
    assert_eq!(served_by(&env.seen()), ["bravo"]);
    assert_eq!(env.account(&id(&alpha)).await["state"], "needs_login");
}

#[tokio::test]
async fn a_plain_400_is_relayed_as_it_came() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    env.mock.control.inject_fault("alpha", MockFault::BadRequest, 1);
    let r = env.send(&presented, "claude-sonnet-4-5", false, "p1").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let want = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "max_tokens: must be at most 64000"}});
    assert_eq!(r.text().await.unwrap(), want.to_string());
    assert_eq!(env.seen().len(), 1, "a request error is not retried");
    assert_eq!(env.account(&id(&alpha)).await["state"], "ready");
    let rows = env.ledger(1).await;
    assert_eq!(rows[0]["status"], 400);
    assert!(rows[0]["error"].is_null(), "{}", rows[0]);
}

#[tokio::test]
async fn a_connection_that_never_finishes_its_head_is_closed() {
    let limits = Limits { header_read: Duration::from_secs(1), ..Limits::default() };
    let env = Env::start_with(limits, None).await;
    for addr in [env.gate.addr, env.gate.admin_addr] {
        let mut partial = tokio::net::TcpStream::connect(addr).await.unwrap();
        partial.write_all(b"POST /d/0123456789.abc/v1/messages HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
        closed_within(&mut partial, Duration::from_secs(5)).await;
        closed_within(&mut silent, Duration::from_secs(5)).await;
    }
}

#[tokio::test]
async fn a_stalled_request_body_gets_408() {
    let limits = Limits { body_gap: Duration::from_millis(500), ..Limits::default() };
    let env = Env::start_with(limits, None).await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    let mut tcp = tokio::net::TcpStream::connect(env.gate.addr).await.unwrap();
    let head = format!(
        "POST /d/{presented}/v1/messages HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 67108000\r\n\r\n{{"
    );
    tcp.write_all(head.as_bytes()).await.unwrap();
    let answer = closed_within(&mut tcp, Duration::from_secs(5)).await;
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
    assert!(env.seen().is_empty());
    assert_eq!(env.ledger(1).await[0]["status"], 408);
}

#[tokio::test]
async fn a_client_that_goes_away_is_booked_once() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    env.mock.control.set_stream_pause(Duration::from_millis(300));

    let resp = env.send(&presented, "claude-sonnet-4-5", true, "gone").await;
    assert_eq!(resp.status(), StatusCode::OK);
    drop(resp);
    let rows = env.ledger(1).await;
    assert_eq!(rows[0]["error"], "client disconnected", "{}", rows[0]);
    assert_eq!(rows[0]["status"], 200);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(env.ledger(1).await.len(), 1, "one row per request");
}

#[tokio::test]
async fn long_model_and_session_names_are_cut_in_the_ledger() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let long_model = format!("claude-sonnet-{}", "é".repeat(3000));
    let long_session = "s".repeat(5000);
    let body = Env::message_body(&long_model, false, "x").to_string();
    let r = env.send_body(&presented, &long_session, body).await;
    r.bytes().await.unwrap();
    let row = &env.ledger(1).await[0];
    assert_eq!(row["model"].as_str().unwrap().chars().count(), 256);
    assert_eq!(row["session_id"].as_str().unwrap().chars().count(), 256);
}

#[tokio::test]
async fn a_client_leaving_during_a_refresh_does_not_lose_the_rotated_token() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    // The upstream refuses the access token, the refresh answers late, the client leaves.
    env.mock.control.inject_fault("alpha", MockFault::Unauthorized, 1);
    env.mock.control.set_token_delay(Duration::from_millis(700));
    let calls = env.mock.control.token_calls();
    let quick = reqwest::Client::builder().timeout(Duration::from_millis(250)).build().unwrap();
    let body = Env::message_body("claude-sonnet-4-5", false, "c1").to_string();
    let r = quick
        .post(env.data(&format!("/d/{presented}/v1/messages")))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    assert!(r.is_err(), "the client gave up");
    until("the refresh", async || env.mock.control.token_calls() > calls).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    env.mock.control.set_token_delay(Duration::ZERO);

    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "c1").await, StatusCode::OK);
    assert_eq!(env.account(&id(&alpha)).await["state"], "ready");
}

#[tokio::test]
async fn shutdown_lets_a_stream_finish_and_books_it() {
    let dir = temp_dir("shutdown");
    let env = Env::start_with(Limits::default(), dir.data_dir()).await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    env.mock.control.set_stream_pause(Duration::from_millis(200));

    let resp = env.send(&presented, "claude-sonnet-4-5", true, "z").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let reading = tokio::spawn(resp.text());
    let Env { mock, gate, token, http } = env;
    gate.shutdown().await;
    let text = reading.await.unwrap().unwrap();
    assert!(text.contains("message_stop"), "{text}");

    // Started again on the same data directory, the ledger holds the finished request.
    let gate = poolgate::start(config(&mock, dir.data_dir(), Limits::default())).await.unwrap();
    let env = Env { mock, gate, token, http };
    let rows = env.ledger(1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], 200);
    assert!(rows[0]["error"].is_null(), "{}", rows[0]);
    let Env { gate, .. } = env;
    gate.shutdown().await;
}

#[tokio::test]
async fn signing_in_again_on_another_account_is_refused_and_changes_nothing() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    env.mock.control.revoke_refresh_token("alpha");

    let (_, start) = env.api(reqwest::Method::POST, "/api/accounts/login/start", Some(json!({}))).await;
    let url = url::Url::parse(start["authorize_url"].as_str().unwrap()).unwrap();
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let finish =
        |code: String, account: &str| json!({"login_id": start["login_id"], "code": code, "account_id": account});
    // The browser was on bravo.
    let code = env.mock.control.issue_code("bravo", &q["state"], &q["code_challenge"]);
    let (s, v) = env.api(reqwest::Method::POST, "/api/accounts/login/finish", Some(finish(code, &id(&alpha)))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        (v["error"]["code"].as_str(), v["error"]["reason"].as_str()),
        (Some("account_mismatch"), Some("account_mismatch"))
    );
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 2);
    let b = env.account(&id(&bravo)).await;
    assert_eq!(b["state"], "ready");

    // The same sign-in, now with the right browser session, renews alpha.
    let code = env.mock.control.issue_code("alpha", &q["state"], &q["code_challenge"]);
    let (s, v) = env.api(reqwest::Method::POST, "/api/accounts/login/finish", Some(finish(code, &id(&alpha)))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(id(&v), id(&alpha));

    // An unknown account id is a 404.
    let (_, start) = env.api(reqwest::Method::POST, "/api/accounts/login/start", Some(json!({}))).await;
    let (s, _) = env
        .api(
            reqwest::Method::POST,
            "/api/accounts/login/finish",
            Some(json!({"login_id": start["login_id"], "code": "x#y", "account_id": "nope"})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_mismatch_names_the_known_account_the_browser_was_on() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    let (s, start) = env.api(reqwest::Method::POST, "/api/accounts/login/start", None).await;
    assert_eq!(s, StatusCode::OK, "a start without a body is a paste sign-in: {start}");
    let url = url::Url::parse(start["authorize_url"].as_str().unwrap()).unwrap();
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let code = env.mock.control.issue_code("bravo", &q["state"], &q["code_challenge"]);
    let (s, v) = env
        .api(
            reqwest::Method::POST,
            "/api/accounts/login/finish",
            Some(json!({"login_id": start["login_id"], "code": code, "account_id": id(&alpha)})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["signed_in_as"]["id"].as_str(), Some(id(&bravo).as_str()));
    assert_eq!(v["error"]["signed_in_as"]["name"], bravo["name"]);

    // A browser on an account poolgate does not know names none.
    let (_, start) = env.api(reqwest::Method::POST, "/api/accounts/login/start", Some(json!({}))).await;
    let url = url::Url::parse(start["authorize_url"].as_str().unwrap()).unwrap();
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    env.mock.control.add_account("charlie");
    let code = env.mock.control.issue_code("charlie", &q["state"], &q["code_challenge"]);
    let (s, v) = env
        .api(
            reqwest::Method::POST,
            "/api/accounts/login/finish",
            Some(json!({"login_id": start["login_id"], "code": code, "account_id": id(&alpha)})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["error"].get("signed_in_as").is_none(), "{v}");
}

#[tokio::test]
async fn admin_errors_name_their_field_and_reason() {
    let env = Env::start().await;
    let (s, v) =
        env.api(reqwest::Method::PATCH, "/api/settings", Some(json!({"public_url": "http://host:8080/"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(
        (v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
        (Some("public_url"), Some("trailing_slash"))
    );
    assert!(v["error"]["message"].as_str().unwrap().starts_with("public_url:"));

    let (_, start) = env.api(reqwest::Method::POST, "/api/accounts/login/start", Some(json!({}))).await;
    let finish = |code: &str| json!({"login_id": start["login_id"], "code": code});
    let (s, v) = env.api(reqwest::Method::POST, "/api/accounts/login/finish", Some(finish("abc#other-state"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!((v["error"]["field"].as_str(), v["error"]["reason"].as_str()), (Some("code"), Some("state_mismatch")));
    for pasted in ["abc#", "#state"] {
        let (_, v) = env.api(reqwest::Method::POST, "/api/accounts/login/finish", Some(finish(pasted))).await;
        assert_eq!(v["error"]["reason"], "bad_format", "{pasted}");
    }
    // A bare code is taken as a code: the token endpoint refuses this one.
    let (s, v) = env.api(reqwest::Method::POST, "/api/accounts/login/finish", Some(finish("no-hash"))).await;
    assert_eq!((s, v["error"]["reason"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_grant")), "{v}");

    // A refused code leaves the sign-in open, as its message says.
    let url = url::Url::parse(start["authorize_url"].as_str().unwrap()).unwrap();
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let (s, v) = env
        .api(reqwest::Method::POST, "/api/accounts/login/finish", Some(finish(&format!("wrong#{}", q["state"]))))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(
        (v["error"]["code"].as_str(), v["error"]["reason"].as_str()),
        (Some("invalid_grant"), Some("invalid_grant"))
    );
    assert!(!v["error"]["message"].as_str().unwrap().contains("again"), "{v}");
    env.mock.control.add_account("alpha");
    let code = env.mock.control.issue_code("alpha", &q["state"], &q["code_challenge"]);
    let (s, _) = env.api(reqwest::Method::POST, "/api/accounts/login/finish", Some(finish(&code))).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn a_disabled_account_reports_no_sessions() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    for s in ["s1", "s2"] {
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", s).await, StatusCode::OK);
    }
    assert_eq!(env.account(&id(&alpha)).await["active_sessions"], 2);
    let v = env.patch(&format!("/api/accounts/{}", id(&alpha)), json!({"enabled": false})).await;
    assert_eq!(v["active_sessions"], 0);
    assert!(env.get("/api/overview").await["sessions"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn usage_buckets_fall_on_local_boundaries() {
    let env = Env::start().await;
    for (window, width) in [("24h", 3_600_000i64), ("30d", 86_400_000)] {
        let v =
            env.get(&format!("/api/usage/series?window={window}&group_by=key&metric=requests&tz_offset_min=120")).await;
        let start = v["start_ms"].as_i64().unwrap();
        assert_eq!((start + 120 * 60_000).rem_euclid(width), 0, "{window}: {start}");
    }
    let (s, v) = env.api(reqwest::Method::GET, "/api/usage/summary?window=24h&tz_offset_min=5000", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["field"], "tz_offset_min");
}

#[tokio::test]
async fn a_token_refused_again_soon_after_a_refresh_does_not_refresh_again() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let calls = env.mock.control.token_calls();

    env.mock.control.inject_fault("alpha", MockFault::TokenRejected, 3);
    for s in ["r1", "r2"] {
        assert_eq!(env.ok(&presented, "claude-sonnet-4-5", s).await, StatusCode::OK);
    }
    assert_eq!(env.mock.control.token_calls(), calls + 1, "one forced refresh for both requests");
    assert_eq!(served_by(&env.seen()), ["bravo", "bravo"]);
    assert_eq!(env.account(&id(&alpha)).await["state"], "ready");
}

#[tokio::test]
async fn shutdown_cuts_a_stream_past_the_grace_period_and_books_it() {
    let dir = temp_dir("shutdown-cut");
    let limits = Limits { shutdown_grace: Duration::from_millis(300), ..Limits::default() };
    let env = Env::start_with(limits, dir.data_dir()).await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    env.mock.control.set_stream_pause(Duration::from_secs(2));

    let resp = env.send(&presented, "claude-sonnet-4-5", true, "z").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let reading = tokio::spawn(resp.text());
    let Env { mock, gate, token, http } = env;
    gate.shutdown().await;
    let text = reading.await.unwrap().unwrap_or_default();
    assert!(!text.contains("message_stop"), "the stream was cut");

    let gate = poolgate::start(config(&mock, dir.data_dir(), Limits::default())).await.unwrap();
    let env = Env { mock, gate, token, http };
    let rows = env.ledger(1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["error"], "client disconnected", "{}", rows[0]);
    let Env { gate, .. } = env;
    gate.shutdown().await;
}

const MODEL: &str = "claude-sonnet-4-5";

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

async fn in_flight(env: &Env, account_id: &str) -> u64 {
    env.account(account_id).await["in_flight"].as_u64().expect("in_flight is reported")
}

/// Opens the store of a stopped server's data directory.
fn open_store(dir: &std::path::Path) -> pg_store::Store {
    let key = pg_store::MasterKey::load_or_create(&dir.join("master.key")).unwrap();
    pg_store::Store::open(&dir.join("poolgate.db"), key).unwrap()
}

#[tokio::test]
async fn in_flight_falls_back_to_zero_on_every_way_a_request_ends() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    env.mock.control.set_stream_pause(Duration::from_millis(300));

    // The client leaves in the middle of the stream.
    let resp = env.send(&presented, MODEL, true, "mid").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(in_flight(&env, &id(&alpha)).await, 1);
    drop(resp);
    until("the abandoned attempt to end", async || in_flight(&env, &id(&alpha)).await == 0).await;
    assert_eq!(env.ledger(1).await[0]["error"], "client disconnected");

    // A stream read to its end, and an attempt that fails over to another account.
    env.mock.control.set_stream_pause(Duration::ZERO);
    let text = env.send(&presented, MODEL, true, "mid").await.text().await.unwrap();
    assert!(text.contains("message_stop"));
    env.mock.control.inject_fault("alpha", MockFault::QuotaExhausted, 1);
    assert_eq!(env.ok(&presented, MODEL, "other").await, StatusCode::OK);
    env.ledger(3).await;
    for a in [&alpha, &bravo] {
        until("every attempt to end", async || in_flight(&env, &id(a)).await == 0).await;
    }

    // An answer poolgate makes itself.
    env.mock.control.inject_fault("bravo", MockFault::Forbidden, 1);
    let r = env.send(&presented, MODEL, false, "x").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    r.bytes().await.unwrap();
    assert_eq!(in_flight(&env, &id(&bravo)).await, 0);
}

#[tokio::test]
async fn switched_marks_only_a_session_moved_to_another_account() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    env.sign_in("charlie", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    assert_eq!(env.ok(&presented, MODEL, "w").await, StatusCode::OK);
    // A quota 429 moves the session: the request is served elsewhere and switched.
    env.mock.control.inject_fault("alpha", MockFault::QuotaExhausted, 1);
    assert_eq!(env.ok(&presented, MODEL, "w").await, StatusCode::OK);
    assert_eq!(env.ok(&presented, MODEL, "w").await, StatusCode::OK);
    // A new session that fails over on its first request had no previous account.
    env.mock.control.inject_fault("bravo", MockFault::QuotaExhausted, 1);
    assert_eq!(env.ok(&presented, MODEL, "fresh").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha", "bravo", "bravo", "charlie"]);

    let mut rows = env.ledger(4).await;
    rows.reverse();
    let got: Vec<(&str, u64, bool)> = rows
        .iter()
        .map(|r| (r["session_id"].as_str().unwrap(), r["attempts"].as_u64().unwrap(), r["switched"].as_bool().unwrap()))
        .collect();
    assert_eq!(got, [("w", 1, false), ("w", 2, true), ("w", 1, false), ("fresh", 2, false)]);
    let overview = env.get("/api/usage/summary?window=24h&group_by=key").await;
    assert_eq!(overview[0]["switched"], 1, "{overview}");
}

#[tokio::test]
async fn switched_is_booked_only_on_a_served_request() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    env.sign_in("charlie", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    assert_eq!(env.ok(&presented, MODEL, "w").await, StatusCode::OK);
    // alpha is out of quota and the request moves to bravo, which fails it: nothing was
    // served, so nothing switched.
    env.mock.control.inject_fault("alpha", MockFault::QuotaExhausted, 1);
    env.mock.control.inject_fault("bravo", MockFault::Overloaded, 1);
    assert_eq!(env.ok(&presented, MODEL, "w").await.as_u16(), 529);
    // bravo serves the next one: that is the move away from alpha, which served last.
    assert_eq!(env.ok(&presented, MODEL, "w").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha", "bravo"]);

    let mut rows = env.ledger(3).await;
    rows.reverse();
    let got: Vec<(u64, u64, bool)> = rows
        .iter()
        .map(|r| (r["status"].as_u64().unwrap(), r["attempts"].as_u64().unwrap(), r["switched"].as_bool().unwrap()))
        .collect();
    assert_eq!(got, [(200, 1, false), (529, 2, false), (200, 1, true)]);
}

#[tokio::test]
async fn sessions_keep_their_account_across_a_restart() {
    let dir = temp_dir("seed");
    let env = Env::start_with(Limits::default(), dir.data_dir()).await;
    env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    assert_eq!(env.ok(&presented, MODEL, "w").await, StatusCode::OK);
    assert_eq!(env.ok(&presented, MODEL, "v").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha", "bravo"]);

    let Env { mock, gate, token, http } = env;
    gate.shutdown().await;
    let gate = poolgate::start(config(&mock, dir.data_dir(), Limits::default())).await.unwrap();
    let env = Env { mock, gate, token, http };

    // v stays on bravo, where its prompt cache is, and that is no move.
    assert_eq!(env.ok(&presented, MODEL, "v").await, StatusCode::OK);
    // Moving it away from bravo after the restart is one.
    env.mock.control.inject_fault("bravo", MockFault::QuotaExhausted, 1);
    assert_eq!(env.ok(&presented, MODEL, "v").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha", "bravo", "bravo", "alpha"]);
    let mut rows = env.ledger(4).await;
    rows.reverse();
    let got: Vec<(&str, bool)> =
        rows.iter().map(|r| (r["account_name"].as_str().unwrap(), r["switched"].as_bool().unwrap())).collect();
    assert_eq!(got, [("alpha", false), ("bravo", false), ("bravo", false), ("alpha", true)]);
    let Env { gate, .. } = env;
    gate.shutdown().await;
}

#[tokio::test]
async fn the_quota_is_read_at_sign_in_and_the_periodic_probe_runs_once_turned_on() {
    let env = Env::start().await;
    env.mock.control.add_account("alpha");
    env.mock.control.set_quota("alpha", 0.1, 0.3);
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    // The sign-in answer already carries the account's quota.
    assert_eq!(alpha["last_probe"]["outcome"], "ok", "{alpha}");
    let weekly = alpha["quota"]["seven_day"]["utilization"].as_f64().unwrap();
    assert!((weekly - 0.3).abs() < 1e-6, "{alpha}");
    assert_eq!(bravo["last_probe"]["outcome"], "ok", "{bravo}");

    assert_eq!(env.get("/api/settings").await["quota_probe_secs"], 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.mock.control.usage_calls(), 2, "off: one reading per sign-in and none after");

    env.mock.control.set_quota("alpha", 0.25, 0.4);
    env.patch("/api/settings", json!({"quota_probe_secs": 60})).await;
    until("the first probe cycle", async || env.mock.control.usage_calls() == 4).await;
    until("the cycle's reading of alpha", async || {
        let a = env.account(&id(&alpha)).await;
        a["quota"]["seven_day"]["utilization"].as_f64().is_some_and(|w| (w - 0.4).abs() < 1e-6)
    })
    .await;

    // Another setting changing does not start a cycle; the next one waits for the interval.
    env.patch("/api/settings", json!({"ledger_retention_days": 30})).await;
    env.patch("/api/settings", json!({"quota_probe_secs": 120})).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.mock.control.usage_calls(), 4);
    env.patch("/api/settings", json!({"quota_probe_secs": 0})).await;
}

#[tokio::test]
async fn a_refused_quota_reading_does_not_fail_the_sign_in() {
    let env = Env::start().await;
    env.mock.control.fail_usage(403, 1);
    let alpha = env.sign_in("alpha", &["default"]).await;
    assert_eq!(
        (alpha["state"].as_str(), alpha["last_probe"]["outcome"].as_str()),
        (Some("ready"), Some("refused")),
        "{alpha}"
    );
    assert!(alpha["refusal"].is_null(), "{alpha}");
}

#[tokio::test]
async fn a_probe_failure_or_refusal_is_recorded_and_changes_nothing_else() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let path = format!("/api/accounts/{}/probe", id(&alpha));

    env.mock.control.fail_usage(500, 1);
    let (s, v) = env.api(reqwest::Method::POST, &path, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["last_probe"]["outcome"], "failed", "{v}");
    assert_eq!(v["last_probe"]["http_status"], 500, "{v}");
    assert!(v["last_probe"]["at"].as_i64().unwrap() > 0);

    env.mock.control.fail_usage(403, 1);
    let (s, v) = env.api(reqwest::Method::POST, "/api/accounts/probe", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let a = &v.as_array().unwrap()[0];
    assert_eq!(a["last_probe"]["outcome"], "refused", "{a}");
    assert_eq!(a["last_probe"]["http_status"], 403);
    assert!(a["last_probe"]["message"].as_str().unwrap().starts_with("refused by the upstream (HTTP 403)"), "{a}");
    // Neither benched, nor signed out, nor marked as refused.
    assert_eq!((a["state"].as_str(), a["status"].as_str()), (Some("ready"), Some("ready")), "{a}");
    assert!(a["refusal"].is_null(), "{a}");
    assert_eq!(env.ok(&presented, MODEL, "after").await, StatusCode::OK);

    let (s, _) = env.api(reqwest::Method::POST, "/api/accounts/nope/probe", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_probe_401_refreshes_the_token_once_and_retries() {
    let env = Env::start_with(no_refresh_floor(), None).await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let path = format!("/api/accounts/{}/probe", id(&alpha));
    let (usage, tokens) = (env.mock.control.usage_calls(), env.mock.control.token_calls());

    env.mock.control.fail_usage(401, 1);
    let (s, v) = env.api(reqwest::Method::POST, &path, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["last_probe"]["outcome"], "ok", "{v}");
    assert_eq!(env.mock.control.usage_calls(), usage + 2);
    assert_eq!(env.mock.control.token_calls(), tokens + 1, "one forced refresh");

    // A 401 again on the fresh token is recorded; the account stays signed in.
    env.mock.control.fail_usage(401, 2);
    let (_, v) = env.api(reqwest::Method::POST, &path, None).await;
    assert_eq!(v["last_probe"]["outcome"], "refused", "{v}");
    assert_eq!(v["last_probe"]["http_status"], 401);
    assert_eq!(env.mock.control.usage_calls(), usage + 4);
    assert_eq!(env.mock.control.token_calls(), tokens + 2);
    assert_eq!((v["state"].as_str(), v["status"].as_str()), (Some("ready"), Some("ready")), "{v}");
}

#[tokio::test]
async fn an_upstream_refusal_is_kept_on_the_account_until_a_sign_in() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    env.patch("/api/settings", json!({"distribute_sessions": "off"})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    assert!(alpha["refusal"].is_null());

    env.mock.control.inject_fault("alpha", MockFault::AccountOnHold, 1);
    assert_eq!(env.ok(&presented, MODEL, "h").await, StatusCode::OK);
    let a = env.account(&id(&alpha)).await;
    assert_eq!(a["refusal"]["code"], "account_on_hold", "{a}");
    assert_eq!(a["refusal"]["message"], "This account is on hold.");
    assert!(a["refusal"]["at"].as_i64().unwrap() >= unix_now() - 60);

    // A 403 with no code.
    env.mock.control.inject_fault("bravo", MockFault::Forbidden, 1);
    assert_eq!(env.send(&presented, MODEL, false, "h").await.status(), StatusCode::BAD_GATEWAY);
    let b = env.account(&id(&bravo)).await;
    assert_eq!(
        (b["refusal"]["code"].as_str(), b["refusal"]["message"].as_str()),
        (Some("http_403"), Some("Request not allowed")),
        "{b}"
    );

    // A new sign-in clears it.
    let again = env.sign_in("alpha", &["default"]).await;
    assert!(again["refusal"].is_null(), "{again}");
    assert!(env.account(&id(&alpha)).await["refusal"].is_null());
}

#[tokio::test]
async fn a_served_response_clears_the_refusal_and_the_store_keeps_both() {
    let dir = temp_dir("refusal");
    let env = Env::start_with(Limits::default(), dir.data_dir()).await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    let Env { mock, gate, token, http } = env;
    gate.shutdown().await;
    let refusal = pg_core::AccountRefusal { code: "http_403".into(), message: "Request not allowed".into(), at: 1 };
    open_store(dir.path()).set_refusal(&id(&alpha), Some(&refusal)).unwrap();

    let gate = poolgate::start(config(&mock, dir.data_dir(), Limits::default())).await.unwrap();
    let env = Env { mock, gate, token, http };
    assert_eq!(env.account(&id(&alpha)).await["refusal"]["code"], "http_403", "a refusal is read back at start");
    assert_eq!(env.ok(&presented, MODEL, "s").await, StatusCode::OK);
    assert!(env.account(&id(&alpha)).await["refusal"].is_null());

    let Env { gate, .. } = env;
    gate.shutdown().await;
    assert!(open_store(dir.path()).get_account(&id(&alpha)).unwrap().refusal.is_none(), "the clearing is stored");
}

#[tokio::test]
async fn the_refresh_token_expiry_comes_from_sign_in_and_refresh() {
    let env = Env::start_with(no_refresh_floor(), None).await;
    let near = |v: &Value, want: i64| (v["refresh_expires_at"].as_i64().unwrap() - want).abs() < 120;

    env.mock.control.set_refresh_token_lifetime(Some(90 * 86_400));
    let alpha = env.sign_in("alpha", &["default"]).await;
    assert!(near(&alpha, unix_now() + 90 * 86_400), "{alpha}");
    assert_eq!(alpha["refresh_expiry_assumed"], false);

    env.mock.control.set_refresh_token_lifetime(None);
    let bravo = env.sign_in("bravo", &["default"]).await;
    assert!(near(&bravo, unix_now() + 30 * 86_400), "{bravo}");
    assert_eq!(bravo["refresh_expiry_assumed"], true);

    // A refresh that states no lifetime keeps the date; one that states it replaces it.
    env.patch(&format!("/api/accounts/{}", id(&alpha)), json!({"enabled": false})).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;
    env.mock.control.inject_fault("bravo", MockFault::Unauthorized, 1);
    assert_eq!(env.ok(&presented, MODEL, "r").await, StatusCode::OK);
    let b = env.account(&id(&bravo)).await;
    assert_eq!(
        (&b["refresh_expires_at"], &b["refresh_expiry_assumed"]),
        (&bravo["refresh_expires_at"], &Value::Bool(true))
    );
    env.mock.control.set_refresh_token_lifetime(Some(10 * 86_400));
    env.mock.control.inject_fault("bravo", MockFault::Unauthorized, 1);
    assert_eq!(env.ok(&presented, MODEL, "r").await, StatusCode::OK);
    let b = env.account(&id(&bravo)).await;
    assert!(near(&b, unix_now() + 10 * 86_400), "{b}");
    assert_eq!(b["refresh_expiry_assumed"], false);
}

fn ledger_row(ts_ms: i64) -> pg_core::RequestRecord {
    pg_core::RequestRecord {
        id: 0,
        ts_ms,
        key_id: "k".into(),
        key_name: "laptop".into(),
        owner: None,
        account_id: None,
        account_name: None,
        pool: None,
        model: None,
        session_id: None,
        path: "/v1/messages".into(),
        status: 200,
        duration_ms: 1,
        attempts: 1,
        usage: Default::default(),
        error: None,
        switched: false,
        provider: pg_core::Provider::Anthropic,
        paid: false,
        cost_micros: None,
        cost_source: None,
    }
}

#[tokio::test]
async fn ledger_rows_past_the_retention_are_pruned_at_start() {
    for (retention, kept) in [(None, 1usize), (Some("0"), 2)] {
        let dir = temp_dir("prune");
        {
            let store = open_store(dir.path());
            if let Some(days) = retention {
                store.set_setting("ledger_retention_days", days).unwrap();
            }
            let now_ms = unix_now() * 1000;
            store.record_request(&ledger_row(now_ms - 100 * 86_400_000)).unwrap();
            store.record_request(&ledger_row(now_ms - 60_000)).unwrap();
        }
        let env = Env::start_with(Limits::default(), dir.data_dir()).await;
        let count = async || env.get("/api/requests?limit=500").await.as_array().unwrap().len();
        if kept == 1 {
            until("the old row to be pruned", async || count().await == 1).await;
        } else {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(count().await, 2, "a retention of 0 keeps everything");
        }
        let Env { gate, .. } = env;
        gate.shutdown().await;
    }
}

/// Collects what a tracing subscriber writes.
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
async fn a_device_request_to_an_unserved_path_logs_one_line() {
    // A process-wide subscriber: the other tests of this file log into it too, so only the
    // lines naming this test's own paths are looked at.
    let logs = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("no other test sets a global subscriber");
    let env = Env::start().await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;

    let r = env.http.get(env.data(&format!("/d/{presented}/v1/unserved-path-log?secret=yes"))).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    // An unknown key is not logged this way.
    let r = env.http.get(env.data("/d/unknown.key/v1/unserved-path-unknown-key")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let text = logs.text();
    assert!(!text.contains("unserved-path-unknown-key"), "{text}");
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("/v1/unserved-path-log")).collect();
    assert_eq!(lines.len(), 1, "{text}");
    let line = lines[0];
    assert!(
        line.contains("INFO") && line.contains("GET") && line.contains("404") && line.contains("does not serve"),
        "{line}"
    );
    assert!(!line.contains("secret") && !line.contains(&presented) && !line.contains(&key_id), "{line}");

    // A pool segment that is no pool name is logged with the path, which shows why.
    let (_, other) = env.key("other-laptop", None, &["default"]).await;
    let r = env.http.post(env.data(&format!("/d/{other}/pool/Unserved-Pool-Log/v1/messages"))).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let text = logs.text();
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("Unserved-Pool-Log")).collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].contains("/pool/Unserved-Pool-Log/v1/messages"), "{}", lines[0]);
    assert!(!lines[0].contains(&other), "{}", lines[0]);

    // A key that keeps asking: a few lines within the minute, then one that says so.
    for _ in 0..30 {
        let r = env.http.get(env.data(&format!("/d/{presented}/v1/unserved-path-flood"))).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
    let text = logs.text();
    let lines = text.lines().filter(|l| l.contains("/v1/unserved-path-flood")).count();
    assert_eq!(lines, 9, "{text}");
    let notes: Vec<&str> =
        text.lines().filter(|l| l.contains("keeps asking for paths poolgate does not serve")).collect();
    assert_eq!(notes.len(), 1, "{text}");
    assert!(notes[0].contains(&key_id) && !notes[0].contains(&presented), "{}", notes[0]);
}
