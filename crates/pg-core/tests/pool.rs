use std::collections::BTreeMap;

use http::{HeaderMap, HeaderName, HeaderValue};
use pg_core::api::AccountState;
use pg_core::pool::{Observation, Pool, SelectCtx, SelectReason, Selection};
use pg_core::{Account, AccountKind, AccountStatus, Distribution, PoolSettings, Provider, QuotaState, QuotaWindow};

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn acct(id: &str, pools: &[&str]) -> Account {
    Account {
        id: id.to_string(),
        name: id.to_string(),
        email: None,
        account_uuid: format!("{id:0>36}"),
        org_uuid: None,
        org_name: None,
        tier: None,
        pools: pools.iter().map(|p| p.to_string()).collect(),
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
        provider: Provider::Anthropic,
        kind: AccountKind::Oauth,
        api: None,
        spend: None,
    }
}

fn win(util: f64, reset: Option<i64>, status: Option<&str>) -> QuotaWindow {
    QuotaWindow { utilization: Some(util), resets_at: reset, status: status.map(str::to_string) }
}

fn with_load(mut a: Account, five: f64, seven: f64) -> Account {
    a.quota.five_hour = win(five, Some(NOW + 3600), Some("allowed"));
    a.quota.seven_day = win(seven, Some(NOW + 3 * DAY), Some("allowed"));
    a
}

fn settings(dist: Distribution) -> PoolSettings {
    PoolSettings { switch_threshold: 0.9, distribute_sessions: dist, session_ttl_secs: 3600 }
}

fn route(pools: &[&str]) -> Vec<String> {
    pools.iter().map(|p| p.to_string()).collect()
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    h
}

struct Req<'a> {
    now: i64,
    route: &'a [String],
    model: Option<&'a str>,
    session: Option<&'a str>,
    exclude: &'a [String],
}

impl<'a> Req<'a> {
    fn new(route: &'a [String]) -> Self {
        Req { now: NOW, route, model: Some("claude-opus-5-5"), session: None, exclude: &[] }
    }
    fn session(mut self, s: &'a str) -> Self {
        self.session = Some(s);
        self
    }
    fn run(&self, pool: &mut Pool) -> Selection {
        pool.select(&SelectCtx {
            now: self.now,
            route: self.route,
            model: self.model,
            session_id: self.session,
            exclude: self.exclude,
            provider: Provider::Anthropic,
            inference: true,
            key_id: "k",
            allow_paid: false,
            key_paid_remaining: None,
        })
    }
}

fn used(sel: &Selection) -> (&str, &str, SelectReason) {
    match sel {
        Selection::Use { account_id, pool, reason, .. } => (account_id, pool, *reason),
        other => panic!("expected Use, got {other:?}"),
    }
}

fn ticket(sel: &Selection) -> u64 {
    match sel {
        Selection::Use { ticket, .. } => *ticket,
        other => panic!("expected Use, got {other:?}"),
    }
}

#[test]
fn rotates_when_current_crosses_threshold() {
    let r = route(&["default"]);
    let mut pool = Pool::new(
        settings(Distribution::Off),
        vec![with_load(acct("a", &["default"]), 0.1, 0.2), with_load(acct("b", &["default"]), 0.3, 0.2)],
    );
    // a and b tie on priority and weekly reset: lower load wins.
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("a", "default", SelectReason::Rotated));
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("a", "default", SelectReason::Current));
    assert_eq!(pool.account("a").unwrap().last_used_at, Some(NOW));

    let h = headers(&[("anthropic-ratelimit-unified-5h-utilization", "0.93")]);
    assert_eq!(pool.observe("a", 200, &h, None, NOW), Observation::Pass);
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("b", "default", SelectReason::Rotated));
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("b", "default", SelectReason::Current));
    assert_eq!(pool.account_state("a", NOW), Some((AccountState::NearLimit, None)));
}

