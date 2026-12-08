//! Key requests: a laptop that knows only the server's address asks for a device key, the
//! owner approves it in the web UI after comparing a short code, and the laptop, which
//! polls meanwhile, receives the key once.
//!
//! On the device listener, with no key: `POST /enroll` files a request; `GET /enroll/{id}`
//! with `Authorization: Bearer <verifier>` reads its answer, the request's `verifier_hash`
//! being the lowercase hex SHA-256 of the verifier's bytes. On the admin API:
//! `GET /api/enrollments`, `POST /api/enrollments/{id}/approve` and `.../deny`.
//!
//! Whether `POST /enroll` is accepted is the `key_requests` setting: `off`, `always`, or
//! `window`, the default, under which requests are accepted only while the owner holds a
//! window open (`GET`, `POST` and `DELETE /api/enrollments/window`). The window lives in
//! memory only: a restart closes it, and so does a change of the setting to another mode.
//! Closing it, by hand or at its end, refuses new requests only: those filed meanwhile can
//! still be approved until they expire.
//!
//! Requests live in memory only, `limits.key_request_lifetime` from their creation
//! whatever their state; an approval leaves at least `limits.key_request_collect` to
//! collect the key. The key of an approval that expires uncollected is deleted: nobody
//! holds its secret. Expiry applies on every access and on a periodic sweep
//! (`housekeeping`). One source address holds at most `limits.key_requests_per_source`
//! of the `MAX_LISTED` places. A request takes its place before its body is read, and its
//! body must arrive within `limits.key_request_body`; whether requests are accepted is
//! decided again once the body is in, so that none is filed after the window closed.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard};

use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use pg_core::api::{
    ApproveEnrollmentRequest, CreateKeyRequest, EnrollPollResponse, EnrollRequest, EnrollResponse, EnrollStatus,
    EnrollmentState, EnrollmentView, KeyRequestWindow,
};
use pg_core::{DeviceKey, KeyRequestMode};

use crate::admin::ApiErr;
use crate::data::{BodyError, anthropic_error, read_body};
use crate::net::{ClientAddr, source_of};
use crate::state::{Shared, lock, now_ms};
use crate::validate;

/// Most requests held waiting or approved and not collected; one more is refused.
const MAX_LISTED: usize = 8;
/// Largest body of `POST /enroll`.
const MAX_BODY_BYTES: usize = 4 << 10;
/// Seconds a laptop waits between two readings of its request.
const POLL_INTERVAL_SECS: u64 = 2;
/// Longest verifier hashed; a longer one is a wrong one.
const MAX_VERIFIER_BYTES: usize = 512;
/// Fixed hash checked against when the id is unknown, so every refusal costs the same.
const DUMMY_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// Length of a window opened without saying, and the longest one, in minutes.
pub(crate) const WINDOW_DEFAULT_MINUTES: u64 = 10;
pub(crate) const WINDOW_MAX_MINUTES: u64 = 60;

/// The refusal of `POST /enroll` under the `off` mode.
const TURNED_OFF: &str = "poolgate: key requests are turned off on this server";
/// The refusal of `POST /enroll` under the `window` mode, the window closed.
const CLOSED: &str = "poolgate: key requests are closed on this server: its owner opens them for a few minutes in the \
                      web UI (Keys, then Add a computer)";

/// The table of key requests, the window in which they are accepted, and the gate approvals
/// and denials pass one at a time.
#[derive(Default)]
pub(crate) struct KeyRequests {
    table: Mutex<Table>,
    window: Mutex<Window>,
    /// Held from the check of a request to the recording of its approval or denial, the
    /// key's creation in the store included.
    gate: tokio::sync::Mutex<()>,
}

/// The window in which key requests are accepted under the `window` mode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Window {
    /// Unix ms at which it closes; `None` when it was never opened or was closed.
    until_ms: Option<i64>,
}

impl Window {
    /// Opens the window, or moves its end, to `length_ms` after `now` (unix ms).
    fn open(&mut self, now: i64, length_ms: i64) {
        self.until_ms = Some(now.saturating_add(length_ms));
    }

    /// Closes the window; true when it was open at `now`.
    fn close(&mut self, now: i64) -> bool {
        self.until_ms.take().is_some_and(|until| until > now)
    }

    /// When the window closes, while it is open at `now`.
    fn open_until(&self, now: i64) -> Option<i64> {
        self.until_ms.filter(|&until| until > now)
    }
}

/// Whether a key request is accepted at `now` under `mode`.
fn accepts(mode: KeyRequestMode, window: &Window, now: i64) -> Result<(), &'static str> {
    match mode {
        KeyRequestMode::Always => Ok(()),
        KeyRequestMode::Off => Err(TURNED_OFF),
        KeyRequestMode::Window if window.open_until(now).is_some() => Ok(()),
        KeyRequestMode::Window => Err(CLOSED),
    }
}

