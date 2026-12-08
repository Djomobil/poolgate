//! Account selection and rotation.
//!
//! `Pool` owns the accounts and the session table. It is plain data behind a
//! mutex in the server: every method is synchronous and none blocks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use http::HeaderMap;
use serde::{Deserialize, Serialize};

use crate::api::{AccountState, PoolView, SessionView};
use crate::glob::any_match;
use crate::model::{
    Account, AccountKind, AccountRefusal, AccountStatus, ApiKeyConfig, Distribution, PoolSettings, ProbeRecord,
    Provider, QuotaState, QuotaWindow, SpendReading, WeeklyBucket,
};
use crate::quota::{
    FABLE_WEEKLY_BUCKET, LimitKind, QuotaUpdate, UsageReport, classify_429, is_rejected, model_family,
    parse_codex_headers, parse_quota_headers, scoped_weekly_bucket,
};
use crate::spend::{SpendBook, next_utc_midnight};

/// The latest served request of one (session, model), read back from the ledger at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSeed {
    pub session_id: String,
    pub model: Option<String>,
    pub account_id: String,
    pub pool: Option<String>,
    /// When the request was made, unix seconds.
    pub at: i64,
}

/// What one request needs from the pool.
#[derive(Debug, Clone)]
pub struct SelectCtx<'a> {
    pub now: i64,
    /// The device key's route: pool names in order of preference.
    pub route: &'a [String],
    pub model: Option<&'a str>,
    pub session_id: Option<&'a str>,
    /// Account ids already tried for this request.
    pub exclude: &'a [String],
    /// The wire family of the request, from its path.
    pub provider: Provider,
    /// Whether the path is an inference call (`/v1/messages`, `/responses`), from its path.
    pub inference: bool,
    /// The device key making the request.
    pub key_id: &'a str,
    /// Whether the key lets API-key accounts serve it.
    pub allow_paid: bool,
    /// Micro-USD the key may still spend today under its own cap; `None` without a cap.
    pub key_paid_remaining: Option<i64>,
}

/// Whether `account` may serve the request at all, whatever its quota: it carries a pool of
/// the route and the request's provider, and, for an API-key account, the request is an
/// Anthropic inference call of a key that allows paid accounts, for a model the account
/// serves, with the account's and the key's daily caps not reached. A codex account is
/// not eligible for a model it was denied within the last 24 hours.
pub fn eligible(account: &Account, ctx: &SelectCtx<'_>, spend: &SpendBook) -> bool {
    if !account.pools.iter().any(|p| ctx.route.contains(p)) || account.provider != ctx.provider {
        return false;
    }
    if account.kind == AccountKind::ApiKey {
        let Some(api) = &account.api else { return false };
        if ctx.provider != Provider::Anthropic || !ctx.allow_paid || !ctx.inference || !model_allowed(api, ctx.model) {
            return false;
        }
        if spend.account_spent_today(&account.id, ctx.now) >= api.daily_cap_micros {
            return false;
        }
        if ctx.key_paid_remaining.is_some_and(|left| left <= 0) {
            return false;
        }
    }
    !(account.provider == Provider::Codex && ctx.model.is_some_and(|m| account.quota.model_is_denied(m, ctx.now)))
}

/// Whether an API-key account serves `model`: any model when `models` is empty, else a
/// model that is a key of `model_map` or matches one of `models`.
pub fn model_allowed(api: &ApiKeyConfig, model: Option<&str>) -> bool {
    if api.models.is_empty() {
        return true;
    }
    model.is_some_and(|m| api.model_map.contains_key(m) || any_match(&api.models, m))
}

/// Whether `model` matches the account's `direct_models`.
pub fn routes_directly(api: &ApiKeyConfig, model: Option<&str>) -> bool {
    model.is_some_and(|m| any_match(&api.direct_models, m))
}

/// Whose daily spend cap stopped a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapScope {
    Key,
    Account,
}

impl CapScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Account => "account",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectReason {
    /// The session was already on this account.
    SessionAffinity,
    /// The pool's current account still has room.
    Current,
    /// The previous account reached the threshold or was benched.
    Rotated,
    /// A new session placed by `Distribution::Even`, or by `Distribution::Adaptive` when
    /// every pressure is 0.
    Spread,
    /// Every account is past the threshold; this one is the least used that is not rejected.
    LastResort,
    /// Taken in turn: a new session under `Distribution::RoundRobin`, or a request with no
    /// session id under any mode but `Off`.
    RoundRobin,
    /// A session placed by the `Distribution::Adaptive` pressure: a new one, or one idle
    /// long enough to be placed again.
    Adaptive,
    /// A new session placed by `Distribution::Adaptive` on an account whose weekly reset is
    /// unknown, so that its window gets learned.
    Discover,
    /// The session had no affinity for this weekly bucket and joined the account one of its
    /// other buckets sits on.
    SiblingBucket,
    /// An API-key account served the request because no subscription could.
    PaidFallback,
    /// The request model matched the API-key account's `direct_models`.
    ModelRoute,
    /// `Distribution::Adaptive` moved a session that was still in use: its account had held
    /// it for at least `REBALANCE_MIN_SECS`, and either its 5-hour window was near the
    /// threshold while this one's is not, or this one's weekly quota resets at least
    /// `REBALANCE_RESET_LEAD` sooner and its pressure is at least `REBALANCE_GAIN` times as
    /// high.
    Rebalanced,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Selection {
    Use {
        account_id: String,
        pool: String,
        reason: SelectReason,
        /// The account the previous request of this (session, weekly bucket) was served by,
        /// when this selection is another one.
        moved_from: Option<String>,
        /// Handed back to `Pool::request_ended` exactly once when this attempt ends,
        /// whatever the outcome (served, failed over, client gone).
        ticket: u64,
    },
    /// The route has signed-in accounts but none can serve now.
    Exhausted {
        retry_at: Option<i64>,
        /// The window that keeps the earliest-returning account out, in the upstream's own
        /// words (`five_hour`, `seven_day`), when known.
        claim: Option<String>,
    },
    /// The only thing keeping the request from a paid account is a daily spend cap.
    SpendCapped {
        scope: CapScope,
        /// The next UTC midnight.
        retry_at: i64,
    },
    /// No enabled, signed-in account belongs to any pool of the route.
    NoAccounts,
}

/// What the caller does with an upstream response.
#[derive(Debug, Clone, PartialEq)]
pub enum Observation {
    /// Relay it to the client.
    Pass,
    /// 429 from a spent quota bucket: the account is benched, retry on another one.
    QuotaExhausted { retry_at: Option<i64> },
    /// 429 from a short-term rate limit: relay it, the account stays in rotation.
    RateLimited,
    /// 401: refresh the token and retry once on the same account.
    Unauthorized,
    /// 403: the upstream refuses this account; never relayed, the request fails over.
    Refused,
    /// 401 on an API-key account: the key is refused. Never refreshed; the request fails over.
    KeyRefused,
    /// 402 on an API-key account: it is benched until `until` (the next UTC midnight); the
    /// request fails over.
    OutOfCredit { until: i64 },
    /// 403 on an API-key account: the caller reads the body. A budget or limit refusal
    /// (`refusal::paid_budget_refusal`) benches the account until the next UTC midnight and
    /// fails over; any other 403 is about the request and is relayed.
    PaidForbidden,
}

/// Longest session id kept in the session table; longer ones are served as requests
/// without a session id.
const MAX_SESSION_ID_LEN: usize = 256;
/// Most sessions the table holds; a new one beyond it drops the idle session seen longest ago.
pub const MAX_SESSIONS: usize = 10_000;
/// A session counts as load on its account while its last request is this recent.
pub const ACTIVE_SESSION_SECS: i64 = 120;
/// `Distribution::Adaptive` counts a session as recent on an account while its last request
/// there is younger than this, or while it has a request running there.
pub const RECENT_SESSION_SECS: i64 = 300;
/// `Distribution::Adaptive` treats as level the candidates whose pressure is at least this
/// share of the highest; among them the fewest recent sessions wins.
pub const ADAPTIVE_LEVEL_SHARE: f64 = 0.8;
/// A session whose last request for a weekly bucket is older than this has most likely
/// lost its prompt cache: under `Distribution::Adaptive` it may be placed again.
pub const IDLE_SESSION_SECS: i64 = 300;
/// An idle session is placed again when the best account's pressure exceeds its own
/// account's by more than this factor.
pub const IDLE_MOVE_GAIN: f64 = 1.2;
/// Under `Distribution::Adaptive` a session stays at least this long on the account it was
/// placed on before it may move for a better pressure.
pub const REBALANCE_MIN_SECS: i64 = 600;
/// A session still in use moves when the best account's weekly pressure is at least this
/// factor of its own account's.
pub const REBALANCE_GAIN: f64 = 2.0;
/// A session still in use moves only to an account whose governing weekly reset comes at
/// least this long before its own account's: only then does the move use quota that would
/// otherwise be lost, and pay for the prompt cache it costs. Two accounts can never each be
/// this far ahead of the other, so a session does not come back while their resets hold.
pub const REBALANCE_RESET_LEAD: i64 = 6 * 3600;
/// How long an `anthropic-ratelimit-unified-status: rejected` keeps the account out at most.
pub const REJECTED_STATUS_SECS: i64 = 1800;
/// `Distribution::Adaptive` passes over an account whose 5-hour utilization is this close
/// to the threshold while a sibling of the same priority is not.
pub const ADAPTIVE_FIVE_HOUR_MARGIN: f64 = 0.10;
/// Bounds of the seconds-to-weekly-reset in the adaptive pressure.
const MIN_PRESSURE_SECS: i64 = 3600;
const MAX_PRESSURE_SECS: i64 = 7 * 86_400;
/// Bench applied by a quota 429 that names no reset and no retry-after.
const DEFAULT_BENCH_SECS: i64 = 300;
/// Longest bench a `retry-after` can ask for: a weekly window.
const MAX_BENCH_SECS: i64 = 7 * 86_400;

/// A pool as seen by one provider: each provider's accounts of a pool rotate on their own.
type PoolKey = (Provider, String);

/// Where one weekly bucket of a session sits.
#[derive(Debug, Clone)]
struct Pin {
    account_id: String,
    pool: String,
    reason: SelectReason,
    first_seen_at: i64,
    /// When the pin took `account_id`: set when it is made and each time its account changes.
    placed_at: i64,
    last_seen_at: i64,
    requests: u64,
}

/// Which account served a (session, weekly bucket), kept apart from the pin so that a move
/// is still seen as one after the pin was dropped (bench, sign-out).
#[derive(Debug, Clone)]
struct Served {
    /// The account of the latest attempt that served or is still running.
    last: String,
    /// The account of the request before the one now being placed: captured on its first
    /// attempt, compared against on every attempt of it.
    before: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Session {
    pins: BTreeMap<WeeklyBucket, Pin>,
    served: BTreeMap<WeeklyBucket, Served>,
    last_seen_at: i64,
}

/// One attempt running on an account.
#[derive(Debug, Clone)]
struct InFlight {
    account_id: String,
    session_id: Option<String>,
    bucket: WeeklyBucket,
    /// `Served::last` of the (session, bucket) before this attempt took it over; it is put
    /// back when the attempt ends without serving.
    prior_last: Option<String>,
}

/// What weighs on an account when new sessions are placed.
#[derive(Debug, Clone, Copy, Default)]
struct Load {
    /// Sessions seen there within `ACTIVE_SESSION_SECS`, or with a request running there.
    active_sessions: u32,
    /// Sessions seen there within `RECENT_SESSION_SECS`, or with a request running there.
    recent_sessions: u32,
    in_flight: u32,
}

#[derive(Debug, Clone)]
pub struct Pool {
    settings: PoolSettings,
    accounts: Vec<Account>,
    sessions: HashMap<String, Session>,
    /// (provider, pool name) to the account new sessions land on while `Distribution::Off`.
    current: HashMap<PoolKey, String>,
    /// (provider, pool name) to the (name, id) of the account a `Distribution::RoundRobin`
    /// placement took last.
    session_turn: HashMap<PoolKey, (String, String)>,
    /// (provider, pool name) to the (name, id) of the account a request without a session id
    /// took last.
    untagged_turn: HashMap<PoolKey, (String, String)>,
    /// The instant of the last sweep of idle sessions: one sweep per instant is enough.
    swept_at: Option<i64>,
    /// Ticket to the attempt it was handed out for.
    in_flight: HashMap<u64, InFlight>,
    next_ticket: u64,
    /// Today's paid spend per account and per key.
    spend: SpendBook,
}

impl Pool {
    /// The accounts' spend readings go into the spend book; its sums start empty until
    /// `load_spend`.
    pub fn new(settings: PoolSettings, accounts: Vec<Account>) -> Self {
        let mut spend = SpendBook::new();
        for a in &accounts {
            if let Some(r) = a.spend {
                spend.set_spend_reading(&a.id, r);
            }
        }
        Self {
            settings,
            accounts,
            sessions: HashMap::new(),
            current: HashMap::new(),
            session_turn: HashMap::new(),
            untagged_turn: HashMap::new(),
            swept_at: None,
            in_flight: HashMap::new(),
            next_ticket: 1,
            spend,
        }
    }

