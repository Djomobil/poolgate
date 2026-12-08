//! Placement modes, per-bucket session affinity, quota buckets and statuses.

use std::collections::BTreeMap;

use http::{HeaderMap, HeaderName, HeaderValue};
use pg_core::api::AccountState;
use pg_core::pool::{MAX_SESSIONS, Observation, Pool, SelectCtx, SelectReason, Selection};
use pg_core::quota::UsageReport;
use pg_core::{
    Account, AccountKind, AccountRefusal, AccountStatus, Distribution, PoolSettings, Provider, QuotaState, QuotaWindow,
    WeeklyBucket,
};

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;
const OPUS: &str = "claude-opus-5-5";
const FABLE: &str = "claude-fable-1";

fn acct(id: &str) -> Account {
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
        provider: Provider::Anthropic,
        kind: AccountKind::Oauth,
        api: None,
        spend: None,
    }
}

fn win(util: Option<f64>, reset: Option<i64>) -> QuotaWindow {
    QuotaWindow { utilization: util, resets_at: reset, status: None }
}

/// An account with a known weekly reading.
fn weekly(id: &str, util: f64, reset: i64) -> Account {
    let mut a = acct(id);
    a.quota.seven_day = win(Some(util), Some(reset));
    a
}

fn tier(mut a: Account, t: &str) -> Account {
    a.tier = Some(t.to_string());
    a
}

fn settings(dist: Distribution, threshold: f64) -> PoolSettings {
    PoolSettings { switch_threshold: threshold, distribute_sessions: dist, session_ttl_secs: 3600 }
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    h
}

fn route() -> Vec<String> {
    vec!["default".to_string()]
}

/// Runs one selection.
fn pick(pool: &mut Pool, now: i64, model: &str, session: Option<&str>, exclude: &[String]) -> Selection {
    let r = route();
    pool.select(&SelectCtx {
        now,
        route: &r,
        model: Some(model),
        session_id: session,
        exclude,
        provider: Provider::Anthropic,
        inference: true,
        key_id: "k",
        allow_paid: false,
        key_paid_remaining: None,
    })
}

fn id(sel: &Selection) -> String {
    match sel {
        Selection::Use { account_id, .. } => account_id.clone(),
        other => panic!("expected Use, got {other:?}"),
    }
}

fn reason(sel: &Selection) -> SelectReason {
    match sel {
        Selection::Use { reason, .. } => *reason,
        other => panic!("expected Use, got {other:?}"),
    }
}

fn moved_from(sel: &Selection) -> Option<String> {
    match sel {
        Selection::Use { moved_from, .. } => moved_from.clone(),
        other => panic!("expected Use, got {other:?}"),
    }
}

fn ticket(sel: &Selection) -> u64 {
    match sel {
        Selection::Use { ticket, .. } => *ticket,
        other => panic!("expected Use, got {other:?}"),
    }
}

/// Serves one request of a session and ends it at once.
fn serve(pool: &mut Pool, now: i64, model: &str, session: &str) -> Selection {
    let sel = pick(pool, now, model, Some(session), &[]);
    pool.request_ended(ticket(&sel), now, true);
    sel
}

/// Serves one opus request of a session and says where it went.
fn place(pool: &mut Pool, now: i64, session: &str) -> String {
    id(&serve(pool, now, OPUS, session))
}

#[test]
fn adaptive_two_max_20x_without_a_five_hour_window() {
    let now = 1_796_417_726;
    let max = |id: &str, util: &str, reset: &str| {
        let mut a = tier(acct(id), "default_claude_max_20x");
        a.quota.five_hour = win(Some(0.3), None);
        let mut pool = Pool::new(PoolSettings::default(), vec![a.clone()]);
        // The headers a Max 20x answer carries: no 5-hour window, a rejected overage bucket.
        let h = headers(&[
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", util),
            ("anthropic-ratelimit-unified-7d-reset", reset),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-overage-status", "rejected"),
        ]);
        assert_eq!(pool.observe(id, 200, &h, None, now), Observation::Pass);
        pool.account(id).unwrap().clone()
    };
    let a = max("A", "0.16", "1796742000");
    let b = max("B", "0.29", "1796590800");
    assert_eq!(a.quota.session_window, Some(false));
    assert_eq!(a.quota.five_hour, QuotaWindow::default(), "a 5-hour reading with no reset is dropped");

    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![a, b]);
    let first = pick(&mut pool, now, OPUS, Some("s1"), &[]);
    assert_eq!((id(&first), reason(&first)), ("B".to_string(), SelectReason::Adaptive));
    // A's pressure is about 64 % of B's: not level with it, so B takes the second session
    // too, although it already carries one.
    let second = pick(&mut pool, now + 5, OPUS, Some("s2"), &[]);
    assert_eq!((id(&second), reason(&second)), ("B".to_string(), SelectReason::Adaptive));
}

#[test]
fn off_keeps_the_current_account_then_rotates_by_reset_load_name_and_id() {
    let mut x = weekly("x", 0.2, NOW + 2 * DAY);
    x.name = "same".into();
    let mut y = weekly("y", 0.2, NOW + 2 * DAY);
    y.name = "same".into();
    let unknown = {
        let mut a = acct("unknown");
        a.quota.seven_day = win(Some(0.5), None);
        a
    };
    let soon = weekly("soon", 0.6, NOW + DAY);
    let mut pool = Pool::new(settings(Distribution::Off, 0.9), vec![x, y, soon, unknown]);
    // An unknown reset sorts first.
    let s = pick(&mut pool, NOW, OPUS, Some("s1"), &[]);
    assert_eq!((id(&s), reason(&s)), ("unknown".to_string(), SelectReason::Rotated));
    assert_eq!(reason(&pick(&mut pool, NOW, OPUS, Some("s2"), &[])), SelectReason::Current);
    pool.bench("unknown", NOW + DAY);
    assert_eq!(id(&pick(&mut pool, NOW, OPUS, Some("s3"), &[])), "soon");
    pool.bench("soon", NOW + DAY);
    // Same reset, same load, same name: the id decides.
    assert_eq!(id(&pick(&mut pool, NOW, OPUS, Some("s4"), &[])), "x");

    // Same reset: the lower load wins.
    let mut pool = Pool::new(
        settings(Distribution::Off, 0.9),
        vec![weekly("a", 0.5, NOW + DAY), weekly("b", 0.3, NOW + DAY), weekly("c", 0.3, NOW + DAY)],
    );
    assert_eq!(id(&pick(&mut pool, NOW, OPUS, None, &[])), "b");
}

#[test]
fn even_orders_by_sessions_in_flight_reset_name_and_id() {
    let mut pool = Pool::new(
        settings(Distribution::Even, 0.9),
        vec![weekly("c", 0.1, NOW + DAY), weekly("b", 0.1, NOW + 2 * DAY), weekly("a", 0.1, NOW + 2 * DAY)],
    );
    // No session anywhere: the soonest reset.
    assert_eq!(place(&mut pool, NOW, "s1"), "c");
    // c has a session; a and b tie on reset: the name.
    assert_eq!(place(&mut pool, NOW, "s2"), "a");
    // A request in flight on b weighs only after active sessions.
    let running = pick(&mut pool, NOW, OPUS, None, &[]);
    assert_eq!(id(&running), "a", "requests without a session id go in turn");
    let running2 = pick(&mut pool, NOW, OPUS, None, &[]);
    assert_eq!(id(&running2), "b");
    assert_eq!(pool.in_flight("b"), 1);
    // b has no session but one in flight; a and c one session each: b.
    assert_eq!(place(&mut pool, NOW, "s3"), "b");
    // Each has one session; a has one in flight, b one, c none: c.
    assert_eq!(place(&mut pool, NOW, "s4"), "c");
    pool.request_ended(ticket(&running), NOW, true);
    pool.request_ended(ticket(&running2), NOW, true);
    // a: 1 session, b: 1, c: 2. a and b tie on everything but the name.
    assert_eq!(place(&mut pool, NOW, "s5"), "a");
}

