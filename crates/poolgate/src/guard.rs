//! The bounds both listeners put on what one client can make the server do: failed
//! authentications, open connections, request bodies held in memory and requests in
//! flight per device key. Every bound comes from `Limits`.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::Limits;
use crate::net::source_of;
use crate::state::lock;

/// Which listener a bound applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Listener {
    Device,
    Admin,
}

impl Listener {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Listener::Device => "device",
            Listener::Admin => "admin",
        }
    }
}

/// Seconds from `now` to `at`, rounded up, at least 1: the value of a `Retry-After`.
pub(crate) fn retry_after_secs(at: Instant, now: Instant) -> u64 {
    let left = at.saturating_duration_since(now);
    left.as_secs().saturating_add(u64::from(left.subsec_nanos() > 0)).max(1)
}

// Failed authentications.

/// Failed authentications of one source on one listener.
struct Failures {
    /// When the recent failures happened, oldest first; at most `Limits::auth_failures`.
    recent: VecDeque<Instant>,
    locked_until: Option<Instant>,
    /// When a line about this source was last logged.
    logged_at: Option<Instant>,
    /// Failures not logged since that line.
    unlogged: u32,
    /// Position in the table's order of arrival.
    seq: u64,
}

#[derive(Default)]
struct FailureTable {
    sources: HashMap<IpAddr, Failures>,
    /// Sources in the order they entered the table, with the `seq` they entered with.
    order: VecDeque<(IpAddr, u64)>,
    next_seq: u64,
    log: LogBudget,
}

/// The lines about failed authentications one listener may log, whatever their sources: at
/// most `Limits::auth_failure_log_lines` per `auth_failure_log_interval`. The lines held
/// back are counted, and the count is logged with the first line of a later interval.
#[derive(Default)]
struct LogBudget {
    /// When the current interval started.
    since: Option<Instant>,
    lines: usize,
    held_back: u64,
}

/// A line about failed authentications, as logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    Failed,
    LockedOut,
    /// A right device key from outside its allowed sources.
    OutsideSources,
    OutsideSourcesLockedOut,
    Refused,
    /// The count of the lines held back by the listener's budget.
    HeldBack(u64),
}

/// What the table says about a source before its credential is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gate {
    Open,
    /// Refused until this instant.
    Locked(Instant),
}

/// Failures of one source held when `Limits::auth_failures` is 0 and nothing locks: enough
/// for the count the log lines give.
const COUNTED_WITHOUT_LOCKOUT: usize = 1000;

/// What failed.
#[derive(Debug, Clone, Copy)]
enum Failure<'a> {
    /// A wrong or unknown credential.
    Wrong,
    /// The right device key `key_id`, presented from outside the sources it is accepted from.
    OutsideSources { key_id: &'a str },
}

/// The failed authentications of one listener, counted per source. After
/// `auth_failures` failures within `auth_failure_window`, the source is refused for
/// `auth_lockout` before any credential of it is hashed; with `auth_failures` 0 nothing is
/// locked, and failures are still logged. A success does not erase earlier failures. At most
/// `auth_failure_sources` sources are held; the oldest one goes first.
pub(crate) struct AuthFailures {
    listener: Listener,
    limits: Limits,
    table: Mutex<FailureTable>,
}

impl AuthFailures {
    pub(crate) fn new(listener: Listener, limits: Limits) -> Self {
        Self { listener, limits, table: Mutex::default() }
    }

    /// Whether `client` may present a credential now. A refusal is logged under the
    /// source's line budget.
    pub(crate) fn check(&self, client: IpAddr) -> Gate {
        self.check_at(client, Instant::now())
    }

    fn check_at(&self, client: IpAddr, now: Instant) -> Gate {
        self.check_logged(client, now).0
    }

    /// `check_at`, with the lines it logged.
    fn check_logged(&self, client: IpAddr, now: Instant) -> (Gate, Vec<Line>) {
        let mut t = lock(&self.table);
        let FailureTable { sources, log, .. } = &mut *t;
        let Some(f) = sources.get_mut(&source_of(client)) else {
            return (Gate::Open, Vec::new());
        };
        let gate = match f.locked_until {
            Some(until) if until > now => {
                let mut lines = Vec::new();
                if self.may_log(f, now) && self.budget(log, now, &mut lines) {
                    tracing::warn!(
                        listener = self.listener.name(),
                        source = %client,
                        retry_after_secs = retry_after_secs(until, now),
                        "request refused: the source is locked out after repeated failed authentications"
                    );
                    lines.push(Line::Refused);
                }
                return (Gate::Locked(until), lines);
            }
            Some(_) => {
                f.locked_until = None;
                Gate::Open
            }
            None => Gate::Open,
        };
        (gate, Vec::new())
    }