#[test]
fn unknown_weekly_reset_first_then_soonest() {
    let mk = |id: &str, reset: Option<i64>| {
        let mut a = acct(id, &["default"]);
        a.quota.seven_day = QuotaWindow { utilization: Some(0.5), resets_at: reset, status: None };
        a
    };
    let r = route(&["default"]);
    // A reset that has passed is as unknown as one never reported; the stale bucket also
    // reads empty, so it is the less loaded of the two in off mode, and first by name in even.
    let accounts = vec![
        mk("late", Some(NOW + 5 * DAY)),
        mk("unknown", None),
        mk("soon", Some(NOW + DAY)),
        mk("stale", Some(NOW - 1)),
    ];
    let mut off = Pool::new(settings(Distribution::Off), accounts.clone());
    assert_eq!(used(&Req::new(&r).run(&mut off)).0, "stale");
    let mut even = Pool::new(settings(Distribution::Even), accounts);
    assert_eq!(used(&Req::new(&r).session("s").run(&mut even)), ("stale", "default", SelectReason::Spread));

    let known = vec![mk("late", Some(NOW + 5 * DAY)), mk("soon", Some(NOW + DAY))];
    let mut off = Pool::new(settings(Distribution::Off), known.clone());
    assert_eq!(used(&Req::new(&r).run(&mut off)).0, "soon");
    let mut even = Pool::new(settings(Distribution::Even), known);
    assert_eq!(used(&Req::new(&r).session("s").run(&mut even)), ("soon", "default", SelectReason::Spread));
}

#[test]
fn priority_beats_reset() {
    let mut a = with_load(acct("a", &["default"]), 0.1, 0.1);
    a.priority = 5;
    let mut b = with_load(acct("b", &["default"]), 0.5, 0.5);
    b.quota.seven_day.resets_at = Some(NOW + 6 * DAY);
    let r = route(&["default"]);
    let mut pool = Pool::new(settings(Distribution::Off), vec![a, b]);
    assert_eq!(used(&Req::new(&r).run(&mut pool)).0, "b");
}

#[test]
fn session_stays_past_the_threshold_and_moves_on_a_bench() {
    let r = route(&["default"]);
    let mut pool = Pool::new(
        settings(Distribution::Even),
        vec![with_load(acct("a", &["default"]), 0.1, 0.1), with_load(acct("b", &["default"]), 0.1, 0.1)],
    );
    assert_eq!(used(&Req::new(&r).session("s1").run(&mut pool)), ("a", "default", SelectReason::Spread));
    assert_eq!(used(&Req::new(&r).session("s2").run(&mut pool)), ("b", "default", SelectReason::Spread));
    for _ in 0..3 {
        assert_eq!(used(&Req::new(&r).session("s1").run(&mut pool)), ("a", "default", SelectReason::SessionAffinity));
    }
    let s1 = pool.sessions(NOW).into_iter().find(|s| s.session_id == "s1").unwrap();
    assert_eq!((s1.requests, s1.first_seen_at, s1.reason), (4, NOW, SelectReason::SessionAffinity));

    let h = headers(&[("anthropic-ratelimit-unified-7d-utilization", "0.95")]);
    pool.observe("a", 200, &h, None, NOW);
    let mut later = Req::new(&r).session("s1");
    later.now = NOW + 10;
    // Past the threshold, a stays usable: the session keeps its prompt cache there.
    assert_eq!(used(&later.run(&mut pool)), ("a", "default", SelectReason::SessionAffinity));
    // A new session no longer lands on a.
    assert_eq!(used(&Req::new(&r).session("s3").run(&mut pool)).0, "b");

    pool.bench("a", NOW + 600);
    later.now = NOW + 20;
    let moved = later.run(&mut pool);
    assert_eq!(used(&moved), ("b", "default", SelectReason::Spread));
    assert!(matches!(&moved, Selection::Use { moved_from: Some(f), .. } if f == "a"), "{moved:?}");
    let s1 = pool.sessions(NOW + 20).into_iter().find(|s| s.session_id == "s1").unwrap();
    assert_eq!((s1.account_id.as_str(), s1.requests, s1.last_seen_at), ("b", 1, NOW + 20));
    assert_eq!(pool.sessions(NOW + 20)[0].session_id, "s1", "most recent first");
}

#[test]
fn session_moves_in_off_mode() {
    let r = route(&["default"]);
    let mut pool = Pool::new(
        settings(Distribution::Off),
        vec![with_load(acct("a", &["default"]), 0.1, 0.1), with_load(acct("b", &["default"]), 0.2, 0.2)],
    );
    assert_eq!(used(&Req::new(&r).session("s1").run(&mut pool)).0, "a");
    assert_eq!(used(&Req::new(&r).session("s1").run(&mut pool)).2, SelectReason::SessionAffinity);
    pool.observe("a", 429, &headers(&[("anthropic-ratelimit-unified-5h-status", "rejected")]), None, NOW);
    assert_eq!(used(&Req::new(&r).session("s1").run(&mut pool)), ("b", "default", SelectReason::Rotated));
}

