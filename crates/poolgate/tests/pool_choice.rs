//! A pool chosen for one launch: `/d/<key>/pool/<name>/<tail>` is served by the accounts of
//! that pool alone, and only when the key's route holds it.

mod common;

use common::*;
use pg_mock::MockFault;
use poolgate::Limits;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const MODEL: &str = "claude-sonnet-4-5";

/// The presented key followed by the pool segment, as `Env::send` puts it after `/d/`.
fn with_pool(presented: &str, pool: &str) -> String {
    format!("{presented}/pool/{pool}")
}

fn not_in_route(pool: &str) -> String {
    format!("poolgate: this device key's route does not include the pool \"{pool}\"")
}

/// `alpha` in the pool `default`, `redteam` in `redteam_pools`, and a key routed over
/// `default` then `redteam`; returns the key's id and presented form.
async fn two_pools(env: &Env, redteam_pools: &[&str]) -> (String, String) {
    env.sign_in("alpha", &["default"]).await;
    env.sign_in("redteam", redteam_pools).await;
    env.key("laptop", None, &["default", "redteam"]).await
}

/// Requests the mock received for `account`, served or not.
fn asked(env: &Env, account: &str) -> usize {
    env.seen().iter().filter(|r| r.account.as_deref() == Some(account)).count()
}

async fn error_of(r: reqwest::Response) -> (StatusCode, Value) {
    let status = r.status();
    assert_eq!(r.headers()["cache-control"], "no-store");
    (status, r.json().await.unwrap())
}

#[tokio::test]
async fn a_request_naming_a_pool_is_served_by_that_pool_and_booked_under_it() {
    let env = Env::start().await;
    // The redteam account is in `default` too, which comes first in the key's route.
    let (key_id, presented) = two_pools(&env, &["default", "redteam"]).await;
    let red = with_pool(&presented, "redteam");

    for i in 0..3 {
        assert_eq!(env.ok(&red, MODEL, &format!("red-{i}")).await, StatusCode::OK);
    }
    assert_eq!(served_by(&env.seen()), ["redteam"; 3]);
    assert!(env.seen().iter().all(|r| r.path == "/v1/messages"), "{:?}", env.seen());

    let rows = env.ledger(3).await;
    for row in &rows[..3] {
        assert_eq!(row["key_id"], key_id.as_str());
        assert_eq!(row["status"], 200, "{row}");
        assert_eq!(row["pool"], "redteam", "{row}");
        assert_eq!(row["account_name"], "redteam", "{row}");
        assert_eq!(row["path"], "/v1/messages", "{row}");
        assert_eq!(row["attempts"], 1, "{row}");
    }
}

#[tokio::test]
async fn a_chosen_pool_out_of_quota_fails_without_asking_any_other_account() {
    let env = Env::start().await;
    let (_, presented) = two_pools(&env, &["redteam"]).await;
    env.mock.control.set_quota("redteam", 1.0, 0.5);

    for round in 0..2 {
        let r = env.send(&with_pool(&presented, "redteam"), MODEL, false, "red").await;
        assert!(r.headers().contains_key("retry-after"));
        let (status, v) = error_of(r).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
        assert_eq!(v["error"]["type"], "rate_limit_error");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("poolgate: every account of pools [redteam] is out of quota"),
            "round {round}: {message}"
        );
    }
    assert_eq!(asked(&env, "redteam"), 1, "the account is benched after its 429");
    assert_eq!(asked(&env, "alpha"), 0, "an account outside the chosen pool is never asked");
    let rows = env.ledger(2).await;
    assert_eq!(rows[1]["pool"], "redteam", "{rows:#?}");
    assert_eq!(rows[1]["path"], "/v1/messages", "{rows:#?}");

    // Without the pool, the key's route serves the request on its other pool.
    assert_eq!(env.ok(&presented, MODEL, "plain").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha"]);
}