/// What the admin API answers about the window at `now`.
fn window_view(mode: KeyRequestMode, window: &Window, now: i64) -> KeyRequestWindow {
    let until = window.open_until(now);
    let left_ms = until.map_or(0, |u| u.saturating_sub(now));
    KeyRequestWindow {
        key_requests: mode,
        open: until.is_some(),
        open_until: until.map(|u| u.saturating_add(999).div_euclid(1000)),
        seconds_left: u64::try_from(left_ms.saturating_add(999).div_euclid(1000)).unwrap_or(0),
        accepting: accepts(mode, window, now).is_ok(),
    }
}

enum Phase {
    Pending,
    /// The key exists; `presented` is its only copy, handed out once.
    Approved {
        key_id: String,
        key_name: String,
        presented: String,
    },
    /// Kept until the laptop reads it or it expires, its name and code dropped.
    Denied,
}

struct Entry {
    name: String,
    code: String,
    verifier_hash: String,
    created_ms: i64,
    expires_ms: i64,
    remote: Option<IpAddr>,
    phase: Phase,
}

impl Entry {
    /// Listed by the admin API and counted against `MAX_LISTED`.
    fn listed(&self) -> bool {
        !matches!(self.phase, Phase::Denied)
    }
}

/// Why a request is not filed, with the unix ms at which the first place it waits for frees
/// (`now` when only requests whose body is being read hold the places).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Full {
    /// `MAX_LISTED` requests are held.
    Server(i64),
    /// Its source already holds its share.
    Source(i64),
}

/// What the laptop reading its request learns.
enum Poll {
    /// Unknown id, expired request, or wrong verifier.
    Unknown,
    Pending,
    Denied,
    Approved {
        key_id: String,
        key_name: String,
        presented: String,
    },
}

/// Why an approval or a denial cannot apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// Unknown, expired, or already denied.
    NotFound,
    AlreadyApproved,
}

impl From<Refusal> for ApiErr {
    fn from(r: Refusal) -> Self {
        match r {
            Refusal::NotFound => ApiErr::not_found("key request"),
            Refusal::AlreadyApproved => {
                ApiErr::new(StatusCode::CONFLICT, "conflict", "the key request is already approved")
            }
        }
    }
}

#[derive(Default)]
struct Table {
    entries: HashMap<String, Entry>,
    /// Requests whose body is being read, per source (`None`: no known address); each holds
    /// a place until it is filed or given up.
    reading: HashMap<Option<IpAddr>, usize>,
}

impl Table {
    /// Takes out the requests whose time is over at `now` (unix ms).
    fn sweep(&mut self, now: i64) -> Vec<(String, Entry)> {
        let gone: Vec<String> =
            self.entries.iter().filter(|(_, e)| e.expires_ms <= now).map(|(id, _)| id.clone()).collect();
        gone.into_iter().filter_map(|id| self.entries.remove(&id).map(|e| (id, e))).collect()
    }

    /// Whether a request from `remote` finds a place at `now`: `MAX_LISTED` in all and
    /// `per_source` from the source of `remote`, counting the requests whose body is being read.
    fn room(&self, remote: Option<IpAddr>, now: i64, per_source: usize) -> Result<(), Full> {
        let listed: Vec<&Entry> = self.entries.values().filter(|e| e.listed()).collect();
        let first_free = |held: &[&Entry]| held.iter().map(|e| e.expires_ms).min().unwrap_or(now);
        let reading: usize = self.reading.values().sum();
        if listed.len() + reading >= MAX_LISTED {
            return Err(Full::Server(first_free(&listed)));
        }
        if let Some(source) = remote.map(source_of) {
            let same: Vec<&Entry> =
                listed.iter().copied().filter(|e| e.remote.map(source_of) == Some(source)).collect();
            let reading = self.reading.get(&Some(source)).copied().unwrap_or(0);
            if same.len() + reading >= per_source {
                return Err(Full::Source(first_free(&same)));
            }
        }
        Ok(())
    }

    /// Holds a place for a request from `remote` while its body is read.
    fn reserve(&mut self, remote: Option<IpAddr>, now: i64, per_source: usize) -> Result<(), Full> {
        self.room(remote, now, per_source)?;
        *self.reading.entry(remote.map(source_of)).or_insert(0) += 1;
        Ok(())
    }