#[test]
fn even_spreads_new_sessions() {
    let r = route(&["default"]);
    let accounts = ["a", "b", "c"].map(|id| with_load(acct(id, &["default"]), 0.1, 0.1)).to_vec();
    let mut pool = Pool::new(settings(Distribution::Even), accounts);
    let names: Vec<String> = (0..9).map(|i| format!("s{i}")).collect();
    let mut counts = BTreeMap::new();
    for s in &names {
        let sel = Req::new(&r).session(s).run(&mut pool);
        let (id, _, reason) = used(&sel);
        assert_eq!(reason, SelectReason::Spread);
        *counts.entry(id.to_string()).or_insert(0) += 1;
    }
    assert_eq!(counts.values().copied().collect::<Vec<_>>(), vec![3, 3, 3]);
    assert_eq!(pool.active_sessions("a", NOW), 3);
    // Requests without a session id use the current account and record nothing.
    used(&Req::new(&r).run(&mut pool));
    assert_eq!(pool.sessions(NOW).len(), 9);
}

#[test]
fn single_pool_route_never_leaves_its_pool() {
    let mut a = acct("a", &["team"]);
    a.quota.blocked_until = Some(NOW + 600);
    let idle = acct("idle", &["other"]);
    let r = route(&["team"]);
    let mut pool = Pool::new(settings(Distribution::Off), vec![a, idle]);
    assert_eq!(Req::new(&r).run(&mut pool), Selection::Exhausted { retry_at: Some(NOW + 600), claim: None });
    assert_eq!(
        Req::new(&r).session("s").run(&mut pool),
        Selection::Exhausted { retry_at: Some(NOW + 600), claim: None }
    );
}

#[test]
fn two_pool_route_falls_to_second_only_without_room() {
    let r = route(&["first", "second"]);
    let mut pool = Pool::new(
        settings(Distribution::Off),
        vec![with_load(acct("a", &["first"]), 0.5, 0.5), with_load(acct("b", &["second"]), 0.0, 0.0)],
    );
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("a", "first", SelectReason::Rotated));
    pool.observe("a", 200, &headers(&[("anthropic-ratelimit-unified-5h-utilization", "0.92")]), None, NOW);
    // a is still usable but past the threshold: the second pool has room, so it serves.
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("b", "second", SelectReason::Rotated));
    pool.observe("a", 200, &headers(&[("anthropic-ratelimit-unified-5h-utilization", "0.10")]), None, NOW);
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("a", "first", SelectReason::Current));
}

#[test]
fn account_in_two_pools() {
    let r = route(&["x", "y"]);
    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["y", "x"])]);
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("a", "x", SelectReason::Rotated));
}

#[test]
fn last_resort_takes_least_loaded_usable() {
    let r = route(&["p1", "p2"]);
    let mut rejected = with_load(acct("rejected", &["p1"]), 0.2, 0.2);
    rejected.quota.five_hour.status = Some("rejected".into());
    let mut pool = Pool::new(
        settings(Distribution::Even),
        vec![
            with_load(acct("a", &["p1"]), 0.97, 0.5),
            with_load(acct("b", &["p1"]), 0.93, 0.95),
            rejected,
            with_load(acct("c", &["p2"]), 0.91, 0.0),
        ],
    );
    // Every account is past 0.9: the first pool with a usable account serves, least loaded first.
    assert_eq!(used(&Req::new(&r).session("s").run(&mut pool)), ("b", "p1", SelectReason::LastResort));
    assert_eq!(pool.sessions(NOW)[0].reason, SelectReason::LastResort);
}

#[test]
fn last_resort_keeps_a_session_on_its_account() {
    let r = route(&["default"]);
    for dist in [Distribution::Even, Distribution::Off] {
        let mut pool = Pool::new(
            settings(dist),
            vec![
                with_load(acct("a", &["default"]), 0.95, 0.5),
                with_load(acct("b", &["default"]), 0.96, 0.5),
                with_load(acct("c", &["default"]), 0.97, 0.5),
            ],
        );
        assert_eq!(used(&Req::new(&r).session("s").run(&mut pool)), ("a", "default", SelectReason::LastResort));
        // a's answer pushes it past b: the session still stays on a.
        let h = headers(&[("anthropic-ratelimit-unified-5h-utilization", "0.99")]);
        pool.observe("a", 200, &h, None, NOW);
        assert_eq!(
            used(&Req::new(&r).session("s").run(&mut pool)),
            ("a", "default", SelectReason::SessionAffinity),
            "{dist:?}"
        );
        // A new session takes the least loaded account.
        assert_eq!(used(&Req::new(&r).session("t").run(&mut pool)).0, "b");
        // Once a is benched, s moves.
        pool.bench("a", NOW + 60);
        assert_eq!(used(&Req::new(&r).session("s").run(&mut pool)).0, "b");
    }
}

