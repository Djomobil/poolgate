//! Codex accounts in the pool: header readings, the 429 rules, denied models, and a
//! rotation kept apart from the Anthropic accounts of the same pool.

use http::{HeaderMap, HeaderName, HeaderValue};
use pg_core::pool::{Observation, Pool, SelectCtx, SelectReason, Selection};
use pg_core::{
    Account, AccountKind, AccountStatus, Distribution, MODEL_DENIED_TTL_SECS, PoolSettings, Provider, QuotaState,
};

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;
const GPT: &str = "gpt-5.5";

fn acct(id: &str, provider: Provider) -> Account {
    Account {
        id: id.to_string(),
        name: id.to_string(),
        email: None,
        account_uuid: format!("{id:0>36}"),
        org_uuid: None,
        org_name: None,
        tier: None,
        pools: vec!["default".to_string()],
        priority: 0,
        enabled: true,
        status: AccountStatus::Ready,
        quota: QuotaState::default(),
        token_expires_at: None,
        created_at: 0,
        last_used_at: None,
        refresh_expires_at: None,
        refresh_expiry_assumed: false,
        refusal: None,
        last_probe: None,
        provider,
        kind: AccountKind::Oauth,
        api: None,
        spend: None,
    }
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    h
}

fn settings(dist: Distribution) -> PoolSettings {
    PoolSettings { switch_threshold: 0.9, distribute_sessions: dist, session_ttl_secs: 3600 }
}

fn select(pool: &mut Pool, provider: Provider, model: &str, now: i64) -> Selection {
    let route = vec!["default".to_string()];
    pool.select(&SelectCtx {
        now,
        route: &route,
        model: Some(model),
        session_id: None,
        exclude: &[],
        provider,
        inference: true,
        key_id: "k",
        allow_paid: true,
        key_paid_remaining: None,
    })
}

fn used(sel: &Selection) -> (&str, SelectReason) {
    match sel {
        Selection::Use { account_id, reason, .. } => (account_id, *reason),
        other => panic!("expected Use, got {other:?}"),
    }
}

/// A subscription's headers: weekly in the unnamed primary, a zeroed secondary, the session
/// window in a named family.
fn subscription_headers(weekly: &str, weekly_reset: i64, five: &str, five_reset: i64, named_weekly: &str) -> HeaderMap {
    headers(&[
        ("x-codex-primary-used-percent", weekly),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-primary-reset-at", &weekly_reset.to_string()),
        ("x-codex-secondary-used-percent", "0"),
        ("x-codex-secondary-window-minutes", "0"),
        ("x-codex-spark-primary-used-percent", five),
        ("x-codex-spark-primary-window-minutes", "300"),
        ("x-codex-spark-primary-reset-at", &five_reset.to_string()),
        ("x-codex-spark-secondary-used-percent", named_weekly),
        ("x-codex-spark-secondary-window-minutes", "10080"),
        ("x-codex-spark-secondary-reset-at", &(NOW + 6 * DAY).to_string()),
        ("x-codex-plan-type", "pro"),
    ])
}

#[test]
fn a_served_response_records_the_codex_windows() {
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("c", Provider::Codex)]);
    let h = subscription_headers("42", NOW + 3 * DAY, "10", NOW + 3600, "5");
    assert_eq!(pool.observe("c", 200, &h, Some(GPT), NOW), Observation::Pass);
    let a = pool.account("c").unwrap();
    assert_eq!(a.quota.seven_day.utilization, Some(0.42));
    assert_eq!(a.quota.five_hour.utilization, Some(0.1));
    assert_eq!(a.quota.five_hour.resets_at, Some(NOW + 3600));
    assert_eq!(a.quota.extra["codex:spark"].utilization, Some(0.05));
    assert_eq!(a.quota.session_window, Some(true));
    assert_eq!(a.tier.as_deref(), Some("pro"));
    assert_eq!(a.quota.updated_at, Some(NOW));

    // A weekly window alone on a served response marks a plan with no 5-hour window.
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("c", Provider::Codex)]);
    let weekly_only = headers(&[("x-codex-primary-used-percent", "1"), ("x-codex-primary-window-minutes", "10080")]);
    pool.observe("c", 200, &weekly_only, Some(GPT), NOW);
    assert_eq!(pool.account("c").unwrap().quota.session_window, Some(false));
}

#[test]
fn a_codex_429_with_a_spent_shared_window_benches_the_account() {
    let mut pool =
        Pool::new(settings(Distribution::Even), vec![acct("c", Provider::Codex), acct("d", Provider::Codex)]);
    let h = subscription_headers("100", NOW + 3 * DAY, "100", NOW + 3600, "5");
    assert_eq!(
        pool.observe("c", 429, &h, Some(GPT), NOW),
        Observation::QuotaExhausted { retry_at: Some(NOW + 3 * DAY) }
    );
    assert!(!pool.is_usable("c", Some(GPT), NOW + 3 * DAY - 1));
    assert!(!pool.is_usable("c", Some("other"), NOW + 1));
    assert!(pool.is_usable("c", Some(GPT), NOW + 3 * DAY));
    assert_eq!(used(&select(&mut pool, Provider::Codex, GPT, NOW + 1)).0, "d");

    // A spent 5-hour window alone benches until its reset.
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("c", Provider::Codex)]);
    let h = subscription_headers("40", NOW + 3 * DAY, "100", NOW + 3600, "5");
    assert_eq!(pool.observe("c", 429, &h, Some(GPT), NOW), Observation::QuotaExhausted { retry_at: Some(NOW + 3600) });
    assert_eq!(
        select(&mut pool, Provider::Codex, GPT, NOW + 1),
        Selection::Exhausted { retry_at: Some(NOW + 3600), claim: Some("five_hour".into()) }
    );

    // A spent window with no reset benches for retry-after.
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("c", Provider::Codex)]);
    let h = headers(&[
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-window-minutes", "10080"),
        ("retry-after", "90"),
    ]);
    assert_eq!(pool.observe("c", 429, &h, Some(GPT), NOW), Observation::QuotaExhausted { retry_at: Some(NOW + 90) });
}