    /// Counts a failed authentication of `client`, and logs it under the source's line
    /// budget. Nothing of what was presented is logged.
    pub(crate) fn failed(&self, client: IpAddr) {
        self.failed_at(client, Instant::now());
    }

    /// Counts the right device key `key_id` presented by `client` from outside the sources it
    /// is accepted from as a failed authentication, logged under the same budgets with the
    /// key id and the source only.
    pub(crate) fn outside_sources(&self, client: IpAddr, key_id: &str) {
        self.failure_at(client, Instant::now(), Failure::OutsideSources { key_id });
    }

    /// Counts a wrong credential; returns the lines it logged.
    fn failed_at(&self, client: IpAddr, now: Instant) -> Vec<Line> {
        self.failure_at(client, now, Failure::Wrong)
    }

    /// Counts the failure; returns the lines it logged.
    fn failure_at(&self, client: IpAddr, now: Instant, failure: Failure<'_>) -> Vec<Line> {
        let source = source_of(client);
        let limits = &self.limits;
        let mut t = lock(&self.table);
        if !t.sources.contains_key(&source) {
            while t.sources.len() >= limits.auth_failure_sources.max(1) {
                let Some((oldest, seq)) = t.order.pop_front() else { break };
                if t.sources.get(&oldest).is_some_and(|f| f.seq == seq) {
                    t.sources.remove(&oldest);
                }
            }
            let seq = t.next_seq;
            t.next_seq += 1;
            t.order.push_back((source, seq));
            t.sources.insert(
                source,
                Failures { recent: VecDeque::new(), locked_until: None, logged_at: None, unlogged: 0, seq },
            );
        }
        let FailureTable { sources, log, .. } = &mut *t;
        let Some(f) = sources.get_mut(&source) else { return Vec::new() };
        while f.recent.front().is_some_and(|&at| now.saturating_duration_since(at) >= limits.auth_failure_window) {
            f.recent.pop_front();
        }
        f.recent.push_back(now);
        if limits.auth_failures == 0 && f.recent.len() > COUNTED_WITHOUT_LOCKOUT {
            f.recent.pop_front();
        }
        f.unlogged = f.unlogged.saturating_add(1);
        let recent = f.recent.len();
        let locked = limits.auth_failures > 0 && recent >= limits.auth_failures;
        if locked {
            f.locked_until = Some(now + limits.auth_lockout);
            f.recent.clear();
        }
        // The start of a lock is always worth a line: it passes over the source's budget, and
        // counts as its line.
        let source_may = if locked {
            f.logged_at = Some(now);
            true
        } else {
            self.may_log(f, now)
        };
        let mut lines = Vec::new();
        if source_may && self.budget(log, now, &mut lines) {
            let unlogged = std::mem::take(&mut f.unlogged);
            match (failure, locked) {
                (Failure::Wrong, true) => {
                    tracing::warn!(
                        listener = self.listener.name(),
                        source = %client,
                        failures = recent,
                        unlogged_failures = unlogged.saturating_sub(1),
                        lockout_secs = limits.auth_lockout.as_secs(),
                        "authentication failed; the source is locked out"
                    );
                    lines.push(Line::LockedOut);
                }
                (Failure::Wrong, false) => {
                    tracing::warn!(
                        listener = self.listener.name(),
                        source = %client,
                        failures = recent,
                        unlogged_failures = unlogged.saturating_sub(1),
                        "authentication failed"
                    );
                    lines.push(Line::Failed);
                }
                (Failure::OutsideSources { key_id }, locked) => {
                    tracing::warn!(key_id, source = %client, "a device key was presented from outside its allowed sources");
                    lines.push(if locked { Line::OutsideSourcesLockedOut } else { Line::OutsideSources });
                }
            }
        }
        lines
    }