    pub fn spend_book(&self) -> &SpendBook {
        &self.spend
    }

    /// Replaces today's sums with the ledger's for `day` (`Store::spent_today`).
    pub fn load_spend(&mut self, day: i64, accounts: BTreeMap<String, i64>, keys: BTreeMap<String, i64>) {
        self.spend.load_spend(day, accounts, keys);
    }

    /// Books the paid cost of a request that started at `at` (unix seconds).
    pub fn record_spend(&mut self, account_id: &str, key_id: &str, micros: i64, at: i64) {
        self.spend.record_spend(account_id, key_id, micros, at);
    }

    /// Keeps the account's latest provider-side spend reading, on the account and in the book.
    pub fn set_spend_reading(&mut self, account_id: &str, reading: SpendReading) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == account_id) {
            a.spend = Some(reading);
            self.spend.set_spend_reading(account_id, reading);
        }
    }

    /// The account's spend today: the larger of the booked sum and today's reading.
    pub fn account_spent_today(&self, account_id: &str, now: i64) -> i64 {
        self.spend.account_spent_today(account_id, now)
    }

    /// The key's paid spend today.
    pub fn key_spent_today(&self, key_id: &str, now: i64) -> i64 {
        self.spend.key_spent_today(key_id, now)
    }

    /// Records that the codex account's plan does not serve `model`, from `now`.
    pub fn deny_model(&mut self, account_id: &str, model: &str, now: i64) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == account_id) {
            a.quota.model_denied.insert(model.to_owned(), now);
        }
    }

    pub fn settings(&self) -> &PoolSettings {
        &self.settings
    }

    pub fn set_settings(&mut self, settings: PoolSettings) {
        self.settings = settings;
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    /// Inserts the account, or replaces the one with the same id. A replaced account keeps
    /// its session affinities.
    pub fn upsert_account(&mut self, account: Account) {
        if let Some(r) = account.spend {
            self.spend.set_spend_reading(&account.id, r);
        }
        match self.accounts.iter_mut().find(|a| a.id == account.id) {
            Some(slot) => *slot = account,
            None => self.accounts.push(account),
        }
    }

    /// Restores session affinities from the ledger: each (session, weekly bucket) is pinned
    /// to the account of its latest served request and recorded as served by it, so that
    /// sessions stay where they were across a restart and a later move is seen as one.
    /// Seeds idle past the session TTL, of an unknown account, or with an invalid session id
    /// are skipped; the newest win, and the table keeps its bound.
    pub fn seed_sessions(&mut self, seeds: &[SessionSeed], now: i64) {
        let ttl = self.settings.session_ttl_secs;
        let mut ordered: Vec<&SessionSeed> = seeds
            .iter()
            .filter(|s| now.saturating_sub(s.at) <= ttl && valid_session(Some(&s.session_id)).is_some())
            .collect();
        ordered.sort_by_key(|s| s.at);
        for seed in ordered {
            let Some(account) = self.account(&seed.account_id) else { continue };
            let pool = match &seed.pool {
                Some(p) if account.pools.contains(p) => p.clone(),
                _ => match account.pools.first() {
                    Some(p) => p.clone(),
                    None => continue,
                },
            };
            let bucket = WeeklyBucket::for_model(seed.model.as_deref());
            if !self.sessions.contains_key(&seed.session_id) {
                self.make_room();
            }
            let s = self.sessions.entry(seed.session_id.clone()).or_default();
            s.last_seen_at = s.last_seen_at.max(seed.at);
            if s.pins.get(&bucket).is_some_and(|p| p.last_seen_at > seed.at) {
                continue;
            }
            let first_seen_at = s.pins.get(&bucket).map_or(seed.at, |p| p.first_seen_at.min(seed.at));
            let requests = s.pins.get(&bucket).map_or(0, |p| p.requests).saturating_add(1);
            s.pins.insert(
                bucket,
                Pin {
                    account_id: seed.account_id.clone(),
                    pool,
                    reason: SelectReason::SessionAffinity,
                    first_seen_at,
                    placed_at: seed.at,
                    last_seen_at: seed.at,
                    requests,
                },
            );
            s.served.insert(bucket, Served { last: seed.account_id.clone(), before: None });
        }
    }

    /// Removes the account and every session affinity pointing at it.
    pub fn remove_account(&mut self, id: &str) {
        self.accounts.retain(|a| a.id != id);
        self.spend.forget_account(id);
        self.forget_account(id);
    }

    /// Picks the account for one request and records the session affinity.
    ///
    /// Only accounts `eligible` for the request take part, in tiers:
    /// 1. API-key accounts whose `direct_models` match the request model (`ModelRoute`);
    /// 2. the subscription (oauth) accounts: the session's pin for the request's weekly
    ///    bucket while its account is usable, unless `Distribution::Adaptive` moves it (see
    ///    `rebalance`); the accounts its other buckets sit on when
    ///    they have room; a new placement by the distribution mode, pool by pool; the last
    ///    resort;
    /// 3. the other API-key accounts (`PaidFallback`), only when no subscription can serve.
    ///
    /// When none serves: `Exhausted` while an eligible account is signed in, `SpendCapped`
    /// when no subscription is in the route and only daily caps keep the API-key accounts
    /// out, `NoAccounts` otherwise.
    pub fn select(&mut self, ctx: &SelectCtx<'_>) -> Selection {
        self.prune(ctx.now);
        let family = block_key(ctx.provider, ctx.model);
        if let Some(sel) = self.select_paid(ctx, family, true) {
            return sel;
        }
        let subscription = self.select_subscription(ctx, family);
        if matches!(subscription, Selection::Use { .. }) {
            return subscription;
        }
        if let Some(sel) = self.select_paid(ctx, family, false) {
            return sel;
        }
        self.unserved(ctx, family, subscription)
    }

    /// The subscription tier of `select`.
    fn select_subscription(&mut self, ctx: &SelectCtx<'_>, family: Option<&str>) -> Selection {
        let now = ctx.now;
        let bucket = WeeklyBucket::for_model(ctx.model);
        let session = valid_session(ctx.session_id);
        let threshold = self.settings.switch_threshold;

        if let Some(sid) = session {
            let pins = self.sessions.get(sid).map(|s| s.pins.clone()).unwrap_or_default();
            if let Some(pin) = pins.get(&bucket) {
                if let Some((i, pool)) = self.keep(&pin.account_id, &pin.pool, ctx, family, false) {
                    if self.settings.distribute_sessions == Distribution::Adaptive
                        && let Some((j, to, reason)) = self.rebalance(ctx, family, sid, bucket, pin, i)
                    {
                        return self.use_account(j, &to, reason, ctx);
                    }
                    return self.use_account(i, &pool, SelectReason::SessionAffinity, ctx);
                }
            } else {
                let mut siblings: Vec<&Pin> = pins.values().collect();
                siblings.sort_by_key(|p| std::cmp::Reverse(p.last_seen_at));
                for pin in siblings {
                    if let Some((i, pool)) = self.keep(&pin.account_id, &pin.pool, ctx, family, true) {
                        return self.use_account(i, &pool, SelectReason::SiblingBucket, ctx);
                    }
                }
            }
        }

        for pool in ctx.route {
            let room: Vec<usize> =
                self.candidates(pool, ctx).filter(|&i| has_room(&self.accounts[i], family, now, threshold)).collect();
            let Some(top) = room.iter().map(|&i| self.accounts[i].priority).min() else { continue };
            let room: Vec<usize> = room.into_iter().filter(|&i| self.accounts[i].priority == top).collect();
            let (i, reason) = self.place(ctx.provider, pool, &room, session, family, now);
            return self.use_account(i, pool, reason, ctx);
        }

        // Past the threshold everywhere: the pool's current account, else the least loaded
        // one that still serves.
        for pool in ctx.route {
            let usable_here: Vec<usize> =
                self.candidates(pool, ctx).filter(|&i| usable(&self.accounts[i], family, now)).collect();
            if let Some(i) = self
                .current
                .get(&(ctx.provider, pool.clone()))
                .and_then(|id| usable_here.iter().copied().find(|&i| &self.accounts[i].id == id))
            {
                return self.use_account(i, pool, SelectReason::Current, ctx);
            }
            let pick = usable_here.iter().copied().min_by(|&x, &y| {
                let (a, b) = (&self.accounts[x], &self.accounts[y]);
                load(a, family, now)
                    .total_cmp(&load(b, family, now))
                    .then(a.priority.cmp(&b.priority))
                    .then(a.name.cmp(&b.name))
                    .then(a.id.cmp(&b.id))
            });
            if let Some(i) = pick {
                return self.use_account(i, pool, SelectReason::LastResort, ctx);
            }
        }

        let in_route: Vec<&Account> =
            self.accounts.iter().filter(|a| signed_in(a) && self.subscription_eligible(a, ctx)).collect();
        if in_route.is_empty() {
            return Selection::NoAccounts;
        }
        let first = in_route
            .iter()
            .filter_map(|a| bench_end(a, family, now).flatten().map(|end| (end, *a)))
            .min_by_key(|&(end, a)| (end, a.name.as_str(), a.id.as_str()));
        match first {
            Some((end, a)) => Selection::Exhausted { retry_at: Some(end), claim: bench_claim(a, family, end, now) },
            None => Selection::Exhausted { retry_at: None, claim: None },
        }
    }

    /// The paid tier of `select`: the signed-in, usable API-key accounts eligible for the
    /// request and not yet tried, only those whose `direct_models` match when `direct`. The
    /// account the session's pin already points at goes first; otherwise route order, then
    /// priority, the least spent today, name and id. `None` when there is none.
    fn select_paid(&mut self, ctx: &SelectCtx<'_>, family: Option<&str>, direct: bool) -> Option<Selection> {
        if ctx.provider != Provider::Anthropic || !ctx.inference || !ctx.allow_paid {
            return None;
        }
        let now = ctx.now;
        let cands: Vec<usize> = self
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                a.kind == AccountKind::ApiKey
                    && !ctx.exclude.contains(&a.id)
                    && usable(a, family, now)
                    && eligible(a, ctx, &self.spend)
                    && (!direct || a.api.as_ref().is_some_and(|api| routes_directly(api, ctx.model)))
            })
            .map(|(i, _)| i)
            .collect();
        if cands.is_empty() {
            return None;
        }
        let reason = if direct { SelectReason::ModelRoute } else { SelectReason::PaidFallback };
        let carries = |i: usize, p: &str| self.accounts[i].pools.iter().any(|q| q == p);
        if let Some(pin) = valid_session(ctx.session_id)
            .and_then(|sid| self.sessions.get(sid))
            .and_then(|s| s.pins.get(&WeeklyBucket::for_model(ctx.model)))
            && let Some(i) = cands.iter().copied().find(|&i| self.accounts[i].id == pin.account_id)
        {
            let pool = if ctx.route.contains(&pin.pool) && carries(i, &pin.pool) {
                Some(pin.pool.clone())
            } else {
                ctx.route.iter().find(|p| carries(i, p)).cloned()
            };
            if let Some(pool) = pool {
                return Some(self.use_account(i, &pool, reason, ctx));
            }
        }
        for pool in ctx.route {
            let pick = cands.iter().copied().filter(|&i| carries(i, pool)).min_by(|&x, &y| {
                let (a, b) = (&self.accounts[x], &self.accounts[y]);
                a.priority
                    .cmp(&b.priority)
                    .then(self.spend.account_spent_today(&a.id, now).cmp(&self.spend.account_spent_today(&b.id, now)))
                    .then(a.name.cmp(&b.name))
                    .then(a.id.cmp(&b.id))
            });
            if let Some(i) = pick {
                return Some(self.use_account(i, pool, reason, ctx));
            }
        }
        None
    }

    /// What `select` answers when no tier served, from the subscription tier's answer.
    fn unserved(&self, ctx: &SelectCtx<'_>, family: Option<&str>, subscription: Selection) -> Selection {
        let now = ctx.now;
        let paid: Vec<&Account> = self
            .accounts
            .iter()
            .filter(|a| a.kind == AccountKind::ApiKey && signed_in(a) && eligible(a, ctx, &self.spend))
            .collect();
        let paid_retry = paid.iter().filter_map(|a| bench_end(a, family, now).flatten()).min();
        match subscription {
            // A paid account returning first is kept out by a daily bench, not by a window.
            Selection::Exhausted { retry_at, claim } => match (retry_at, paid_retry) {
                (Some(a), Some(b)) if b < a => Selection::Exhausted { retry_at: Some(b), claim: None },
                (None, Some(b)) => Selection::Exhausted { retry_at: Some(b), claim: None },
                _ => Selection::Exhausted { retry_at, claim },
            },
            _ if !paid.is_empty() => Selection::Exhausted { retry_at: paid_retry, claim: None },
            _ => match self.spend_capped(ctx) {
                Some(scope) => Selection::SpendCapped { scope, retry_at: next_utc_midnight(now) },
                None => Selection::NoAccounts,
            },
        }
    }

    /// Whose cap keeps out the signed-in API-key accounts that would be eligible without
    /// daily caps: the key's when it has none left, else the accounts'. `None` when no such
    /// account exists.
    fn spend_capped(&self, ctx: &SelectCtx<'_>) -> Option<CapScope> {
        let uncapped = SelectCtx { key_paid_remaining: None, ..ctx.clone() };
        let nothing_spent = SpendBook::new();
        let capped = self
            .accounts
            .iter()
            .any(|a| a.kind == AccountKind::ApiKey && signed_in(a) && eligible(a, &uncapped, &nothing_spent));
        if !capped {
            return None;
        }
        Some(if ctx.key_paid_remaining.is_some_and(|left| left <= 0) { CapScope::Key } else { CapScope::Account })
    }

    /// A subscription (oauth) account `eligible` for the request.
    fn subscription_eligible(&self, a: &Account, ctx: &SelectCtx<'_>) -> bool {
        a.kind == AccountKind::Oauth && eligible(a, ctx, &self.spend)
    }

    /// Feeds one upstream response back and says what to do with it. `model` is the
    /// request model. Each account type reads only its own signals:
    /// - anthropic/oauth: the unified rate-limit headers; a quota 429 benches the account;
    ///   a served response also clears a `rejected` unified status;
    /// - codex: the `x-codex-*` headers; a 429 with a spent window benches the account, one
    ///   with only a named family spent blocks `model` until that family's reset;
    /// - api_key: the status alone, never a rate-limit header the backend may relay; a 402
    ///   benches the account until the next UTC midnight.
    ///
    /// A served response (status below 400) clears the account's refusal.
    pub fn observe(
        &mut self,
        account_id: &str,
        status: u16,
        headers: &HeaderMap,
        model: Option<&str>,
        now: i64,
    ) -> Observation {
        let Some(account) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return Observation::Pass;
        };
        if status < 400 {
            account.refusal = None;
        }
        let observation = match (account.kind, account.provider) {
            (AccountKind::ApiKey, _) => observe_paid(account, status, now),
            (AccountKind::Oauth, Provider::Codex) => observe_codex(account, status, headers, model, now),
            (AccountKind::Oauth, Provider::Anthropic) => observe_anthropic(account, status, headers, now),
        };
        if matches!(observation, Observation::OutOfCredit { .. }) {
            self.forget_account(account_id);
        }
        observation
    }

    /// Keeps the account out of rotation until `until` (it stays signed in) and drops its
    /// session affinities. A longer bench already in place is kept.
    pub fn bench(&mut self, account_id: &str, until: i64) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == account_id) {
            a.quota.blocked_until = Some(a.quota.blocked_until.map_or(until, |t| t.max(until)));
        }
        self.forget_account(account_id);
    }

    /// Drops the session affinities pointing at the account, and its place as a pool's
    /// current account.
    pub fn forget_sessions(&mut self, account_id: &str) {
        self.forget_account(account_id);
    }

    /// Marks the account as needing a new sign-in and drops its session affinities.
    pub fn mark_needs_login(&mut self, account_id: &str) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == account_id) {
            a.status = AccountStatus::NeedsLogin;
        }
        self.forget_account(account_id);
    }

    /// Ends the attempt `ticket` was handed out for; `served` says whether the account
    /// answered it with a status below 400. An attempt that did not serve leaves the
    /// (session, bucket) recorded as served by the account it was on before. An unknown or
    /// already ended ticket is ignored.
    pub fn request_ended(&mut self, ticket: u64, now: i64, served: bool) {
        let Some(ended) = self.in_flight.remove(&ticket) else { return };
        let Some(s) = ended.session_id.as_deref().and_then(|sid| self.sessions.get_mut(sid)) else { return };
        if !served && s.served.get(&ended.bucket).is_some_and(|v| v.last == ended.account_id) {
            match ended.prior_last {
                Some(prior) => {
                    if let Some(v) = s.served.get_mut(&ended.bucket) {
                        v.last = prior;
                    }
                }
                None => {
                    s.served.remove(&ended.bucket);
                }
            }
        }
        if let Some(pin) = s.pins.get_mut(&ended.bucket)
            && pin.account_id == ended.account_id
        {
            pin.last_seen_at = pin.last_seen_at.max(now);
            s.last_seen_at = s.last_seen_at.max(now);
        }
    }

    /// Attempts running on the account now.
    pub fn in_flight(&self, account_id: &str) -> u32 {
        let n = self.in_flight.values().filter(|f| f.account_id == account_id).count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Applies a quota probe's readings field by field, as a response's headers would be.
    pub fn apply_usage_report(&mut self, account_id: &str, report: &UsageReport, now: i64) {
        let Some(account) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        let q = &mut account.quota;
        if let Some(w) = &report.five_hour {
            merge_probed(&mut q.five_hour, w);
        }
        if let Some(w) = &report.seven_day {
            merge_probed(&mut q.seven_day, w);
        }
        for (name, w) in &report.scoped_weekly {
            merge_probed(q.extra.entry(name.clone()).or_default(), w);
        }
        let five_hour_reset = report.five_hour.as_ref().is_some_and(|w| w.resets_at.is_some());
        if five_hour_reset || report.session_listed {
            q.session_window = Some(true);
        } else if report.limits_listed && report.seven_day.as_ref().is_some_and(|w| w.utilization.is_some()) {
            q.session_window = Some(false);
        }
        drop_unanchored_five_hour(q);
        q.updated_at = Some(now);
    }

    /// Records the outcome of the account's last quota probe.
    pub fn record_probe(&mut self, account_id: &str, record: ProbeRecord) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == account_id) {
            a.last_probe = Some(record);
        }
    }

    /// Sets or clears what the upstream said when it last refused the account.
    pub fn set_refusal(&mut self, account_id: &str, refusal: Option<AccountRefusal>) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == account_id) {
            a.refusal = refusal;
        }
    }

    /// Whether the account can take a request for `model` at `now`: enabled, signed in,
    /// not benched, not rejected by the upstream.
    pub fn is_usable(&self, account_id: &str, model: Option<&str>, now: i64) -> bool {
        self.account(account_id).is_some_and(|a| usable(a, block_key(a.provider, model), now))
    }

    /// One row per (session, weekly bucket) affinity seen within the TTL or with a request
    /// in flight, most recent first.
    pub fn sessions(&self, now: i64) -> Vec<SessionView> {
        let ttl = self.settings.session_ttl_secs;
        let mut out: Vec<SessionView> = Vec::new();
        for (id, s) in &self.sessions {
            for (&bucket, pin) in &s.pins {
                let in_flight = self
                    .in_flight
                    .values()
                    .filter(|f| f.session_id.as_deref() == Some(id.as_str()) && f.bucket == bucket)
                    .count();
                if in_flight == 0 && now.saturating_sub(pin.last_seen_at) > ttl {
                    continue;
                }
                out.push(SessionView {
                    session_id: id.clone(),
                    bucket,
                    account_id: pin.account_id.clone(),
                    pool: pin.pool.clone(),
                    reason: pin.reason,
                    first_seen_at: pin.first_seen_at,
                    last_seen_at: pin.last_seen_at,
                    requests: pin.requests,
                    in_flight: u32::try_from(in_flight).unwrap_or(u32::MAX),
                });
            }
        }
        out.sort_by(|a, b| {
            b.last_seen_at
                .cmp(&a.last_seen_at)
                .then_with(|| a.session_id.cmp(&b.session_id))
                .then(a.bucket.cmp(&b.bucket))
        });
        out
    }

    /// One view per pool name carried by any account. `keys` is left empty: the caller fills it.
    pub fn pool_views(&self, now: i64) -> Vec<PoolView> {
        let names: BTreeSet<&str> = self.accounts.iter().flat_map(|a| a.pools.iter().map(String::as_str)).collect();
        names
            .into_iter()
            .map(|name| {
                let members: Vec<&Account> =
                    self.accounts.iter().filter(|a| a.pools.iter().any(|p| p == name)).collect();
                let usable_members: Vec<&Account> = members.iter().copied().filter(|a| usable(a, None, now)).collect();
                let mean = |pick: fn(&Account) -> &QuotaWindow| {
                    let known: Vec<f64> =
                        usable_members.iter().filter_map(|a| known_utilization(pick(a), now)).collect();
                    (!known.is_empty()).then(|| known.iter().sum::<f64>() / known.len() as f64)
                };
                PoolView {
                    name: name.to_string(),
                    account_ids: members.iter().map(|a| a.id.clone()).collect(),
                    key_ids: Vec::new(),
                    usable_accounts: u32::try_from(usable_members.len()).unwrap_or(u32::MAX),
                    utilization_5h: mean(|a| &a.quota.five_hour),
                    utilization_7d: mean(|a| &a.quota.seven_day),
                }
            })
            .collect()
    }

    /// The account's state as the admin views show it, with the instant an `Exhausted`
    /// account serves again when known. `None` for an unknown id.
    pub fn account_state(&self, account_id: &str, now: i64) -> Option<(AccountState, Option<i64>)> {
        let a = self.account(account_id)?;
        let state = if !a.enabled {
            (AccountState::Disabled, None)
        } else if a.status == AccountStatus::NeedsLogin {
            (AccountState::NeedsLogin, None)
        } else if let Some(end) = bench_end(a, None, now) {
            (AccountState::Exhausted, end)
        } else if !under_threshold(a, None, now, self.settings.switch_threshold) {
            (AccountState::NearLimit, None)
        } else {
            (AccountState::Ready, None)
        };
        Some(state)
    }

    /// Sessions that count as load on the account: an affinity on it whose last request is
    /// under `ACTIVE_SESSION_SECS` old, or with a request of the session running on it.
    pub fn active_sessions(&self, account_id: &str, now: i64) -> u32 {
        self.loads(now, None).get(account_id).map_or(0, |l| l.active_sessions)
    }

    /// Indices of the signed-in subscription accounts carrying `pool` and eligible for the
    /// request, minus the excluded ones.
    fn candidates<'s>(&'s self, pool: &'s str, ctx: &'s SelectCtx<'_>) -> impl Iterator<Item = usize> + 's {
        self.accounts
            .iter()
            .enumerate()
            .filter(move |(_, a)| {
                signed_in(a)
                    && a.pools.iter().any(|p| p == pool)
                    && !ctx.exclude.contains(&a.id)
                    && self.subscription_eligible(a, ctx)
            })
            .map(|(i, _)| i)
    }

    /// The account a session's affinity points at, with the pool to serve it through, when
    /// the session may stay there: usable for the family (with room when `need_room`), not
    /// excluded, in a pool of the route, and no account of that pool with a strictly lower
    /// priority value has room.
    fn keep(
        &self,
        account_id: &str,
        pool: &str,
        ctx: &SelectCtx<'_>,
        family: Option<&str>,
        need_room: bool,
    ) -> Option<(usize, String)> {
        let now = ctx.now;
        let threshold = self.settings.switch_threshold;
        let i = self.accounts.iter().position(|a| a.id == account_id)?;
        let a = &self.accounts[i];
        if ctx.exclude.contains(&a.id) || !usable(a, family, now) || !self.subscription_eligible(a, ctx) {
            return None;
        }
        if need_room && !has_room(a, family, now, threshold) {
            return None;
        }
        let carries = |p: &str| a.pools.iter().any(|q| q == p);
        let pool = if ctx.route.iter().any(|p| p == pool) && carries(pool) {
            pool.to_string()
        } else {
            ctx.route.iter().find(|p| carries(p))?.clone()
        };
        let outranked = self
            .candidates(&pool, ctx)
            .any(|j| self.accounts[j].priority < a.priority && has_room(&self.accounts[j], family, now, threshold));
        (!outranked).then_some((i, pool))
    }

    /// Picks among `room` (non-empty, every account of the same priority, all with room)
    /// by the distribution mode.
    fn place(
        &mut self,
        provider: Provider,
        pool: &str,
        room: &[usize],
        session: Option<&str>,
        family: Option<&str>,
        now: i64,
    ) -> (usize, SelectReason) {
        let key: PoolKey = (provider, pool.to_string());
        match (self.settings.distribute_sessions, session.is_some()) {
            (Distribution::Off, _) => {
                if let Some(i) =
                    self.current.get(&key).and_then(|id| room.iter().copied().find(|&i| &self.accounts[i].id == id))
                {
                    return (i, SelectReason::Current);
                }
                let pick = room
                    .iter()
                    .copied()
                    .min_by(|&x, &y| {
                        let (a, b) = (&self.accounts[x], &self.accounts[y]);
                        reset_key(a, family, now)
                            .cmp(&reset_key(b, family, now))
                            .then(load(a, family, now).total_cmp(&load(b, family, now)))
                            .then(a.name.cmp(&b.name))
                            .then(a.id.cmp(&b.id))
                    })
                    .unwrap_or(room[0]);
                self.current.insert(key, self.accounts[pick].id.clone());
                (pick, SelectReason::Rotated)
            }
            (_, false) => (take_turn(&mut self.untagged_turn, &self.accounts, key, room), SelectReason::RoundRobin),
            (Distribution::Even, true) => {
                (self.even(room, family, now, &self.loads(now, session)), SelectReason::Spread)
            }
            (Distribution::RoundRobin, true) => {
                (take_turn(&mut self.session_turn, &self.accounts, key, room), SelectReason::RoundRobin)
            }
            (Distribution::Adaptive, true) => self.adaptive(room, family, now, &self.loads(now, session), true),
        }
    }

    /// Fewest active sessions, then fewest in flight, then soonest weekly reset (unknown
    /// first), then name and id.
    fn even(&self, room: &[usize], family: Option<&str>, now: i64, loads: &HashMap<String, Load>) -> usize {
        let load_of = |a: &Account| loads.get(&a.id).copied().unwrap_or_default();
        room.iter()
            .copied()
            .min_by(|&x, &y| {
                let (a, b) = (&self.accounts[x], &self.accounts[y]);
                let (la, lb) = (load_of(a), load_of(b));
                la.active_sessions
                    .cmp(&lb.active_sessions)
                    .then(la.in_flight.cmp(&lb.in_flight))
                    .then(reset_key(a, family, now).cmp(&reset_key(b, family, now)))
                    .then(a.name.cmp(&b.name))
                    .then(a.id.cmp(&b.id))
            })
            .unwrap_or(room[0])
    }

    /// The weekly quota that would be lost soonest goes first, weighted by plan size, with
    /// the 5-hour window respected.
    ///
    /// Accounts within `ADAPTIVE_FIVE_HOUR_MARGIN` of the threshold on their 5-hour window are
    /// passed over while another is not; with `discover`, an account whose weekly reset is
    /// unknown and that has no active session is taken to learn it (`Discover`). Otherwise the
    /// candidates whose
    /// `pressure` is at least `ADAPTIVE_LEVEL_SHARE` of the highest are level, and among them
    /// the fewest recent sessions wins, then the fewest requests in flight, the higher
    /// pressure, the soonest weekly reset (unknown first), name and id. When no pressure is
    /// above 0, `even` decides (`Spread`).
    fn adaptive(
        &self,
        room: &[usize],
        family: Option<&str>,
        now: i64,
        loads: &HashMap<String, Load>,
        discover: bool,
    ) -> (usize, SelectReason) {
        let threshold = self.settings.switch_threshold;
        let near = |i: usize| {
            five_hour_utilization(&self.accounts[i], now).is_some_and(|u| u >= threshold - ADAPTIVE_FIVE_HOUR_MARGIN)
        };
        let clear: Vec<usize> = room.iter().copied().filter(|&i| !near(i)).collect();
        let cands: &[usize] = if clear.is_empty() { room } else { &clear };
        let load_of = |a: &Account| loads.get(&a.id).copied().unwrap_or_default();

        let discover = cands
            .iter()
            .copied()
            .filter(|_| discover)
            .filter(|&i| {
                let a = &self.accounts[i];
                weekly(a, family, now).1.is_none() && load_of(a).active_sessions == 0
            })
            .min_by(|&x, &y| {
                let (a, b) = (&self.accounts[x], &self.accounts[y]);
                a.name.cmp(&b.name).then(a.id.cmp(&b.id))
            });
        if let Some(i) = discover {
            return (i, SelectReason::Discover);
        }

        let pressures: Vec<(usize, f64)> =
            cands.iter().map(|&i| (i, pressure(&self.accounts[i], family, now, threshold))).collect();
        let top = pressures.iter().map(|&(_, p)| p).fold(0.0, f64::max);
        if top <= 0.0 {
            return (self.even(cands, family, now, loads), SelectReason::Spread);
        }
        let floor = top * ADAPTIVE_LEVEL_SHARE;
        let best = pressures.iter().copied().filter(|&(_, p)| p >= floor).min_by(|&(x, px), &(y, py)| {
            let (a, b) = (&self.accounts[x], &self.accounts[y]);
            let (la, lb) = (load_of(a), load_of(b));
            la.recent_sessions
                .cmp(&lb.recent_sessions)
                .then(la.in_flight.cmp(&lb.in_flight))
                .then(py.total_cmp(&px))
                .then(reset_key(a, family, now).cmp(&reset_key(b, family, now)))
                .then(a.name.cmp(&b.name))
                .then(a.id.cmp(&b.id))
        });
        match best {
            Some((i, _)) => (i, SelectReason::Adaptive),
            None => (self.even(cands, family, now, loads), SelectReason::Spread),
        }
    }

    /// Where `Distribution::Adaptive` would move the session `sid`: the first pool of the route
    /// with an account with room, its lowest priority value, then `adaptive` without its
    /// `Discover` step (an account is not learned by moving a session there), the session's own
    /// requests left out of the counts. Changes nothing.
    fn adaptive_target(
        &self,
        ctx: &SelectCtx<'_>,
        family: Option<&str>,
        sid: &str,
    ) -> Option<(usize, String, SelectReason)> {
        let now = ctx.now;
        let threshold = self.settings.switch_threshold;
        let loads = self.loads(now, Some(sid));
        for pool in ctx.route {
            let room: Vec<usize> =
                self.candidates(pool, ctx).filter(|&i| has_room(&self.accounts[i], family, now, threshold)).collect();
            let Some(top) = room.iter().map(|&i| self.accounts[i].priority).min() else { continue };
            let room: Vec<usize> = room.into_iter().filter(|&i| self.accounts[i].priority == top).collect();
            let (i, reason) = self.adaptive(&room, family, now, &loads, false);
            return Some((i, pool.clone(), reason));
        }
        None
    }

    /// Whether `Distribution::Adaptive` moves the session `sid`, whose pin for `bucket` sits
    /// on the account at `current`, and where to. Only a pin that has held its account for
    /// at least `REBALANCE_MIN_SECS`, on an account that still has room, moves:
    /// - idle (its last request for the bucket older than `IDLE_SESSION_SECS`, none running),
    ///   its prompt cache most likely gone, it is placed again as a new session would be when
    ///   that account's pressure exceeds `IDLE_MOVE_GAIN` times its own; the reason is the
    ///   placement's;
    /// - otherwise, with the reason `Rebalanced`, when its account's 5-hour utilization is
    ///   within `ADAPTIVE_FIVE_HOUR_MARGIN` of the threshold and the target's is not;
    /// - or when the target's weekly reset comes at least `REBALANCE_RESET_LEAD` before its
    ///   own account's, and the target's pressure is at least `REBALANCE_GAIN` times its own
    ///   both with and without the 5-hour factor: a 5-hour window, which comes and goes
    ///   within hours, neither starts such a move nor makes one that an idle placement would
    ///   undo.
    ///
    /// Requests of the session already running stay where they are.
    fn rebalance(
        &self,
        ctx: &SelectCtx<'_>,
        family: Option<&str>,
        sid: &str,
        bucket: WeeklyBucket,
        pin: &Pin,
        current: usize,
    ) -> Option<(usize, String, SelectReason)> {
        let now = ctx.now;
        let threshold = self.settings.switch_threshold;
        if now.saturating_sub(pin.placed_at) < REBALANCE_MIN_SECS
            || !has_room(&self.accounts[current], family, now, threshold)
        {
            return None;
        }
        let (target, pool, reason) = self.adaptive_target(ctx, family, sid)?;
        if target == current {
            return None;
        }
        let here = pressure(&self.accounts[current], family, now, threshold);
        let there = pressure(&self.accounts[target], family, now, threshold);
        if there <= 0.0 {
            return None;
        }
        let running = self.in_flight.values().any(|f| f.session_id.as_deref() == Some(sid) && f.bucket == bucket);
        let idle = !running && now.saturating_sub(pin.last_seen_at) > IDLE_SESSION_SECS;
        if idle && there > here * IDLE_MOVE_GAIN {
            return Some((target, pool, reason));
        }
        let (from, to) = (&self.accounts[current], &self.accounts[target]);
        let near =
            |a: &Account| five_hour_utilization(a, now).is_some_and(|u| u >= threshold - ADAPTIVE_FIVE_HOUR_MARGIN);
        if near(from) && !near(to) {
            return Some((target, pool, SelectReason::Rebalanced));
        }
        let reset_of = |a: &Account| weekly(a, family, now).1.unwrap_or(now.saturating_add(MAX_PRESSURE_SECS));
        let lead =
            weekly(to, family, now).1.is_some() && reset_of(from).saturating_sub(reset_of(to)) >= REBALANCE_RESET_LEAD;
        let weekly_gain = weekly_pressure(to, family, now, threshold)
            >= weekly_pressure(from, family, now, threshold) * REBALANCE_GAIN;
        let gain = there >= here * REBALANCE_GAIN;
        (lead && weekly_gain && gain).then_some((target, pool, SelectReason::Rebalanced))
    }

    /// Active and recent sessions and attempts in flight per account id, not counting the
    /// session `skip`. A session counts once per account, on the accounts its pins point at
    /// and those its running requests are on.
    fn loads(&self, now: i64, skip: Option<&str>) -> HashMap<String, Load> {
        let mut out: HashMap<String, Load> = HashMap::new();
        let mut running: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for f in self.in_flight.values() {
            out.entry(f.account_id.clone()).or_default().in_flight += 1;
            if let Some(sid) = f.session_id.as_deref() {
                running.entry(sid).or_default().insert(f.account_id.as_str());
            }
        }
        let empty = BTreeSet::new();
        for (sid, s) in &self.sessions {
            if Some(sid.as_str()) == skip {
                continue;
            }
            let runs = running.get(sid.as_str()).unwrap_or(&empty);
            let seen_within = |secs: i64| -> BTreeSet<&str> {
                s.pins
                    .values()
                    .filter(|p| now.saturating_sub(p.last_seen_at) < secs || runs.contains(p.account_id.as_str()))
                    .map(|p| p.account_id.as_str())
                    .collect()
            };
            for account in seen_within(ACTIVE_SESSION_SECS) {
                out.entry(account.to_string()).or_default().active_sessions += 1;
            }
            let mut recent = seen_within(RECENT_SESSION_SECS);
            recent.extend(runs.iter().copied());
            for account in recent {
                out.entry(account.to_string()).or_default().recent_sessions += 1;
            }
        }
        out
    }

    /// Forgets affinities idle past the TTL with nothing in flight, and sessions left with
    /// nothing to remember.
    fn prune(&mut self, now: i64) {
        if self.swept_at == Some(now) {
            return;
        }
        self.swept_at = Some(now);
        let ttl = self.settings.session_ttl_secs;
        let running: HashSet<(&str, WeeklyBucket)> =
            self.in_flight.values().filter_map(|f| f.session_id.as_deref().map(|s| (s, f.bucket))).collect();
        let busy: HashSet<&str> = running.iter().map(|&(s, _)| s).collect();
        self.sessions.retain(|sid, s| {
            let idle = |at: i64| now.saturating_sub(at) > ttl;
            s.pins.retain(|&b, p| !idle(p.last_seen_at) || running.contains(&(sid.as_str(), b)));
            if idle(s.last_seen_at) && !busy.contains(sid.as_str()) {
                s.served.clear();
            }
            !s.pins.is_empty() || !s.served.is_empty()
        });
    }

    /// Makes space for one more session: the idle session seen longest ago goes, or the
    /// oldest one when every session has a request in flight.
    fn make_room(&mut self) {
        if self.sessions.len() < MAX_SESSIONS {
            return;
        }
        let running: HashSet<&str> = self.in_flight.values().filter_map(|f| f.session_id.as_deref()).collect();
        let oldest = |idle_only: bool| {
            self.sessions
                .iter()
                .filter(|(sid, _)| !idle_only || !running.contains(sid.as_str()))
                .min_by(|(ia, a), (ib, b)| a.last_seen_at.cmp(&b.last_seen_at).then_with(|| ia.cmp(ib)))
                .map(|(sid, _)| sid.clone())
        };
        if let Some(sid) = oldest(true).or_else(|| oldest(false)) {
            self.sessions.remove(&sid);
        }
    }

    fn use_account(&mut self, index: usize, pool: &str, reason: SelectReason, ctx: &SelectCtx<'_>) -> Selection {
        let now = ctx.now;
        let bucket = WeeklyBucket::for_model(ctx.model);
        let session_id = valid_session(ctx.session_id);
        // A model routed to a paid account leaves the session's subscription pin where it is,
        // so the session's other requests keep their account and its prompt cache.
        let keeps_pin = reason == SelectReason::ModelRoute
            && session_id
                .and_then(|sid| self.sessions.get(sid))
                .and_then(|s| s.pins.get(&bucket))
                .and_then(|p| self.account(&p.account_id))
                .is_some_and(|a| a.kind == AccountKind::Oauth);
        let account = &mut self.accounts[index];
        account.last_used_at = Some(now);
        let account_id = account.id.clone();
        let mut moved_from = None;
        let mut prior_last = None;
        if let Some(sid) = session_id {
            if !self.sessions.contains_key(sid) {
                self.make_room();
            }
            let s = self.sessions.entry(sid.to_string()).or_default();
            s.last_seen_at = now;
            let previous = s.served.get(&bucket).map(|v| v.last.clone());
            prior_last.clone_from(&previous);
            let served = s.served.entry(bucket).or_insert_with(|| Served { last: account_id.clone(), before: None });
            if ctx.exclude.is_empty() {
                served.before = previous;
            }
            moved_from = served.before.clone().filter(|b| *b != account_id);
            served.last.clone_from(&account_id);
            if keeps_pin {
                if let Some(pin) = s.pins.get_mut(&bucket) {
                    pin.last_seen_at = now;
                }
            } else {
                let pin = s.pins.entry(bucket).or_insert_with(|| Pin {
                    account_id: account_id.clone(),
                    pool: pool.to_string(),
                    reason,
                    first_seen_at: now,
                    placed_at: now,
                    last_seen_at: now,
                    requests: 0,
                });
                if pin.account_id != account_id {
                    pin.placed_at = now;
                }
                pin.account_id.clone_from(&account_id);
                pin.pool = pool.to_string();
                pin.reason = reason;
                pin.last_seen_at = now;
                pin.requests = pin.requests.saturating_add(1);
            }
        }
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.in_flight.insert(
            ticket,
            InFlight { account_id: account_id.clone(), session_id: session_id.map(str::to_owned), bucket, prior_last },
        );
        Selection::Use { account_id, pool: pool.to_string(), reason, moved_from, ticket }
    }

    fn forget_account(&mut self, id: &str) {
        for s in self.sessions.values_mut() {
            s.pins.retain(|_, p| p.account_id != id);
        }
        self.current.retain(|_, a| a != id);
    }
}

