//! The limits a device key carries that the server counts in memory: its inference requests
//! within the last 60 seconds and its tokens of the UTC day; and the bound on the ledger rows
//! of the requests refused on a key's limits.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pg_core::spend::DAY_SECS;

use crate::state::{Shared, StoreCallError, lock};

/// The span `DeviceKey::requests_per_minute` counts over.
pub(crate) const RATE_WINDOW: Duration = Duration::from_secs(60);

/// When the inference requests of each key were accepted, the oldest first; only those
/// younger than `RATE_WINDOW` are kept, at most the key's limit of them.
#[derive(Default)]
pub(crate) struct RateWindows {
    per_key: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl RateWindows {
    /// Accepts a request of `key_id` at `now` when fewer than `limit` were accepted within the
    /// `RATE_WINDOW` before it, so that no span of that length holds more than `limit`.
    /// Otherwise returns the instant from which one more is accepted.
    pub(crate) fn admit_at(&self, key_id: &str, limit: u32, now: Instant) -> Result<(), Instant> {
        let mut m = lock(&self.per_key);
        let times = m.entry(key_id.to_owned()).or_default();
        forget_old(times, now);
        let limit = usize::try_from(limit.max(1)).unwrap_or(usize::MAX);
        if times.len() >= limit {
            // A lowered limit leaves more than `limit` held: the one that must age out is the
            // `limit`-th youngest.
            let oldest_kept = times[times.len() - limit];
            return Err(oldest_kept + RATE_WINDOW);
        }
        times.push_back(now);
        Ok(())
    }

    /// The requests of `key_id` accepted within the `RATE_WINDOW` before `now`.
    pub(crate) fn recent_at(&self, key_id: &str, now: Instant) -> u64 {
        let mut m = lock(&self.per_key);
        let Some(times) = m.get_mut(key_id) else { return 0 };
        forget_old(times, now);
        let n = times.len() as u64;
        if times.is_empty() {
            m.remove(key_id);
        }
        n
    }

    /// Drops what is held for `key_id`: the key is gone or no longer has the limit.
    pub(crate) fn forget(&self, key_id: &str) {
        lock(&self.per_key).remove(key_id);
    }
}

/// Drops the times that are `RATE_WINDOW` old or older at `now`.
fn forget_old(times: &mut VecDeque<Instant>, now: Instant) {
    while times.front().is_some_and(|&at| now.saturating_duration_since(at) >= RATE_WINDOW) {
        times.pop_front();
    }
}

/// The tokens of each key on one UTC day: those of the ledger rows written before this server
/// started, read once, plus those of the requests this server booked since, counted as they
/// are booked. A row belongs to the day its request started.
pub(crate) struct DailyTokens {
    /// Unix ms at which this server started: the ledger rows of its own requests start at or
    /// after it.
    started_ms: i64,
    per_key: Mutex<HashMap<String, DayCount>>,
}

#[derive(Debug, Clone, Copy)]
struct DayCount {
    /// Days since 1970-01-01, UTC.
    day: i64,
    /// The tokens of the day's rows from before this server started, once read.
    before_start: Option<u64>,
    /// The tokens of the day's requests this server booked.
    booked: u64,
}

impl DailyTokens {
    pub(crate) fn new(started_ms: i64) -> Self {
        Self { started_ms, per_key: Mutex::default() }
    }

    /// Counts `tokens` of a request of `key_id` that started on `day`. A request of a day
    /// earlier than the one counted now changes nothing.
    pub(crate) fn add(&self, key_id: &str, day: i64, tokens: u64) {
        if tokens == 0 {
            return;
        }
        let mut m = lock(&self.per_key);
        let count = m.entry(key_id.to_owned()).or_insert(DayCount { day, before_start: None, booked: 0 });
        if count.day < day {
            *count = DayCount { day, before_start: None, booked: 0 };
        }
        if count.day == day {
            count.booked = count.booked.saturating_add(tokens);
        }
    }