    /// Whether the listener's budget lets one more line out at `now`; a `true` counts as that
    /// line. The first line of a new interval is preceded by the count of the lines held back
    /// before it, pushed to `lines`.
    fn budget(&self, log: &mut LogBudget, now: Instant, lines: &mut Vec<Line>) -> bool {
        let interval = self.limits.auth_failure_log_interval;
        if log.since.is_none_or(|since| now.saturating_duration_since(since) >= interval) {
            log.since = Some(now);
            log.lines = 0;
            let held_back = std::mem::take(&mut log.held_back);
            if held_back > 0 {
                tracing::warn!(
                    listener = self.listener.name(),
                    held_back_lines = held_back,
                    "authentication failures came from more sources than the log takes; lines about them were held back"
                );
                lines.push(Line::HeldBack(held_back));
            }
        }
        if log.lines >= self.limits.auth_failure_log_lines.max(1) {
            log.held_back = log.held_back.saturating_add(1);
            return false;
        }
        log.lines += 1;
        true
    }

    /// Whether a line about the source may be logged now; a `true` counts as that line.
    fn may_log(&self, f: &mut Failures, now: Instant) -> bool {
        if f.logged_at.is_some_and(|at| now.saturating_duration_since(at) < self.limits.auth_failure_log_interval) {
            return false;
        }
        f.logged_at = Some(now);
        true
    }

    #[cfg(test)]
    fn held(&self) -> usize {
        lock(&self.table).sources.len()
    }
}

// Connections.

#[derive(Default)]
struct ConnectionCounts {
    per_listener: HashMap<Listener, usize>,
    per_source: HashMap<(Listener, IpAddr), usize>,
}

/// The connections open on both listeners, each counted apart so that one cannot fill the
/// other: at most `max_connections` on the device listener and `admin_max_connections` on
/// the admin one, and per source of the socket peer at most `device_connections_per_source`
/// and `admin_connections_per_source`. A peer inside a trusted proxy range carries many
/// clients and is held only to its listener's total.
pub(crate) struct Connections {
    limits: Limits,
    counts: Mutex<ConnectionCounts>,
}

/// Why a connection is closed at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Full {
    Total,
    Source,
}

/// One open connection, counted until it is dropped.
pub(crate) struct ConnectionSlot {
    owner: Arc<Connections>,
    listener: Listener,
    key: Option<(Listener, IpAddr)>,
}

impl Connections {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self { limits, counts: Mutex::default() })
    }

    /// Counts a new connection from `peer`, or says which bound it would cross.
    pub(crate) fn admit(
        self: &Arc<Self>,
        listener: Listener,
        peer: IpAddr,
        trusted_proxy: bool,
    ) -> Result<ConnectionSlot, Full> {
        let mut c = lock(&self.counts);
        let total = match listener {
            Listener::Device => self.limits.max_connections,
            Listener::Admin => self.limits.admin_max_connections,
        };
        if c.per_listener.get(&listener).copied().unwrap_or(0) >= total.max(1) {
            return Err(Full::Total);
        }
        let key = if trusted_proxy {
            None
        } else {
            let per_source = match listener {
                Listener::Device => self.limits.device_connections_per_source,
                Listener::Admin => self.limits.admin_connections_per_source,
            };
            let key = (listener, source_of(peer));
            let held = c.per_source.entry(key).or_insert(0);
            if *held >= per_source.max(1) {
                return Err(Full::Source);
            }
            *held += 1;
            Some(key)
        };
        *c.per_listener.entry(listener).or_insert(0) += 1;
        Ok(ConnectionSlot { owner: self.clone(), listener, key })
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut c = lock(&self.owner.counts);
        if let Some(n) = c.per_listener.get_mut(&self.listener) {
            *n = n.saturating_sub(1);
        }
        if let Some(key) = self.key
            && let Some(held) = c.per_source.get_mut(&key)
        {
            *held = held.saturating_sub(1);
            if *held == 0 {
                c.per_source.remove(&key);
            }
        }
    }
}

// Request bodies.

/// Bytes of request bodies held in memory at one time over all requests.
pub(crate) struct BodyBudget {
    bytes: Arc<tokio::sync::Semaphore>,
    wait: Duration,
}