const FABLE: &str = "fable";

/// The key of `QuotaState::model_blocked_until` a request model falls under: its family
/// (`quota::model_family`) on Anthropic, the model itself on Codex.
fn block_key(provider: Provider, model: Option<&str>) -> Option<&str> {
    match provider {
        Provider::Anthropic => model.and_then(model_family),
        Provider::Codex => model,
    }
}

/// A session id the table keeps; anything else is served as a request without one.
fn valid_session(id: Option<&str>) -> Option<&str> {
    id.filter(|s| !s.is_empty() && s.len() <= MAX_SESSION_ID_LEN)
}

/// Takes the account after the (name, id) `turns` holds for `pool`, in (name, id) order,
/// wrapping. The position holds even when that account has left since.
fn take_turn(
    turns: &mut HashMap<PoolKey, (String, String)>,
    accounts: &[Account],
    pool: PoolKey,
    room: &[usize],
) -> usize {
    let key = |i: usize| (accounts[i].name.as_str(), accounts[i].id.as_str());
    let mut order: Vec<usize> = room.to_vec();
    order.sort_by(|&x, &y| key(x).cmp(&key(y)));
    let next = turns
        .get(&pool)
        .and_then(|(name, id)| order.iter().copied().find(|&i| key(i) > (name.as_str(), id.as_str())))
        .unwrap_or(order[0]);
    turns.insert(pool, (accounts[next].name.clone(), accounts[next].id.clone()));
    next
}