#[test]
fn round_robin_takes_turns_as_accounts_enter_and_leave() {
    let mut pool = Pool::new(settings(Distribution::RoundRobin, 0.9), vec![acct("b"), acct("a"), acct("c")]);
    let mut got = Vec::new();
    for s in ["s1", "s2", "s3", "s4"] {
        let sel = pick(&mut pool, NOW, OPUS, Some(s), &[]);
        assert_eq!(reason(&sel), SelectReason::RoundRobin);
        got.push(id(&sel));
    }
    assert_eq!(got, ["a", "b", "c", "a"]);
    pool.upsert_account(acct("bb"));
    assert_eq!(place(&mut pool, NOW, "s5"), "b");
    assert_eq!(place(&mut pool, NOW, "s6"), "bb");
    // The account the cursor stands on leaves: the turn goes on after its place.
    pool.remove_account("bb");
    assert_eq!(place(&mut pool, NOW, "s7"), "c");
    let mut off = acct("a");
    off.enabled = false;
    pool.upsert_account(off);
    assert_eq!(place(&mut pool, NOW, "s8"), "b");
    assert_eq!(place(&mut pool, NOW, "s9"), "c");
    assert_eq!(place(&mut pool, NOW, "s10"), "b");
    // A lower priority value takes every new session while it has room.
    let mut first = acct("z");
    first.priority = -1;
    pool.upsert_account(first);
    assert_eq!(place(&mut pool, NOW, "s11"), "z");
    assert_eq!(place(&mut pool, NOW, "s12"), "z");
}

#[test]
fn requests_without_a_session_id_in_each_mode() {
    for dist in Distribution::ALL {
        let mut low = acct("low");
        low.priority = 5;
        let mut pool = Pool::new(settings(dist, 0.9), vec![acct("b"), acct("a"), low]);
        let got: Vec<String> = (0..4).map(|_| id(&pick(&mut pool, NOW, OPUS, None, &[]))).collect();
        match dist {
            Distribution::Off => assert_eq!(got, ["a", "a", "a", "a"], "off keeps the current account"),
            _ => assert_eq!(got, ["a", "b", "a", "b"], "{dist:?} takes turns"),
        }
        let first = pick(&mut pool, NOW, OPUS, None, &[]);
        let want = if dist == Distribution::Off { SelectReason::Current } else { SelectReason::RoundRobin };
        assert_eq!(reason(&first), want);
        assert_eq!(moved_from(&first), None);
        assert!(pool.sessions(NOW).is_empty(), "nothing is remembered without a session id");
        // An empty or overlong session id is no session id.
        let long = "x".repeat(300);
        pick(&mut pool, NOW, OPUS, Some(""), &[]);
        pick(&mut pool, NOW, OPUS, Some(&long), &[]);
        assert!(pool.sessions(NOW).is_empty());
    }
}

#[test]
fn adaptive_ties_go_to_the_soonest_reset_then_the_name() {
    // Same pressure: same capacity, headroom and seconds to the reset (clamped to 7 days).
    let mut pool = Pool::new(
        settings(Distribution::Adaptive, 0.9),
        vec![weekly("b", 0.5, NOW + 8 * DAY), weekly("a", 0.5, NOW + 9 * DAY), weekly("c", 0.5, NOW + 10 * DAY)],
    );
    assert_eq!(place(&mut pool, NOW, "s1"), "b", "soonest reset");
    let mut pool = Pool::new(
        settings(Distribution::Adaptive, 0.9),
        vec![weekly("b", 0.5, NOW + 2 * DAY), weekly("a", 0.5, NOW + 2 * DAY)],
    );
    assert_eq!(place(&mut pool, NOW, "s1"), "a", "then the name");
}

#[test]
fn adaptive_learns_an_unknown_weekly_reset_first() {
    let mut pool = Pool::new(
        settings(Distribution::Adaptive, 0.9),
        vec![tier(weekly("known", 0.1, NOW + DAY), "max_20x"), acct("new2"), acct("new1")],
    );
    let s1 = pick(&mut pool, NOW, OPUS, Some("s1"), &[]);
    assert_eq!((id(&s1), reason(&s1)), ("new1".to_string(), SelectReason::Discover));
    let s2 = pick(&mut pool, NOW, OPUS, Some("s2"), &[]);
    assert_eq!((id(&s2), reason(&s2)), ("new2".to_string(), SelectReason::Discover));
    // Both unknown accounts carry a session now: the pressure decides.
    let s3 = pick(&mut pool, NOW, OPUS, Some("s3"), &[]);
    assert_eq!((id(&s3), reason(&s3)), ("known".to_string(), SelectReason::Adaptive));
}