/// Bytes of the budget one request holds; given back when it is dropped.
#[derive(Default)]
pub(crate) struct BodyShare {
    held: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl BodyShare {
    pub(crate) fn bytes(&self) -> usize {
        self.held.as_ref().map_or(0, tokio::sync::OwnedSemaphorePermit::num_permits)
    }
}

/// The budget had no room for the request within `body_budget_wait`.
#[derive(Debug)]
pub(crate) struct NoRoom;

impl BodyBudget {
    pub(crate) fn new(limits: &Limits) -> Self {
        let total = limits.body_budget_bytes.min(tokio::sync::Semaphore::MAX_PERMITS);
        Self { bytes: Arc::new(tokio::sync::Semaphore::new(total)), wait: limits.body_budget_wait }
    }

    /// Grows `share` by `more` bytes, waiting at most what is left of `body_budget_wait`
    /// once `waited` (the time this request already waited) is taken off.
    pub(crate) async fn grow(&self, share: &mut BodyShare, more: usize, waited: &mut Duration) -> Result<(), NoRoom> {
        if more == 0 {
            return Ok(());
        }
        let n = u32::try_from(more).map_err(|_| NoRoom)?;
        let permit = match self.bytes.clone().try_acquire_many_owned(n) {
            Ok(p) => p,
            Err(_) => {
                let left = self.wait.saturating_sub(*waited);
                let started = Instant::now();
                let acquired = tokio::time::timeout(left, self.bytes.clone().acquire_many_owned(n)).await;
                *waited += started.elapsed();
                match acquired {
                    Ok(Ok(p)) => p,
                    _ => return Err(NoRoom),
                }
            }
        };
        match share.held.as_mut() {
            Some(held) => held.merge(permit),
            None => share.held = Some(permit),
        }
        Ok(())
    }
}

// Requests in flight.

/// Requests of each device key whose answer is not over yet.
#[derive(Default)]
pub(crate) struct InFlight {
    per_key: Arc<Mutex<HashMap<String, usize>>>,
}

/// One request in flight, counted until it is dropped.
pub(crate) struct InFlightSlot {
    per_key: Arc<Mutex<HashMap<String, usize>>>,
    key_id: String,
}

impl InFlight {
    /// The requests of `key_id` in flight now.
    pub(crate) fn count(&self, key_id: &str) -> usize {
        lock(&self.per_key).get(key_id).copied().unwrap_or(0)
    }

