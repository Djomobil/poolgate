//! Money of API-key accounts: the UTC day, today's spend per account and per key, cost
//! arithmetic. Amounts are integer micro-USD; OpenRouter credits count one for one as USD.

use std::collections::{BTreeMap, HashMap};

use crate::glob::glob_match;
use crate::model::{PriceRule, SpendReading, Usage};

pub const DAY_SECS: i64 = 86_400;
pub const MICROS_PER_USD: i64 = 1_000_000;

/// The UTC day of a unix second: `floor(now / 86400)`.
pub fn utc_day(now: i64) -> i64 {
    now.div_euclid(DAY_SECS)
}

/// Unix seconds of the first UTC midnight after `now`.
pub fn next_utc_midnight(now: i64) -> i64 {
    utc_day(now).saturating_add(1).saturating_mul(DAY_SECS)
}

pub fn micros_to_usd(micros: i64) -> f64 {
    micros as f64 / MICROS_PER_USD as f64
}

/// A USD amount as micro-USD: `None` when it is not finite, is negative, or carries more
/// than 6 decimals.
pub fn usd_to_micros(usd: f64) -> Option<i64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let scaled = usd * MICROS_PER_USD as f64;
    if scaled >= i64::MAX as f64 {
        return None;
    }
    let rounded = scaled.round();
    // A thousandth of a micro-USD absorbs the binary representation error of a decimal
    // amount up to far beyond any cap.
    ((scaled - rounded).abs() <= 1e-3).then_some(rounded as i64)
}

/// Highest cost one request is booked with: $10,000, the largest daily cap an account can
/// have. A reported, read or priced cost above it is taken as unknown, so that one faulty
/// figure cannot hold the caps for the day or push the ledger's sums past their range.
pub const MAX_REQUEST_COST_MICROS: i64 = 10_000 * MICROS_PER_USD;

/// The cost of one request in credits (USD) as micro-USD, rounded and never below 0;
/// `None` when it is not a number or is above `MAX_REQUEST_COST_MICROS`.
pub fn request_cost_micros(cost: f64) -> Option<i64> {
    if !cost.is_finite() {
        return None;
    }
    Some(credits_to_micros(cost)).filter(|m| *m <= MAX_REQUEST_COST_MICROS)
}

/// A reported amount in credits (USD) as micro-USD: rounded, never below 0.
pub fn credits_to_micros(cost: f64) -> i64 {
    if !cost.is_finite() || cost <= 0.0 {
        return 0;
    }
    let scaled = (cost * MICROS_PER_USD as f64).round();
    if scaled >= i64::MAX as f64 { i64::MAX } else { scaled as i64 }
}

/// The first rule whose pattern matches `model`.
pub fn price_rule<'r>(rules: &'r [PriceRule], model: &str) -> Option<&'r PriceRule> {
    rules.iter().find(|r| glob_match(&r.pattern, model))
}

/// Cost of `usage` under the first rule matching `model`, micro-USD, rounded half up.
/// `None` when no rule matches or the cost is above `MAX_REQUEST_COST_MICROS`. Negative
/// rates count as 0.
pub fn price_micros(rules: &[PriceRule], model: &str, usage: &Usage) -> Option<i64> {
    let rule = price_rule(rules, model)?;
    let term = |tokens: u64, rate: i64| i128::from(tokens) * i128::from(rate.max(0));
    let per_million = term(usage.input_tokens, rule.input)
        + term(usage.output_tokens, rule.output)
        + term(usage.cache_read_input_tokens, rule.cache_read)
        + term(usage.cache_creation_input_tokens, rule.cache_write);
    let micros = (per_million + 500_000) / 1_000_000;
    i64::try_from(micros).ok().filter(|m| *m <= MAX_REQUEST_COST_MICROS)
}

/// Today's paid spend per account and per key, for the UTC day it holds, with the last
/// provider-side reading of each account. A `now` in a later day starts an empty one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpendBook {
    day: i64,
    accounts: HashMap<String, i64>,
    keys: HashMap<String, i64>,
    readings: HashMap<String, SpendReading>,
}