#[tokio::test]
async fn a_chosen_pool_whose_account_is_refused_fails_without_asking_any_other_account() {
    let env = Env::start().await;
    let (_, presented) = two_pools(&env, &["redteam"]).await;
    env.mock.control.inject_fault("redteam", MockFault::Forbidden, 1);

    let (status, v) = error_of(env.send(&with_pool(&presented, "redteam"), MODEL, false, "red").await).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{v}");
    assert_eq!(v["error"]["message"], "poolgate: the upstream refused every account tried in pools [redteam]");
    assert_eq!(asked(&env, "redteam"), 1);
    assert_eq!(asked(&env, "alpha"), 0);
}

#[tokio::test]
async fn a_chosen_pool_whose_account_is_signed_out_names_that_pool_alone() {
    let env = Env::start().await;
    let (_, presented) = two_pools(&env, &["redteam"]).await;
    env.mock.control.revoke_refresh_token("redteam");
    env.mock.control.inject_fault("redteam", MockFault::Unauthorized, 1);

    for _ in 0..2 {
        let r = env.send(&with_pool(&presented, "redteam"), MODEL, false, "red").await;
        assert_eq!(r.headers()["x-should-retry"], "false");
        let (status, v) = error_of(r).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        // The pool `default` holds a signed-in account, yet the answer names the chosen pool only.
        assert_eq!(
            v,
            json!({"type": "error", "error": {"type": "api_error", "message": "poolgate: no signed-in Claude account in pools [redteam]"}})
        );
    }
    assert_eq!(asked(&env, "alpha"), 0);
}