    /// Gives back the place `reserve` held for a request from `remote`.
    fn release(&mut self, remote: Option<IpAddr>) {
        let source = remote.map(source_of);
        if let Some(n) = self.reading.get_mut(&source) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.reading.remove(&source);
            }
        }
    }

    /// Files a request living `lifetime_ms`; returns its id and code, or why it is not
    /// filed when `MAX_LISTED` are held, or `per_source` from the source of `remote`.
    fn create(
        &mut self,
        name: String,
        verifier_hash: String,
        remote: Option<IpAddr>,
        now: i64,
        lifetime_ms: i64,
        per_source: usize,
    ) -> Result<(String, String), Full> {
        self.room(remote, now, per_source)?;
        let listed: Vec<&Entry> = self.entries.values().filter(|e| e.listed()).collect();
        let mut code = pg_core::keys::new_key_request_code();
        while listed.iter().any(|e| e.code == code) {
            code = pg_core::keys::new_key_request_code();
        }
        let mut id = pg_core::keys::new_key_request_id();
        while self.entries.contains_key(&id) {
            id = pg_core::keys::new_key_request_id();
        }
        let entry = Entry {
            name,
            code: code.clone(),
            verifier_hash,
            created_ms: now,
            expires_ms: now.saturating_add(lifetime_ms),
            remote,
            phase: Phase::Pending,
        };
        self.entries.insert(id.clone(), entry);
        Ok((id, code))
    }

    /// The answer to the laptop holding `verifier`. A denial or an approval read with the
    /// right verifier is forgotten. The hash is compared in constant time, against a dummy
    /// one when the id is unknown.
    fn poll(&mut self, id: &str, verifier: Option<&str>) -> Poll {
        let entry = self.entries.get(id);
        let hash = entry.map_or(DUMMY_HASH, |e| e.verifier_hash.as_str());
        let matches = verifier.is_some_and(|v| pg_core::keys::verify(v, hash));
        let Some(entry) = entry.filter(|_| matches) else {
            return Poll::Unknown;
        };
        if matches!(entry.phase, Phase::Pending) {
            return Poll::Pending;
        }
        match self.entries.remove(id).map(|e| e.phase) {
            Some(Phase::Approved { key_id, key_name, presented }) => Poll::Approved { key_id, key_name, presented },
            Some(Phase::Denied) => Poll::Denied,
            Some(Phase::Pending) | None => Poll::Unknown,
        }
    }

    /// The name the laptop proposed, while the request waits for the owner.
    fn pending_name(&self, id: &str) -> Result<String, Refusal> {
        match self.entries.get(id).map(|e| (&e.phase, &e.name)) {
            Some((Phase::Pending, name)) => Ok(name.clone()),
            Some((Phase::Approved { .. }, _)) => Err(Refusal::AlreadyApproved),
            Some((Phase::Denied, _)) | None => Err(Refusal::NotFound),
        }
    }

    /// Hands `key` to a waiting request, which stays collectable at least `collect_ms`
    /// from `now`. False when the request no longer waits.
    fn approve(&mut self, id: &str, key: &DeviceKey, presented: String, now: i64, collect_ms: i64) -> bool {
        match self.entries.get_mut(id) {
            Some(e) if matches!(e.phase, Phase::Pending) => {
                e.phase = Phase::Approved { key_id: key.id.clone(), key_name: key.name.clone(), presented };
                e.expires_ms = e.expires_ms.max(now.saturating_add(collect_ms));
                true
            }
            _ => false,
        }
    }

    fn deny(&mut self, id: &str) -> Result<(), Refusal> {
        match self.entries.get_mut(id) {
            Some(e) if matches!(e.phase, Phase::Pending) => {
                e.phase = Phase::Denied;
                e.name = String::new();
                e.code = String::new();
                e.remote = None;
                Ok(())
            }
            Some(Entry { phase: Phase::Approved { .. }, .. }) => Err(Refusal::AlreadyApproved),
            _ => Err(Refusal::NotFound),
        }
    }

    /// The listed requests, oldest first.
    fn views(&self) -> Vec<EnrollmentView> {
        let mut rows: Vec<(&String, &Entry)> = self.entries.iter().filter(|(_, e)| e.listed()).collect();
        rows.sort_by(|a, b| a.1.created_ms.cmp(&b.1.created_ms).then_with(|| a.0.cmp(b.0)));
        rows.into_iter()
            .map(|(id, e)| EnrollmentView {
                id: id.clone(),
                name: e.name.clone(),
                code: e.code.clone(),
                state: if matches!(e.phase, Phase::Pending) {
                    EnrollmentState::Pending
                } else {
                    EnrollmentState::Approved
                },
                created_at: e.created_ms.div_euclid(1000),
                expires_at: e.expires_ms.div_euclid(1000),
                remote: e.remote.map(|ip| ip.to_string()),
            })
            .collect()
    }

    /// Takes out the approvals holding the key `key_id`.
    fn drop_approvals_of(&mut self, key_id: &str) -> Vec<String> {
        let held: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| matches!(&e.phase, Phase::Approved { key_id: k, .. } if k == key_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &held {
            self.entries.remove(id);
        }
        held
    }
}

/// Deletes the key of an approval nobody collected, in the background.
fn delete_uncollected_key(st: &Shared, key_id: String) {
    st.db_detached("delete an uncollected key", move |s| match s.delete_key(&key_id) {
        Err(pg_store::Error::NotFound) => Ok(()),
        other => other,
    });
}

/// Forgets the requests in `expired`, deleting the keys of uncollected approvals.
fn settle_expired(st: &Shared, expired: Vec<(String, Entry)>) {
    for (id, e) in expired {
        match e.phase {
            Phase::Approved { key_id, .. } => {
                tracing::info!(id = %id, key_id = %key_id, "key request expired before its key was collected; the key is deleted");
                delete_uncollected_key(st, key_id);
            }
            Phase::Pending => tracing::info!(id = %id, "key request expired"),
            Phase::Denied => tracing::info!(id = %id, "denied key request expired"),
        }
    }
}