#[test]
fn bench_keeps_the_account_signed_in_until_it_ends() {
    let r = route(&["default"]);
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("a", &["default"]), acct("b", &["default"])]);
    let first = used(&Req::new(&r).session("s").run(&mut pool)).0.to_owned();
    pool.bench(&first, NOW + 300);
    assert_eq!(pool.active_sessions(&first, NOW), 0);
    assert!(!pool.is_usable(&first, None, NOW));
    assert!(pool.is_usable(&first, None, NOW + 300));
    assert_eq!(pool.account(&first).unwrap().status, AccountStatus::Ready);
    // A shorter bench does not cut a longer one.
    pool.bench(&first, NOW + 10);
    assert_eq!(pool.account(&first).unwrap().quota.blocked_until, Some(NOW + 300));
    assert_ne!(used(&Req::new(&r).session("s").run(&mut pool)).0, first);
}

#[test]
fn forget_sessions_clears_affinity() {
    let r = route(&["default"]);
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("a", &["default"])]);
    used(&Req::new(&r).session("s").run(&mut pool));
    assert_eq!(pool.active_sessions("a", NOW), 1);
    pool.forget_sessions("a");
    assert_eq!(pool.active_sessions("a", NOW), 0);
}

#[test]
fn observe_403_is_a_refusal() {
    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["default"])]);
    assert_eq!(pool.observe("a", 403, &HeaderMap::new(), None, NOW), Observation::Refused);
}

#[test]
fn a_huge_retry_after_neither_overflows_nor_skips_the_bench() {
    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["default"])]);
    let h = headers(&[("anthropic-ratelimit-unified-5h-status", "rejected"), ("retry-after", "9223372036854775807")]);
    let until = NOW + 7 * DAY;
    assert_eq!(pool.observe("a", 429, &h, None, NOW), Observation::QuotaExhausted { retry_at: Some(until) });
    assert_eq!(pool.account("a").unwrap().quota.blocked_until, Some(until));
    assert!(!pool.is_usable("a", None, NOW + DAY));
}

#[test]
fn exhausted_reports_earliest_return() {
    let r = route(&["default"]);
    let mut blocked = acct("blocked", &["default"]);
    blocked.quota.blocked_until = Some(NOW + 900);
    // Two causes: it returns when the later one ends.
    let mut both = acct("both", &["default"]);
    both.quota.five_hour = win(1.0, Some(NOW + 100), Some("rejected"));
    both.quota.seven_day = win(1.0, Some(NOW + 2000), Some("rejected"));
    let mut unknown = acct("unknown", &["default"]);
    unknown.quota.five_hour = QuotaWindow { utilization: None, resets_at: None, status: Some("rejected".into()) };
    let mut off = acct("off", &["default"]);
    off.enabled = false;
    let mut pool = Pool::new(settings(Distribution::Off), vec![blocked, both, unknown.clone(), off]);
    assert_eq!(Req::new(&r).run(&mut pool), Selection::Exhausted { retry_at: Some(NOW + 900), claim: None });

    let mut only_unknown = Pool::new(settings(Distribution::Off), vec![unknown]);
    assert_eq!(Req::new(&r).run(&mut only_unknown), Selection::Exhausted { retry_at: None, claim: None });
}

#[test]
fn no_accounts() {
    let mut off = acct("off", &["default"]);
    off.enabled = false;
    let mut relog = acct("relog", &["default"]);
    relog.status = AccountStatus::NeedsLogin;
    let elsewhere = acct("elsewhere", &["other"]);
    let mut pool = Pool::new(settings(Distribution::Off), vec![off, relog, elsewhere]);
    assert_eq!(Req::new(&route(&["default"])).run(&mut pool), Selection::NoAccounts);
    assert_eq!(Req::new(&route(&["missing"])).run(&mut pool), Selection::NoAccounts);
    assert_eq!(Req::new(&route(&[])).run(&mut pool), Selection::NoAccounts);
}