    /// Counts a request of `key_id`, unless the key already has `max` in flight.
    pub(crate) fn enter(&self, key_id: &str, max: usize) -> Option<InFlightSlot> {
        let mut m = lock(&self.per_key);
        let n = m.entry(key_id.to_owned()).or_insert(0);
        if *n >= max.max(1) {
            return None;
        }
        *n += 1;
        Some(InFlightSlot { per_key: self.per_key.clone(), key_id: key_id.to_owned() })
    }
}

impl Drop for InFlightSlot {
    fn drop(&mut self) {
        let mut m = lock(&self.per_key);
        if let Some(n) = m.get_mut(&self.key_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.key_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn limits() -> Limits {
        Limits::default()
    }

    #[test]
    fn ten_failures_within_the_window_lock_the_source_for_the_lockout() {
        let g = AuthFailures::new(Listener::Device, limits());
        let t0 = Instant::now();
        let a = ip("203.0.113.7");
        for i in 0..9 {
            g.failed_at(a, t0 + Duration::from_secs(i));
            assert_eq!(g.check_at(a, t0 + Duration::from_secs(i)), Gate::Open);
        }
        g.failed_at(a, t0 + Duration::from_secs(9));
        let until = t0 + Duration::from_secs(69);
        assert_eq!(g.check_at(a, t0 + Duration::from_secs(10)), Gate::Locked(until));
        assert_eq!(g.check_at(ip("203.0.113.8"), t0 + Duration::from_secs(10)), Gate::Open, "another source");
        assert_eq!(g.check_at(a, until), Gate::Open, "the lockout ends");
        // The failures that led to the lockout are not counted again.
        g.failed_at(a, until);
        assert_eq!(g.check_at(a, until), Gate::Open);
    }

    #[test]
    fn the_start_of_a_lock_is_logged_even_right_after_a_failure_line() {
        let g = AuthFailures::new(Listener::Device, limits());
        let t0 = Instant::now();
        let a = ip("203.0.113.7");
        assert_eq!(g.failed_at(a, t0), [Line::Failed]);
        for i in 1..9 {
            assert!(g.failed_at(a, t0 + Duration::from_millis(i)).is_empty(), "within the source's interval");
        }
        assert_eq!(g.failed_at(a, t0 + Duration::from_millis(9)), [Line::LockedOut]);
        let (gate, lines) = g.check_logged(a, t0 + Duration::from_millis(10));
        assert!(matches!(gate, Gate::Locked(_)) && lines.is_empty(), "the lock line counts as the source's line");
        let (_, lines) = g.check_logged(a, t0 + Duration::from_secs(11));
        assert_eq!(lines, [Line::Refused]);
    }

    #[test]
    fn the_listener_logs_a_bounded_number_of_lines_whatever_the_sources() {
        let l = Limits { auth_failure_log_lines: 3, ..limits() };
        let g = AuthFailures::new(Listener::Admin, l);
        let t0 = Instant::now();
        let logged: Vec<Vec<Line>> = (0..10u8).map(|i| g.failed_at(ip(&format!("203.0.113.{i}")), t0)).collect();
        assert_eq!(logged.iter().filter(|l| !l.is_empty()).count(), 3, "{logged:?}");
        // The next interval starts with the count of the lines held back.
        let next = g.failed_at(ip("203.0.113.200"), t0 + Duration::from_secs(10));
        assert_eq!(next, [Line::HeldBack(7), Line::Failed]);
        // A source held back keeps its failures for its next line.
        let later = g.failed_at(ip("203.0.113.9"), t0 + Duration::from_secs(10));
        assert_eq!(later, [Line::Failed]);
    }

    #[test]
    fn no_number_of_failures_locks_when_the_lockout_is_off() {
        let g = AuthFailures::new(Listener::Device, Limits { auth_failures: 0, ..limits() });
        let t0 = Instant::now();
        let a = ip("203.0.113.70");
        assert_eq!(g.failed_at(a, t0), [Line::Failed], "failures are still logged");
        for i in 0..3000 {
            g.failed_at(a, t0 + Duration::from_millis(i));
        }
        assert_eq!(g.check_at(a, t0 + Duration::from_secs(3)), Gate::Open);
        let held = lock(&g.table).sources.get(&a).map(|f| f.recent.len());
        assert_eq!(held, Some(COUNTED_WITHOUT_LOCKOUT), "what is held stays bounded");
    }

    #[test]
    fn a_key_from_outside_its_sources_counts_as_a_failure_and_names_the_key() {
        let g = AuthFailures::new(Listener::Device, Limits { auth_failures: 3, ..limits() });
        let t0 = Instant::now();
        let a = ip("203.0.113.71");
        let outside = |at| g.failure_at(a, at, Failure::OutsideSources { key_id: "k1" });
        assert_eq!(outside(t0), [Line::OutsideSources]);
        assert!(outside(t0 + Duration::from_millis(1)).is_empty(), "within the source's line budget");
        assert_eq!(g.failed_at(a, t0 + Duration::from_millis(2)), [Line::LockedOut], "one count for both kinds");
        assert!(matches!(g.check_at(a, t0 + Duration::from_millis(3)), Gate::Locked(_)));
        let b = ip("203.0.113.72");
        g.failed_at(b, t0);
        g.failed_at(b, t0);
        assert_eq!(
            g.failure_at(b, t0 + Duration::from_secs(1), Failure::OutsideSources { key_id: "k1" }),
            [Line::OutsideSourcesLockedOut]
        );
    }

    #[test]
    fn failures_spread_over_more_than_the_window_do_not_lock() {
        let g = AuthFailures::new(Listener::Admin, limits());
        let t0 = Instant::now();
        let a = ip("203.0.113.1");
        for i in 0..30 {
            g.failed_at(a, t0 + Duration::from_secs(7 * i));
        }
        assert_eq!(g.check_at(a, t0 + Duration::from_secs(7 * 30)), Gate::Open);
    }

    #[test]
    fn an_ipv6_network_is_one_source() {
        let g = AuthFailures::new(Listener::Device, limits());
        let t0 = Instant::now();
        for i in 0..10u16 {
            g.failed_at(IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 1, i, 0, 0, 1)), t0);
        }
        assert!(matches!(g.check_at(ip("2001:db8:0:1:ffff::9"), t0), Gate::Locked(_)));
        assert_eq!(g.check_at(ip("2001:db8:0:2::1"), t0), Gate::Open);
    }