/// The table, once the requests past their time are taken out.
fn table(st: &Shared) -> MutexGuard<'_, Table> {
    let mut t = lock(&st.key_requests.table);
    let expired = t.sweep(now_ms());
    settle_expired(st, expired);
    t
}

/// Expires the requests past their time.
pub(crate) fn sweep(st: &Shared) {
    drop(table(st));
}

/// Forgets the approval, not collected yet, holding the key `key_id`, which the owner
/// rotated, disabled or deleted: what it would hand out no longer works, and its expiry must
/// not delete a key the owner has since dealt with. The laptop's next reading gets a 404.
pub(crate) fn forget_approval_of(st: &Shared, key_id: &str) {
    for id in table(st).drop_approvals_of(key_id) {
        tracing::info!(id = %id, key_id, "key request forgotten: its key changed before it was collected");
    }
}

/// Forgets every request, deleting the keys of uncollected approvals: the server stops.
pub(crate) fn forget_all(st: &Shared) {
    let all: Vec<(String, Entry)> = lock(&st.key_requests.table).entries.drain().collect();
    for (id, e) in all {
        if let Phase::Approved { key_id, .. } = e.phase {
            tracing::info!(id = %id, key_id = %key_id, "the server stops before the key of an approved request was collected; the key is deleted");
            delete_uncollected_key(st, key_id);
        }
    }
}