#[test]
fn exclude_skips_tried_accounts() {
    let r = route(&["default"]);
    let mut pool = Pool::new(
        settings(Distribution::Off),
        vec![with_load(acct("a", &["default"]), 0.0, 0.0), with_load(acct("b", &["default"]), 0.5, 0.5)],
    );
    let tried = vec!["a".to_string()];
    let mut req = Req::new(&r);
    req.exclude = &tried;
    assert_eq!(used(&req.run(&mut pool)).0, "b");
    let all = vec!["a".to_string(), "b".to_string()];
    req.exclude = &all;
    // Excluded accounts are still signed in: Exhausted, not NoAccounts.
    assert_eq!(req.run(&mut pool), Selection::Exhausted { retry_at: None, claim: None });
}

#[test]
fn stale_buckets_count_as_empty() {
    let r = route(&["default"]);
    let mut a = acct("a", &["default"]);
    a.quota.five_hour = win(1.0, Some(NOW - 1), Some("rejected"));
    a.quota.seven_day = win(0.99, Some(NOW), Some("rejected"));
    a.quota.extra.insert("7d_oi".into(), win(1.0, Some(NOW - 10), Some("rejected")));
    let mut b = acct("b", &["default"]);
    b.quota.five_hour = win(0.5, None, Some("allowed"));
    let mut pool = Pool::new(settings(Distribution::Off), vec![a, b]);
    assert!(pool.is_usable("a", Some("claude-fable-1"), NOW));
    assert_eq!(used(&Req::new(&r).run(&mut pool)), ("a", "default", SelectReason::Rotated));
    let view = &pool.pool_views(NOW)[0];
    assert_eq!(view.utilization_5h, Some(0.25));
}

#[test]
fn fable_block_leaves_other_models() {
    let r = route(&["default"]);
    let mut a = acct("a", &["default"]);
    a.quota.model_blocked_until.insert("fable".into(), NOW + 500);
    let mut b = acct("b", &["default"]);
    b.priority = 1;
    b.quota.extra.insert("7d_oi".into(), win(1.0, Some(NOW + 800), Some("allowed")));
    let mut pool = Pool::new(settings(Distribution::Off), vec![a, b]);

    let mut fable = Req::new(&r);
    fable.model = Some("claude-fable-1");
    // a has a fable block, b a spent 7d_oi bucket: no account serves fable.
    assert_eq!(fable.run(&mut pool), Selection::Exhausted { retry_at: Some(NOW + 500), claim: None });
    assert_eq!(used(&Req::new(&r).run(&mut pool)).0, "a");
    assert!(pool.is_usable("a", Some("claude-opus-5-5"), NOW));
    assert!(pool.is_usable("a", None, NOW));
    assert!(!pool.is_usable("a", Some("claude-fable-1"), NOW));
    assert!(pool.is_usable("b", Some("claude-sonnet-4-5"), NOW));
    assert!(!pool.is_usable("b", Some("claude-fable-1"), NOW));
    fable.now = NOW + 501;
    assert_eq!(used(&fable.run(&mut pool)).0, "a");
}

#[test]
fn observe_quota_429_account_wide() {
    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["default"])]);
    let h = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
        ("anthropic-ratelimit-unified-5h-reset", &(NOW + 1000).to_string()),
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
        ("anthropic-ratelimit-unified-7d-utilization", "0.4"),
        ("anthropic-ratelimit-unified-7d-reset", &(NOW + 5 * DAY).to_string()),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ("retry-after", "30"),
    ]);
    assert_eq!(pool.observe("a", 429, &h, None, NOW), Observation::QuotaExhausted { retry_at: Some(NOW + 1000) });
    let a = pool.account("a").unwrap();
    assert_eq!(a.quota.blocked_until, Some(NOW + 1000));
    assert_eq!(a.quota.five_hour, win(1.0, Some(NOW + 1000), Some("rejected")));
    assert_eq!(a.quota.updated_at, Some(NOW));
    assert!(!pool.is_usable("a", None, NOW));
    assert!(pool.is_usable("a", None, NOW + 1000));
    assert_eq!(pool.account_state("a", NOW), Some((AccountState::Exhausted, Some(NOW + 1000))));
}