/// Plan weight in adaptive placement. Codex: the `pro` plan is 20, any other 1.
fn capacity(a: &Account) -> f64 {
    let tier = a.tier.as_deref().unwrap_or_default().to_ascii_lowercase();
    if a.provider == Provider::Codex {
        return if tier.trim() == "pro" { 20.0 } else { 1.0 };
    }
    if tier.contains("max_20x") {
        20.0
    } else if tier.contains("max_5x") {
        5.0
    } else {
        1.0
    }
}

/// How much weekly quota the account would lose if left unused, per second, in plan units:
/// `capacity * headroom / secs * five_hour_factor`; 0 for anything not finite. An unknown
/// weekly reset counts as the farthest one (7 days): the least pressure.
fn pressure(a: &Account, family: Option<&str>, now: i64, threshold: f64) -> f64 {
    let weekly_rate = weekly_pressure(a, family, now, threshold);
    let five_hour_factor = match five_hour_utilization(a, now) {
        Some(u) if threshold > 0.0 => ((threshold - u) / threshold).clamp(0.0, 1.0),
        Some(_) => 0.0,
        None => 1.0,
    };
    let p = weekly_rate * five_hour_factor;
    if p.is_finite() { p.max(0.0) } else { 0.0 }
}

/// `pressure` without its 5-hour factor: `capacity * headroom / secs`.
fn weekly_pressure(a: &Account, family: Option<&str>, now: i64, threshold: f64) -> f64 {
    let (used, reset) = weekly(a, family, now);
    let headroom = (threshold - used.unwrap_or(0.0)).max(0.0);
    let secs = reset.map_or(MAX_PRESSURE_SECS, |r| r.saturating_sub(now).clamp(MIN_PRESSURE_SECS, MAX_PRESSURE_SECS));
    let p = capacity(a) * headroom / secs as f64;
    if p.is_finite() { p.max(0.0) } else { 0.0 }
}