#[test]
fn adaptive_weighs_plan_capacity() {
    // max_5x has less headroom (0.2 against 0.3) but five times the capacity: its pressure
    // is 1.0 against 0.3 in the same unit, so the Pro account is never level with it.
    let pro = tier(weekly("pro", 0.6, NOW + 3 * DAY), "default_claude_pro");
    let max = tier(weekly("max", 0.7, NOW + 3 * DAY), "default_claude_max_5x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.9), vec![pro, max]);
    let got: Vec<String> = (0..4).map(|i| place(&mut pool, NOW, &format!("s{i}"))).collect();
    assert_eq!(got, ["max", "max", "max", "max"]);

    // Same headroom and reset: the largest plan takes every session.
    let pro = tier(weekly("pro", 0.1, NOW + 3 * DAY), "pro");
    let max20 = tier(weekly("max20", 0.1, NOW + 3 * DAY), "max_20x");
    let max5 = tier(weekly("max5", 0.1, NOW + 3 * DAY), "max_5x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.9), vec![pro, max5, max20]);
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for i in 0..30 {
        *counts.entry(place(&mut pool, NOW, &format!("s{i}"))).or_insert(0) += 1;
    }
    assert_eq!(counts, BTreeMap::from([("max20".to_string(), 30)]));

    // Capacity is a weight, not a rank: a Pro account whose week ends within the hour has
    // more to lose per second than a Max 20x one resetting in 7 days.
    let pro = tier(weekly("pro", 0.1, NOW + 3600), "default_claude_pro");
    let max20 = tier(weekly("max20", 0.1, NOW + 7 * DAY), "default_claude_max_20x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.9), vec![pro, max20]);
    assert_eq!(place(&mut pool, NOW, "s"), "pro");
}

/// Two accounts of the same plan level within `ADAPTIVE_LEVEL_SHARE`: the one with fewer
/// recent sessions takes the next one, then requests in flight decide.
#[test]
fn adaptive_spreads_sessions_over_level_accounts() {
    // b's pressure is 90 % of a's.
    let a = tier(weekly("a", 0.5, NOW + 3 * DAY), "default_claude_max_20x");
    let b = tier(weekly("b", 0.545, NOW + 3 * DAY), "default_claude_max_20x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![a, b]);
    assert_eq!(place(&mut pool, NOW, "s1"), "a", "the higher pressure first");
    assert_eq!(place(&mut pool, NOW + 1, "s2"), "b", "a has a recent session, b none");
    assert_eq!(place(&mut pool, NOW + 2, "s3"), "a", "one each: the higher pressure");
    // At +301 s1 and s2 are 300 s old or more and no longer count; s3 still does.
    assert_eq!(place(&mut pool, NOW + 301, "s4"), "b");
    // A request in flight counts its session as recent, however old its last one.
    let running = pick(&mut pool, NOW + 1000, OPUS, Some("s5"), &[]);
    assert_eq!(id(&running), "a", "nothing recent anywhere: the higher pressure");
    assert_eq!(place(&mut pool, NOW + 1700, "s6"), "b", "s5 still runs on a");
    pool.request_ended(ticket(&running), NOW + 1700, true);
    assert_eq!(place(&mut pool, NOW + 2001, "s7"), "a", "nothing recent anywhere");
}

fn max20(id: &str, util: f64, reset_in: i64) -> Account {
    let mut a = tier(weekly(id, util, NOW + reset_in), "default_claude_max_20x");
    a.quota.session_window = Some(false);
    a
}

fn seed(session: &str, account: &str, at: i64) -> pg_core::pool::SessionSeed {
    pg_core::pool::SessionSeed {
        session_id: session.into(),
        model: Some(OPUS.into()),
        account_id: account.into(),
        pool: Some("default".into()),
        at,
    }
}

/// Three Max 20x accounts, none with a 5-hour window: `soon` at 60 % resetting in 18 hours,
/// `late` at 4 % in 6.5 days, `later` at 1 % in 6 days. The 38 % left on `soon` is lost at its
/// reset; the others can wait. `soon` carries five sessions, four of them one-request
/// sessions from 50 minutes ago, and a long session sits on `late`.
#[test]
fn adaptive_uses_the_quota_lost_soonest_and_moves_a_long_session_to_it() {
    let soon = max20("soon", 0.60, 18 * 3600);
    let late = max20("late", 0.04, 6 * DAY + DAY / 2);
    let later = max20("later", 0.01, 6 * DAY);
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![late, later, soon]);
    let mut seeds: Vec<_> = (1..=4).map(|i| seed(&format!("one{i}"), "soon", NOW - 3000)).collect();
    seeds.push(seed("busy", "soon", NOW - 30));
    seeds.push(seed("long", "late", NOW - 60));
    pool.seed_sessions(&seeds, NOW);

    // A new session goes to `soon`, its sessions notwithstanding.
    let new = serve(&mut pool, NOW, OPUS, "new");
    assert_eq!((id(&new), reason(&new)), ("soon".to_string(), SelectReason::Adaptive));

    // The long session keeps its account and its prompt cache until `late` has held it
    // 600 s, then moves to `soon`, whose pressure is more than three times as high.
    for t in (0..=480).step_by(60) {
        let stay = serve(&mut pool, NOW + t, OPUS, "long");
        assert_eq!((id(&stay), reason(&stay), moved_from(&stay)), ("late".into(), SelectReason::SessionAffinity, None));
    }
    let moved = serve(&mut pool, NOW + 540, OPUS, "long");
    assert_eq!(
        (id(&moved), reason(&moved), moved_from(&moved)),
        ("soon".to_string(), SelectReason::Rebalanced, Some("late".to_string()))
    );
    let view = pool.sessions(NOW + 540).into_iter().find(|v| v.session_id == "long").unwrap();
    assert_eq!((view.account_id.as_str(), view.reason), ("soon", SelectReason::Rebalanced));
    let next = serve(&mut pool, NOW + 600, OPUS, "long");
    assert_eq!((id(&next), reason(&next), moved_from(&next)), ("soon".into(), SelectReason::SessionAffinity, None));
}

/// A request of the session still running when it moves finishes on its account.
#[test]
fn a_rebalanced_session_leaves_its_running_request_where_it_is() {
    let mut pool = Pool::new(
        settings(Distribution::Adaptive, 0.95),
        vec![max20("hot", 0.60, 18 * 3600), max20("cold", 0.04, 6 * DAY)],
    );
    pool.seed_sessions(&[seed("long", "cold", NOW - 30)], NOW);
    for t in (0..=540).step_by(60) {
        assert_eq!(id(&serve(&mut pool, NOW + t, OPUS, "long")), "cold", "at +{t}");
    }
    let running = pick(&mut pool, NOW + 560, OPUS, Some("long"), &[]);
    assert_eq!(id(&running), "cold");
    // Cold has held the session 601 s; it is in use, and hot's pressure is three times cold's.
    let moved = pick(&mut pool, NOW + 571, OPUS, Some("long"), &[]);
    assert_eq!(
        (id(&moved), reason(&moved), moved_from(&moved)),
        ("hot".to_string(), SelectReason::Rebalanced, Some("cold".to_string()))
    );
    assert_eq!((pool.in_flight("cold"), pool.in_flight("hot")), (1, 1));
    pool.request_ended(ticket(&running), NOW + 600, true);
    pool.request_ended(ticket(&moved), NOW + 600, true);
    assert_eq!(id(&serve(&mut pool, NOW + 660, OPUS, "long")), "hot");
}

/// Warm, a session moves only for twice the pressure; idle past 300 s, for more than 1.2
/// times.
#[test]
fn adaptive_moves_no_session_for_a_gain_under_the_factor() {
    // a has 0.10 of headroom, b the multiple of it given, same plan and reset.
    let pair = |b_gain: f64| {
        let a = max20("a", 0.85, 3 * DAY);
        let b = max20("b", 0.95 - 0.10 * b_gain, 3 * DAY);
        Pool::new(settings(Distribution::Adaptive, 0.95), vec![a, b])
    };

    // In use for half an hour beside an account with 1.9 times its pressure: it stays.
    let mut pool = pair(1.9);
    pool.bench("b", NOW + 1);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    for t in (60..=1800).step_by(60) {
        let stay = serve(&mut pool, NOW + t, OPUS, "s");
        assert_eq!((id(&stay), reason(&stay)), ("a".into(), SelectReason::SessionAffinity), "at +{t}");
    }

    // 1.3 times: kept while in use, moved once idle for more than 300 s.
    let mut pool = pair(1.3);
    pool.bench("b", NOW + 1);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    for t in (60..=1200).step_by(60) {
        assert_eq!(id(&serve(&mut pool, NOW + t, OPUS, "s")), "a", "at +{t}");
    }
    let still = serve(&mut pool, NOW + 1500, OPUS, "s");
    assert_eq!(id(&still), "a", "idle for exactly 300 s");
    let moved = serve(&mut pool, NOW + 1801, OPUS, "s");
    assert_eq!(
        (id(&moved), reason(&moved), moved_from(&moved)),
        ("b".to_string(), SelectReason::Adaptive, Some("a".to_string()))
    );

    // 1.1 times: an idle session stays too.
    let mut pool = pair(1.1);
    pool.seed_sessions(&[seed("s", "a", NOW - 700)], NOW);
    let stay = serve(&mut pool, NOW, OPUS, "s");
    assert_eq!((id(&stay), reason(&stay)), ("a".into(), SelectReason::SessionAffinity));

    // Idle, but placed less than 600 s ago: it stays whatever the gain.
    let mut pool = pair(5.0);
    pool.bench("b", NOW + 1);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    assert_eq!(id(&serve(&mut pool, NOW + 599, OPUS, "s")), "a");
}

/// A pin past the threshold holds as in every mode: its account has no room, so the
/// adaptive rules do not move it.
#[test]
fn a_session_on_an_account_past_the_threshold_is_not_rebalanced() {
    let mut pool = Pool::new(
        settings(Distribution::Adaptive, 0.95),
        vec![max20("full", 0.97, 6 * DAY), max20("fresh", 0.10, DAY)],
    );
    pool.seed_sessions(&[seed("s", "full", NOW - 700)], NOW);
    for t in [0, 700, 1500] {
        let stay = serve(&mut pool, NOW + t, OPUS, "s");
        assert_eq!((id(&stay), reason(&stay)), ("full".into(), SelectReason::SessionAffinity), "at +{t}");
    }
}

#[test]
fn adaptive_rebalancing_passes_over_a_five_hour_window_near_the_threshold() {
    let a = tier(weekly("a", 0.85, NOW + 3 * DAY), "default_claude_max_20x");
    let mut b = tier(weekly("b", 0.10, NOW + DAY), "default_claude_max_20x");
    b.quota.five_hour = win(Some(0.86), Some(NOW + 4 * 3600));
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![a, b.clone()]);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    for t in (60..=1200).step_by(60) {
        assert_eq!(id(&serve(&mut pool, NOW + t, OPUS, "s")), "a", "at +{t}");
    }
    // b's 5-hour window cools down: its pressure is now far above a's.
    b.quota.five_hour = win(Some(0.20), Some(NOW + 4 * 3600));
    pool.upsert_account(b);
    let moved = serve(&mut pool, NOW + 1260, OPUS, "s");
    assert_eq!((id(&moved), reason(&moved)), ("b".to_string(), SelectReason::Rebalanced));
}

#[test]
fn adaptive_rebalancing_across_plans() {
    // Same usage and reset: the Max 5x account has five times the Pro one's pressure, and new
    // sessions go there; a session in use stays, since both lose their quota at once.
    let pro = tier(weekly("pro", 0.5, NOW + 2 * DAY), "default_claude_pro");
    let max5 = tier(weekly("max5", 0.5, NOW + 2 * DAY), "default_claude_max_5x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![pro.clone(), max5.clone()]);
    assert_eq!(place(&mut pool, NOW, "new"), "max5");
    pool.seed_sessions(&[seed("s", "pro", NOW - 30)], NOW);
    for t in (0..=1800).step_by(60) {
        assert_eq!(id(&serve(&mut pool, NOW + t, OPUS, "s")), "pro", "at +{t}");
    }

    // The Max 5x account resetting a day sooner: the session moves once its account held it 600 s.
    let max5 = tier(weekly("max5", 0.5, NOW + DAY), "default_claude_max_5x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![pro.clone(), max5]);
    pool.seed_sessions(&[seed("s", "pro", NOW - 30)], NOW);
    assert_eq!(id(&serve(&mut pool, NOW + 540, OPUS, "s")), "pro");
    let moved = serve(&mut pool, NOW + 570, OPUS, "s");
    assert_eq!((id(&moved), reason(&moved)), ("max5".to_string(), SelectReason::Rebalanced));

    // A Max 20x account with 8 % of its week left against a Pro one with 85 %: within
    // the factor, the session stays on the Pro account.
    let pro = tier(weekly("pro", 0.10, NOW + 2 * DAY), "default_claude_pro");
    let max = tier(weekly("max", 0.87, NOW + 2 * DAY), "default_claude_max_20x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![pro, max]);
    pool.seed_sessions(&[seed("s", "pro", NOW - 30)], NOW);
    for t in (0..=1800).step_by(60) {
        assert_eq!(id(&serve(&mut pool, NOW + t, OPUS, "s")), "pro", "at +{t}");
    }
}

/// A session in use moves for quota that would be lost sooner, never for a reset an hour
/// apart, nor for a 5-hour window about to reset.
#[test]
fn a_session_in_use_does_not_move_between_accounts_whose_resets_are_close() {
    // One session alone on two Max 20x accounts at 0.50, resetting in 2 days and in 2 days and
    // an hour; a request a minute, each using 0.0003 of the week.
    let mut pool = Pool::new(
        settings(Distribution::Adaptive, 0.95),
        vec![max20("a", 0.50, 2 * DAY), max20("b", 0.50, 2 * DAY + 3600)],
    );
    let mut state: BTreeMap<String, (f64, i64)> =
        [("a".to_string(), (0.50, NOW + 2 * DAY)), ("b".to_string(), (0.50, NOW + 2 * DAY + 3600))].into();
    let mut last: Option<String> = None;
    let mut moves = Vec::new();
    for step in 0..(2 * DAY / 60) {
        let now = NOW + step * 60;
        let sel = serve(&mut pool, now, OPUS, "s");
        assert_ne!(reason(&sel), SelectReason::Rebalanced, "at +{}", step * 60);
        let served = id(&sel);
        if last.as_ref().is_some_and(|l| *l != served) {
            moves.push((now - NOW, served.clone()));
        }
        last = Some(served.clone());
        let (util, reset) = state.get_mut(&served).unwrap();
        *util += 0.0003;
        let h = headers(&[
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", &format!("{util:.4}")),
            ("anthropic-ratelimit-unified-7d-reset", &reset.to_string()),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ]);
        pool.observe(&served, 200, &h, Some(OPUS), now);
    }
    // The only move is the one the switch threshold makes.
    assert!(moves.len() <= 1, "{moves:?}");
    assert!(state["a"].0 >= 0.95 || moves.is_empty(), "{moves:?} {state:?}");

    // Equal weeks; a's 5-hour window is higher but resets in 90 s: the session stays.
    let mut a = max20("a", 0.50, 3 * DAY);
    let mut b = max20("b", 0.50, 3 * DAY);
    for (acc, used) in [(&mut a, 0.80), (&mut b, 0.50)] {
        acc.quota.session_window = Some(true);
        acc.quota.five_hour = win(Some(used), Some(NOW + 690));
    }
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![a, b]);
    pool.seed_sessions(&[seed("s", "a", NOW - 30)], NOW);
    for t in (0..=660).step_by(60) {
        let stay = serve(&mut pool, NOW + t, OPUS, "s");
        assert_eq!((id(&stay), reason(&stay)), ("a".into(), SelectReason::SessionAffinity), "at +{t}");
    }
}

/// A session in use leaves an account whose 5-hour window nears the threshold for one whose
/// window does not, whatever their weekly resets.
#[test]
fn a_session_in_use_leaves_a_five_hour_window_near_the_threshold() {
    let mut a = max20("a", 0.50, 2 * DAY);
    let mut b = max20("b", 0.50, 3 * DAY);
    for (acc, used) in [(&mut a, 0.88), (&mut b, 0.20)] {
        acc.quota.session_window = Some(true);
        acc.quota.five_hour = win(Some(used), Some(NOW + 4 * 3600));
    }
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![a, b]);
    pool.seed_sessions(&[seed("s", "a", NOW - 30)], NOW);
    assert_eq!(id(&serve(&mut pool, NOW + 540, OPUS, "s")), "a", "held 570 s only");
    let moved = serve(&mut pool, NOW + 570, OPUS, "s");
    assert_eq!((id(&moved), reason(&moved)), ("b".to_string(), SelectReason::Rebalanced));
}

/// An account whose weekly reset passed unseen, as an account nobody uses has, does not
/// hold back the move of a session to the account whose quota is lost soonest.
#[test]
fn a_rebalance_passes_over_an_account_whose_reset_is_unknown() {
    let soon = max20("soon", 0.60, 18 * 3600);
    let late = max20("late", 0.04, 6 * DAY + DAY / 2);
    // later's weekly reset passed an hour ago: its window no longer holds, its reset is unknown.
    let later = max20("later", 0.30, -3600);
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![late, later, soon]);
    pool.seed_sessions(&[seed("long", "late", NOW - 60)], NOW);
    for t in (0..=480).step_by(60) {
        assert_eq!(id(&serve(&mut pool, NOW + t, OPUS, "long")), "late", "at +{t}");
    }
    let moved = serve(&mut pool, NOW + 540, OPUS, "long");
    assert_eq!((id(&moved), reason(&moved)), ("soon".to_string(), SelectReason::Rebalanced));
    // A new session still goes to learn the unknown reset.
    let new = serve(&mut pool, NOW + 600, OPUS, "new");
    assert_eq!((id(&new), reason(&new)), ("later".to_string(), SelectReason::Discover));
}

/// A simulated day on three Max 5x accounts with 5-hour windows: sessions in use move a few
/// times at most, never twice within 600 s.
#[test]
fn adaptive_moves_sessions_in_use_rarely_over_a_day_with_five_hour_windows() {
    const STEP: i64 = 60;
    const STEPS: i64 = 24 * 60;
    const SESSIONS: usize = 6;
    // (utilization, reset) of the week and of the 5-hour window, per account.
    let mut state: BTreeMap<&str, (f64, i64, f64, i64)> = BTreeMap::new();
    let mut list = Vec::new();
    for (name, util, reset) in [("a", 0.30, NOW + 20 * 3600), ("b", 0.10, NOW + 3 * DAY), ("c", 0.05, NOW + 5 * DAY)] {
        let mut acc = tier(weekly(name, util, reset), "default_claude_max_5x");
        acc.quota.session_window = Some(true);
        list.push(acc);
        state.insert(name, (util, reset, 0.0, NOW));
    }
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), list);
    let mut last: Vec<Option<String>> = vec![None; SESSIONS];
    let mut rebalanced = vec![Vec::new(); SESSIONS];
    for step in 0..STEPS {
        let now = NOW + step * STEP;
        for (k, last) in last.iter_mut().enumerate() {
            let k = k as i64;
            if step < k * 10 || (step + 5 * k) % 30 < 6 {
                continue;
            }
            let sel = serve(&mut pool, now, OPUS, &format!("s{k}"));
            let served = id(&sel);
            if reason(&sel) == SelectReason::Rebalanced {
                rebalanced[k as usize].push(now - NOW);
            }
            *last = Some(served.clone());
            let (week, week_reset, five, five_reset) = state.get_mut(served.as_str()).unwrap();
            if now >= *week_reset {
                *week_reset += 7 * DAY;
                *week = 0.0;
            }
            if now >= *five_reset {
                *five_reset = now + 5 * 3600;
                *five = 0.0;
            }
            *week += 0.0004;
            *five += 0.001;
            let h = headers(&[
                ("anthropic-ratelimit-unified-status", "allowed"),
                ("anthropic-ratelimit-unified-7d-utilization", &format!("{week:.4}")),
                ("anthropic-ratelimit-unified-7d-reset", &week_reset.to_string()),
                ("anthropic-ratelimit-unified-7d-status", "allowed"),
                ("anthropic-ratelimit-unified-5h-utilization", &format!("{five:.4}")),
                ("anthropic-ratelimit-unified-5h-reset", &five_reset.to_string()),
                ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ]);
            pool.observe(&served, 200, &h, Some(OPUS), now);
        }
    }
    for (k, times) in rebalanced.iter().enumerate() {
        assert!(times.len() <= 2, "s{k} rebalanced at {times:?}");
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] >= 600, "s{k} rebalanced at {times:?}");
        }
    }
}