#[test]
fn observe_quota_429_fallbacks() {
    let cases: &[(&[(&str, &str)], i64)] = &[
        (&[("anthropic-ratelimit-unified-7d-status", "rejected"), ("retry-after", "120")], NOW + 120),
        (&[("anthropic-ratelimit-unified-7d-status", "rejected")], NOW + 300),
        (
            &[("anthropic-ratelimit-unified-7d-status", "rejected"), ("anthropic-ratelimit-unified-7d-reset", "5")],
            NOW + 300,
        ),
    ];
    for (pairs, until) in cases {
        let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["default"])]);
        assert_eq!(
            pool.observe("a", 429, &headers(pairs), None, NOW),
            Observation::QuotaExhausted { retry_at: Some(*until) },
            "{pairs:?}"
        );
        assert_eq!(pool.account("a").unwrap().quota.blocked_until, Some(*until));
        assert!(!pool.is_usable("a", None, until - 1));
        assert!(pool.is_usable("a", None, *until), "{pairs:?}: serves again once the bench ends");
    }
}

#[test]
fn observe_quota_429_model_scoped() {
    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["default"])]);
    let h = headers(&[
        ("anthropic-ratelimit-unified-5h-status", "allowed"),
        ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
        ("anthropic-ratelimit-unified-7d_oi-utilization", "1.0"),
        ("anthropic-ratelimit-unified-7d_oi-reset", &(NOW + 4 * DAY).to_string()),
    ]);
    assert_eq!(pool.observe("a", 429, &h, None, NOW), Observation::QuotaExhausted { retry_at: Some(NOW + 4 * DAY) });
    let a = pool.account("a").unwrap();
    assert_eq!(a.quota.blocked_until, None);
    assert_eq!(a.quota.model_blocked_until.get("fable"), Some(&(NOW + 4 * DAY)));
    assert!(pool.is_usable("a", Some("claude-opus-5-5"), NOW));
    assert!(!pool.is_usable("a", Some("claude-fable-1"), NOW));

    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["default"])]);
    let h = headers(&[("anthropic-ratelimit-unified-7d_oi-status", "rejected"), ("retry-after", "60")]);
    assert_eq!(pool.observe("a", 429, &h, None, NOW), Observation::QuotaExhausted { retry_at: Some(NOW + 60) });
    assert!(pool.is_usable("a", Some("claude-fable-1"), NOW + 60));
}

#[test]
fn observe_burst_401_and_ok() {
    let mut pool = Pool::new(settings(Distribution::Off), vec![acct("a", &["default"])]);
    let burst = headers(&[("anthropic-ratelimit-unified-status", "allowed"), ("retry-after", "5")]);
    assert_eq!(pool.observe("a", 429, &burst, None, NOW), Observation::RateLimited);
    assert!(pool.is_usable("a", None, NOW));
    assert_eq!(pool.account("a").unwrap().quota.blocked_until, None);

    assert_eq!(pool.observe("a", 401, &HeaderMap::new(), None, NOW), Observation::Unauthorized);
    assert_eq!(
        pool.observe("missing", 429, &headers(&[("anthropic-ratelimit-unified-5h-status", "rejected")]), None, NOW),
        Observation::Pass
    );

    let ok = headers(&[
        ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
        ("anthropic-ratelimit-unified-5h-reset", &(NOW + 100).to_string()),
        ("anthropic-ratelimit-unified-5h-status", "allowed"),
        ("anthropic-ratelimit-unified-7d_oi-utilization", "0.3"),
    ]);
    assert_eq!(pool.observe("a", 200, &ok, None, NOW + 1), Observation::Pass);
    let q = &pool.account("a").unwrap().quota;
    assert_eq!(q.five_hour, win(0.42, Some(NOW + 100), Some("allowed")));
    assert_eq!(q.seven_day, QuotaWindow::default());
    assert_eq!(q.extra["7d_oi"].utilization, Some(0.3));
    assert_eq!(q.updated_at, Some(NOW + 1));

    // A later response stating only utilization keeps the stored reset and status.
    pool.observe("a", 200, &headers(&[("anthropic-ratelimit-unified-5h-utilization", "0.5")]), None, NOW + 2);
    assert_eq!(pool.account("a").unwrap().quota.five_hour, win(0.5, Some(NOW + 100), Some("allowed")));
    // A new period drops the previous period's status.
    let mut a = pool.account("a").unwrap().clone();
    a.quota.five_hour.status = Some("rejected".into());
    pool.upsert_account(a);
    pool.observe(
        "a",
        200,
        &headers(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0.0"),
            ("anthropic-ratelimit-unified-5h-reset", &(NOW + 18_000).to_string()),
        ]),
        None,
        NOW + 200,
    );
    assert_eq!(pool.account("a").unwrap().quota.five_hour, win(0.0, Some(NOW + 18_000), None));
}