/// The window, or `None` when its reset has passed and its readings no longer hold.
fn live(w: &QuotaWindow, now: i64) -> Option<&QuotaWindow> {
    match w.resets_at {
        Some(r) if r <= now => None,
        _ => Some(w),
    }
}

/// Utilization for averages: a stale bucket reads 0, a never-reported one is unknown.
fn known_utilization(w: &QuotaWindow, now: i64) -> Option<f64> {
    match live(w, now) {
        Some(w) => w.utilization,
        None => Some(0.0),
    }
}

fn live_rejected(w: &QuotaWindow, now: i64) -> bool {
    is_rejected(live(w, now))
}

/// The live 5-hour reading. On a plan with no 5-hour window a reading with no reset does
/// not count.
fn five_hour_utilization(a: &Account, now: i64) -> Option<f64> {
    let w = &a.quota.five_hour;
    if a.quota.session_window == Some(false) && w.resets_at.is_none() {
        return None;
    }
    live(w, now).and_then(|w| w.utilization)
}

/// The family's model-scoped weekly bucket, while live.
fn scoped<'q>(q: &'q QuotaState, family: Option<&str>, now: i64) -> Option<&'q QuotaWindow> {
    family.and_then(|f| q.extra.get(&scoped_weekly_bucket(f))).and_then(|w| live(w, now))
}