#[test]
fn a_codex_429_with_only_a_named_family_spent_blocks_the_model() {
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("c", Provider::Codex)]);
    let h = subscription_headers("40", NOW + 3 * DAY, "20", NOW + 3600, "100");
    assert_eq!(
        pool.observe("c", 429, &h, Some("gpt-5.3-codex-spark"), NOW),
        Observation::QuotaExhausted { retry_at: Some(NOW + 6 * DAY) }
    );
    let a = pool.account("c").unwrap();
    assert_eq!(a.quota.blocked_until, None, "the account is not benched");
    assert_eq!(a.quota.model_blocked_until.get("gpt-5.3-codex-spark"), Some(&(NOW + 6 * DAY)));
    assert!(!pool.is_usable("c", Some("gpt-5.3-codex-spark"), NOW + 1));
    assert!(pool.is_usable("c", Some(GPT), NOW + 1));
    assert_eq!(
        select(&mut pool, Provider::Codex, "gpt-5.3-codex-spark", NOW + 1),
        Selection::Exhausted { retry_at: Some(NOW + 6 * DAY), claim: None }
    );
    assert_eq!(used(&select(&mut pool, Provider::Codex, GPT, NOW + 1)).0, "c");
}

#[test]
fn a_codex_429_with_nothing_spent_is_a_burst() {
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("c", Provider::Codex)]);
    let h = subscription_headers("40", NOW + 3 * DAY, "20", NOW + 3600, "5");
    assert_eq!(pool.observe("c", 429, &h, Some(GPT), NOW), Observation::RateLimited);
    assert_eq!(pool.observe("c", 429, &HeaderMap::new(), Some(GPT), NOW), Observation::RateLimited);
    assert!(pool.is_usable("c", Some(GPT), NOW));
    // Anthropic headers relayed on a codex account are not read.
    let anthropic = headers(&[
        ("anthropic-ratelimit-unified-7d-status", "rejected"),
        ("anthropic-ratelimit-unified-7d-reset", "1900000000"),
    ]);
    assert_eq!(pool.observe("c", 429, &anthropic, Some(GPT), NOW), Observation::RateLimited);
    assert!(pool.is_usable("c", Some(GPT), NOW));
    assert_eq!(pool.observe("c", 401, &HeaderMap::new(), Some(GPT), NOW), Observation::Unauthorized);
}

#[test]
fn a_denied_model_skips_the_account_for_a_day() {
    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("c", Provider::Codex), acct("d", Provider::Codex)]);
    assert_eq!(used(&select(&mut pool, Provider::Codex, "gpt-5.5-pro", NOW)).0, "c");
    pool.deny_model("c", "gpt-5.5-pro", NOW);
    assert_eq!(pool.account("c").unwrap().quota.model_denied.get("gpt-5.5-pro"), Some(&NOW));
    assert_eq!(used(&select(&mut pool, Provider::Codex, "gpt-5.5-pro", NOW + 1)).0, "d");
    pool.deny_model("d", "gpt-5.5-pro", NOW);
    assert_eq!(select(&mut pool, Provider::Codex, "gpt-5.5-pro", NOW + 2), Selection::NoAccounts);
    assert!(
        matches!(select(&mut pool, Provider::Codex, GPT, NOW + 2), Selection::Use { .. }),
        "other models are still served"
    );
    // 24 hours later the denial no longer counts.
    assert!(matches!(
        select(&mut pool, Provider::Codex, "gpt-5.5-pro", NOW + MODEL_DENIED_TTL_SECS - 1),
        Selection::NoAccounts
    ));
    assert!(matches!(
        select(&mut pool, Provider::Codex, "gpt-5.5-pro", NOW + MODEL_DENIED_TTL_SECS),
        Selection::Use { .. }
    ));
}

#[test]
fn codex_and_anthropic_accounts_of_one_pool_rotate_apart() {
    let mut pool = Pool::new(
        settings(Distribution::Off),
        vec![acct("a", Provider::Anthropic), acct("b", Provider::Anthropic), acct("c", Provider::Codex)],
    );
    assert_eq!(used(&select(&mut pool, Provider::Anthropic, "claude-opus-5-5", NOW)), ("a", SelectReason::Rotated));
    assert_eq!(used(&select(&mut pool, Provider::Codex, GPT, NOW)), ("c", SelectReason::Rotated));
    assert_eq!(used(&select(&mut pool, Provider::Anthropic, "claude-opus-5-5", NOW)), ("a", SelectReason::Current));
    assert_eq!(used(&select(&mut pool, Provider::Codex, GPT, NOW)), ("c", SelectReason::Current));
    // A codex request on a pool with only anthropic accounts finds no account.
    let mut anthropic_only = Pool::new(settings(Distribution::Off), vec![acct("a", Provider::Anthropic)]);
    assert_eq!(select(&mut anthropic_only, Provider::Codex, GPT, NOW), Selection::NoAccounts);
}