fn millis(d: std::time::Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// A JSON answer of the key request routes: never stored by a cache.
fn json_answer<T: serde::Serialize>(status: StatusCode, body: &T) -> Response {
    let mut r = (status, axum::Json(body)).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn bad_request(message: &str) -> Response {
    anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", message)
}

/// The body is declared `application/json`, with or without parameters.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// Whether key requests are accepted now; the refusal answer when they are not.
fn open_now(st: &Shared, window: &Window, now: i64) -> Result<(), Response> {
    let mode = st.server_settings().key_requests;
    accepts(mode, window, now).map_err(|message| {
        tracing::debug!(mode = mode.as_str(), "key request refused: key requests are not open");
        let mut r = anthropic_error(StatusCode::FORBIDDEN, "permission_error", message);
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        r
    })
}

/// The 429 of a request that finds no place at `now`.
fn full_answer(full: Full, now: i64) -> Response {
    let (message, first_free_ms) = match full {
        Full::Server(at) => ("poolgate: too many key requests are waiting", at),
        Full::Source(at) => ("poolgate: too many key requests are waiting from this address", at),
    };
    let mut r = anthropic_error(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", message);
    let secs = (first_free_ms.saturating_sub(now) + 999).div_euclid(1000).max(1);
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
    r
}

/// The place a request holds while its body is read; given back when dropped unless the
/// request was filed meanwhile.
struct Reservation {
    st: Shared,
    remote: Option<IpAddr>,
    held: bool,
}

impl Reservation {
    fn take(st: &Shared, remote: Option<IpAddr>) -> Result<Self, Full> {
        table(st).reserve(remote, now_ms(), st.limits.key_requests_per_source)?;
        Ok(Self { st: st.clone(), remote, held: true })
    }

    /// Gives the place back through the table already locked.
    fn release_in(mut self, t: &mut Table) {
        t.release(self.remote);
        self.held = false;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.held {
            lock(&self.st.key_requests.table).release(self.remote);
        }
    }
}

/// `POST /enroll`.
pub(crate) async fn create(st: &Shared, req: Request) -> Response {
    let now = now_ms();
    if let Err(refused) = open_now(st, &lock(&st.key_requests.window), now) {
        return refused;
    }
    let remote = req.extensions().get::<ClientAddr>().map(|c| c.0);
    let (parts, body) = req.into_parts();
    // A browser sends a cross-site POST of text or a form without asking first; for JSON it
    // asks with an OPTIONS request, which this listener refuses. So no web page a browser on
    // the network opens can file requests.
    if !is_json(&parts.headers) {
        return bad_request("poolgate: a key request is sent with Content-Type: application/json");
    }
    // The place is taken before the body is read, so that slow bodies count against the
    // source and the server like filed requests.
    let reservation = match Reservation::take(st, remote) {
        Ok(r) => r,
        Err(full) => return full_answer(full, now),
    };
    let deadline = st.limits.key_request_body;
    let read = read_body(&parts.headers, body, MAX_BODY_BYTES, deadline, deadline, &st.body_budget);
    let body = match read.await {
        Ok((b, _share)) => b,
        Err(BodyError::NoRoom) => {
            return anthropic_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "overloaded_error",
                "poolgate: too many large requests at once",
            );
        }
        Err(BodyError::TooLarge) => return bad_request("poolgate: a key request is at most 4 KiB"),
        Err(BodyError::TimedOut) => {
            return anthropic_error(
                StatusCode::REQUEST_TIMEOUT,
                "invalid_request_error",
                "poolgate: the request body did not arrive in time",
            );
        }
        Err(BodyError::Read(e)) => {
            tracing::debug!(error = %e, "key request body could not be read");
            return bad_request("poolgate: request body could not be read");
        }
    };
    // The parser's own message may quote the body: it is not passed on. A JSON array
    // would deserialize into the struct too, hence the object check first.
    let input = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .filter(serde_json::Value::is_object)
        .and_then(|v| serde_json::from_value::<EnrollRequest>(v).ok());
    let Some(input) = input else {
        return bad_request(
            "poolgate: a key request is a JSON object with only the fields name and verifier_hash, both strings",
        );
    };
    let name = match validate::name("name", &input.name) {
        Ok(n) => n,
        Err(e) => return bad_request(&format!("poolgate: {}", e.message())),
    };
    if !pg_core::keys::is_sha256_hex(&input.verifier_hash) {
        return bad_request("poolgate: verifier_hash: must be 64 lowercase hex characters");
    }
    let now = now_ms();
    let lifetime = st.limits.key_request_lifetime;
    let created = {
        let mut t = table(st);
        reservation.release_in(&mut t);
        // The window may have closed while the body was read.
        if let Err(refused) = open_now(st, &lock(&st.key_requests.window), now) {
            return refused;
        }
        t.create(name.clone(), input.verifier_hash, remote, now, millis(lifetime), st.limits.key_requests_per_source)
    };
    match created {
        Ok((id, code)) => {
            let remote = remote.map_or_else(|| "-".to_owned(), |ip| ip.to_string());
            tracing::info!(id = %id, name = %name, remote = %remote, "key request received");
            let expires_in = u64::try_from(lifetime.as_millis().div_ceil(1000)).unwrap_or(u64::MAX);
            json_answer(StatusCode::CREATED, &EnrollResponse { id, code, expires_in, interval: POLL_INTERVAL_SECS })
        }
        Err(full) => full_answer(full, now),
    }
}

/// `GET /enroll/{id}`.
pub(crate) fn poll(st: &Shared, id: &str, headers: &HeaderMap) -> Response {
    let verifier = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= MAX_VERIFIER_BYTES);
    let outcome = table(st).poll(id, verifier);
    let answer = |status, presented, key| EnrollPollResponse { status, presented, key };
    match outcome {
        Poll::Unknown => {
            anthropic_error(StatusCode::NOT_FOUND, "not_found_error", "poolgate: unknown or expired key request")
        }
        Poll::Pending => json_answer(StatusCode::OK, &answer(EnrollStatus::Pending, None, None)),
        Poll::Denied => json_answer(StatusCode::OK, &answer(EnrollStatus::Denied, None, None)),
        Poll::Approved { key_id, key_name, presented } => {
            tracing::info!(id, key_id = %key_id, "key request collected");
            json_answer(StatusCode::OK, &answer(EnrollStatus::Approved, Some(presented), Some(key_name)))
        }
    }
}

/// `GET /api/enrollments`.
pub(crate) fn list(st: &Shared) -> Vec<EnrollmentView> {
    table(st).views()
}

/// `GET /api/enrollments/window`.
pub(crate) fn window(st: &Shared) -> KeyRequestWindow {
    window_view(st.server_settings().key_requests, &lock(&st.key_requests.window), now_ms())
}

/// `POST /api/enrollments/window`: opens the window for `minutes` (1 to
/// `WINDOW_MAX_MINUTES`, checked by the caller), or moves its end there. Refused under the
/// `off` mode, where it would open nothing.
pub(crate) fn open_window(st: &Shared, minutes: u64) -> Result<KeyRequestWindow, ApiErr> {
    let mode = st.server_settings().key_requests;
    if mode == KeyRequestMode::Off {
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            "conflict",
            "key requests are turned off in the settings: choose \"window\" or \"always\" there first",
        )
        .about("key_requests", "turned_off"));
    }
    let now = now_ms();
    let length = std::time::Duration::from_secs(minutes.saturating_mul(60));
    let mut window = lock(&st.key_requests.window);
    window.open(now, millis(length));
    tracing::info!(minutes, "key requests opened");
    Ok(window_view(mode, &window, now))
}

/// `DELETE /api/enrollments/window`: closes the window, whether it was open or not.
pub(crate) fn close_window(st: &Shared) -> KeyRequestWindow {
    let now = now_ms();
    let mut window = lock(&st.key_requests.window);
    if window.close(now) {
        tracing::info!("key requests closed");
    }
    window_view(st.server_settings().key_requests, &window, now)
}

/// Closes the window when the setting changes to a mode that does not use it, so that a
/// later return to `window` starts closed.
pub(crate) fn mode_changed(st: &Shared, mode: KeyRequestMode) {
    if mode != KeyRequestMode::Window && lock(&st.key_requests.window).close(now_ms()) {
        tracing::info!(mode = mode.as_str(), "key requests window closed: the setting changed");
    }
}