/// The governing weekly figure for a family: the higher of the 7-day bucket and the
/// family's scoped weekly bucket (`None` when neither is known), and the reset of the bucket
/// that gives it. The scoped bucket governs when its utilization is at least the 7-day one,
/// or when it is the only one known; a governing bucket with no reset lends the other's.
fn weekly(a: &Account, family: Option<&str>, now: i64) -> (Option<f64>, Option<i64>) {
    let seven = live(&a.quota.seven_day, now);
    let scoped = scoped(&a.quota, family, now);
    let util = |w: Option<&QuotaWindow>| w.and_then(|w| w.utilization);
    let reset = |w: Option<&QuotaWindow>| w.and_then(|w| w.resets_at);
    let scoped_governs = match (util(seven), util(scoped)) {
        (Some(s), Some(f)) => f >= s,
        (None, Some(_)) => true,
        (Some(_), None) => false,
        (None, None) => reset(scoped).is_some(),
    };
    let used = [util(seven), util(scoped)].into_iter().flatten().reduce(f64::max);
    let reset = if scoped_governs { reset(scoped).or(reset(seven)) } else { reset(seven).or(reset(scoped)) };
    (used, reset)
}

fn signed_in(a: &Account) -> bool {
    a.enabled && a.status == AccountStatus::Ready
}

/// When a `rejected` unified status stops keeping the account out: 30 minutes after it was
/// seen, or at the 5-hour or 7-day reset that was ahead then, whichever comes first.
/// `None` when it does not keep the account out at `now`.
fn unified_rejection_end(q: &QuotaState, now: i64) -> Option<i64> {
    if !q.unified_status.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("rejected")) {
        return None;
    }
    let at = q.unified_status_at?;
    let end = [&q.five_hour, &q.seven_day]
        .into_iter()
        .filter_map(|w| w.resets_at)
        .filter(|&r| r > at)
        .fold(at.saturating_add(REJECTED_STATUS_SECS), i64::min);
    (end > now).then_some(end)
}