#[tokio::test]
async fn a_session_asking_for_a_pool_is_placed_again_inside_it() {
    let env = Env::start().await;
    let (_, presented) = two_pools(&env, &["redteam"]).await;
    let red = with_pool(&presented, "redteam");

    assert_eq!(env.ok(&presented, MODEL, "s1").await, StatusCode::OK);
    assert_eq!(env.ok(&presented, MODEL, "s1").await, StatusCode::OK);
    // The session sits on `alpha`; asked with the pool, it moves into the pool.
    assert_eq!(env.ok(&red, MODEL, "s1").await, StatusCode::OK);
    assert_eq!(env.ok(&red, MODEL, "s1").await, StatusCode::OK);
    // A new session without a pool goes through the key's route as before.
    assert_eq!(env.ok(&presented, MODEL, "s2").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha", "alpha", "redteam", "redteam", "alpha"]);

    let rows = env.ledger(5).await;
    let pools: Vec<&Value> = rows[..5].iter().rev().map(|r| &r["pool"]).collect();
    assert_eq!(pools, ["default", "default", "redteam", "redteam", "default"]);
    let switched: Vec<&Value> = rows[..5].iter().rev().map(|r| &r["switched"]).collect();
    assert_eq!(switched, [false, false, true, false, false], "{rows:#?}");
}

/// The scenario of `a_session_asking_for_a_pool_is_placed_again_inside_it` for the sibling
/// bucket too, under `distribution`: a session pinned outside the chosen pool is placed again
/// inside it, for the bucket it sits in and for another one.
async fn a_session_is_placed_inside_the_pool_under(distribution: &str) {
    let env = Env::start().await;
    let (_, presented) = two_pools(&env, &["redteam"]).await;
    let v = env.patch("/api/settings", json!({"distribute_sessions": distribution})).await;
    assert_eq!(v["distribute_sessions"], distribution);
    let red = with_pool(&presented, "redteam");

    // The same bucket: the pin on `alpha` is not kept.
    assert_eq!(env.ok(&presented, MODEL, "s1").await, StatusCode::OK);
    assert_eq!(env.ok(&red, MODEL, "s1").await, StatusCode::OK);
    // Another bucket: the pin of the session's other bucket, on `alpha`, is not followed.
    assert_eq!(env.ok(&presented, MODEL, "s2").await, StatusCode::OK);
    assert_eq!(env.ok(&red, FABLE_MODEL, "s2").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha", "redteam", "alpha", "redteam"], "{distribution}");

    let rows = env.ledger(4).await;
    let pools: Vec<&Value> = rows[..4].iter().rev().map(|r| &r["pool"]).collect();
    assert_eq!(pools, ["default", "redteam", "default", "redteam"], "{distribution}");
}

/// A model of the fable family, whose weekly bucket is not `MODEL`'s.
const FABLE_MODEL: &str = "claude-fable-1";

#[tokio::test]
async fn a_session_asking_for_a_pool_is_placed_inside_it_for_any_bucket() {
    a_session_is_placed_inside_the_pool_under("off").await;
}

#[tokio::test]
async fn a_session_asking_for_a_pool_is_placed_inside_it_for_any_bucket_under_adaptive() {
    a_session_is_placed_inside_the_pool_under("adaptive").await;
}

#[tokio::test]
async fn a_session_on_an_account_that_carries_the_chosen_pool_stays_there() {
    let env = Env::start().await;
    // `alpha` sorts first and holds only `redteam`: a new placement in that pool could take it.
    env.sign_in("alpha", &["redteam"]).await;
    env.sign_in("both", &["default", "redteam"]).await;
    let (_, presented) = env.key("laptop", None, &["default", "redteam"]).await;
    let red = with_pool(&presented, "redteam");

    assert_eq!(env.ok(&presented, MODEL, "s1").await, StatusCode::OK);
    assert_eq!(env.ok(&red, MODEL, "s1").await, StatusCode::OK);
    assert_eq!(env.ok(&red, FABLE_MODEL, "s1").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["both", "both", "both"]);

    let rows = env.ledger(3).await;
    let got: Vec<(&Value, &Value)> = rows[..3].iter().rev().map(|r| (&r["pool"], &r["switched"])).collect();
    assert_eq!(
        got,
        [(&json!("default"), &json!(false)), (&json!("redteam"), &json!(false)), (&json!("redteam"), &json!(false))],
        "{rows:#?}"
    );
}

/// Creates an OpenRouter account of the mock in `pools`, with `extra` merged into its request.
async fn openrouter_account(env: &Env, name: &str, key: &str, pools: &[&str], extra: Value) {
    env.mock.control.add_openrouter_key(key);
    let mut body = json!({
        "name": name,
        "vendor": "openrouter",
        "upstream_base": env.mock.openrouter_base(),
        "api_key": key,
        "daily_cap_usd": 5,
        "pools": pools,
    });
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let (s, v) = env.api(Method::POST, "/api/accounts/apikey", Some(body)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

/// Model calls the mock OpenRouter backend received.
fn paid_calls(env: &Env) -> usize {
    env.mock.control.openrouter_seen().iter().filter(|r| r.path == "/openrouter/api/v1/messages").count()
}

#[tokio::test]
async fn a_chosen_pool_is_never_served_by_a_paid_account_of_another_pool() {
    let env = Env::start().await;
    env.sign_in("redteam", &["redteam"]).await;
    openrouter_account(&env, "or-plain", "sk-or-v1-POOL-PLAIN-0001", &["default"], json!({})).await;
    openrouter_account(&env, "or-direct", "sk-or-v1-POOL-DIRECT-0002", &["default"], json!({"direct_models": [MODEL]}))
        .await;
    let body = json!({"name": "laptop", "route": ["default", "redteam"], "allow_paid": true});
    let (s, v) = env.api(Method::POST, "/api/keys", Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let presented = v["presented"].as_str().unwrap().to_owned();
    let red = with_pool(&presented, "redteam");
    env.mock.control.set_quota("redteam", 1.0, 0.5);

    // The pool's account answers 429, then sits out: neither the account that takes the
    // model directly nor the paid fallback is asked.
    for round in 0..2 {
        let (status, v) = error_of(env.send(&red, MODEL, false, "red").await).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("poolgate: every account of pools [redteam] is out of quota"),
            "round {round}: {message}"
        );
    }
    assert_eq!(asked(&env, "redteam"), 1);
    assert_eq!(paid_calls(&env), 0, "no paid account outside the chosen pool is asked");

    // Without the pool, the key's route reaches the paid accounts.
    assert_eq!(env.ok(&presented, MODEL, "plain").await, StatusCode::OK);
    assert_eq!(paid_calls(&env), 1);
}

#[tokio::test]
async fn a_pooled_request_takes_the_keys_slot_and_budget_like_a_plain_one() {
    let env = Env::start().await;
    two_pools(&env, &["redteam"]).await;
    let body = json!({"name": "busy", "route": ["default", "redteam"], "requests_per_minute": 3, "max_in_flight": 1});
    let (s, v) = env.api(Method::POST, "/api/keys", Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let presented = v["presented"].as_str().unwrap().to_owned();
    let red = with_pool(&presented, "redteam");

    assert_eq!(env.ok(&presented, MODEL, "a").await, StatusCode::OK);
    // A pooled request in flight holds the key's one slot.
    env.mock.control.set_stream_pause(std::time::Duration::from_millis(300));
    let open = env.send(&red, MODEL, true, "b").await;
    assert_eq!(open.status(), StatusCode::OK);
    let (status, v) = error_of(env.send(&red, MODEL, false, "c").await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(v["error"]["message"], "poolgate: too many requests in flight for this key");
    open.text().await.unwrap();
    env.mock.control.set_stream_pause(std::time::Duration::from_millis(15));

    // The plain and the pooled requests count against the same budget.
    assert_eq!(env.ok(&red, MODEL, "d").await, StatusCode::OK);
    let (status, v) = error_of(env.send(&red, MODEL, false, "e").await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "poolgate: this device key is limited to 3 requests per minute"}})
    );
    assert_eq!(served_by(&env.seen()), ["alpha", "redteam", "redteam"]);
}

#[tokio::test]
async fn a_pool_outside_the_keys_route_is_refused_and_booked_without_locking_the_source_out() {
    let limits = Limits { auth_failures: 3, refusal_rows_per_minute: 2, ..Limits::default() };
    let env = Env::start_with(limits, None).await;
    env.sign_in("alpha", &["default"]).await;
    env.sign_in("redteam", &["redteam"]).await;
    let (key_id, presented) = env.key("laptop", None, &["default"]).await;
    let red = with_pool(&presented, "redteam");

    for i in 0..6 {
        let (status, v) = error_of(env.send(&red, MODEL, false, &format!("s{i}")).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            v,
            json!({"type": "error", "error": {"type": "permission_error", "message": not_in_route("redteam")}})
        );
        let r = env.http.get(env.data(&format!("/d/{red}/api/hello"))).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }
    assert!(env.seen().is_empty(), "nothing refused went upstream: {:?}", env.seen());

    // The source is not locked out: the key is served at once without the pool.
    assert_eq!(env.ok(&presented, MODEL, "plain").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), ["alpha"]);

    // Booked like the key's other refusals: a bounded number of rows a minute.
    let rows = env.ledger(3).await;
    let refused: Vec<&Value> = rows.iter().filter(|r| r["key_id"] == key_id.as_str() && r["status"] == 403).collect();
    assert_eq!(refused.len(), 2, "{rows:#?}");
    for row in refused {
        assert_eq!(row["error"], "this device key's route does not include the pool \"redteam\"");
        assert_eq!(row["path"], "/v1/messages");
        assert!(row["account_id"].is_null() && row["pool"].is_null(), "{row}");
    }
}

#[tokio::test]
async fn the_hello_with_a_pool_checks_the_pool_against_the_route() {
    let env = Env::start().await;
    let (_, presented) = two_pools(&env, &["redteam"]).await;
    let (_, narrow) = env.key("narrow", None, &["default"]).await;
    let hello = |device: String| env.http.get(env.data(&format!("/d/{device}/api/hello"))).send();

    let r = hello(with_pool(&presented, "redteam")).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v, json!({"ok": true, "poolgate": env!("CARGO_PKG_VERSION"), "key": "laptop", "pool": "redteam"}));
    let r = hello(presented.clone()).await.unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v, json!({"ok": true, "poolgate": env!("CARGO_PKG_VERSION"), "key": "laptop"}));

    let (status, v) = error_of(hello(with_pool(&narrow, "redteam")).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(v, json!({"type": "error", "error": {"type": "permission_error", "message": not_in_route("redteam")}}));
    let (status, v) = error_of(hello(with_pool(&narrow, "nowhere")).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["message"], not_in_route("nowhere"));

    let (status, v) = error_of(hello(with_pool("0123456789.nope", "redteam")).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "poolgate: unknown or disabled device key"}})
    );

    let r = env.http.head(env.data(&format!("/d/{}/api/hello", with_pool("anything", "redteam")))).send().await;
    let r = r.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.bytes().await.unwrap().is_empty());

    for device in [with_pool(&presented, "RedTeam"), with_pool(&presented, &"a".repeat(33))] {
        let (status, v) = error_of(hello(device).await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            v,
            json!({"type": "error", "error": {"type": "not_found_error", "message": "poolgate: no such route"}})
        );
    }
    assert!(env.seen().is_empty());
}