/// Usage fed in step by step over a simulated day and a half: no session goes back and
/// forth. A session never moves twice within 600 s, and moves stay few.
#[test]
fn adaptive_does_not_go_back_and_forth_over_a_simulated_day() {
    const STEP: i64 = 60;
    const STEPS: i64 = 36 * 60;
    const SESSIONS: usize = 6;
    let accounts = [
        ("a", "default_claude_max_20x", 0.30, NOW + 20 * 3600),
        ("b", "default_claude_max_20x", 0.10, NOW + 3 * DAY),
        ("c", "default_claude_max_20x", 0.05, NOW + 5 * DAY),
        ("d", "default_claude_max_5x", 0.20, NOW + 2 * DAY),
    ];
    // What the upstream would report: utilization and reset per account, rolled over a week
    // at each reset.
    let mut state: BTreeMap<&str, (f64, i64, f64)> = BTreeMap::new();
    let mut list = Vec::new();
    for (name, plan, util, reset) in accounts {
        let mut a = tier(weekly(name, util, reset), plan);
        a.quota.session_window = Some(false);
        list.push(a);
        let per_request = if plan.contains("20x") { 0.0001 } else { 0.0004 };
        state.insert(name, (util, reset, per_request));
    }
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), list);

    let mut last: Vec<Option<String>> = vec![None; SESSIONS];
    let mut moves: Vec<Vec<i64>> = vec![Vec::new(); SESSIONS];
    let mut rebalanced = 0;
    for step in 0..STEPS {
        let now = NOW + step * STEP;
        for (k, (last, moves)) in last.iter_mut().zip(moves.iter_mut()).enumerate() {
            let k = k as i64;
            // Session k starts after k * 10 minutes and pauses 6 minutes out of every 30.
            if step < k * 10 || (step + 5 * k) % 30 < 6 {
                continue;
            }
            let sel = serve(&mut pool, now, OPUS, &format!("s{k}"));
            let served = id(&sel);
            if reason(&sel) == SelectReason::Rebalanced {
                rebalanced += 1;
            }
            if last.as_ref().is_some_and(|l| *l != served) {
                moves.push(now);
            }
            *last = Some(served.clone());
            let (util, reset, per_request) = state.get_mut(served.as_str()).unwrap();
            if now >= *reset {
                *reset += 7 * DAY;
                *util = 0.0;
            }
            *util += *per_request;
            let h = headers(&[
                ("anthropic-ratelimit-unified-status", "allowed"),
                ("anthropic-ratelimit-unified-7d-utilization", &format!("{util:.4}")),
                ("anthropic-ratelimit-unified-7d-reset", &reset.to_string()),
                ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ]);
            assert_eq!(pool.observe(&served, 200, &h, Some(OPUS), now), Observation::Pass);
        }
    }
    for (k, times) in moves.iter().enumerate() {
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] >= 600, "s{k} moved at {times:?}");
        }
        assert!(times.len() <= 2, "s{k} moved at {times:?}");
    }
    let total: usize = moves.iter().map(Vec::len).sum();
    assert!(total >= 1 && rebalanced >= 1, "a's reset makes the sessions leave it: {moves:?}");
}

