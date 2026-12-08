//! The paid tier of `Pool::select`: API-key accounts after the subscriptions, model
//! routing, daily caps.

use std::collections::BTreeMap;

use pg_core::pool::{CapScope, Pool, SelectCtx, SelectReason, Selection};
use pg_core::spend::{next_utc_midnight, utc_day};
use pg_core::{
    Account, AccountKind, AccountStatus, ApiKeyConfig, ApiVendor, AuthScheme, Distribution, OPENROUTER_API_BASE,
    PoolSettings, Provider, QuotaState, QuotaWindow, SpendReading,
};

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;
const OPUS: &str = "claude-opus-5-5";

fn sub(id: &str) -> Account {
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

fn paid(id: &str, cap: i64) -> Account {
    let mut a = sub(id);
    a.kind = AccountKind::ApiKey;
    a.account_uuid = id.to_string();
    a.api = Some(ApiKeyConfig {
        vendor: ApiVendor::Openrouter,
        upstream_base: OPENROUTER_API_BASE.to_string(),
        auth_scheme: AuthScheme::Bearer,
        models: Vec::new(),
        direct_models: Vec::new(),
        model_map: BTreeMap::new(),
        strip_request_fields: vec!["metadata".to_string()],
        prices: Vec::new(),
        daily_cap_micros: cap,
    });
    a
}

fn direct(mut a: Account, patterns: &[&str]) -> Account {
    a.api.as_mut().unwrap().direct_models = patterns.iter().map(|p| p.to_string()).collect();
    a
}

fn benched(mut a: Account, until: i64) -> Account {
    a.quota.blocked_until = Some(until);
    a
}

/// Past the threshold but still accepted upstream.
fn near_limit(mut a: Account) -> Account {
    a.quota.seven_day =
        QuotaWindow { utilization: Some(0.97), resets_at: Some(NOW + 3 * DAY), status: Some("allowed".into()) };
    a
}

fn pool(accounts: Vec<Account>) -> Pool {
    Pool::new(
        PoolSettings { switch_threshold: 0.9, distribute_sessions: Distribution::Even, session_ttl_secs: 3600 },
        accounts,
    )
}

struct Req<'a> {
    now: i64,
    route: Vec<String>,
    model: Option<&'a str>,
    session: Option<&'a str>,
    exclude: Vec<String>,
    provider: Provider,
    inference: bool,
    allow_paid: bool,
    key_paid_remaining: Option<i64>,
}

impl<'a> Req<'a> {
    fn new() -> Self {
        Req {
            now: NOW,
            route: vec!["default".to_string()],
            model: Some(OPUS),
            session: None,
            exclude: Vec::new(),
            provider: Provider::Anthropic,
            inference: true,
            allow_paid: true,
            key_paid_remaining: None,
        }
    }
    fn model(mut self, m: &'a str) -> Self {
        self.model = Some(m);
        self
    }
    fn session(mut self, s: &'a str) -> Self {
        self.session = Some(s);
        self
    }
    fn at(mut self, now: i64) -> Self {
        self.now = now;
        self
    }
    fn no_paid(mut self) -> Self {
        self.allow_paid = false;
        self
    }
    fn run(&self, pool: &mut Pool) -> Selection {
        pool.select(&SelectCtx {
            now: self.now,
            route: &self.route,
            model: self.model,
            session_id: self.session,
            exclude: &self.exclude,
            provider: self.provider,
            inference: self.inference,
            key_id: "k",
            allow_paid: self.allow_paid,
            key_paid_remaining: self.key_paid_remaining,
        })
    }
}

fn used(sel: &Selection) -> (&str, SelectReason) {
    match sel {
        Selection::Use { account_id, reason, .. } => (account_id, *reason),
        other => panic!("expected Use, got {other:?}"),
    }
}

#[test]
fn a_subscription_past_the_threshold_serves_before_a_paid_account() {
    let mut p = pool(vec![near_limit(sub("a")), paid("p", 1_000_000)]);
    assert_eq!(used(&Req::new().run(&mut p)), ("a", SelectReason::LastResort));
    assert_eq!(used(&Req::new().session("s").run(&mut p)).0, "a");
}

#[test]
fn the_paid_tier_runs_only_after_the_subscriptions_are_exhausted() {
    let mut p = pool(vec![benched(sub("a"), NOW + 600), paid("p", 1_000_000)]);
    assert_eq!(Req::new().no_paid().run(&mut p), Selection::Exhausted { retry_at: Some(NOW + 600), claim: None });
    assert_eq!(used(&Req::new().run(&mut p)), ("p", SelectReason::PaidFallback));
    // Every subscription already tried for this request counts as unusable too.
    let mut p = pool(vec![sub("a"), paid("p", 1_000_000)]);
    let mut req = Req::new();
    req.exclude = vec!["a".to_string()];
    assert_eq!(used(&req.run(&mut p)), ("p", SelectReason::PaidFallback));
    req.exclude.push("p".to_string());
    assert_eq!(req.run(&mut p), Selection::Exhausted { retry_at: None, claim: None });
}