    #[test]
    fn the_table_drops_its_oldest_source_when_full() {
        let l = Limits { auth_failure_sources: 3, auth_failures: 2, ..limits() };
        let g = AuthFailures::new(Listener::Device, l);
        let t0 = Instant::now();
        g.failed_at(ip("10.0.0.1"), t0);
        g.failed_at(ip("10.0.0.2"), t0);
        g.failed_at(ip("10.0.0.3"), t0);
        g.failed_at(ip("10.0.0.1"), t0);
        assert!(matches!(g.check_at(ip("10.0.0.1"), t0), Gate::Locked(_)));
        g.failed_at(ip("10.0.0.4"), t0);
        assert_eq!(g.held(), 3);
        assert_eq!(g.check_at(ip("10.0.0.1"), t0), Gate::Open, "the oldest source was dropped");
        // 10.0.0.2 is still held with its one failure.
        g.failed_at(ip("10.0.0.2"), t0);
        assert!(matches!(g.check_at(ip("10.0.0.2"), t0), Gate::Locked(_)));
        assert_eq!(g.held(), 3);
    }

    #[test]
    fn connections_are_bounded_per_source_and_in_all() {
        let l = Limits {
            max_connections: 3,
            admin_max_connections: 2,
            device_connections_per_source: 2,
            admin_connections_per_source: 1,
            ..limits()
        };
        let c = Connections::new(l);
        let a = ip("192.168.1.10");
        let d1 = c.admit(Listener::Device, a, false).unwrap();
        let _d2 = c.admit(Listener::Device, a, false).unwrap();
        assert_eq!(c.admit(Listener::Device, a, false).err(), Some(Full::Source));
        let _a1 = c.admit(Listener::Admin, a, false).unwrap();
        assert_eq!(c.admit(Listener::Admin, a, false).err(), Some(Full::Source));
        let _p = c.admit(Listener::Device, ip("10.0.0.1"), true).unwrap();
        assert_eq!(c.admit(Listener::Device, ip("10.0.0.2"), true).err(), Some(Full::Total));
        // The device listener is full; the admin one keeps its own room.
        let _a2 = c.admit(Listener::Admin, ip("127.0.0.1"), false).unwrap();
        assert_eq!(c.admit(Listener::Admin, ip("127.0.0.2"), false).err(), Some(Full::Total));
        drop(d1);
        let _d3 = c.admit(Listener::Device, a, false).unwrap();
    }

    #[test]
    fn in_flight_requests_are_counted_per_key() {
        let f = InFlight::default();
        let a = f.enter("k1", 2).unwrap();
        let _b = f.enter("k1", 2).unwrap();
        assert!(f.enter("k1", 2).is_none());
        let _c = f.enter("k2", 2).unwrap();
        assert_eq!((f.count("k1"), f.count("k2"), f.count("k3")), (2, 1, 0));
        drop(a);
        assert_eq!(f.count("k1"), 1);
        assert!(f.enter("k1", 2).is_some());
    }

    #[tokio::test]
    async fn the_body_budget_waits_then_gives_up() {
        let l = Limits { body_budget_bytes: 100, body_budget_wait: Duration::from_millis(50), ..limits() };
        let b = BodyBudget::new(&l);
        let mut first = BodyShare::default();
        let mut waited = Duration::ZERO;
        b.grow(&mut first, 60, &mut waited).await.unwrap();
        b.grow(&mut first, 30, &mut waited).await.unwrap();
        assert_eq!(first.bytes(), 90);
        let mut second = BodyShare::default();
        let mut waited2 = Duration::ZERO;
        assert!(b.grow(&mut second, 20, &mut waited2).await.is_err());
        assert!(waited2 >= Duration::from_millis(50));
        drop(first);
        let mut waited3 = Duration::ZERO;
        b.grow(&mut second, 100, &mut waited3).await.unwrap();
    }

    #[test]
    fn retry_after_rounds_up() {
        let now = Instant::now();
        assert_eq!(retry_after_secs(now + Duration::from_millis(1500), now), 2);
        assert_eq!(retry_after_secs(now, now), 1);
        assert_eq!(retry_after_secs(now + Duration::from_secs(60), now), 60);
    }
}