#[test]
fn adaptive_passes_over_a_five_hour_window_near_the_threshold() {
    // The Pro account's weekly quota would be lost sooner, but its 5-hour window is within
    // 0.10 of the threshold.
    let mut pro = tier(weekly("pro", 0.1, NOW + DAY), "default_claude_pro");
    pro.quota.five_hour = win(Some(0.86), Some(NOW + 3600));
    let max = tier(weekly("max", 0.94, NOW + 6 * DAY), "default_claude_max_20x");
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![pro.clone(), max.clone()]);
    let s1 = pick(&mut pool, NOW, OPUS, Some("s1"), &[]);
    assert_eq!((id(&s1), reason(&s1)), ("max".to_string(), SelectReason::Adaptive));

    // Below the margin, the Pro account's pressure wins.
    let mut cooler = pro.clone();
    cooler.quota.five_hour = win(Some(0.5), Some(NOW + 3600));
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![cooler, max]);
    assert_eq!(place(&mut pool, NOW, "s1"), "pro");

    // Alone in its priority, the Pro account is still chosen.
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![pro]);
    let s = pick(&mut pool, NOW, OPUS, Some("s1"), &[]);
    assert_eq!((id(&s), reason(&s)), ("pro".to_string(), SelectReason::Adaptive));
}

#[test]
fn a_pin_leaves_for_a_lower_priority_value_with_room_or_on_exclusion() {
    let mut first = acct("first");
    first.quota.blocked_until = Some(NOW + 100);
    let mut second = acct("second");
    second.priority = 1;
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![first, second]);
    assert_eq!(place(&mut pool, NOW, "s"), "second");
    assert_eq!(reason(&pick(&mut pool, NOW + 1, OPUS, Some("s"), &[])), SelectReason::SessionAffinity);

    // Back, but with no room: the pin stays.
    let mut full = pool.account("first").unwrap().clone();
    full.quota.blocked_until = None;
    full.quota.seven_day = win(Some(0.95), Some(NOW + DAY));
    pool.upsert_account(full.clone());
    let stay = pick(&mut pool, NOW + 2, OPUS, Some("s"), &[]);
    assert_eq!((id(&stay), reason(&stay), moved_from(&stay)), ("second".into(), SelectReason::SessionAffinity, None));

    // With room: the session goes to the lower priority value.
    full.quota.seven_day = win(Some(0.1), Some(NOW + DAY));
    pool.upsert_account(full);
    let back = pick(&mut pool, NOW + 3, OPUS, Some("s"), &[]);
    assert_eq!((id(&back), moved_from(&back)), ("first".to_string(), Some("second".to_string())));

    // Excluded for this request: another account serves it, the pin follows.
    let attempt = pick(&mut pool, NOW + 4, OPUS, Some("s"), &[]);
    assert_eq!((id(&attempt), moved_from(&attempt)), ("first".to_string(), None));
    pool.request_ended(ticket(&attempt), NOW + 4, false);
    let tried = vec!["first".to_string()];
    let failover = pick(&mut pool, NOW + 4, OPUS, Some("s"), &tried);
    assert_eq!((id(&failover), moved_from(&failover)), ("second".to_string(), Some("first".to_string())));
    let next = pick(&mut pool, NOW + 5, OPUS, Some("s"), &[]);
    assert_eq!(id(&next), "first", "the lower priority value with room wins the next request");
}

#[test]
fn moved_from_is_set_only_on_a_real_move() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    let s = pick(&mut pool, NOW, OPUS, Some("s"), &[]);
    assert_eq!((id(&s), moved_from(&s)), ("a".to_string(), None));
    assert_eq!(moved_from(&pick(&mut pool, NOW, OPUS, Some("s"), &[])), None);

    // A new session whose first attempt fails over: no request came before.
    let first = pick(&mut pool, NOW, OPUS, Some("t"), &[]);
    assert_eq!(id(&first), "b");
    let tried = vec!["b".to_string()];
    let retry = pick(&mut pool, NOW, OPUS, Some("t"), &tried);
    assert_eq!((id(&retry), moved_from(&retry)), ("a".to_string(), None));
    // A third attempt of the same request still compares with the request before it.
    let tried = vec!["b".to_string(), "a".to_string()];
    assert!(matches!(pick(&mut pool, NOW, OPUS, Some("t"), &tried), Selection::Exhausted { .. }));
    assert_eq!(moved_from(&pick(&mut pool, NOW, OPUS, Some("t"), &[])), None, "t was served by a last");

    // A bench drops the pin, the move is still reported.
    pool.bench("a", NOW + 600);
    let moved = pick(&mut pool, NOW + 1, OPUS, Some("s"), &[]);
    assert_eq!((id(&moved), moved_from(&moved)), ("b".to_string(), Some("a".to_string())));
    // A sign-out too.
    pool.mark_needs_login("b");
    assert!(matches!(pick(&mut pool, NOW + 2, OPUS, Some("s"), &[]), Selection::Exhausted { .. }));
}

#[test]
fn fable_and_shared_pins_of_one_session_live_on_different_accounts() {
    let mut a = acct("a");
    a.quota.extra.insert("7d_oi".into(), win(Some(1.0), Some(NOW + DAY)));
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![a, acct("b")]);
    let opus = pick(&mut pool, NOW, OPUS, Some("s"), &[]);
    assert_eq!(id(&opus), "a");
    let fable = pick(&mut pool, NOW, FABLE, Some("s"), &[]);
    assert_eq!((id(&fable), reason(&fable), moved_from(&fable)), ("b".to_string(), SelectReason::Spread, None));
    let views = pool.sessions(NOW);
    let pins: Vec<(WeeklyBucket, &str)> = views.iter().map(|v| (v.bucket, v.account_id.as_str())).collect();
    assert_eq!(pins, [(WeeklyBucket::Shared, "a"), (WeeklyBucket::Fable, "b")]);
    assert_eq!(reason(&pick(&mut pool, NOW + 1, OPUS, Some("s"), &[])), SelectReason::SessionAffinity);
    assert_eq!(id(&pick(&mut pool, NOW + 1, FABLE, Some("s"), &[])), "b");
    assert_eq!(id(&pick(&mut pool, NOW + 1, OPUS, Some("s"), &[])), "a");
    // One session on two accounts counts once on each.
    assert_eq!((pool.active_sessions("a", NOW + 1), pool.active_sessions("b", NOW + 1)), (1, 1));
}