#[test]
fn sessions_expire() {
    let r = route(&["default"]);
    let mut pool = Pool::new(
        settings(Distribution::Even),
        vec![with_load(acct("a", &["default"]), 0.1, 0.1), with_load(acct("b", &["default"]), 0.1, 0.1)],
    );
    let first = Req::new(&r).session("old").run(&mut pool);
    assert_eq!(used(&first).0, "a");
    // A session with a request in flight is kept whatever its age.
    assert_eq!(pool.sessions(NOW + 3601).len(), 1);
    pool.request_ended(ticket(&first), NOW, true);
    assert_eq!(pool.sessions(NOW + 3600).len(), 1);
    assert!(pool.sessions(NOW + 3601).is_empty());
    let mut later = Req::new(&r).session("new");
    later.now = NOW + 3601;
    // The expired session no longer weighs on a: the new session lands there.
    assert_eq!(used(&later.run(&mut pool)), ("a", "default", SelectReason::Spread));
    let mut again = Req::new(&r).session("old");
    again.now = NOW + 3602;
    let (_, _, reason) = used(&again.run(&mut pool));
    assert_eq!(reason, SelectReason::Spread);
    let s = pool.sessions(NOW + 3602).into_iter().find(|s| s.session_id == "old").unwrap();
    assert_eq!((s.first_seen_at, s.requests), (NOW + 3602, 1));
}

#[test]
fn upsert_remove_and_relogin() {
    let r = route(&["default"]);
    let mut pool = Pool::new(settings(Distribution::Even), vec![acct("a", &["default"]), acct("b", &["default"])]);
    assert_eq!(used(&Req::new(&r).session("s1").run(&mut pool)).0, "a");
    assert_eq!(used(&Req::new(&r).session("s2").run(&mut pool)).0, "b");

    let mut renamed = acct("a", &["default"]);
    renamed.name = "zz".into();
    pool.upsert_account(renamed);
    assert_eq!(pool.accounts().len(), 2);
    assert_eq!(pool.account("a").unwrap().name, "zz");
    assert_eq!(used(&Req::new(&r).session("s1").run(&mut pool)), ("a", "default", SelectReason::SessionAffinity));

    pool.upsert_account(acct("c", &["default"]));
    assert_eq!(pool.accounts().len(), 3);

    pool.mark_needs_login("a");
    assert_eq!(pool.account("a").unwrap().status, AccountStatus::NeedsLogin);
    assert!(!pool.is_usable("a", None, NOW));
    assert!(pool.sessions(NOW).iter().all(|s| s.account_id != "a"));
    assert_eq!(pool.account_state("a", NOW), Some((AccountState::NeedsLogin, None)));

    pool.remove_account("b");
    assert!(pool.account("b").is_none());
    assert!(pool.sessions(NOW).is_empty());
    assert_eq!(used(&Req::new(&r).session("s2").run(&mut pool)).0, "c");
}

#[test]
fn pool_views() {
    let mut blocked = with_load(acct("blocked", &["team"]), 0.9, 0.9);
    blocked.quota.blocked_until = Some(NOW + 10);
    let mut unknown = acct("unknown", &["team", "default"]);
    unknown.quota.seven_day = win(0.6, Some(NOW + DAY), None);
    let accounts = vec![with_load(acct("a", &["team"]), 0.2, 0.4), blocked, unknown, acct("solo", &["zeta"])];
    let pool = Pool::new(settings(Distribution::Off), accounts);
    let views = pool.pool_views(NOW);
    let names: Vec<&str> = views.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, ["default", "team", "zeta"]);
    let team = &views[1];
    assert_eq!(team.account_ids, ["a", "blocked", "unknown"]);
    assert!(team.key_ids.is_empty());
    assert_eq!(team.usable_accounts, 2);
    assert_eq!(team.utilization_5h, Some(0.2));
    assert!((team.utilization_7d.unwrap() - 0.5).abs() < 1e-9);
    assert_eq!(views[2].utilization_5h, None);
    assert_eq!(views[2].usable_accounts, 1);
}