/// `POST /api/enrollments/{id}/approve`: creates the key as `POST /api/keys` does, the
/// name defaulting to the one the laptop proposed, and hands it to the request. It runs as
/// its own task: a closed admin connection drops the caller, and must not stop it between
/// the key's creation and its hand-over, which would leave a key nobody can collect.
pub(crate) async fn approve(st: &Shared, id: &str, req: ApproveEnrollmentRequest) -> Result<DeviceKey, ApiErr> {
    let (st, id) = (st.clone(), id.to_owned());
    tokio::spawn(async move { approve_now(&st, &id, req).await })
        .await
        .map_err(|e| ApiErr::internal("approve a key request", e))?
}

async fn approve_now(st: &Shared, id: &str, req: ApproveEnrollmentRequest) -> Result<DeviceKey, ApiErr> {
    let _gate = st.key_requests.gate.lock().await;
    let proposed = table(st).pending_name(id)?;
    let create = CreateKeyRequest {
        name: req.name.unwrap_or(proposed),
        owner: req.owner,
        route: req.route,
        allow_paid: req.allow_paid.unwrap_or(false),
        paid_daily_cap_usd: req.paid_daily_cap_usd,
        limits: req.limits,
    };
    let (key, presented) = crate::admin::insert_key(st, create).await?;
    let handed = table(st).approve(id, &key, presented, now_ms(), millis(st.limits.key_request_collect));
    if !handed {
        // The request expired while the key was being stored.
        let del = key.id.clone();
        st.db(move |s| s.delete_key(&del)).await?;
        return Err(Refusal::NotFound.into());
    }
    tracing::info!(id, key_id = %key.id, "key request approved");
    Ok(key)
}