#[test]
fn a_new_bucket_joins_the_account_its_session_sits_on() {
    let mut pool = Pool::new(settings(Distribution::RoundRobin, 0.9), vec![acct("a"), acct("b")]);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    // Round robin would hand b out next; s's shared bucket sits on a, so fable joins it.
    let fable = pick(&mut pool, NOW + 1, FABLE, Some("s"), &[]);
    assert_eq!((id(&fable), reason(&fable), moved_from(&fable)), ("a".to_string(), SelectReason::SiblingBucket, None));
    assert_eq!(place(&mut pool, NOW + 1, "t"), "b");
    // A sibling past the threshold is not joined.
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    pool.observe("a", 200, &headers(&[("anthropic-ratelimit-unified-7d-utilization", "0.92")]), None, NOW);
    assert_eq!(id(&pick(&mut pool, NOW + 1, FABLE, Some("s"), &[])), "b");
}

#[test]
fn a_spent_fable_bucket_moves_only_fable_requests() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    assert_eq!(id(&pick(&mut pool, NOW, FABLE, Some("s"), &[])), "a");
    let h = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-status", "allowed"),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
        ("anthropic-ratelimit-unified-7d_oi-utilization", "1.0"),
        ("anthropic-ratelimit-unified-7d_oi-reset", &(NOW + 3 * DAY).to_string()),
    ]);
    assert_eq!(
        pool.observe("a", 429, &h, None, NOW + 1),
        Observation::QuotaExhausted { retry_at: Some(NOW + 3 * DAY) }
    );
    let fable = pick(&mut pool, NOW + 2, FABLE, Some("s"), &[]);
    assert_eq!((id(&fable), moved_from(&fable)), ("b".to_string(), Some("a".to_string())));
    let opus = pick(&mut pool, NOW + 2, OPUS, Some("s"), &[]);
    assert_eq!((id(&opus), reason(&opus)), ("a".to_string(), SelectReason::SessionAffinity));
    assert!(pool.is_usable("a", Some(OPUS), NOW + 2), "the unified rejection belongs to the fable bucket");

    // A fable bucket past the threshold, not spent: the fable pin stays, a new fable session
    // goes elsewhere, a new opus session may still land there.
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    assert_eq!(id(&serve(&mut pool, NOW, FABLE, "s")), "a");
    pool.observe("a", 200, &headers(&[("anthropic-ratelimit-unified-7d_oi-utilization", "0.93")]), None, NOW);
    assert_eq!(reason(&serve(&mut pool, NOW + 1, FABLE, "s")), SelectReason::SessionAffinity);
    assert_eq!(id(&serve(&mut pool, NOW + 1, FABLE, "t")), "b");
    assert_eq!(id(&serve(&mut pool, NOW + 1, OPUS, "u")), "a");
}

#[test]
fn a_rejected_unified_status_ages_out_after_30_minutes_or_at_a_reset() {
    let rejected = headers(&[("anthropic-ratelimit-unified-status", "rejected"), ("retry-after", "5")]);
    let mut pool = Pool::new(settings(Distribution::Off, 0.9), vec![acct("a")]);
    assert_eq!(pool.observe("a", 429, &rejected, None, NOW), Observation::RateLimited, "relayed as a burst limit");
    let q = &pool.account("a").unwrap().quota;
    assert_eq!((q.unified_status.as_deref(), q.unified_status_at), (Some("rejected"), Some(NOW)));
    assert!(!pool.is_usable("a", None, NOW + 1799));
    assert_eq!(pool.account_state("a", NOW + 10), Some((AccountState::Exhausted, Some(NOW + 1800))));
    assert_eq!(
        pick(&mut pool, NOW + 10, OPUS, Some("s"), &[]),
        Selection::Exhausted { retry_at: Some(NOW + 1800), claim: None }
    );
    assert!(pool.is_usable("a", None, NOW + 1800));

    // A 5-hour reset ahead at that time ends it sooner.
    let mut a = acct("a");
    a.quota.five_hour = win(Some(0.4), Some(NOW + 600));
    let mut pool = Pool::new(settings(Distribution::Off, 0.9), vec![a]);
    pool.observe("a", 429, &rejected, None, NOW);
    assert!(!pool.is_usable("a", None, NOW + 599));
    assert!(pool.is_usable("a", None, NOW + 600));

    // So does a 7-day reset.
    let mut pool = Pool::new(settings(Distribution::Off, 0.9), vec![weekly("a", 0.4, NOW + 900)]);
    pool.observe("a", 429, &rejected, None, NOW);
    assert_eq!(pool.account_state("a", NOW), Some((AccountState::Exhausted, Some(NOW + 900))));
    assert!(!pool.is_usable("a", None, NOW + 899));
    assert!(pool.is_usable("a", None, NOW + 900));

    // A served response clears it.
    let mut pool = Pool::new(settings(Distribution::Off, 0.9), vec![acct("a")]);
    pool.observe("a", 429, &rejected, None, NOW);
    assert_eq!(pool.observe("a", 200, &HeaderMap::new(), None, NOW + 1), Observation::Pass);
    assert!(pool.is_usable("a", None, NOW + 1));
    assert_eq!(pool.account("a").unwrap().quota.unified_status, None);

    // A per-window status that says otherwise keeps the account in rotation.
    let mut pool = Pool::new(settings(Distribution::Off, 0.9), vec![acct("a")]);
    let said_otherwise = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-status", "allowed"),
    ]);
    assert_eq!(pool.observe("a", 429, &said_otherwise, None, NOW), Observation::RateLimited);
    assert_eq!(pool.account("a").unwrap().quota.unified_status.as_deref(), Some("allowed"));
    assert!(pool.is_usable("a", None, NOW));
}

#[test]
fn a_rejected_overage_bucket_changes_nothing() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a")]);
    let served = headers(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        ("anthropic-ratelimit-unified-7d-utilization", "0.2"),
        ("anthropic-ratelimit-unified-7d-reset", &(NOW + DAY).to_string()),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ("anthropic-ratelimit-unified-overage-status", "rejected"),
    ]);
    assert_eq!(pool.observe("a", 200, &served, None, NOW), Observation::Pass);
    assert_eq!(pool.account_state("a", NOW), Some((AccountState::Ready, None)));
    assert_eq!(reason(&pick(&mut pool, NOW, OPUS, Some("s"), &[])), SelectReason::Spread);
    assert_eq!(id(&pick(&mut pool, NOW, FABLE, Some("t"), &[])), "a");

    let overage_only = headers(&[("anthropic-ratelimit-unified-overage-status", "rejected"), ("retry-after", "3")]);
    assert_eq!(pool.observe("a", 429, &overage_only, None, NOW), Observation::RateLimited);
    assert!(pool.is_usable("a", Some(FABLE), NOW));
    let mut spent = pool.account("a").unwrap().clone();
    spent.quota.extra.insert(
        "overage".into(),
        QuotaWindow { utilization: Some(5.0), resets_at: None, status: Some("rejected".into()) },
    );
    pool.upsert_account(spent);
    assert_eq!(pool.account_state("a", NOW), Some((AccountState::Ready, None)));
}

#[test]
fn the_session_window_mark_is_set_and_cleared() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a")]);
    let weekly_only = headers(&[
        ("anthropic-ratelimit-unified-7d-utilization", "0.3"),
        ("anthropic-ratelimit-unified-7d-reset", &(NOW + DAY).to_string()),
    ]);
    // A refused response says nothing about the plan.
    pool.observe("a", 400, &weekly_only, None, NOW);
    assert_eq!(pool.account("a").unwrap().quota.session_window, None);
    pool.observe("a", 200, &weekly_only, None, NOW);
    assert_eq!(pool.account("a").unwrap().quota.session_window, Some(false));

    // A 5-hour reading with no reset no longer counts on such a plan.
    let mut a = pool.account("a").unwrap().clone();
    a.quota.five_hour = win(Some(0.99), None);
    pool.upsert_account(a);
    assert_eq!(pool.account_state("a", NOW), Some((AccountState::Ready, None)));
    assert_eq!(id(&pick(&mut pool, NOW, OPUS, Some("s"), &[])), "a");

    // Any 5-hour header marks a window again.
    pool.observe("a", 200, &headers(&[("anthropic-ratelimit-unified-5h-status", "allowed")]), None, NOW + 1);
    assert_eq!(pool.account("a").unwrap().quota.session_window, Some(true));
    assert_eq!(pool.account_state("a", NOW + 1), Some((AccountState::NearLimit, None)));
}