    /// The tokens of `key_id` on `day`, when the part from before the start is known.
    pub(crate) fn get(&self, key_id: &str, day: i64) -> Option<u64> {
        // A day that began after the start has nothing from before it.
        let nothing_before = self.ledger_range(day).is_none().then_some(0);
        let m = lock(&self.per_key);
        match m.get(key_id).filter(|c| c.day == day) {
            Some(c) => c.before_start.or(nothing_before).map(|b| b.saturating_add(c.booked)),
            None => nothing_before,
        }
    }

    /// The range `[from, to)` of unix ms whose ledger rows hold the part of `day` from before
    /// the start; `None` when the day began after the start.
    pub(crate) fn ledger_range(&self, day: i64) -> Option<(i64, i64)> {
        let day_ms = DAY_SECS * 1000;
        let from = day.saturating_mul(day_ms);
        let to = from.saturating_add(day_ms).min(self.started_ms);
        (from < to).then_some((from, to))
    }

    /// Records the part of `day` from before the start, read from the ledger, unless it is
    /// known already; returns the tokens of `key_id` on `day`.
    pub(crate) fn set_before_start(&self, key_id: &str, day: i64, tokens: u64) -> u64 {
        let mut m = lock(&self.per_key);
        let count = m.entry(key_id.to_owned()).or_insert(DayCount { day, before_start: None, booked: 0 });
        if count.day < day {
            *count = DayCount { day, before_start: None, booked: 0 };
        }
        if count.day != day {
            return tokens;
        }
        let before = *count.before_start.get_or_insert(tokens);
        before.saturating_add(count.booked)
    }
}

/// The tokens of `key_id` on the UTC day `day`, read from the ledger the first time the key is
/// looked at that day.
pub(crate) async fn tokens_on_day(st: &Shared, key_id: &str, day: i64) -> Result<u64, StoreCallError> {
    if let Some(n) = st.key_tokens.get(key_id, day) {
        return Ok(n);
    }
    let read = match st.key_tokens.ledger_range(day) {
        Some((from, to)) => {
            let id = key_id.to_owned();
            st.db(move |s| s.key_tokens_between(&id, from, to)).await?
        }
        None => 0,
    };
    Ok(st.key_tokens.set_before_start(key_id, day, read))
}

/// The ledger rows of the requests refused on each key's own limits (allowed sources,
/// requests in flight, requests per minute, tokens per day): at most
/// `Limits::refusal_rows_per_minute` per key in each minute counted from the first one. The
/// others are answered the same and not booked, so a client that keeps sending what is
/// refused cannot make the ledger grow without bound.
#[derive(Default)]
pub(crate) struct RefusalRows {
    per_key: Mutex<HashMap<String, RefusalMinute>>,
}

#[derive(Debug, Clone, Copy)]
struct RefusalMinute {
    since: Instant,
    booked: usize,
}

/// Whether a refusal gets its ledger row, and whether it is the first of its minute not to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalRow {
    Book,
    Skip { first: bool },
}

/// Keys whose refusals `RefusalRows` remembers; past it, the minutes that ended are dropped.
const MAX_REFUSING_KEYS: usize = 4096;