/// Signs a Codex account in through the web UI's flow, into `pools`.
async fn sign_in_codex(env: &Env, name: &str, pools: &[&str]) {
    env.mock.control.add_codex_account(name);
    let (s, start) =
        env.api(Method::POST, "/api/accounts/login/start", Some(json!({"provider": "codex", "pools": pools}))).await;
    assert_eq!(s, StatusCode::OK, "{start}");
    let page =
        env.http.get(format!("{}&account={name}", start["authorize_url"].as_str().unwrap())).send().await.unwrap();
    let location = page.headers()["location"].to_str().unwrap().to_owned();
    let (s, v) = env
        .api(Method::POST, "/api/accounts/login/finish", Some(json!({"login_id": start["login_id"], "code": location})))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

/// A streamed Codex request to `/d/<device>/<tail>`.
async fn send_codex(env: &Env, device: &str, tail: &str) -> reqwest::Response {
    send_codex_model(env, device, tail, "gpt-5.5").await
}

/// A streamed Codex request for `model` to `/d/<device>/<tail>`.
async fn send_codex_model(env: &Env, device: &str, tail: &str, model: &str) -> reqwest::Response {
    let body =
        json!({"model": model, "stream": true, "input": [{"role": "user", "content": "Morning"}], "instructions": "x"})
            .to_string();
    env.http
        .post(env.data(&format!("/d/{device}{tail}")))
        .header("content-type", "application/json")
        .header("user-agent", "codex_cli_rs/0.166.0")
        .body(body)
        .send()
        .await
        .unwrap()
}

/// Model calls the mock Codex backend received for `account`, served or not; its usage
/// readings are not counted.
fn codex_asked(env: &Env, account: &str) -> usize {
    let seen = env.mock.control.codex_seen();
    seen.iter().filter(|r| r.account.as_deref() == Some(account) && r.path.starts_with("/backend-api/codex/")).count()
}

#[tokio::test]
async fn a_codex_path_with_a_pool_is_served_by_it_and_answers_errors_in_the_codex_shape() {
    let env = Env::start().await;
    sign_in_codex(&env, "cx-default", &["default"]).await;
    sign_in_codex(&env, "cx-red", &["redteam"]).await;
    let (_, presented) = env.key("laptop", None, &["default", "redteam"]).await;
    let (_, narrow) = env.key("narrow", None, &["default"]).await;
    let red = with_pool(&presented, "redteam");
    env.mock.control.clear_seen_requests();

    let r = send_codex(&env, &red, "/backend-api/codex/responses").await;
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();
    assert_eq!((codex_asked(&env, "cx-red"), codex_asked(&env, "cx-default")), (1, 0));
    let row = env.ledger(1).await[0].clone();
    assert_eq!((row["pool"].as_str(), row["path"].as_str()), (Some("redteam"), Some("/backend-api/codex/responses")));

    // The chosen pool out of quota: poolgate's answer, in the Codex shape, naming that pool.
    env.mock.control.set_codex_quota("cx-red", 100.0);
    let (status, v) = error_of(send_codex(&env, &red, "/backend-api/codex/responses").await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert!(v.get("type").is_none(), "{v}");
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("poolgate: every account of pools [redteam] is out of quota"),
        "{v}"
    );
    assert_eq!(codex_asked(&env, "cx-default"), 0, "the other pool is never asked");

    // A pool outside the route, and a path poolgate does not serve, in the Codex shape.
    let (status, v) =
        error_of(send_codex(&env, &with_pool(&narrow, "redteam"), "/backend-api/codex/responses").await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(v, json!({"error": {"type": "permission_error", "message": not_in_route("redteam")}}));
    let (status, v) = error_of(send_codex(&env, &red, "/backend-api/codex/other").await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v, json!({"error": {"type": "not_found_error", "message": "poolgate: no such route"}}));
    assert_eq!(codex_asked(&env, "cx-default"), 0);
}

#[tokio::test]
async fn a_model_the_chosen_pool_does_not_serve_is_denied_though_another_pool_serves_it() {
    let env = Env::start().await;
    sign_in_codex(&env, "cx-default", &["default"]).await;
    sign_in_codex(&env, "cx-red", &["redteam"]).await;
    env.mock.control.set_codex_unsupported_model("cx-red", "gpt-x");
    let (_, presented) = env.key("laptop", None, &["default", "redteam"]).await;
    let red = with_pool(&presented, "redteam");
    env.mock.control.clear_seen_requests();
    let denied = "The 'gpt-x' model is not supported when using Codex with a ChatGPT account.";

    // The backend's own refusal is relayed; the next request is refused by poolgate, which
    // finds the model denied by every account of the chosen pool.
    let r = send_codex_model(&env, &red, "/backend-api/codex/responses", "gpt-x").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["detail"], denied, "{v}");
    let (status, v) = error_of(send_codex_model(&env, &red, "/backend-api/codex/responses", "gpt-x").await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["message"], denied, "{v}");
    assert_eq!((codex_asked(&env, "cx-red"), codex_asked(&env, "cx-default")), (1, 0));

    // Without the pool, the key's route serves the model on its other pool.
    let r = send_codex_model(&env, &presented, "/backend-api/codex/responses", "gpt-x").await;
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();
    assert_eq!(codex_asked(&env, "cx-default"), 1);

    // A model denied by an account outside the chosen pool says nothing of the pool: with
    // no account left in the pool, the answer is that one.
    env.mock.control.set_codex_unsupported_model("cx-default", "gpt-y");
    let r = send_codex_model(&env, &presented, "/backend-api/codex/responses", "gpt-y").await;
    assert_eq!(r.status(), StatusCode::OK, "the key's route goes on to cx-red");
    r.bytes().await.unwrap();
    let accounts = env.get("/api/accounts").await;
    let cx_red = accounts.as_array().unwrap().iter().find(|a| a["pools"] == json!(["redteam"])).map(id).unwrap();
    env.patch(&format!("/api/accounts/{cx_red}"), json!({"enabled": false})).await;
    let (status, v) = error_of(send_codex_model(&env, &red, "/backend-api/codex/responses", "gpt-y").await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"]["message"], "poolgate: no signed-in ChatGPT account in pools [redteam]", "{v}");
}