#[test]
fn a_probe_report_merges_and_marks_the_session_window() {
    let mut a = acct("a");
    a.quota.five_hour = win(Some(0.4), None);
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![a]);
    let mut report = UsageReport {
        seven_day: Some(win(Some(0.25), Some(NOW + 2 * DAY))),
        limits_listed: true,
        ..UsageReport::default()
    };
    report.scoped_weekly.insert("7d_oi".into(), win(Some(0.6), Some(NOW + 3 * DAY)));
    pool.apply_usage_report("a", &report, NOW);
    let q = &pool.account("a").unwrap().quota;
    assert_eq!(q.session_window, Some(false));
    assert_eq!(q.five_hour, QuotaWindow::default());
    assert_eq!(q.seven_day, win(Some(0.25), Some(NOW + 2 * DAY)));
    assert_eq!(q.extra["7d_oi"], win(Some(0.6), Some(NOW + 3 * DAY)));
    assert_eq!(q.updated_at, Some(NOW));

    // Field by field: a later report stating only utilization keeps the reset.
    let later = UsageReport {
        five_hour: Some(win(Some(0.1), Some(NOW + 3600))),
        seven_day: Some(win(Some(0.3), None)),
        session_listed: true,
        limits_listed: true,
        ..UsageReport::default()
    };
    pool.apply_usage_report("a", &later, NOW + 60);
    let q = &pool.account("a").unwrap().quota;
    assert_eq!(q.session_window, Some(true));
    assert_eq!(q.seven_day, win(Some(0.3), Some(NOW + 2 * DAY)));
    assert_eq!(q.five_hour, win(Some(0.1), Some(NOW + 3600)));
    pool.apply_usage_report("missing", &later, NOW);
}

#[test]
fn a_served_response_clears_the_refusal_and_a_refusal_does_not_gate() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a")]);
    let refusal = AccountRefusal { code: "http_403".into(), message: "Forbidden".into(), at: NOW };
    pool.set_refusal("a", Some(refusal.clone()));
    assert!(pool.is_usable("a", None, NOW));
    pool.observe("a", 403, &HeaderMap::new(), None, NOW);
    assert_eq!(pool.account("a").unwrap().refusal, Some(refusal));
    pool.observe("a", 200, &HeaderMap::new(), None, NOW + 1);
    assert_eq!(pool.account("a").unwrap().refusal, None);
}

#[test]
fn active_sessions_and_in_flight_counting() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    let s1 = pick(&mut pool, NOW, OPUS, Some("s1"), &[]);
    assert_eq!(id(&s1), "a");
    assert_eq!((pool.in_flight("a"), pool.active_sessions("a", NOW)), (1, 1));
    assert_eq!(pool.sessions(NOW)[0].in_flight, 1);
    // In flight past the active window: still active.
    assert_eq!(pool.active_sessions("a", NOW + 500), 1);
    pool.request_ended(ticket(&s1), NOW + 200, true);
    pool.request_ended(ticket(&s1), NOW + 200, true);
    assert_eq!(pool.in_flight("a"), 0, "a ticket ends once");
    assert_eq!(pool.sessions(NOW + 200)[0].last_seen_at, NOW + 200);
    assert_eq!(pool.active_sessions("a", NOW + 319), 1);
    assert_eq!(pool.active_sessions("a", NOW + 320), 0, "idle for 120 s: no longer load");

    // An idle session no longer weighs: a new session lands on a again.
    assert_eq!(place(&mut pool, NOW + 320, "s2"), "a");
    // A failed-over attempt ends its own ticket.
    let attempt = pick(&mut pool, NOW + 321, OPUS, Some("s3"), &[]);
    assert_eq!(id(&attempt), "b");
    pool.request_ended(ticket(&attempt), NOW + 321, false);
    let tried = vec!["b".to_string()];
    let retry = pick(&mut pool, NOW + 321, OPUS, Some("s3"), &tried);
    assert_eq!(id(&retry), "a");
    assert_eq!((pool.in_flight("a"), pool.in_flight("b")), (1, 0));
    pool.request_ended(ticket(&retry), NOW + 322, true);
    assert_eq!(pool.in_flight("a"), 0);
    pool.request_ended(u64::MAX, NOW, true);
}

#[test]
fn the_session_table_holds_ten_thousand_sessions() {
    let mut pool = Pool::new(settings(Distribution::Off, 0.9), vec![acct("a")]);
    let first = pick(&mut pool, NOW, OPUS, Some("s00000"), &[]);
    for i in 1..MAX_SESSIONS {
        place(&mut pool, NOW, &format!("s{i:05}"));
    }
    assert_eq!(pool.sessions(NOW).len(), MAX_SESSIONS);
    // s00000 is the oldest by id but has a request in flight: the next idle one goes.
    place(&mut pool, NOW, "t1");
    let ids: Vec<String> = pool.sessions(NOW).into_iter().map(|s| s.session_id).collect();
    assert_eq!(ids.len(), MAX_SESSIONS);
    assert!(ids.iter().any(|s| s == "s00000") && ids.iter().any(|s| s == "t1"));
    assert!(!ids.iter().any(|s| s == "s00001"));
    pool.request_ended(ticket(&first), NOW, true);
    // A later session drops the idle one seen longest ago (ties by id).
    place(&mut pool, NOW + 1, "t2");
    let ids: Vec<String> = pool.sessions(NOW + 1).into_iter().map(|s| s.session_id).collect();
    assert_eq!(ids.len(), MAX_SESSIONS);
    assert!(!ids.iter().any(|s| s == "s00000"));
}

#[test]
fn absurd_readings_and_instants_neither_panic_nor_overflow() {
    let wild = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-utilization", "1e308"),
        ("anthropic-ratelimit-unified-5h-reset", "9223372036854775807"),
        ("anthropic-ratelimit-unified-7d-utilization", "1e308"),
        ("anthropic-ratelimit-unified-7d-reset", "1e300"),
        ("anthropic-ratelimit-unified-7d_oi-utilization", "inf"),
        ("anthropic-ratelimit-unified-7d_oi-reset", "-9223372036854775808"),
        ("retry-after", "9223372036854775807"),
    ]);
    for dist in Distribution::ALL {
        for now in [i64::MIN, i64::MIN + 1, -1, 0, NOW, i64::MAX - 1, i64::MAX] {
            let mut s = settings(dist, 0.9);
            s.session_ttl_secs = if now % 2 == 0 { i64::MAX } else { -5 };
            let mut a = tier(acct("a"), "max_20x");
            a.quota.seven_day = win(Some(f64::MAX), Some(i64::MAX));
            let mut b = acct("b");
            b.quota.blocked_until = Some(i64::MIN);
            b.quota.five_hour = win(Some(0.95), Some(i64::MIN));
            let mut pool = Pool::new(s, vec![a, b]);
            for status in [200, 429, 401, 403, 500] {
                pool.observe("a", status, &wild, None, now);
                pool.observe("b", status, &wild, None, now);
            }
            pool.bench("b", i64::MAX);
            for model in [OPUS, FABLE] {
                for session in [Some("s"), None] {
                    let sel = {
                        let r = route();
                        pool.select(&SelectCtx {
                            now,
                            route: &r,
                            model: Some(model),
                            session_id: session,
                            exclude: &[],
                            provider: Provider::Anthropic,
                            inference: true,
                            key_id: "k",
                            allow_paid: false,
                            key_paid_remaining: None,
                        })
                    };
                    if let Selection::Use { ticket, .. } = sel {
                        pool.request_ended(ticket, now, true);
                    }
                }
            }
            pool.sessions(now);
            pool.pool_views(now);
            pool.account_state("a", now);
            pool.active_sessions("a", now);
            pool.is_usable("a", Some(FABLE), now);
        }
    }
}