/// `Pool::observe` for an anthropic/oauth account.
fn observe_anthropic(account: &mut Account, status: u16, headers: &HeaderMap, now: i64) -> Observation {
    let update = parse_quota_headers(headers);
    let served = status < 400;
    let q = &mut account.quota;
    if let Some(w) = &update.five_hour {
        merge_window(&mut q.five_hour, w);
    }
    if let Some(w) = &update.seven_day {
        merge_window(&mut q.seven_day, w);
    }
    for (name, w) in &update.extra {
        merge_window(q.extra.entry(name.clone()).or_default(), w);
    }
    note_unified_status(q, &update, served, now);
    note_session_window(q, &update, served);
    q.updated_at = Some(now);

    match status {
        429 => match classify_429(&update) {
            LimitKind::Burst => Observation::RateLimited,
            LimitKind::Quota => {
                let fallback = update
                    .retry_after_secs
                    .map_or(now.saturating_add(DEFAULT_BENCH_SECS), |s| now.saturating_add(s.clamp(1, MAX_BENCH_SECS)));
                let account_wide = is_rejected(update.five_hour.as_ref()) || is_rejected(update.seven_day.as_ref());
                let until = if account_wide {
                    let mut rejected: Vec<&mut QuotaWindow> = Vec::new();
                    if is_rejected(update.five_hour.as_ref()) {
                        rejected.push(&mut q.five_hour);
                    }
                    if is_rejected(update.seven_day.as_ref()) {
                        rejected.push(&mut q.seven_day);
                    }
                    let until =
                        rejected.iter().filter_map(|w| w.resets_at).filter(|&r| r > now).max().unwrap_or(fallback);
                    for w in rejected {
                        settle_reset(w, until, now);
                    }
                    q.blocked_until = Some(until);
                    until
                } else {
                    let w = q.extra.entry(FABLE_WEEKLY_BUCKET.to_string()).or_default();
                    let until = w.resets_at.filter(|&r| r > now).unwrap_or(fallback);
                    settle_reset(w, until, now);
                    q.model_blocked_until.insert(FABLE.to_string(), until);
                    until
                };
                Observation::QuotaExhausted { retry_at: Some(until) }
            }
        },
        401 => Observation::Unauthorized,
        403 => Observation::Refused,
        _ => Observation::Pass,
    }
}

/// `Pool::observe` for a codex account: the readings of `parse_codex_headers`, then the
/// 429 rules. Codex states no status word: a window is spent at a utilization of 1.0.
/// - A spent 5-hour or weekly window benches the account until the latest reset among the
///   spent ones (else `retry-after`, clamped to 1 s..7 days, else 300 s).
/// - Only a named family's weekly window spent blocks `model` on the account until that
///   window's reset, and the account keeps serving other models.
/// - Any other 429 is a burst.
fn observe_codex(
    account: &mut Account,
    status: u16,
    headers: &HeaderMap,
    model: Option<&str>,
    now: i64,
) -> Observation {
    let update = parse_codex_headers(headers);
    let served = status < 400;
    if let Some(plan) = &update.plan_type {
        account.tier = Some(plan.clone());
    }
    let q = &mut account.quota;
    if let Some(w) = &update.five_hour {
        merge_window(&mut q.five_hour, w);
    }
    if let Some(w) = &update.seven_day {
        merge_window(&mut q.seven_day, w);
    }
    for (name, w) in &update.extra {
        merge_window(q.extra.entry(name.clone()).or_default(), w);
    }
    if update.five_hour.is_some() {
        q.session_window = Some(true);
    } else if served && update.seven_day.is_some() {
        q.session_window = Some(false);
    }
    q.updated_at = Some(now);
    match status {
        429 => {
            let spent = |w: &&QuotaWindow| w.utilization.is_some_and(|u| u >= 1.0);
            let fallback = update
                .retry_after_secs
                .map_or(now.saturating_add(DEFAULT_BENCH_SECS), |s| now.saturating_add(s.clamp(1, MAX_BENCH_SECS)));
            let latest = |ws: &[&QuotaWindow]| {
                ws.iter().filter_map(|w| w.resets_at).filter(|&r| r > now).max().unwrap_or(fallback)
            };
            let shared: Vec<&QuotaWindow> =
                [update.five_hour.as_ref(), update.seven_day.as_ref()].into_iter().flatten().filter(spent).collect();
            if !shared.is_empty() {
                let until = latest(&shared);
                q.blocked_until = Some(q.blocked_until.map_or(until, |t| t.max(until)));
                return Observation::QuotaExhausted { retry_at: Some(until) };
            }
            let named: Vec<&QuotaWindow> =
                update.named.values().filter_map(|f| f.weekly.as_ref()).filter(spent).collect();
            match model {
                Some(m) if !named.is_empty() => {
                    let until = latest(&named);
                    q.model_blocked_until.insert(m.to_owned(), until);
                    Observation::QuotaExhausted { retry_at: Some(until) }
                }
                _ => Observation::RateLimited,
            }
        }
        401 => Observation::Unauthorized,
        403 => Observation::Refused,
        _ => Observation::Pass,
    }
}

/// `Pool::observe` for an API-key account: the status alone decides.
fn observe_paid(account: &mut Account, status: u16, now: i64) -> Observation {
    match status {
        401 => Observation::KeyRefused,
        402 => {
            let until = next_utc_midnight(now);
            let q = &mut account.quota;
            q.blocked_until = Some(q.blocked_until.map_or(until, |t| t.max(until)));
            Observation::OutOfCredit { until }
        }
        403 => Observation::PaidForbidden,
        429 => Observation::RateLimited,
        _ => Observation::Pass,
    }
}

/// When the account stops being benched for `family`: `None` when it is not benched,
/// `Some(None)` when one of its causes has no known end.
fn bench_end(a: &Account, family: Option<&str>, now: i64) -> Option<Option<i64>> {
    let q = &a.quota;
    let mut ends: Vec<Option<i64>> = Vec::new();
    if let Some(t) = q.blocked_until.filter(|&t| t > now) {
        ends.push(Some(t));
    }
    if let Some(&t) = family.and_then(|f| q.model_blocked_until.get(f)).filter(|&&t| t > now) {
        ends.push(Some(t));
    }
    // A spent bucket that names no reset keeps the account out for `REJECTED_STATUS_SECS`
    // after the last reading, like a rejected unified status. Only a state that was never
    // read from a response (no `updated_at`) has no known end.
    let spent_end = |w: &QuotaWindow| match (w.resets_at, q.updated_at) {
        (Some(r), _) => Some(Some(r)),
        (None, Some(at)) => Some(at.saturating_add(REJECTED_STATUS_SECS)).filter(|&end| end > now).map(Some),
        (None, None) => Some(None),
    };
    for w in [&q.five_hour, &q.seven_day] {
        if live_rejected(w, now)
            && let Some(end) = spent_end(w)
        {
            ends.push(end);
        }
    }
    if let Some(w) = scoped(q, family, now)
        && (is_rejected(Some(w)) || w.utilization.is_some_and(|u| u >= 1.0))
        && let Some(end) = spent_end(w)
    {
        ends.push(end);
    }
    if let Some(t) = unified_rejection_end(q, now) {
        ends.push(Some(t));
    }
    if ends.is_empty() {
        return None;
    }
    Some(ends.iter().copied().collect::<Option<Vec<i64>>>().and_then(|v| v.into_iter().max()))
}

/// The window that keeps `a` out until `end`, in the upstream's words: the spent window
/// whose reset is `end`, else a spent window whose reset is unknown (its end is then the one
/// assumed for it), the 5-hour one first. A model-scoped weekly bucket counts as `seven_day`.
/// `None` when no spent window explains `end`: a spent window that resets before `end` is not
/// what keeps the account out until then.
fn bench_claim(a: &Account, family: Option<&str>, end: i64, now: i64) -> Option<String> {
    let q = &a.quota;
    let spent =
        |w: Option<&QuotaWindow>| w.is_some_and(|w| is_rejected(Some(w)) || w.utilization.is_some_and(|u| u >= 1.0));
    let five = live(&q.five_hour, now);
    let weekly = [live(&q.seven_day, now), scoped(q, family, now)];
    let resets_at_end = |w: Option<&QuotaWindow>| w.is_some_and(|w| w.resets_at == Some(end));
    let reset_unknown = |w: Option<&QuotaWindow>| w.is_some_and(|w| w.resets_at.is_none());
    let claim = if spent(five) && resets_at_end(five) {
        "five_hour"
    } else if weekly.iter().any(|&w| spent(w) && resets_at_end(w)) {
        "seven_day"
    } else if spent(five) && reset_unknown(five) {
        "five_hour"
    } else if weekly.iter().any(|&w| spent(w) && reset_unknown(w)) {
        "seven_day"
    } else {
        return None;
    };
    Some(claim.to_owned())
}

fn usable(a: &Account, family: Option<&str>, now: i64) -> bool {
    signed_in(a) && bench_end(a, family, now).is_none()
}

/// The higher of the 5-hour and governing weekly utilizations, unknown ones reading 0.
fn load(a: &Account, family: Option<&str>, now: i64) -> f64 {
    five_hour_utilization(a, now).unwrap_or(0.0).max(weekly(a, family, now).0.unwrap_or(0.0))
}

/// Both the 5-hour bucket and the governing weekly figure are below the threshold.
fn under_threshold(a: &Account, family: Option<&str>, now: i64, threshold: f64) -> bool {
    five_hour_utilization(a, now).unwrap_or(0.0) < threshold && weekly(a, family, now).0.unwrap_or(0.0) < threshold
}

fn has_room(a: &Account, family: Option<&str>, now: i64, threshold: f64) -> bool {
    usable(a, family, now) && under_threshold(a, family, now, threshold)
}

/// Sort key putting an unknown governing weekly reset first, then the soonest.
fn reset_key(a: &Account, family: Option<&str>, now: i64) -> (bool, i64) {
    match weekly(a, family, now).1 {
        Some(r) => (true, r),
        None => (false, 0),
    }
}

/// Stores the unified status word with the time it was seen. A served response never
/// leaves `rejected` in place. On a refused one, `rejected` is kept as an account-wide
/// verdict only when no per-window status explains it: a non-rejected 5-hour or 7-day
/// status turns it into `allowed`, and so does a rejected model-scoped weekly bucket, which
/// benches its own family.
fn note_unified_status(q: &mut QuotaState, update: &QuotaUpdate, served: bool, now: i64) {
    let rejected = |s: &str| s.eq_ignore_ascii_case("rejected");
    let Some(word) = update.unified_status.as_deref() else {
        if served && q.unified_status.as_deref().is_some_and(rejected) {
            q.unified_status = None;
            q.unified_status_at = None;
        }
        return;
    };
    let effective = if !rejected(word) {
        word
    } else if served {
        "allowed"
    } else {
        let shared = [update.five_hour.as_ref(), update.seven_day.as_ref()];
        let shared_rejected = shared.iter().any(|w| is_rejected(*w));
        let shared_stated = shared.iter().any(|w| w.is_some_and(|w| w.status.is_some()));
        let scoped_rejected = update.extra.iter().any(|(name, w)| name.starts_with("7d_") && is_rejected(Some(w)));
        if !shared_rejected && (shared_stated || scoped_rejected) { "allowed" } else { word }
    };
    q.unified_status = Some(effective.to_string());
    q.unified_status_at = Some(now);
}