impl RefusalRows {
    pub(crate) fn decide_at(&self, key_id: &str, per_minute: usize, now: Instant) -> RefusalRow {
        let mut m = lock(&self.per_key);
        if m.len() >= MAX_REFUSING_KEYS && !m.contains_key(key_id) {
            m.retain(|_, r| now.saturating_duration_since(r.since) < RATE_WINDOW);
        }
        let minute = m.entry(key_id.to_owned()).or_insert(RefusalMinute { since: now, booked: 0 });
        if now.saturating_duration_since(minute.since) >= RATE_WINDOW {
            *minute = RefusalMinute { since: now, booked: 0 };
        }
        if minute.booked < per_minute {
            minute.booked += 1;
            return RefusalRow::Book;
        }
        let first = minute.booked == per_minute;
        if first {
            minute.booked += 1;
        }
        RefusalRow::Skip { first }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn no_sixty_seconds_hold_more_than_the_limit() {
        let w = RateWindows::default();
        let t0 = Instant::now();
        for i in 0..3 {
            assert_eq!(w.admit_at("k", 3, t0 + secs(i)), Ok(()));
        }
        // The fourth waits for the first to be 60 s old.
        assert_eq!(w.admit_at("k", 3, t0 + secs(10)), Err(t0 + secs(60)));
        assert_eq!(w.admit_at("k", 3, t0 + secs(59)), Err(t0 + secs(60)));
        assert_eq!(w.recent_at("k", t0 + secs(59)), 3, "a refusal is not counted");
        assert_eq!(w.admit_at("k", 3, t0 + secs(60)), Ok(()));
        assert_eq!(w.admit_at("k", 3, t0 + secs(60)), Err(t0 + secs(61)));
        assert_eq!(w.admit_at("other", 3, t0 + secs(60)), Ok(()), "keys are counted apart");
        // Every span of 60 s holds at most 3 of the times accepted.
        assert_eq!(w.recent_at("k", t0 + secs(119)), 1);
        assert_eq!(w.recent_at("k", t0 + secs(120)), 0);
    }

    #[test]
    fn a_lowered_limit_waits_for_enough_requests_to_age_out() {
        let w = RateWindows::default();
        let t0 = Instant::now();
        for i in 0..5 {
            w.admit_at("k", 5, t0 + secs(i)).unwrap();
        }
        // One more is accepted once only one is held: the one accepted at 3 s must age out first.
        assert_eq!(w.admit_at("k", 2, t0 + secs(10)), Err(t0 + secs(63)));
        assert_eq!(w.admit_at("k", 2, t0 + secs(63)), Ok(()));
        w.forget("k");
        assert_eq!(w.recent_at("k", t0 + secs(63)), 0);
    }

    #[test]
    fn a_day_adds_the_rows_before_the_start_to_those_booked_since() {
        let day = 20_000;
        let day_ms = DAY_SECS * 1000;
        let started = day * day_ms + 3_600_000;
        let t = DailyTokens::new(started);
        assert_eq!(t.ledger_range(day), Some((day * day_ms, started)));
        assert_eq!(t.ledger_range(day + 1), None, "a day that began after the start has no rows before it");
        assert_eq!(t.ledger_range(day - 1), Some(((day - 1) * day_ms, day * day_ms)));

        assert_eq!(t.get("k", day), None, "the ledger is read first");
        t.add("k", day, 50);
        assert_eq!(t.get("k", day), None);
        assert_eq!(t.set_before_start("k", day, 1_000), 1_050);
        assert_eq!(t.set_before_start("k", day, 9_999), 1_050, "read once");
        t.add("k", day, 25);
        t.add("k", day - 1, 1_000_000);
        assert_eq!(t.get("k", day), Some(1_075), "a request of the day before counts on that day");

        // The next day starts from what this server booked on it.
        t.add("k", day + 1, 7);
        assert_eq!(t.get("k", day + 1), Some(7));
        assert_eq!(t.get("k", day), None, "only one day is held");
        assert_eq!(t.get("new", day + 1), Some(0));
    }

    #[test]
    fn refusals_are_booked_up_to_the_bound_per_key_and_minute() {
        let r = RefusalRows::default();
        let t0 = Instant::now();
        assert_eq!(r.decide_at("k", 2, t0), RefusalRow::Book);
        assert_eq!(r.decide_at("k", 2, t0 + secs(1)), RefusalRow::Book);
        assert_eq!(r.decide_at("k", 2, t0 + secs(2)), RefusalRow::Skip { first: true });
        assert_eq!(r.decide_at("k", 2, t0 + secs(3)), RefusalRow::Skip { first: false });
        assert_eq!(r.decide_at("other", 2, t0 + secs(3)), RefusalRow::Book);
        assert_eq!(r.decide_at("k", 2, t0 + secs(60)), RefusalRow::Book, "a new minute");
    }
}