/// A spent window that resets before the account comes back is not what keeps it out: no
/// window is claimed for that wait.
#[test]
fn a_wait_past_the_reset_of_the_spent_window_claims_no_window() {
    let spent = |pool: &mut Pool| {
        let h = headers(&[
            ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
            ("anthropic-ratelimit-unified-5h-reset", &(NOW + 600).to_string()),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
        ]);
        pool.observe("a", 429, &h, None, NOW);
    };
    let mut pool = Pool::new(settings(Distribution::Even, 0.95), vec![acct("a")]);
    spent(&mut pool);
    assert_eq!(
        pick(&mut pool, NOW + 1, OPUS, None, &[]),
        Selection::Exhausted { retry_at: Some(NOW + 600), claim: Some("five_hour".into()) }
    );
    // Benched for an hour besides: the 5-hour window is not what keeps it out that long.
    pool.bench("a", NOW + 3600);
    assert_eq!(
        pick(&mut pool, NOW + 1, OPUS, None, &[]),
        Selection::Exhausted { retry_at: Some(NOW + 3600), claim: None }
    );
}

#[test]
fn a_rejected_window_without_a_reset_keeps_the_account_out_for_thirty_minutes() {
    // A served answer that says the 7-day bucket is rejected but names no reset.
    let mut pool = Pool::new(settings(Distribution::Even, 0.95), vec![acct("a")]);
    let h = headers(&[
        ("anthropic-ratelimit-unified-7d-utilization", "0.5"),
        ("anthropic-ratelimit-unified-7d-status", "rejected"),
    ]);
    pool.observe("a", 200, &h, None, NOW);
    assert!(!pool.is_usable("a", None, NOW + 1));
    assert_eq!(
        pick(&mut pool, NOW + 1, OPUS, Some("s"), &[]),
        Selection::Exhausted { retry_at: Some(NOW + 1800), claim: Some("seven_day".into()) }
    );
    assert!(pool.is_usable("a", None, NOW + 1800));
    assert!(pool.is_usable("a", None, NOW + 30 * DAY));

    // A 529 that says the 5-hour bucket is rejected, with no reset.
    let mut pool = Pool::new(settings(Distribution::Even, 0.95), vec![acct("a")]);
    pool.observe("a", 529, &headers(&[("anthropic-ratelimit-unified-5h-status", "rejected")]), None, NOW);
    assert_eq!(
        pick(&mut pool, NOW + 5, OPUS, None, &[]),
        Selection::Exhausted { retry_at: Some(NOW + 1800), claim: Some("five_hour".into()) }
    );
    assert_eq!(id(&pick(&mut pool, NOW + 1800, OPUS, None, &[])), "a");

    // A spent fable bucket with no reset benches fable requests the same way.
    let mut pool = Pool::new(settings(Distribution::Even, 0.95), vec![acct("a")]);
    pool.observe("a", 200, &headers(&[("anthropic-ratelimit-unified-7d_oi-utilization", "1.0")]), None, NOW);
    assert!(!pool.is_usable("a", Some(FABLE), NOW + 1));
    assert!(pool.is_usable("a", Some(OPUS), NOW + 1));
    assert!(pool.is_usable("a", Some(FABLE), NOW + 1800));
}

#[test]
fn the_governing_weekly_reset_is_the_one_of_the_bucket_that_governs() {
    // a: 7-day 0.90 resetting in 6 days governs over its fable bucket at 0.10 resetting in
    // an hour. b: both 0.10, resetting in 2 days. b has far more weekly room to use.
    let mut a = tier(weekly("a", 0.90, NOW + 6 * DAY), "default_claude_max_20x");
    a.quota.extra.insert("7d_oi".into(), win(Some(0.10), Some(NOW + 3600)));
    let mut b = tier(weekly("b", 0.10, NOW + 2 * DAY), "default_claude_max_20x");
    b.quota.extra.insert("7d_oi".into(), win(Some(0.10), Some(NOW + 2 * DAY)));
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![a.clone(), b.clone()]);
    let s = pick(&mut pool, NOW, FABLE, Some("s"), &[]);
    assert_eq!((id(&s), reason(&s)), ("b".to_string(), SelectReason::Adaptive));

    // When the fable bucket is the higher one, its reset is the one that counts: a's fable
    // room is lost within the hour.
    a.quota.extra.insert("7d_oi".into(), win(Some(0.50), Some(NOW + 3600)));
    a.quota.seven_day = win(Some(0.20), Some(NOW + 6 * DAY));
    let mut pool = Pool::new(settings(Distribution::Adaptive, 0.95), vec![a, b]);
    assert_eq!(id(&pick(&mut pool, NOW, FABLE, Some("s"), &[])), "a");
}

#[test]
fn an_attempt_that_did_not_serve_is_not_the_account_a_session_was_served_by() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    assert_eq!(place(&mut pool, NOW, "s"), "a");
    pool.bench("a", NOW + 100);
    // The next request goes to b, which fails it.
    let failed = pick(&mut pool, NOW + 1, OPUS, Some("s"), &[]);
    assert_eq!((id(&failed), moved_from(&failed)), ("b".to_string(), Some("a".to_string())));
    pool.request_ended(ticket(&failed), NOW + 1, false);
    // The request after it is served by a again: no move, a served the one before too.
    pool.mark_needs_login("b");
    let back = pick(&mut pool, NOW + 200, OPUS, Some("s"), &[]);
    assert_eq!((id(&back), moved_from(&back)), ("a".to_string(), None));

    // A new session whose only attempt failed has no served account yet.
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    let first = pick(&mut pool, NOW, OPUS, Some("t"), &[]);
    assert_eq!(id(&first), "a");
    pool.request_ended(ticket(&first), NOW, false);
    pool.bench("a", NOW + 100);
    let next = pick(&mut pool, NOW + 1, OPUS, Some("t"), &[]);
    assert_eq!((id(&next), moved_from(&next)), ("b".to_string(), None));
}

#[test]
fn sessions_seeded_from_the_ledger_keep_their_account() {
    use pg_core::pool::SessionSeed;
    let seed = |sid: &str, model: &str, account: &str, at: i64| SessionSeed {
        session_id: sid.into(),
        model: Some(model.into()),
        account_id: account.into(),
        pool: Some("default".into()),
        at,
    };
    let mut pool = Pool::new(settings(Distribution::Even, 0.9), vec![acct("a"), acct("b")]);
    pool.seed_sessions(
        &[
            seed("s", OPUS, "a", NOW - 50),
            seed("s", "claude-haiku-4-5", "b", NOW - 10),
            seed("s", FABLE, "a", NOW - 20),
            seed("old", OPUS, "b", NOW - 4000),
            seed("gone", OPUS, "nobody", NOW - 10),
        ],
        NOW,
    );
    let ids: Vec<(String, WeeklyBucket, String)> =
        pool.sessions(NOW).into_iter().map(|v| (v.session_id, v.bucket, v.account_id)).collect();
    assert_eq!(
        ids,
        [
            ("s".to_string(), WeeklyBucket::Shared, "b".to_string()),
            ("s".to_string(), WeeklyBucket::Fable, "a".to_string())
        ],
        "the newest request of a bucket wins; idle and unknown ones are skipped"
    );
    let stay = pick(&mut pool, NOW + 1, OPUS, Some("s"), &[]);
    assert_eq!((id(&stay), reason(&stay), moved_from(&stay)), ("b".to_string(), SelectReason::SessionAffinity, None));
    pool.request_ended(ticket(&stay), NOW + 1, true);
    // Moving away from the seeded account is seen as a move.
    pool.bench("a", NOW + 100);
    let fable = pick(&mut pool, NOW + 2, FABLE, Some("s"), &[]);
    assert_eq!((id(&fable), moved_from(&fable)), ("b".to_string(), Some("a".to_string())));
    // A seeded session within the active window weighs on its account.
    assert_eq!(pool.active_sessions("b", NOW + 2), 1);
}

#[test]
fn a_probe_reading_room_in_a_bucket_ends_its_rejected_status() {
    let mut pool = Pool::new(settings(Distribution::Even, 0.95), vec![acct("a")]);
    let h = headers(&[
        ("anthropic-ratelimit-unified-7d-utilization", "0.5"),
        ("anthropic-ratelimit-unified-7d-status", "rejected"),
    ]);
    pool.observe("a", 200, &h, None, NOW);
    assert!(!pool.is_usable("a", None, NOW + 1));
    // A probe that reads the bucket with room and no reset: the bucket is not spent.
    let report = UsageReport { seven_day: Some(win(Some(0.1), None)), limits_listed: true, ..Default::default() };
    pool.apply_usage_report("a", &report, NOW + 1700);
    assert!(pool.is_usable("a", None, NOW + 1700));
    assert!(pool.is_usable("a", None, NOW + 1800), "a probe never keeps an account out");
}