/// `POST /api/enrollments/{id}/deny`.
pub(crate) async fn deny(st: &Shared, id: &str) -> Result<(), ApiErr> {
    let _gate = st.key_requests.gate.lock().await;
    table(st).deny(id)?;
    tracing::info!(id, "key request denied");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pg_core::keys::key_request_verifier_hash;

    const LIFE: i64 = 600_000;
    const COLLECT: i64 = 60_000;

    fn file(t: &mut Table, verifier: &str, now: i64) -> Result<(String, String), Full> {
        t.create("laptop".into(), key_request_verifier_hash(verifier), None, now, LIFE, 3)
    }

    fn file_from(t: &mut Table, remote: &str, now: i64) -> Result<(String, String), Full> {
        t.create("laptop".into(), key_request_verifier_hash("v"), Some(remote.parse().unwrap()), now, LIFE, 3)
    }

    fn key(id: &str) -> DeviceKey {
        DeviceKey {
            id: id.into(),
            name: "laptop".into(),
            owner: None,
            route: vec!["default".into()],
            enabled: true,
            created_at: 0,
            last_used_at: None,
            allow_paid: false,
            paid_daily_cap_micros: None,
            allowed_sources: Vec::new(),
            max_in_flight: None,
            requests_per_minute: None,
            tokens_per_day: None,
        }
    }

    fn state(p: &Poll) -> &'static str {
        match p {
            Poll::Unknown => "unknown",
            Poll::Pending => "pending",
            Poll::Denied => "denied",
            Poll::Approved { .. } => "approved",
        }
    }

    #[test]
    fn the_window_opens_moves_closes_and_ends_on_its_own() {
        const MIN: i64 = 60_000;
        let mut w = Window::default();
        let shut = |w: &Window, now| accepts(KeyRequestMode::Window, w, now);
        assert_eq!(shut(&w, 0), Err(CLOSED), "closed until opened");
        let view = window_view(KeyRequestMode::Window, &w, 0);
        assert_eq!((view.open, view.open_until, view.seconds_left, view.accepting), (false, None, 0, false));

        w.open(1_000, 10 * MIN);
        assert_eq!(shut(&w, 1_000), Ok(()));
        let view = window_view(KeyRequestMode::Window, &w, 1_000);
        assert_eq!((view.open, view.open_until, view.seconds_left, view.accepting), (true, Some(601), 600, true));
        assert_eq!(window_view(KeyRequestMode::Window, &w, 1_001).seconds_left, 600, "rounded up");

        // Opening again moves the end, later or sooner.
        w.open(5 * MIN, 30 * MIN);
        assert_eq!(w.open_until(5 * MIN), Some(35 * MIN));
        w.open(6 * MIN, MIN);
        assert_eq!(w.open_until(6 * MIN), Some(7 * MIN));

        // At its end it closes by itself.
        assert_eq!(shut(&w, 7 * MIN - 1), Ok(()));
        assert_eq!(shut(&w, 7 * MIN), Err(CLOSED));
        let view = window_view(KeyRequestMode::Window, &w, 7 * MIN);
        assert_eq!((view.open, view.open_until, view.seconds_left), (false, None, 0));
        assert!(!w.close(7 * MIN), "an ended window was not open any more");

        // Closed by hand.
        w.open(0, MIN);
        assert!(w.close(1));
        assert_eq!(shut(&w, 1), Err(CLOSED));
        assert!(!w.close(1), "closing twice is fine");
    }

    #[test]
    fn the_mode_decides_before_the_window() {
        let mut open = Window::default();
        open.open(0, 60_000);
        let closed = Window::default();
        for w in [&open, &closed] {
            assert_eq!(accepts(KeyRequestMode::Off, w, 1), Err(TURNED_OFF));
            assert_eq!(accepts(KeyRequestMode::Always, w, 1), Ok(()));
        }
        assert!(window_view(KeyRequestMode::Always, &closed, 1).accepting);
        assert!(!window_view(KeyRequestMode::Off, &open, 1).accepting);
    }

    #[test]
    fn at_most_eight_are_held_and_a_denial_or_an_expiry_frees_a_place() {
        let mut t = Table::default();
        let ids: Vec<String> = (0..MAX_LISTED as i64).map(|i| file(&mut t, "v", 1000 + i).unwrap().0).collect();
        assert_eq!(
            file(&mut t, "v", 2000),
            Err(Full::Server(1000 + LIFE)),
            "the first place frees when the oldest expires"
        );
        t.deny(&ids[3]).unwrap();
        let (ninth, _) = file(&mut t, "v", 2000).expect("a denial frees a place");
        assert_eq!(t.entries.len(), MAX_LISTED + 1, "the denial is kept for the laptop to read");
        assert!(file(&mut t, "v", 2001).is_err());
        // The approved and not collected still count.
        assert!(t.approve(&ids[7], &key("k7"), "k7.s".into(), 2002, COLLECT));
        assert!(file(&mut t, "v", 2003).is_err());
        let expired = t.sweep(1000 + LIFE);
        assert_eq!(expired.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), [ids[0].as_str()]);
        assert!(file(&mut t, "v", 1000 + LIFE).is_ok(), "an expiry frees a place");
        assert!(t.entries.contains_key(&ninth));
    }

    #[test]
    fn one_source_holds_its_share_of_the_places() {
        let mut t = Table::default();
        let first = file_from(&mut t, "192.168.1.10", 1000).unwrap().0;
        file_from(&mut t, "192.168.1.10", 1001).unwrap();
        file_from(&mut t, "192.168.1.10", 1002).unwrap();
        assert_eq!(file_from(&mut t, "192.168.1.10", 1003), Err(Full::Source(1000 + LIFE)));
        // Another address, and an IPv6 network, each have their own share.
        file_from(&mut t, "100.64.0.5", 1004).unwrap();
        for host in ["2001:db8:0:1::10", "2001:db8:0:1::11", "2001:db8:0:1:aaaa::1"] {
            file_from(&mut t, host, 1005).unwrap();
        }
        assert!(
            matches!(file_from(&mut t, "2001:db8:0:1:ffff::2", 1006), Err(Full::Source(_))),
            "one /64 is one source"
        );
        // A denial frees the source's place; an approval not collected keeps it.
        t.deny(&first).unwrap();
        let (again, _) = file_from(&mut t, "192.168.1.10", 1008).unwrap();
        assert!(t.approve(&again, &key("k1"), "k1.s".into(), 1009, COLLECT));
        assert!(matches!(file_from(&mut t, "192.168.1.10", 1010), Err(Full::Source(_))));
        assert_eq!(t.views().iter().filter(|v| v.remote.as_deref() == Some("192.168.1.10")).count(), 3);
        file_from(&mut t, "2001:db8:0:2::10", 1011).unwrap();
        assert!(
            matches!(file_from(&mut t, "10.0.0.1", 1012), Err(Full::Server(_))),
            "the places of the whole server count first"
        );
    }

    #[test]
    fn a_request_whose_body_is_being_read_holds_its_place() {
        let mut t = Table::default();
        let a: Option<IpAddr> = Some("192.168.1.10".parse().unwrap());
        let a_again: Option<IpAddr> = Some("192.168.1.10".parse().unwrap());
        for _ in 0..3 {
            t.reserve(a, 1000, 3).unwrap();
        }
        assert_eq!(t.reserve(a_again, 1000, 3), Err(Full::Source(1000)), "three bodies being read fill the share");
        assert!(file_from(&mut t, "192.168.1.10", 1000).is_err(), "and keep a filed request out too");
        t.release(a);
        file_from(&mut t, "192.168.1.10", 1001).expect("a body given up frees its place");
        // Five more sources reading fill the server's places.
        for i in 0..5 {
            t.reserve(Some(format!("10.0.0.{i}").parse().unwrap()), 1002, 3).unwrap();
        }
        assert!(matches!(t.reserve(Some("10.0.1.1".parse().unwrap()), 1002, 3), Err(Full::Server(_))));
        assert!(matches!(file_from(&mut t, "10.0.1.2", 1002), Err(Full::Server(_))));
        t.release(Some("10.0.0.0".parse().unwrap()));
        assert!(t.reading.values().sum::<usize>() == 6 && !t.reading.contains_key(&Some("10.0.0.0".parse().unwrap())));
        file_from(&mut t, "10.0.1.2", 1003).unwrap();
    }

    #[test]
    fn an_approval_whose_key_changed_is_dropped() {
        let mut t = Table::default();
        let (a, _) = file(&mut t, "v", 0).unwrap();
        let (b, _) = file(&mut t, "v", 0).unwrap();
        assert!(t.approve(&a, &key("k1"), "k1.s".into(), 0, COLLECT));
        assert!(t.drop_approvals_of("k2").is_empty());
        assert_eq!(t.drop_approvals_of("k1"), std::slice::from_ref(&a));
        assert_eq!(state(&t.poll(&a, Some("v"))), "unknown");
        assert!(t.sweep(LIFE).iter().all(|(id, _)| *id == b), "nothing left to delete at expiry");
    }

    #[test]
    fn codes_are_unique_among_the_listed_requests() {
        let mut t = Table::default();
        for i in 0..MAX_LISTED as i64 {
            file(&mut t, "v", i).unwrap();
        }
        let views = t.views();
        let mut codes: Vec<&str> = views.iter().map(|v| v.code.as_str()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), MAX_LISTED);
        assert!(views.windows(2).all(|w| w[0].created_at <= w[1].created_at));
    }

    #[test]
    fn only_the_right_verifier_reads_a_request_and_an_answer_is_read_once() {
        let mut t = Table::default();
        let (a, _) = file(&mut t, "right", 0).unwrap();
        assert_eq!(state(&t.poll(&a, Some("wrong"))), "unknown");
        assert_eq!(state(&t.poll(&a, None)), "unknown");
        assert_eq!(state(&t.poll("ffffffffffffffff", Some("right"))), "unknown");
        assert_eq!(state(&t.poll(&a, Some("right"))), "pending");
        assert_eq!(state(&t.poll(&a, Some("right"))), "pending");

        assert!(t.approve(&a, &key("k1"), "k1.secret".into(), 10, COLLECT));
        assert_eq!(state(&t.poll(&a, Some("wrong"))), "unknown", "a wrong verifier does not take the key");
        match t.poll(&a, Some("right")) {
            Poll::Approved { key_id, key_name, presented } => {
                assert_eq!((key_id.as_str(), key_name.as_str(), presented.as_str()), ("k1", "laptop", "k1.secret"));
            }
            other => panic!("{}", state(&other)),
        }
        assert_eq!(state(&t.poll(&a, Some("right"))), "unknown", "given once");

        let (b, _) = file(&mut t, "right", 0).unwrap();
        t.deny(&b).unwrap();
        assert_eq!(state(&t.poll(&b, Some("wrong"))), "unknown");
        assert_eq!(state(&t.poll(&b, Some("right"))), "denied");
        assert_eq!(state(&t.poll(&b, Some("right"))), "unknown", "a denial is forgotten once read");
    }

    #[test]
    fn approvals_and_denials_apply_to_waiting_requests_only() {
        let mut t = Table::default();
        let (a, _) = file(&mut t, "v", 0).unwrap();
        let (b, _) = file(&mut t, "v", 0).unwrap();
        assert_eq!(t.pending_name(&a), Ok("laptop".into()));
        assert_eq!(t.pending_name("nope"), Err(Refusal::NotFound));
        assert!(t.approve(&a, &key("k1"), "k1.s".into(), 0, COLLECT));
        assert_eq!(t.pending_name(&a), Err(Refusal::AlreadyApproved));
        assert_eq!(t.deny(&a), Err(Refusal::AlreadyApproved));
        assert!(!t.approve(&a, &key("k2"), "k2.s".into(), 0, COLLECT));
        t.deny(&b).unwrap();
        assert_eq!(t.deny(&b), Err(Refusal::NotFound));
        assert_eq!(t.pending_name(&b), Err(Refusal::NotFound));
        assert_eq!(t.views().len(), 1, "a denial is not listed");
        assert_eq!(t.views()[0].state, EnrollmentState::Approved);
    }

    #[test]
    fn an_approval_leaves_time_to_collect_and_its_key_goes_with_its_expiry() {
        let mut t = Table::default();
        let (a, _) = file(&mut t, "v", 0).unwrap();
        let late = LIFE - 1000;
        assert!(t.approve(&a, &key("k1"), "k1.s".into(), late, COLLECT));
        assert_eq!(t.views()[0].expires_at, (late + COLLECT) / 1000);
        assert!(t.sweep(LIFE).is_empty(), "still collectable after the request's own time");
        let expired = t.sweep(late + COLLECT);
        assert_eq!(expired.len(), 1);
        assert!(matches!(&expired[0].1.phase, Phase::Approved { key_id, .. } if key_id == "k1"));
        assert_eq!(state(&t.poll(&a, Some("v"))), "unknown");

        // An early approval keeps the request's own time.
        let (b, _) = file(&mut t, "v", 0).unwrap();
        assert!(t.approve(&b, &key("k2"), "k2.s".into(), 5, COLLECT));
        assert_eq!(t.views()[0].expires_at, LIFE / 1000);
    }
}