/// A served response that names the 7-day bucket and no 5-hour header, with no rejected
/// 5-hour, 7-day or fable bucket, marks a plan with no 5-hour window; any 5-hour header
/// marks one with it.
fn note_session_window(q: &mut QuotaState, update: &QuotaUpdate, served: bool) {
    if update.five_hour_named {
        q.session_window = Some(true);
    } else if served
        && update.seven_day.as_ref().is_some_and(|w| w.utilization.is_some())
        && !is_rejected(update.seven_day.as_ref())
        && !is_rejected(update.extra.get(FABLE_WEEKLY_BUCKET))
    {
        q.session_window = Some(false);
    }
    drop_unanchored_five_hour(q);
}

/// On a plan with no 5-hour window, a 5-hour reading with no reset is dropped.
fn drop_unanchored_five_hour(q: &mut QuotaState) {
    if q.session_window == Some(false) && q.five_hour.resets_at.is_none() {
        q.five_hour = QuotaWindow::default();
    }
}

/// Applies what a response stated about one bucket. A new reset instant starts a new
/// period, so readings of the previous one that the response does not repeat are dropped.
fn merge_window(dst: &mut QuotaWindow, src: &QuotaWindow) {
    if src.resets_at.is_some() && src.resets_at != dst.resets_at {
        *dst = QuotaWindow::default();
    }
    if src.utilization.is_some() {
        dst.utilization = src.utilization;
    }
    if src.resets_at.is_some() {
        dst.resets_at = src.resets_at;
    }
    if src.status.is_some() {
        dst.status.clone_from(&src.status);
    }
}

/// `merge_window` for a probe's reading. The probe reads the bucket itself: one it finds with
/// room and states no status for is not rejected any more.
fn merge_probed(dst: &mut QuotaWindow, src: &QuotaWindow) {
    merge_window(dst, src);
    if src.status.is_none() && src.utilization.is_some_and(|u| u < 1.0) && is_rejected(Some(dst)) {
        dst.status = None;
    }
}

/// A rejected bucket whose reset is unknown or past would bench the account forever or
/// not at all: it takes the bench instant as its reset.
fn settle_reset(w: &mut QuotaWindow, until: i64, now: i64) {
    if w.resets_at.is_none_or(|r| r <= now) {
        w.resets_at = Some(until);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(id: &str, tier: Option<&str>) -> Account {
        Account {
            id: id.into(),
            name: id.into(),
            email: None,
            account_uuid: id.into(),
            org_uuid: None,
            org_name: None,
            tier: tier.map(Into::into),
            pools: vec!["default".into()],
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

    fn api_config(cap: i64) -> ApiKeyConfig {
        ApiKeyConfig {
            vendor: crate::model::ApiVendor::Openrouter,
            upstream_base: crate::model::OPENROUTER_API_BASE.into(),
            auth_scheme: crate::model::AuthScheme::Bearer,
            models: Vec::new(),
            direct_models: Vec::new(),
            model_map: BTreeMap::new(),
            strip_request_fields: Vec::new(),
            prices: Vec::new(),
            daily_cap_micros: cap,
        }
    }

    fn ctx<'a>(route: &'a [String], model: Option<&'a str>) -> SelectCtx<'a> {
        SelectCtx {
            now: 1_800_000_000,
            route,
            model,
            session_id: None,
            exclude: &[],
            provider: Provider::Anthropic,
            inference: true,
            key_id: "k",
            allow_paid: true,
            key_paid_remaining: None,
        }
    }

    #[test]
    fn eligibility() {
        let route = vec!["default".to_string()];
        let book = SpendBook::new();
        let sub = acct("s", None);
        assert!(eligible(&sub, &ctx(&route, Some("m")), &book));
        let other_route = vec!["team".to_string()];
        assert!(!eligible(&sub, &ctx(&other_route, Some("m")), &book));
        assert!(!eligible(&sub, &SelectCtx { provider: Provider::Codex, ..ctx(&route, Some("m")) }, &book));

        let mut paid = acct("p", None);
        paid.kind = AccountKind::ApiKey;
        assert!(!eligible(&paid, &ctx(&route, Some("m")), &book), "no api config");
        paid.api = Some(api_config(1_000));
        assert!(eligible(&paid, &ctx(&route, Some("m")), &book));
        assert!(!eligible(&paid, &SelectCtx { allow_paid: false, ..ctx(&route, Some("m")) }, &book));
        assert!(!eligible(&paid, &SelectCtx { inference: false, ..ctx(&route, Some("m")) }, &book));
        assert!(!eligible(&paid, &SelectCtx { key_paid_remaining: Some(0), ..ctx(&route, Some("m")) }, &book));
        assert!(eligible(&paid, &SelectCtx { key_paid_remaining: Some(1), ..ctx(&route, Some("m")) }, &book));

        let mut capped = SpendBook::new();
        capped.record_spend("p", "k", 999, 1_800_000_000);
        assert!(eligible(&paid, &ctx(&route, Some("m")), &capped));
        capped.record_spend("p", "k", 1, 1_800_000_000);
        assert!(!eligible(&paid, &ctx(&route, Some("m")), &capped), "equal to the cap is refused");

        let api = paid.api.as_mut().unwrap();
        api.models = vec!["claude-*".into()];
        api.model_map.insert("sonnet".into(), "anthropic/claude-sonnet-5".into());
        assert!(eligible(&paid, &ctx(&route, Some("claude-x")), &book));
        assert!(eligible(&paid, &ctx(&route, Some("sonnet")), &book));
        assert!(!eligible(&paid, &ctx(&route, Some("gpt-5")), &book));
        assert!(!eligible(&paid, &ctx(&route, None), &book));

        let mut codex = acct("c", None);
        codex.provider = Provider::Codex;
        let codex_ctx = SelectCtx { provider: Provider::Codex, ..ctx(&route, Some("gpt-x")) };
        assert!(eligible(&codex, &codex_ctx, &book));
        codex.quota.model_denied.insert("gpt-x".into(), 1_800_000_000 - 10);
        assert!(!eligible(&codex, &codex_ctx, &book));
        codex.quota.model_denied.insert("gpt-x".into(), 1_800_000_000 - crate::model::MODEL_DENIED_TTL_SECS);
        assert!(eligible(&codex, &codex_ctx, &book));
    }

    #[test]
    fn a_codex_request_on_anthropic_pools_finds_no_account() {
        let route = vec!["default".to_string()];
        let mut pool = Pool::new(PoolSettings::default(), vec![acct("a", None)]);
        let sel = pool.select(&SelectCtx { provider: Provider::Codex, ..ctx(&route, Some("gpt-5")) });
        assert_eq!(sel, Selection::NoAccounts);
    }

    #[test]
    fn an_api_key_account_reads_no_rate_limit_header() {
        let mut paid = acct("p", None);
        paid.kind = AccountKind::ApiKey;
        paid.api = Some(api_config(1_000));
        let mut pool = Pool::new(PoolSettings::default(), vec![paid]);
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-5h-status", http::HeaderValue::from_static("rejected"));
        h.insert("anthropic-ratelimit-unified-status", http::HeaderValue::from_static("rejected"));
        assert_eq!(pool.observe("p", 429, &h, None, 100), Observation::RateLimited);
        assert_eq!(pool.observe("p", 200, &h, None, 100), Observation::Pass);
        assert_eq!(pool.account("p").unwrap().quota, QuotaState::default());
        assert_eq!(pool.observe("p", 401, &h, None, 100), Observation::KeyRefused);
        assert_eq!(pool.observe("p", 403, &h, None, 100), Observation::PaidForbidden);
        pool.record_spend("p", "k", 700, 100);
        assert_eq!(pool.observe("p", 402, &h, None, 100), Observation::OutOfCredit { until: 86_400 });
        assert_eq!(pool.account_spent_today("p", 100), 700, "a 402 keeps today's spend");
        assert_eq!(pool.account("p").unwrap().quota.blocked_until, Some(86_400));
    }

    #[test]
    fn capacity_by_tier() {
        assert_eq!(capacity(&acct("a", Some("default_claude_max_20x"))), 20.0);
        assert_eq!(capacity(&acct("a", Some("default_claude_max_5x"))), 5.0);
        assert_eq!(capacity(&acct("a", Some("default_claude_pro"))), 1.0);
        assert_eq!(capacity(&acct("a", None)), 1.0);
        let codex = |tier: Option<&str>| Account { provider: Provider::Codex, ..acct("c", tier) };
        assert_eq!(capacity(&codex(Some("pro"))), 20.0);
        assert_eq!(capacity(&codex(Some("Pro"))), 20.0);
        assert_eq!(capacity(&codex(Some("plus"))), 1.0);
        assert_eq!(capacity(&codex(Some("prolite"))), 1.0);
        assert_eq!(capacity(&codex(Some("max_20x"))), 1.0);
        assert_eq!(capacity(&codex(None)), 1.0);
    }

    #[test]
    fn pressure_is_finite_on_absurd_readings() {
        let mut a = acct("a", Some("max_20x"));
        a.quota.seven_day = QuotaWindow { utilization: Some(f64::MAX), resets_at: Some(i64::MAX), status: None };
        a.quota.five_hour = QuotaWindow { utilization: Some(f64::MAX), resets_at: Some(i64::MAX), status: None };
        for now in [i64::MIN, 0, i64::MAX - 1] {
            for threshold in [0.0, -1.0, f64::NAN, 0.95, f64::INFINITY] {
                let s = pressure(&a, None, now, threshold);
                assert!(s.is_finite() && s >= 0.0, "{now} {threshold} {s}");
            }
        }
    }
}