impl SpendBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// The UTC day the sums are for.
    pub fn day(&self) -> i64 {
        self.day
    }

    /// Replaces the sums with the ledger's for `day` (accounts, keys), as read at start.
    pub fn load_spend(&mut self, day: i64, accounts: BTreeMap<String, i64>, keys: BTreeMap<String, i64>) {
        self.day = day;
        self.accounts = accounts.into_iter().collect();
        self.keys = keys.into_iter().collect();
    }

    /// Adds the cost of a request that started at `at` (unix seconds) to the account and
    /// the key, on the request's UTC day as the ledger counts it. The cost of a day the book
    /// has already left is not added; a later day starts an empty book.
    pub fn record_spend(&mut self, account_id: &str, key_id: &str, micros: i64, at: i64) {
        let day = utc_day(at);
        if day < self.day {
            return;
        }
        if day > self.day {
            self.day = day;
            self.accounts.clear();
            self.keys.clear();
        }
        let micros = micros.max(0);
        let add = |m: &mut HashMap<String, i64>, id: &str| {
            let slot = m.entry(id.to_owned()).or_insert(0);
            *slot = slot.saturating_add(micros);
        };
        add(&mut self.accounts, account_id);
        add(&mut self.keys, key_id);
    }

    /// Keeps the account's latest provider-side reading.
    pub fn set_spend_reading(&mut self, account_id: &str, reading: SpendReading) {
        self.readings.insert(account_id.to_owned(), reading);
    }

    pub fn forget_account(&mut self, account_id: &str) {
        self.accounts.remove(account_id);
        self.readings.remove(account_id);
    }

    fn sum(&self, m: &HashMap<String, i64>, id: &str, now: i64) -> i64 {
        if utc_day(now) == self.day { m.get(id).copied().unwrap_or(0) } else { 0 }
    }

    /// The account's spend today: the larger of the booked sum and the provider's reading
    /// for today.
    pub fn account_spent_today(&self, account_id: &str, now: i64) -> i64 {
        let reading =
            self.readings.get(account_id).filter(|r| r.day == utc_day(now)).map_or(0, |r| r.usage_daily_micros);
        self.sum(&self.accounts, account_id, now).max(reading)
    }

    /// The key's paid spend today, as booked.
    pub fn key_spent_today(&self, key_id: &str, now: i64) -> i64 {
        self.sum(&self.keys, key_id, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn utc_days() {
        assert_eq!(utc_day(0), 0);
        assert_eq!(utc_day(86_399), 0);
        assert_eq!(utc_day(86_400), 1);
        assert_eq!(utc_day(-1), -1);
        assert_eq!(next_utc_midnight(0), 86_400);
        assert_eq!(next_utc_midnight(86_399), 86_400);
        assert_eq!(next_utc_midnight(86_400), 172_800);
    }

    #[test]
    fn usd_amounts() {
        assert_eq!(usd_to_micros(1.5), Some(1_500_000));
        assert_eq!(usd_to_micros(0.1), Some(100_000));
        assert_eq!(usd_to_micros(0.000001), Some(1));
        assert_eq!(usd_to_micros(10_000.0), Some(10_000_000_000));
        assert_eq!(usd_to_micros(1.0000001), None);
        assert_eq!(usd_to_micros(-1.0), None);
        assert_eq!(usd_to_micros(f64::NAN), None);
        assert_eq!(micros_to_usd(1_230_000), 1.23);
        assert_eq!(credits_to_micros(0.0123456), 12_346);
        assert_eq!(credits_to_micros(-3.0), 0);
        assert_eq!(credits_to_micros(f64::INFINITY), 0);
    }

    #[test]
    fn a_request_cost_past_the_ceiling_is_unknown() {
        assert_eq!(request_cost_micros(0.0123456), Some(12_346));
        assert_eq!(request_cost_micros(-1.0), Some(0));
        assert_eq!(request_cost_micros(10_000.0), Some(MAX_REQUEST_COST_MICROS));
        assert_eq!(request_cost_micros(10_000.01), None);
        assert_eq!(request_cost_micros(1e13), None);
        assert_eq!(request_cost_micros(f64::NAN), None);
        assert_eq!(request_cost_micros(f64::INFINITY), None);
        let rule = vec![PriceRule { pattern: "*".into(), input: i64::MAX, output: 0, cache_read: 0, cache_write: 0 }];
        assert_eq!(price_micros(&rule, "m", &Usage { input_tokens: 1_000_000, ..Usage::default() }), None);
        assert_eq!(price_micros(&rule, "m", &Usage::default()), Some(0));
    }

    #[test]
    fn price_arithmetic() {
        let rules = vec![
            PriceRule {
                pattern: "anthropic/claude-sonnet-*".into(),
                input: 3_000_000,
                output: 15_000_000,
                cache_read: 300_000,
                cache_write: 3_750_000,
            },
            PriceRule { pattern: "*".into(), input: 1, output: 1, cache_read: 1, cache_write: 1 },
        ];
        let usage = Usage {
            input_tokens: 1_000,
            output_tokens: 2_000,
            cache_creation_input_tokens: 100,
            cache_read_input_tokens: 10_000,
        };
        // 1000*3 + 2000*15 + 10000*0.3 + 100*3.75 = 3000 + 30000 + 3000 + 375 micro-USD.
        assert_eq!(price_micros(&rules, "anthropic/claude-sonnet-5", &usage), Some(36_375));
        // Rounded half up: 13100 tokens at 1 micro-USD per million is 0.0131 micro-USD.
        assert_eq!(price_micros(&rules, "other", &usage), Some(0));
        let half = Usage { input_tokens: 500_000, ..Usage::default() };
        assert_eq!(price_micros(&rules, "other", &half), Some(1));
        assert_eq!(price_micros(&rules[..1], "other", &usage), None);
        assert_eq!(price_micros(&[], "x", &usage), None);
    }

    #[test]
    fn the_book_rolls_over_at_utc_midnight() {
        let mut book = SpendBook::new();
        book.load_spend(utc_day(NOW), BTreeMap::from([("a".into(), 100)]), BTreeMap::from([("k".into(), 40)]));
        book.record_spend("a", "k", 10, NOW);
        assert_eq!((book.account_spent_today("a", NOW), book.key_spent_today("k", NOW)), (110, 50));
        let tomorrow = next_utc_midnight(NOW);
        assert_eq!((book.account_spent_today("a", tomorrow), book.key_spent_today("k", tomorrow)), (0, 0));
        book.record_spend("a", "k", 7, tomorrow);
        assert_eq!((book.account_spent_today("a", tomorrow), book.key_spent_today("k", tomorrow)), (7, 7));
        assert_eq!(book.day(), utc_day(tomorrow));
    }

    #[test]
    fn a_cost_counts_on_the_day_its_request_started() {
        let midnight = next_utc_midnight(NOW);
        let mut book = SpendBook::new();
        book.load_spend(utc_day(NOW), BTreeMap::new(), BTreeMap::new());
        // Started before midnight, known after it, before the book moved on: yesterday's.
        book.record_spend("a", "k", 30, midnight - 5);
        assert_eq!(book.account_spent_today("a", midnight + 1), 0);
        book.record_spend("a", "k", 7, midnight + 1);
        // Once the book is on the new day, a cost of the day before is not added to it.
        book.record_spend("a", "k", 50, midnight - 2);
        assert_eq!((book.account_spent_today("a", midnight + 2), book.key_spent_today("k", midnight + 2)), (7, 7));
    }

    #[test]
    fn a_larger_reading_of_today_wins() {
        let mut book = SpendBook::new();
        book.record_spend("a", "k", 500, NOW);
        let reading = |day: i64, micros: i64| SpendReading {
            day,
            usage_daily_micros: micros,
            limit_remaining_micros: None,
            at: NOW,
        };
        book.set_spend_reading("a", reading(utc_day(NOW), 2_000));
        assert_eq!(book.account_spent_today("a", NOW), 2_000);
        book.set_spend_reading("a", reading(utc_day(NOW), 100));
        assert_eq!(book.account_spent_today("a", NOW), 500);
        book.set_spend_reading("a", reading(utc_day(NOW) - 1, 9_000));
        assert_eq!(book.account_spent_today("a", NOW), 500);
        assert_eq!(book.key_spent_today("k", NOW), 500);
    }
}
