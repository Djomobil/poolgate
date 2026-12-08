//! Placement through the whole stack: quotas learned from the probe and from response
//! headers, sessions placed by the adaptive pressure, pins kept past the threshold and moved
//! by a quota 429, and the binary's help without the mock feature.

mod common;

use common::*;
use pg_mock::MockFault;
use reqwest::{Method, StatusCode};
use serde_json::json;

const MODEL: &str = "claude-opus-4-1";

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

/// The account each session of the overview sits on, by session id.
async fn placed(env: &Env, session: &str) -> (String, String) {
    let ov = env.get("/api/overview").await;
    let s = ov["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == session)
        .cloned()
        .unwrap_or_else(|| panic!("session {session} listed: {ov}"));
    (s["account_id"].as_str().unwrap().to_owned(), s["reason"].as_str().unwrap().to_owned())
}

/// Two Max 20x accounts with no 5-hour window and an overage bucket rejected on every
/// served answer. Weekly use: alpha 16 % resetting in 324 274 s, bravo 29 % resetting in
/// 173 074 s. Bravo loses its quota sooner, so it takes the first new session; alpha's
/// pressure is about 64 % of bravo's, not level with it, so bravo takes the next one too.
#[tokio::test]
async fn adaptive_places_sessions_where_weekly_quota_would_be_lost_first() {
    let env = Env::start().await;
    let now = unix_now();
    for (name, weekly, reset_in) in [("alpha", 0.16, 324_274), ("bravo", 0.29, 173_074)] {
        env.mock.control.add_account(name);
        env.mock.control.set_tier(name, "default_claude_max_20x");
        env.mock.control.set_session_window(name, false);
        env.mock.control.set_overage_rejected(name, true);
        env.mock.control.set_quota(name, 0.0, weekly);
        env.mock.control.set_resets(name, now + 5 * 3600, now + reset_in);
    }
    let alpha = id(&env.sign_in("alpha", &["default"]).await);
    let bravo = id(&env.sign_in("bravo", &["default"]).await);
    let v = env.patch("/api/settings", json!({"distribute_sessions": "adaptive", "switch_threshold": 0.95})).await;
    assert_eq!(v["distribute_sessions"], "adaptive");

    // The probe teaches both weekly windows and that neither plan has a 5-hour one.
    let (s, views) = env.api(Method::POST, "/api/accounts/probe", None).await;
    assert_eq!(s, StatusCode::OK, "{views}");
    for a in views.as_array().unwrap() {
        assert_eq!(a["last_probe"]["outcome"], "ok", "{a}");
        assert_eq!(a["quota"]["session_window"], false, "{a}");
        assert!(a["quota"]["seven_day"]["resets_at"].as_i64().is_some(), "{a}");
    }

    let (_, presented) = env.key("laptop", None, &["default"]).await;
    assert_eq!(env.ok(&presented, MODEL, "first").await, StatusCode::OK);
    assert_eq!(placed(&env, "first").await, (bravo.clone(), "adaptive".to_owned()));
    assert_eq!(env.ok(&presented, MODEL, "second").await, StatusCode::OK);
    assert_eq!(placed(&env, "second").await, (bravo.clone(), "adaptive".to_owned()));
    assert_eq!(served_by(&env.seen()), ["bravo", "bravo"]);

    // Served answers with no 5-hour header and a rejected overage bucket keep both accounts
    // usable and with no session window.
    for (a, sessions) in [(&alpha, 0), (&bravo, 2)] {
        let v = env.account(a).await;
        assert_eq!(v["state"], "ready", "{v}");
        assert_eq!(v["quota"]["session_window"], false, "{v}");
        assert!(v["quota"]["five_hour"]["utilization"].is_null(), "{v}");
        assert_eq!(v["active_sessions"], sessions, "{v}");
    }
}

/// A pinned session stays on its account past the threshold, and leaves it on a quota 429,
/// which the ledger books as a switch.
#[tokio::test]
async fn a_pin_holds_past_the_threshold_and_a_quota_429_moves_it() {
    let env = Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    env.sign_in("bravo", &["default"]).await;
    let (_, presented) = env.key("laptop", None, &["default"]).await;

    assert_eq!(env.ok(&presented, MODEL, "pinned").await, StatusCode::OK);
    let first = served_by(&env.seen())[0].clone();
    let other = if first == "alpha" { "bravo" } else { "alpha" };

    env.mock.control.set_quota(&first, 0.10, 0.99);
    for _ in 0..3 {
        assert_eq!(env.ok(&presented, MODEL, "pinned").await, StatusCode::OK);
    }
    env.mock.control.inject_fault(&first, MockFault::QuotaExhausted, 1);
    assert_eq!(env.ok(&presented, MODEL, "pinned").await, StatusCode::OK);
    assert_eq!(env.ok(&presented, MODEL, "pinned").await, StatusCode::OK);
    assert_eq!(served_by(&env.seen()), [first.as_str(), &first, &first, &first, other, other]);

    let mut rows = env.ledger(6).await;
    rows.reverse();
    let got: Vec<(u64, bool)> =
        rows.iter().map(|r| (r["attempts"].as_u64().unwrap(), r["switched"].as_bool().unwrap())).collect();
    assert_eq!(got, [(1, false), (1, false), (1, false), (1, false), (2, true), (1, false)]);
    let totals = env.get("/api/overview").await["totals_24h"].clone();
    assert_eq!(totals["switched"], 1, "{totals}");

    let benched = env.get("/api/accounts").await;
    let benched = benched.as_array().unwrap().iter().find(|a| a["name"] == first.as_str()).unwrap().clone();
    assert_eq!(benched["state"], "exhausted", "{benched}");
}

/// The shipped binary has no demo mode: neither `serve --mock` nor `mock-upstream` exists
/// without the `mock` feature.
#[test]
fn the_help_shows_the_mock_only_with_the_mock_feature() {
    let help = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_poolgate")).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let (top, serve) = (help(&["--help"]), help(&["serve", "--help"]));
    let with_mock = cfg!(feature = "mock");
    assert_eq!(top.contains("mock-upstream"), with_mock, "{top}");
    assert_eq!(serve.contains("--mock"), with_mock, "{serve}");
    assert_eq!(serve.contains("--mock-listen"), with_mock, "{serve}");
    assert!(top.contains("login"), "{top}");
}