#[test]
fn paid_accounts_without_subscriptions_serve_a_key_that_allows_them() {
    let mut p = pool(vec![paid("p", 1_000_000)]);
    assert_eq!(used(&Req::new().run(&mut p)), ("p", SelectReason::PaidFallback));
    assert_eq!(Req::new().no_paid().run(&mut p), Selection::NoAccounts);
}

#[test]
fn paid_ordering_priority_then_spend_then_name() {
    let mut low = paid("z-low", 1_000_000);
    low.priority = -1;
    let mut p = pool(vec![benched(sub("a"), NOW + 600), paid("p1", 1_000_000), paid("p2", 1_000_000), low]);
    assert_eq!(used(&Req::new().run(&mut p)).0, "z-low");
    let mut p = pool(vec![benched(sub("a"), NOW + 600), paid("p1", 1_000_000), paid("p2", 1_000_000)]);
    assert_eq!(used(&Req::new().run(&mut p)).0, "p1", "equal spend: by name");
    p.record_spend("p1", "k", 500, NOW);
    p.record_spend("p2", "k", 100, NOW);
    assert_eq!(used(&Req::new().run(&mut p)).0, "p2", "the least spent today");
}

#[test]
fn paid_accounts_follow_the_route_order() {
    let mut team = paid("t", 1_000_000);
    team.pools = vec!["team".to_string()];
    team.priority = -5;
    let mut p = pool(vec![paid("d", 1_000_000), team]);
    let mut req = Req::new();
    req.route = vec!["default".to_string(), "team".to_string()];
    match req.run(&mut p) {
        Selection::Use { account_id, pool, .. } => assert_eq!((account_id.as_str(), pool.as_str()), ("d", "default")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_session_stays_on_its_paid_account_then_goes_back_to_a_subscription() {
    let mut p = pool(vec![benched(sub("a"), NOW + 600), paid("p1", 1_000_000), paid("p2", 1_000_000)]);
    assert_eq!(used(&Req::new().session("s").run(&mut p)).0, "p1");
    p.record_spend("p1", "k", 900, NOW);
    assert_eq!(
        used(&Req::new().session("s").at(NOW + 1).run(&mut p)),
        ("p1", SelectReason::PaidFallback),
        "the pin holds"
    );
    assert_eq!(used(&Req::new().session("t").at(NOW + 1).run(&mut p)).0, "p2", "a new session takes the least spent");
    // The bench ends: the subscription has room again and takes the session back.
    let back = Req::new().session("s").at(NOW + 600).run(&mut p);
    assert_eq!(used(&back).0, "a");
    assert!(matches!(&back, Selection::Use { moved_from: Some(f), .. } if f == "p1"), "{back:?}");
    assert_eq!(used(&Req::new().session("s").at(NOW + 601).run(&mut p)), ("a", SelectReason::SessionAffinity));
}

#[test]
fn direct_models_go_to_the_paid_account_first() {
    let slug = "anthropic/claude-sonnet-5";
    let routed = direct(paid("p", 1_000_000), &["anthropic/*"]);
    let mut p = pool(vec![sub("a"), routed.clone()]);
    assert_eq!(used(&Req::new().model(slug).run(&mut p)), ("p", SelectReason::ModelRoute));
    assert_eq!(used(&Req::new().run(&mut p)).0, "a", "other models stay on the subscription");
    // The key does not allow paid accounts: the normal order.
    assert_eq!(used(&Req::new().model(slug).no_paid().run(&mut p)).0, "a");
    // The account is capped: the normal order too.
    p.record_spend("p", "k", 1_000_000, NOW);
    assert_eq!(used(&Req::new().model(slug).run(&mut p)).0, "a");
    // Count-tokens never goes to a paid account, routed or not.
    let mut p = pool(vec![sub("a"), routed]);
    let mut count = Req::new().model(slug);
    count.inference = false;
    assert_eq!(used(&count.run(&mut p)).0, "a");
}

#[test]
fn a_routed_model_leaves_the_session_on_its_subscription() {
    let mut p = pool(vec![sub("a"), sub("b"), direct(paid("p", 1_000_000), &["anthropic/*"])]);
    let first = used(&Req::new().session("s").run(&mut p)).0.to_string();
    assert_eq!(used(&Req::new().session("s").model("anthropic/claude-sonnet-5").run(&mut p)).0, "p");
    assert_eq!(used(&Req::new().session("s").run(&mut p)), (first.as_str(), SelectReason::SessionAffinity));
}

#[test]
fn count_tokens_never_goes_to_a_paid_account() {
    let mut p = pool(vec![benched(sub("a"), NOW + 600), paid("p", 1_000_000)]);
    let mut count = Req::new();
    count.inference = false;
    assert_eq!(count.run(&mut p), Selection::Exhausted { retry_at: Some(NOW + 600), claim: None });
    let mut only_paid = pool(vec![paid("p", 1_000_000)]);
    assert_eq!(count.run(&mut only_paid), Selection::NoAccounts);
}

#[test]
fn codex_requests_never_go_to_a_paid_account() {
    let mut p = pool(vec![paid("p", 1_000_000)]);
    let mut req = Req::new().model("gpt-5.5");
    req.provider = Provider::Codex;
    assert_eq!(req.run(&mut p), Selection::NoAccounts);
}

#[test]
fn the_models_list_limits_a_paid_account() {
    let mut p_acct = paid("p", 1_000_000);
    p_acct.api.as_mut().unwrap().models = vec!["claude-*".to_string()];
    p_acct.api.as_mut().unwrap().model_map.insert("sonnet".to_string(), "anthropic/claude-sonnet-5".to_string());
    let mut p = pool(vec![p_acct]);
    assert_eq!(used(&Req::new().run(&mut p)).0, "p");
    assert_eq!(used(&Req::new().model("sonnet").run(&mut p)).0, "p", "a key of the model map matches");
    assert_eq!(Req::new().model("gpt-5").run(&mut p), Selection::NoAccounts);
}

#[test]
fn an_account_cap_reached_answers_spend_capped() {
    let mut p = pool(vec![paid("p", 1_000)]);
    p.record_spend("p", "k", 999, NOW);
    assert_eq!(used(&Req::new().run(&mut p)).0, "p");
    p.record_spend("p", "k", 1, NOW);
    assert_eq!(
        Req::new().run(&mut p),
        Selection::SpendCapped { scope: CapScope::Account, retry_at: next_utc_midnight(NOW) }
    );
    // A key that does not allow paid accounts is not told about a cap.
    assert_eq!(Req::new().no_paid().run(&mut p), Selection::NoAccounts);
    // The UTC day rolls over: the book starts empty.
    let midnight = next_utc_midnight(NOW);
    assert_eq!(used(&Req::new().at(midnight).run(&mut p)).0, "p");
    assert_eq!(p.account_spent_today("p", midnight), 0);
}

#[test]
fn a_key_cap_reached_answers_spend_capped_for_the_key() {
    let mut p = pool(vec![paid("p", 1_000_000)]);
    let mut req = Req::new();
    req.key_paid_remaining = Some(1);
    assert_eq!(used(&req.run(&mut p)).0, "p");
    req.key_paid_remaining = Some(0);
    assert_eq!(req.run(&mut p), Selection::SpendCapped { scope: CapScope::Key, retry_at: next_utc_midnight(NOW) });
    req.key_paid_remaining = Some(-5);
    assert_eq!(req.run(&mut p), Selection::SpendCapped { scope: CapScope::Key, retry_at: next_utc_midnight(NOW) });
}

#[test]
fn a_reading_larger_than_the_book_caps_the_account() {
    let mut p = pool(vec![paid("p", 1_000)]);
    p.record_spend("p", "k", 10, NOW);
    p.set_spend_reading(
        "p",
        SpendReading { day: utc_day(NOW), usage_daily_micros: 1_000, limit_remaining_micros: None, at: NOW },
    );
    assert_eq!(p.account_spent_today("p", NOW), 1_000);
    assert!(matches!(Req::new().run(&mut p), Selection::SpendCapped { scope: CapScope::Account, .. }));
    // Yesterday's reading does not count.
    p.set_spend_reading(
        "p",
        SpendReading { day: utc_day(NOW) - 1, usage_daily_micros: 5_000, limit_remaining_micros: None, at: NOW },
    );
    assert_eq!(used(&Req::new().run(&mut p)).0, "p");
}

#[test]
fn capped_paid_accounts_behind_exhausted_subscriptions_keep_the_quota_answer() {
    let mut p = pool(vec![benched(sub("a"), NOW + 600), paid("p", 1_000)]);
    p.record_spend("p", "k", 1_000, NOW);
    assert_eq!(Req::new().run(&mut p), Selection::Exhausted { retry_at: Some(NOW + 600), claim: None });
}

#[test]
fn a_benched_paid_account_is_exhausted_until_its_bench_ends() {
    let midnight = next_utc_midnight(NOW);
    let mut p = pool(vec![benched(paid("p", 1_000_000), midnight)]);
    assert_eq!(Req::new().run(&mut p), Selection::Exhausted { retry_at: Some(midnight), claim: None });
    let mut p = pool(vec![benched(sub("a"), midnight + DAY), benched(paid("p", 1_000_000), midnight)]);
    assert_eq!(
        Req::new().run(&mut p),
        Selection::Exhausted { retry_at: Some(midnight), claim: None },
        "the first one back"
    );
    let mut refused = paid("p", 1_000_000);
    refused.status = AccountStatus::NeedsLogin;
    let mut p = pool(vec![refused]);
    assert_eq!(Req::new().run(&mut p), Selection::NoAccounts, "a refused key is not signed in");
}
