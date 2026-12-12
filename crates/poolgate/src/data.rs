//! The device-facing listener: authenticates the device key, picks an account, forwards,
//! relays the answer as it streams and books its usage. It also takes the key requests of
//! laptops that have no key yet (`crate::enroll`).

use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use pg_core::api::HelloResponse;
use pg_core::body::{AccountUuidSlot, peek_request};
use pg_core::pool::{CapScope, Observation, SelectCtx, Selection};
use pg_core::quota::codex_unsupported_model;
use pg_core::refusal::{account_refusal_code, paid_budget_refusal};
use pg_core::spend::{next_utc_midnight, price_micros, request_cost_micros, utc_day};
use pg_core::sse::{
    MAX_RESPONSES_EVENT_BYTES, ResponsesTap, UsageTap, reported_cost_from_json, responses_usage_from_json,
    usage_from_json,
};
use pg_core::{
    AccountKind, AccountRefusal, ApiKeyConfig, ApiVendor, CostSource, DeviceKey, Provider, RequestRecord, Usage,
};
use pg_upstream::{UpstreamTarget, outgoing_body, response_head_timeout};

use crate::guard::{BodyBudget, BodyShare, Gate, InFlightSlot, retry_after_secs};
use crate::keylimits::RefusalRow;
use crate::net::ClientAddr;
use crate::state::{Shared, TokenError, lock, now_ms, now_secs};
use crate::usage_watch::{UsageMiss, header_label};
use crate::validate::{DataRoute, classify, codex_session_id, device_path_parts};

/// Most subscription (oauth) accounts one request is tried on.
const MAX_ATTEMPTS: usize = 6;
/// Most API-key accounts one request is tried on, counted apart from the subscriptions.
const MAX_PAID_ATTEMPTS: usize = 2;
/// Longest wait for one reading of an OpenRouter generation record.
const GENERATION_TIMEOUT: Duration = Duration::from_secs(10);
/// The upstream header naming the window a quota answer is about.
const CLAIM_HEADER: &str = "anthropic-ratelimit-unified-representative-claim";
/// The claim sent when no window is known to keep the accounts out.
const DEFAULT_CLAIM: &str = "seven_day";
/// Non-streamed answers up to this size are read for usage while they are relayed.
const MAX_JSON_TAP_BYTES: usize = 1 << 20;
const SESSION_HEADER: &str = "x-claude-code-session-id";
/// The session header of the Codex CLI.
const CODEX_SESSION_HEADER: &str = "session-id";
/// Most of an upstream error body read to tell an account refusal from a request error.
const MAX_ERROR_PEEK_BYTES: usize = 64 << 10;
/// Longest wait for that much of an upstream error body.
const ERROR_PEEK_TIMEOUT: Duration = Duration::from_secs(10);
/// Smallest buffer a request body gets.
const MIN_BODY_BUFFER: usize = 8 << 10;
/// How long a refused account (403 without a refusal code) stays out of rotation.
const REFUSED_BENCH_SECS: i64 = 300;
/// Longest model name or session id kept in the ledger.
const MAX_LEDGER_FIELD_CHARS: usize = 256;
/// Longest refusal message kept on an account.
const MAX_REFUSAL_MESSAGE_CHARS: usize = 200;
/// Longest refusal code kept on an account.
const MAX_REFUSAL_CODE_CHARS: usize = 64;

pub(crate) fn router(state: Shared) -> Router {
    Router::new().fallback(handle).with_state(state)
}

/// The body of an error answer poolgate makes, in the shape the client of `provider` reads:
/// the Anthropic error object, or for codex the `{"error": {...}}` object of the ChatGPT
/// backend, carrying `resets_at` (unix seconds) when a quota return time is known.
fn error_body(provider: Provider, kind: &str, message: &str, resets_at: Option<i64>) -> serde_json::Value {
    match provider {
        Provider::Anthropic => serde_json::json!({ "type": "error", "error": { "type": kind, "message": message } }),
        Provider::Codex => {
            let mut error = serde_json::json!({ "type": kind, "message": message });
            if let Some(at) = resets_at {
                error["resets_at"] = at.into();
            }
            serde_json::json!({ "error": error })
        }
    }
}

/// An error answer poolgate makes, in the shape of `provider`.
fn error_response(
    provider: Provider,
    status: StatusCode,
    kind: &str,
    message: &str,
    resets_at: Option<i64>,
) -> Response {
    let mut r = (status, axum::Json(error_body(provider, kind, message, resets_at))).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// An error answer in the Anthropic shape.
pub(crate) fn anthropic_error(status: StatusCode, kind: &str, message: &str) -> Response {
    error_response(Provider::Anthropic, status, kind, message, None)
}

/// The provider whose error shape an answer to `path` takes.
fn provider_of_path(path: &str) -> Provider {
    match device_path(path) {
        Some((_, tail)) if tail.starts_with("/backend-api/") => Provider::Codex,
        _ => Provider::Anthropic,
    }
}

/// The answer to a source locked out after failed authentications.
fn locked_out(provider: Provider, until: std::time::Instant) -> Response {
    let mut r = error_response(
        provider,
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limit_error",
        "poolgate: too many failed authentications from this address; try again later",
        None,
    );
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(retry_after_secs(until, std::time::Instant::now())));
    r
}

async fn handle(State(st): State<Shared>, req: Request) -> Response {
    let started = Instant::now();
    let path = req.uri().path().to_owned();
    let client = ClientAddr::of(&req);
    if let Gate::Locked(until) = st.device_auth.check(client) {
        return locked_out(provider_of_path(&path), until);
    }
    match classify(req.method(), &path) {
        DataRoute::HelloHead => StatusCode::OK.into_response(),
        DataRoute::HelloGet { presented, pool } => match authenticate(&st, client, presented).await {
            Ok(key) => match pool {
                Some(pool) if !key.route.iter().any(|p| p == pool) => error_response(
                    Provider::Anthropic,
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    &pool_not_in_route(pool),
                    None,
                ),
                _ => axum::Json(HelloResponse {
                    ok: true,
                    poolgate: env!("CARGO_PKG_VERSION").to_owned(),
                    key: key.name,
                    pool: pool.map(str::to_owned),
                })
                .into_response(),
            },
            Err(refused) => refused.answer(Provider::Anthropic),
        },
        DataRoute::NotFound => {
            let status = StatusCode::NOT_FOUND;
            let mut provider = Provider::Anthropic;
            if let Some((presented, tail)) = device_path(&path) {
                if tail.starts_with("/backend-api/") {
                    provider = Provider::Codex;
                }
                match authenticate(&st, client, presented).await {
                    Ok(key) => {
                        let now = std::time::Instant::now();
                        match st.unserved_lines.decide_at(&key.id, UNSERVED_LINES_PER_MINUTE, now) {
                            RefusalRow::Book => {
                                // Everything after the key, the pool segment included: a bad
                                // pool name is often why the path is not served.
                                let after_key = &path["/d/".len() + presented.len()..];
                                tracing::info!(method = %req.method(), path = after_key, status = status.as_u16(), "device request to a path poolgate does not serve");
                            }
                            RefusalRow::Skip { first: true } => tracing::info!(
                                key_id = %key.id,
                                lines_per_minute = UNSERVED_LINES_PER_MINUTE,
                                "a device key keeps asking for paths poolgate does not serve; the next ones within the \
                                 minute are answered without a log line"
                            ),
                            RefusalRow::Skip { first: false } => {}
                        }
                    }
                    Err(refused @ Refused::OutsideSources(_)) => return refused.answer(provider),
                    Err(Refused::Unknown) => {}
                }
            }
            error_response(provider, status, "not_found_error", "poolgate: no such route", None)
        }
        DataRoute::Forward { presented, pool, upstream_path, provider, inference } => {
            let call =
                Call { upstream_path: upstream_path.to_owned(), pool: pool.map(str::to_owned), provider, inference };
            forward(st, req, client, presented.to_owned(), call, started).await
        }
        DataRoute::Enroll => crate::enroll::create(&st, req).await,
        DataRoute::EnrollPoll { id } => crate::enroll::poll(&st, id, req.headers()),
    }
}

/// Lines logged per key and minute for its requests to paths poolgate does not serve: a key
/// that keeps sending them cannot make the log grow without bound.
const UNSERVED_LINES_PER_MINUTE: usize = 10;

/// The presented key and the tail in `/d/{presented}[/pool/{pool}]/{tail}`: the tail is
/// what follows the pool segment, whatever that segment holds, so that the answer to a path
/// with a pool takes the shape of the provider the tail names.
fn device_path(path: &str) -> Option<(&str, &str)> {
    device_path_parts(path).map(|p| (p.presented, p.tail))
}

/// Fixed hash checked against when the key id is unknown, so both refusals cost the same.
const DUMMY_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Why a presented device key is not accepted.
enum Refused {
    /// Malformed, unknown, wrong or disabled.
    Unknown,
    /// The right enabled key, from outside the sources it is accepted from.
    OutsideSources(Box<DeviceKey>),
}

const UNKNOWN_KEY: &str = "poolgate: unknown or disabled device key";
const OUTSIDE_SOURCES: &str = "poolgate: this device key is not accepted from this address";

/// The refusal of a path naming a pool its key's route does not hold. The key itself was
/// accepted: this is no failed authentication.
fn pool_not_in_route(pool: &str) -> String {
    format!("poolgate: this device key's route does not include the pool \"{pool}\"")
}

impl Refused {
    /// The answer to a request with no booking, in the shape of `provider`.
    fn answer(&self, provider: Provider) -> Response {
        match self {
            Refused::Unknown => {
                error_response(provider, StatusCode::BAD_REQUEST, "invalid_request_error", UNKNOWN_KEY, None)
            }
            Refused::OutsideSources(_) => {
                error_response(provider, StatusCode::FORBIDDEN, "permission_error", OUTSIDE_SOURCES, None)
            }
        }
    }
}

/// The enabled device key `presented` names, if its secret is right and `client` is within
/// the key's allowed sources. A wrong secret, an unknown id or a malformed key counts as a
/// failed authentication of `client`, as does the right key from outside its sources; the
/// right secret of a disabled key does not.
async fn authenticate(st: &Shared, client: IpAddr, presented: &str) -> Result<DeviceKey, Refused> {
    let Some((id, secret)) = pg_core::keys::parse_presented(presented) else {
        st.device_auth.failed(client);
        return Err(Refused::Unknown);
    };
    let lookup_id = id.to_owned();
    let found = match st.db(move |s| s.get_key_with_hash(&lookup_id)).await {
        Ok(f) => f,
        Err(e) => {
            tracing::error!(error = %e, "device key lookup failed");
            return Err(Refused::Unknown);
        }
    };
    match found {
        Some((key, hash)) => {
            if !pg_core::keys::verify(secret, &hash) {
                st.device_auth.failed(client);
                return Err(Refused::Unknown);
            }
            if !key.enabled {
                return Err(Refused::Unknown);
            }
            if !source_allowed(&key.allowed_sources, client) {
                st.device_auth.outside_sources(client, &key.id);
                return Err(Refused::OutsideSources(Box::new(key)));
            }
            Ok(key)
        }
        None => {
            let _ = pg_core::keys::verify(secret, DUMMY_HASH);
            st.device_auth.failed(client);
            Err(Refused::Unknown)
        }
    }
}

/// Whether `client` is within `sources`; no sources is anywhere. A range that does not read
/// takes in no address.
fn source_allowed(sources: &[String], client: IpAddr) -> bool {
    sources.is_empty()
        || sources.iter().filter_map(|s| s.parse::<crate::net::IpRange>().ok()).any(|range| range.contains(client))
}

/// The tokens of a request, as `DeviceKey::tokens_per_day` counts them.
fn request_tokens(usage: &Usage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_creation_input_tokens)
        .saturating_add(usage.cache_read_input_tokens)
}

/// Bytes counted as one token when an answer's usage is not known in full.
const BYTES_PER_ESTIMATED_TOKEN: u64 = 4;

/// The tokens `DeviceKey::tokens_per_day` counts for an answer that ended before it said
/// its usage: the input and output it said so far, or the bytes of the request and of the
/// answer relayed, whichever is more. The account was charged for that work all the same.
fn estimated_tokens(usage: &Usage, request_bytes: u64, relayed_bytes: u64) -> u64 {
    let input = usage
        .input_tokens
        .saturating_add(usage.cache_creation_input_tokens)
        .saturating_add(usage.cache_read_input_tokens);
    input
        .max(request_bytes / BYTES_PER_ESTIMATED_TOKEN)
        .saturating_add(usage.output_tokens.max(relayed_bytes / BYTES_PER_ESTIMATED_TOKEN))
}

/// Checks the key's tokens of today and its requests of the last minute before an inference
/// request is forwarded; the refusal, when one of them is used up. The minute is counted last:
/// a request it accepts is one that is forwarded.
async fn check_key_budgets(st: &Shared, key: &DeviceKey) -> Option<KeyRefusal> {
    if let Some(budget) = key.tokens_per_day {
        let now = now_secs();
        match crate::keylimits::tokens_on_day(st, &key.id, utc_day(now)).await {
            Ok(used) if used >= budget => {
                return Some(KeyRefusal {
                    status: StatusCode::TOO_MANY_REQUESTS,
                    kind: "rate_limit_error",
                    message: format!(
                        "poolgate: this device key has used its {budget} tokens for today; the count starts again at \
                         00:00 UTC"
                    ),
                    retry_after: Some(next_utc_midnight(now).saturating_sub(now).max(1).unsigned_abs()),
                });
            }
            Ok(_) => {}
            Err(e) => tracing::error!(key_id = %key.id, error = %e, "reading the tokens of a device key failed"),
        }
    }
    if let Some(limit) = key.requests_per_minute {
        let now = std::time::Instant::now();
        if let Err(at) = st.key_rates.admit_at(&key.id, limit, now) {
            return Some(KeyRefusal {
                status: StatusCode::TOO_MANY_REQUESTS,
                kind: "rate_limit_error",
                message: format!("poolgate: this device key is limited to {limit} requests per minute"),
                retry_after: Some(retry_after_secs(at, now)),
            });
        }
    }
    None
}

/// A request refused on one of its key's own limits.
struct KeyRefusal {
    status: StatusCode,
    kind: &'static str,
    message: String,
    /// Whole seconds until the request may be sent again.
    retry_after: Option<u64>,
}

pub(crate) enum BodyError {
    TooLarge,
    Read(String),
    TimedOut,
    /// The body budget had no room for it in time.
    NoRoom,
}

/// The capacity a body buffer of `capacity` bytes grows to so as to hold `needed`: twice as
/// much each time, from `MIN_BODY_BUFFER`, never past the declared length or `max`, never
/// under `needed`. The buffer grows with what is really sent, whatever length is declared.
fn body_capacity(capacity: usize, needed: usize, declared: Option<u64>, max: usize) -> usize {
    if needed <= capacity {
        return capacity;
    }
    let ceiling = declared.map_or(max, |n| usize::try_from(n).unwrap_or(usize::MAX).min(max));
    let grown = capacity.saturating_mul(2).max(MIN_BODY_BUFFER).min(ceiling);
    grown.max(needed)
}

/// Reads the request body, at most `max` bytes, giving up when the client sends nothing
/// for `gap` or has not finished within `total`. The memory the body takes is taken from
/// `budget` before the buffer grows, as bytes arrive; the returned share holds it until it is
/// dropped.
pub(crate) async fn read_body(
    headers: &HeaderMap,
    body: Body,
    max: usize,
    gap: Duration,
    total: Duration,
    budget: &BodyBudget,
) -> Result<(Bytes, BodyShare), BodyError> {
    let declared =
        headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max as u64) {
        return Err(BodyError::TooLarge);
    }
    let deadline = tokio::time::Instant::now() + total;
    let mut buf: Vec<u8> = Vec::new();
    let mut share = BodyShare::default();
    let mut waited = Duration::ZERO;
    let mut stream = body.into_data_stream();
    loop {
        let wait = (tokio::time::Instant::now() + gap).min(deadline);
        let chunk = match tokio::time::timeout_at(wait, stream.next()).await {
            Ok(Some(chunk)) => chunk.map_err(|e| BodyError::Read(e.to_string()))?,
            Ok(None) => break,
            Err(_) => return Err(BodyError::TimedOut),
        };
        let needed = buf.len() + chunk.len();
        if needed > max {
            return Err(BodyError::TooLarge);
        }
        let capacity = body_capacity(buf.capacity(), needed, declared, max);
        if capacity > buf.capacity() {
            let more = capacity.saturating_sub(share.bytes());
            budget.grow(&mut share, more, &mut waited).await.map_err(|_| BodyError::NoRoom)?;
            buf.reserve_exact(capacity - buf.len());
            // The allocator may hand out more than asked: that is memory held too.
            let extra = buf.capacity().saturating_sub(share.bytes());
            budget.grow(&mut share, extra, &mut waited).await.map_err(|_| BodyError::NoRoom)?;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((Bytes::from(buf), share))
}

/// `bytes` in MiB when it is a whole number of them, in bytes otherwise.
fn size_text(bytes: usize) -> String {
    if bytes >= 1 << 20 && bytes.is_multiple_of(1 << 20) {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{bytes} bytes")
    }
}

/// Why an account could not serve this request.
enum Failure {
    /// Transport error, or no usable token for a reason other than a refused grant.
    Upstream(String),
    /// The upstream refused the account: a 403, an account refusal, or a 401 that a
    /// fresh token did not cure.
    Refused,
    Quota(Return),
    /// A daily spend cap is all that keeps the request from a paid account.
    SpendCapped {
        scope: CapScope,
        retry_at: i64,
    },
    NeedsLogin,
    /// A codex account's plan does not serve the request model: its own 400, relayed when
    /// no other account can take the request.
    ModelDenied(Box<Stored>),
}

/// When the earliest out-of-quota account serves again, and the window that keeps it out.
#[derive(Debug, Clone, Default, PartialEq)]
struct Return {
    at: Option<i64>,
    claim: Option<String>,
    /// When that account's 5-hour window resets, when known.
    five_hour_reset: Option<i64>,
}

impl Return {
    /// The earlier of two returns, with its claim; an unknown time loses to a known one.
    fn earliest(self, other: Return) -> Return {
        match (self.at, other.at) {
            (Some(a), Some(b)) if a < b => self,
            (Some(a), Some(b)) if b < a => other,
            (Some(_), None) => self,
            (None, Some(_)) => other,
            _ => Return {
                at: self.at,
                claim: self.claim.or(other.claim),
                five_hour_reset: self.five_hour_reset.or(other.five_hour_reset),
            },
        }
    }

    /// Whether the 5-hour window is what keeps the account out until `at`: the claim names it
    /// and the window resets then.
    fn held_by_five_hour_window(&self) -> bool {
        self.claim.as_deref() == Some("five_hour") && self.at.is_some() && self.five_hour_reset == self.at
    }
}

/// An upstream answer read whole, kept to be relayed later.
struct Stored {
    head: ResponseHead,
    body: Bytes,
}

/// What the path says about a forwarded call.
struct Call {
    upstream_path: String,
    /// The one pool the path names: the request is served by it alone, in place of the key's
    /// route.
    pool: Option<String>,
    provider: Provider,
    inference: bool,
}

async fn forward(
    st: Shared,
    req: Request,
    client: IpAddr,
    presented: String,
    call: Call,
    started: Instant,
) -> Response {
    let Call { upstream_path, pool: chosen_pool, provider, inference } = call;
    let (parts, body) = req.into_parts();

    let key = match authenticate(&st, client, &presented).await {
        Ok(key) => key,
        Err(Refused::OutsideSources(key)) => {
            let mut booking = Booking::new(st.clone(), &key, upstream_path, started);
            booking.record.provider = provider;
            return booking.refuse(KeyRefusal {
                status: StatusCode::FORBIDDEN,
                kind: "permission_error",
                message: OUTSIDE_SOURCES.to_owned(),
                retry_after: None,
            });
        }
        Err(refused) => return refused.answer(provider),
    };
    drop(presented);
    st.touch_key(&key.id, now_secs());

    let mut booking = Booking::new(st.clone(), &key, upstream_path.clone(), started);
    booking.record.provider = provider;
    booking.inference = inference;
    // A pool outside the route is refused before the request takes a slot or a unit of the
    // key's budgets: it is never forwarded.
    if let Some(pool) = chosen_pool.as_deref()
        && !key.route.iter().any(|p| p == pool)
    {
        return booking.refuse(KeyRefusal {
            status: StatusCode::FORBIDDEN,
            kind: "permission_error",
            message: pool_not_in_route(pool),
            retry_after: None,
        });
    }
    let max_in_flight = key.max_in_flight.map_or(st.limits.key_in_flight, |n| n as usize);
    match st.in_flight.enter(&key.id, max_in_flight) {
        Some(slot) => booking.in_flight = Some(slot),
        None => {
            return booking.refuse(KeyRefusal {
                status: StatusCode::TOO_MANY_REQUESTS,
                kind: "rate_limit_error",
                message: "poolgate: too many requests in flight for this key".to_owned(),
                retry_after: None,
            });
        }
    }
    if inference && let Some(refusal) = check_key_budgets(&st, &key).await {
        return booking.refuse(refusal);
    }

    let limits = &st.limits;
    let read =
        read_body(&parts.headers, body, limits.body_max_bytes, limits.body_gap, limits.body_total, &st.body_budget);
    // The share of the body budget is held as long as the body may be sent again.
    let (body, _body_share) = match read.await {
        Ok(b) => b,
        Err(BodyError::NoRoom) => {
            return booking.answer(
                StatusCode::SERVICE_UNAVAILABLE,
                "overloaded_error",
                "poolgate: too many large requests at once",
            );
        }
        Err(BodyError::TimedOut) => {
            return booking.answer(
                StatusCode::REQUEST_TIMEOUT,
                "invalid_request_error",
                "poolgate: the request body did not arrive in time",
            );
        }
        Err(BodyError::TooLarge) => {
            return booking.answer(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                &format!("poolgate: request body is larger than {}", size_text(st.limits.body_max_bytes)),
            );
        }
        Err(BodyError::Read(e)) => {
            tracing::debug!(error = %e, "request body could not be read");
            return booking.answer(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "poolgate: request body could not be read",
            );
        }
    };

    booking.request_bytes = body.len() as u64;
    let info = peek_request(&body);
    let session = match provider {
        Provider::Anthropic => parts
            .headers
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or(info.session_id.clone()),
        Provider::Codex => parts
            .headers
            .get(CODEX_SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(codex_session_id)
            .map(str::to_owned),
    };
    booking.record.model = info.model.clone();
    booking.record.session_id = session.clone();

    let path_and_query = match parts.uri.query() {
        Some(q) => format!("{upstream_path}?{q}"),
        None => upstream_path,
    };
    // A pool named in the path is the whole route of the request: every selection, the
    // final answer and the model check see that pool alone.
    let route = match &chosen_pool {
        Some(pool) => vec![pool.clone()],
        None => key.route.clone(),
    };
    // Pools outside the route are worth naming only when the route is the key's own.
    let name_other_pools = chosen_pool.is_none();
    // Subscription and paid attempts have budgets of their own: once one is spent, every
    // account of that tier is excluded from the selections that follow.
    let (oauth_ids, paid_ids): (Vec<String>, Vec<String>) = {
        let pool = lock(&st.pool);
        let (paid, oauth): (Vec<_>, Vec<_>) = pool.accounts().iter().partition(|a| a.kind == AccountKind::ApiKey);
        (oauth.into_iter().map(|a| a.id.clone()).collect(), paid.into_iter().map(|a| a.id.clone()).collect())
    };
    let subscription_budget = oauth_ids.len().clamp(1, MAX_ATTEMPTS);
    let paid_possible = key.allow_paid && inference && provider == Provider::Anthropic && !paid_ids.is_empty();
    let (mut subscription_tries, mut paid_tries) = (0usize, 0usize);
    let uuid_slot = AccountUuidSlot::find(&body);
    let mut tried: Vec<String> = Vec::new();
    let mut last: Option<Failure> = None;

    loop {
        let subscriptions_spent = subscription_tries >= subscription_budget;
        let paid_spent = !paid_possible || paid_tries >= MAX_PAID_ATTEMPTS;
        if subscriptions_spent && paid_spent {
            return give_up(booking, last, &route, name_other_pools);
        }
        let mut exclude = tried.clone();
        if subscriptions_spent {
            exclude.extend(oauth_ids.iter().cloned());
        }
        if paid_spent {
            exclude.extend(paid_ids.iter().cloned());
        }
        let selection = {
            let now = now_secs();
            let mut pool = lock(&st.pool);
            let key_paid_remaining =
                key.paid_daily_cap_micros.map(|cap| cap.saturating_sub(pool.key_spent_today(&key.id, now)));
            pool.select(&SelectCtx {
                now,
                route: &route,
                model: info.model.as_deref(),
                session_id: session.as_deref(),
                exclude: &exclude,
                provider,
                inference,
                key_id: &key.id,
                allow_paid: key.allow_paid,
                key_paid_remaining,
            })
        };
        let (account_id, pool_name) = match selection {
            Selection::Use { account_id, pool, moved_from, ticket, .. } => {
                booking.ticket = Some(ticket);
                // The pool compares with the account of the previous served request of this
                // (session, bucket), not with earlier attempts of this one.
                booking.moved = moved_from.is_some();
                (account_id, pool)
            }
            Selection::NoAccounts => {
                let last = match last {
                    Some(f @ (Failure::Upstream(_) | Failure::Refused | Failure::ModelDenied(_))) => f,
                    _ => {
                        // Every codex account of the route sits the model out: the refusal
                        // is final for the model, so it is answered as the backend words it.
                        if let Some(model) = info.model.as_deref()
                            && model_denied_in_route(&st, &route, provider, model)
                        {
                            let model: String = model.chars().take(64).collect();
                            return booking.answer(
                                StatusCode::BAD_REQUEST,
                                "invalid_request_error",
                                &format!(
                                    "The '{model}' model is not supported when using Codex with a ChatGPT account."
                                ),
                            );
                        }
                        Failure::NeedsLogin
                    }
                };
                return give_up(booking, Some(last), &route, name_other_pools);
            }
            Selection::SpendCapped { scope, retry_at } => {
                let last = match last {
                    Some(f @ (Failure::Upstream(_) | Failure::Refused | Failure::ModelDenied(_))) => f,
                    _ => Failure::SpendCapped { scope, retry_at },
                };
                return give_up(booking, Some(last), &route, name_other_pools);
            }
            Selection::Exhausted { retry_at, claim } => {
                // The pool claims the 5-hour window only for a wait that ends at its reset.
                let five_hour_reset = retry_at.filter(|_| claim.as_deref() == Some("five_hour"));
                let pool_return = Return { at: retry_at, claim, five_hour_reset };
                let last = match last {
                    Some(f @ (Failure::Upstream(_) | Failure::Refused | Failure::ModelDenied(_))) => f,
                    Some(Failure::Quota(r)) => Failure::Quota(pool_return.earliest(r)),
                    _ => Failure::Quota(pool_return),
                };
                return give_up(booking, Some(last), &route, name_other_pools);
            }
        };

        let account = lock(&st.pool).account(&account_id).cloned();
        tried.push(account_id.clone());
        if account.as_ref().is_some_and(|a| a.kind == AccountKind::ApiKey) {
            paid_tries += 1;
        } else {
            subscription_tries += 1;
        }
        booking.record.attempts = tried.len() as u32;
        booking.record.account_id = Some(account_id.clone());
        booking.record.account_name = Some(account.as_ref().map(|a| a.name.clone()).unwrap_or_default());
        booking.record.pool = Some(pool_name);
        let Some(account) = account else {
            booking.end_attempt(false);
            last = Some(Failure::Upstream("the account was removed".into()));
            continue;
        };
        let subscription = account.kind == AccountKind::Oauth;

        let send_body = match outgoing_body(&body, &account, uuid_slot) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(account_id = %account_id, error = %e, "no request body for the account");
                booking.end_attempt(false);
                last = Some(Failure::Upstream(e.to_string()));
                continue;
            }
        };
        booking.record.paid = account.kind == AccountKind::ApiKey;

        // The token the upstream refused with a 401, once one was.
        let mut rejected: Option<String> = None;
        let mut may_have_run = false;
        let failure = loop {
            let token = match st.access_token(&account_id, rejected.as_deref()).await {
                Ok(t) => t,
                Err(TokenError::InvalidGrant) => {
                    st.mark_needs_login(&account_id).await;
                    break Failure::NeedsLogin;
                }
                Err(TokenError::Other(m)) => break Failure::Upstream(m),
            };
            if account.kind == AccountKind::ApiKey
                && api_base(&st, &account_id) != account.api.as_ref().map(|a| a.upstream_base.clone())
            {
                // The key and the base were replaced since this attempt began.
                break Failure::Upstream("the account was changed".into());
            }
            let target = match UpstreamTarget::for_account(&st.endpoints, &account, &token) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(account_id = %account_id, error = %e, "no upstream target for the account");
                    break Failure::Upstream(e.to_string());
                }
            };
            let sent =
                st.forwarder.send(parts.method.clone(), &path_and_query, &parts.headers, send_body.clone(), &target);
            let resp = match tokio::time::timeout(response_head_timeout(&account), sent).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    tracing::warn!(account_id = %account_id, error = %e, "upstream request failed");
                    break Failure::Upstream("upstream unreachable".into());
                }
                Err(_) => {
                    tracing::warn!(account_id = %account_id, "upstream sent no response head in time");
                    // The upstream may still run the request it was sent, and bill it.
                    may_have_run = true;
                    break Failure::Upstream("upstream timed out".into());
                }
            };
            let status = resp.status().as_u16();
            let (observation, had_refusal) = {
                let mut pool = lock(&st.pool);
                let had_refusal = pool.account(&account_id).is_some_and(|a| a.refusal.is_some());
                (pool.observe(&account_id, status, resp.headers(), info.model.as_deref(), now_secs()), had_refusal)
            };
            st.persist_quota(&account_id);
            match observation {
                // A 400 can be about the account rather than the request: an Anthropic
                // account refusal code, or a ChatGPT plan that does not serve the model.
                Observation::Pass if status == 400 && subscription && is_json(resp.headers()) => {
                    let head = ResponseHead::of(&resp);
                    let peeked = peek_body(resp).await;
                    match account.provider {
                        Provider::Anthropic => {
                            if let Some(code) =
                                peeked.complete.then(|| account_refusal_code(400, &peeked.prefix)).flatten()
                            {
                                refuse_account(&st, &account_id, Some(code), 400, &peeked.prefix).await;
                                break Failure::Refused;
                            }
                        }
                        Provider::Codex => {
                            if peeked.complete
                                && let Some(model) = info.model.as_deref()
                                && codex_unsupported_model(&peeked.prefix, model)
                            {
                                tracing::info!(account_id = %account_id, model, "the account's plan does not serve the model, failing over");
                                lock(&st.pool).deny_model(&account_id, model, now_secs());
                                st.persist_quota(&account_id);
                                break Failure::ModelDenied(Box::new(Stored { head, body: peeked.prefix }));
                            }
                        }
                    }
                    let prefix = futures_util::stream::once(std::future::ready(Ok(peeked.prefix)));
                    return relay(head, Box::pin(prefix.chain(peeked.rest)), booking);
                }
                Observation::Pass | Observation::RateLimited => {
                    if status < 400 && had_refusal {
                        st.clear_refusal(&account_id);
                    }
                    let head = ResponseHead::of(&resp);
                    return relay(head, Box::pin(resp.bytes_stream()), booking);
                }
                Observation::QuotaExhausted { retry_at } => {
                    tracing::info!(account_id = %account_id, "account out of quota, rotating");
                    let claim = (account.provider == Provider::Anthropic)
                        .then(|| resp.headers().get(CLAIM_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned))
                        .flatten()
                        .filter(|c| !c.is_empty());
                    let five_hour_reset = resp
                        .headers()
                        .get("anthropic-ratelimit-unified-5h-reset")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<i64>().ok());
                    break Failure::Quota(Return { at: retry_at, claim, five_hour_reset });
                }
                Observation::Refused => {
                    let peeked = peek_body(resp).await;
                    let code = peeked.complete.then(|| account_refusal_code(403, &peeked.prefix)).flatten();
                    refuse_account(&st, &account_id, code, status, &peeked.prefix).await;
                    break Failure::Refused;
                }
                Observation::KeyRefused => {
                    let peeked = peek_body(resp).await;
                    let mut refusal = refusal_of(status, &peeked.prefix, now_secs());
                    refusal.code = "invalid_api_key".into();
                    st.record_refusal(&account_id, refusal);
                    st.mark_needs_login(&account_id).await;
                    break Failure::Refused;
                }
                Observation::OutOfCredit { until } => {
                    let peeked = peek_body(resp).await;
                    tracing::warn!(account_id = %account_id, until, "API-key account out of credit, failing over");
                    let mut refusal = refusal_of(status, &peeked.prefix, now_secs());
                    refusal.code = "http_402".into();
                    st.record_refusal(&account_id, refusal);
                    break Failure::Refused;
                }
                Observation::PaidForbidden => {
                    let head = ResponseHead::of(&resp);
                    let peeked = peek_body(resp).await;
                    if peeked.complete && paid_budget_refusal(&peeked.prefix) {
                        let now = now_secs();
                        tracing::warn!(account_id = %account_id, "API-key account over a budget, failing over");
                        st.record_refusal(&account_id, refusal_of(status, &peeked.prefix, now));
                        lock(&st.pool).bench(&account_id, next_utc_midnight(now));
                        st.persist_quota(&account_id);
                        break Failure::Refused;
                    }
                    let prefix = futures_util::stream::once(std::future::ready(Ok(peeked.prefix)));
                    return relay(head, Box::pin(prefix.chain(peeked.rest)), booking);
                }
                Observation::Unauthorized if rejected.is_none() => rejected = Some(token),
                Observation::Unauthorized => {
                    // A fresh token was refused too: this request moves on, and a later one
                    // gets to refresh again. Only a refused grant signs the account out.
                    tracing::warn!(account_id = %account_id, "upstream refused a fresh token, failing over");
                    break Failure::Refused;
                }
            }
        };
        booking.end_attempt(false);
        // A paid attempt that was refused or never reached the upstream cost nothing: the
        // request is booked as paid only while a paid upstream may have run it.
        if !may_have_run {
            booking.record.paid = false;
        }
        last = Some(match (failure, last) {
            (Failure::Quota(r), Some(Failure::Quota(prev))) => Failure::Quota(r.earliest(prev)),
            (f, _) => f,
        });
    }
}

/// The base URL the pool holds now for an API-key account.
fn api_base(st: &Shared, account_id: &str) -> Option<String> {
    lock(&st.pool).account(account_id).and_then(|a| a.api.as_ref()).map(|a| a.upstream_base.clone())
}

/// Whether a signed-in codex account of the route was denied `model` within the last day.
fn model_denied_in_route(st: &Shared, route: &[String], provider: Provider, model: &str) -> bool {
    if provider != Provider::Codex {
        return false;
    }
    let now = now_secs();
    lock(&st.pool).accounts().iter().any(|a| {
        a.provider == Provider::Codex
            && a.enabled
            && a.status == pg_core::AccountStatus::Ready
            && a.pools.iter().any(|p| route.contains(p))
            && a.quota.model_is_denied(model, now)
    })
}

/// Takes a refusing account out of rotation: until a new sign-in for a refusal code that
/// names the account, for a while otherwise. What the upstream said is kept on the account.
async fn refuse_account(st: &Shared, account_id: &str, code: Option<&str>, status: u16, body: &[u8]) {
    st.record_refusal(account_id, refusal_of(status, body, now_secs()));
    match code {
        Some(code) => {
            tracing::warn!(account_id, code, "upstream refused the account");
            st.mark_needs_login(account_id).await;
        }
        None => {
            tracing::warn!(
                account_id,
                bench_secs = REFUSED_BENCH_SECS,
                "upstream refused the account (403), failing over"
            );
            lock(&st.pool).bench(account_id, now_secs() + REFUSED_BENCH_SECS);
            st.persist_quota(account_id);
        }
    }
}

/// What an upstream refusal said: `error.details.error_code` (or `http_<status>`) and
/// `error.message` on one plain line.
fn refusal_of(status: u16, body: &[u8], at: i64) -> AccountRefusal {
    let v: Option<serde_json::Value> = serde_json::from_slice(body).ok();
    let error = v.as_ref().and_then(|v| v.get("error"));
    let code = error
        .and_then(|e| e.pointer("/details/error_code"))
        .and_then(serde_json::Value::as_str)
        .filter(|c| !c.is_empty())
        .map_or_else(|| format!("http_{status}"), |c| plain_line(c, MAX_REFUSAL_CODE_CHARS));
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(|m| plain_line(m, MAX_REFUSAL_MESSAGE_CHARS));
    let message = match message {
        Some(m) if !m.is_empty() => m,
        _ => format!("the upstream refused the account (HTTP {status})"),
    };
    AccountRefusal { code, message, at }
}

/// Unix seconds as an RFC 3339 UTC timestamp, e.g. `2026-12-05T08:00:00Z`.
fn rfc3339(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (proleptic Gregorian), H. Hinnant's algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// The text on one line, whitespace and control characters folded into single spaces,
/// at most `max` characters.
pub(crate) fn plain_line(text: &str, max: usize) -> String {
    let words: Vec<&str> =
        text.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect();
    words.join(" ").chars().take(max).collect()
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("application/json"))
}

/// The start of an upstream body and the stream of what follows it.
struct Peeked {
    prefix: Bytes,
    rest: ByteStream,
    /// The body ended within the prefix.
    complete: bool,
}

/// Reads up to `MAX_ERROR_PEEK_BYTES` of the body, waiting at most `ERROR_PEEK_TIMEOUT`.
async fn peek_body(resp: reqwest::Response) -> Peeked {
    let mut rest: ByteStream = Box::pin(resp.bytes_stream());
    let mut buf = BytesMut::new();
    let deadline = tokio::time::Instant::now() + ERROR_PEEK_TIMEOUT;
    let complete = loop {
        if buf.len() >= MAX_ERROR_PEEK_BYTES {
            break false;
        }
        match tokio::time::timeout_at(deadline, rest.next()).await {
            Ok(Some(Ok(chunk))) => buf.extend_from_slice(&chunk),
            Ok(None) => break true,
            Ok(Some(Err(e))) => {
                tracing::debug!(error = %e, "upstream error body broke");
                break false;
            }
            Err(_) => break false,
        }
    };
    Peeked { prefix: buf.freeze(), rest, complete }
}

/// Sets `retry-after` to the seconds until `at`, at least 1; returns the instant it names.
fn set_retry_after(resp: &mut Response, at: i64, now: i64) -> i64 {
    let secs = at.saturating_sub(now).max(1);
    resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
    now + secs
}

/// The headers an Anthropic client reads a usage limit from: the pool is refused until
/// `reset`, held out by the window `claim`, when one is named.
fn set_rejected_headers(resp: &mut Response, reset: i64, claim: Option<&str>) {
    let h = resp.headers_mut();
    h.insert("anthropic-ratelimit-unified-status", HeaderValue::from_static("rejected"));
    h.insert("anthropic-ratelimit-unified-reset", HeaderValue::from(reset));
    if let Some(v) = claim.and_then(|c| HeaderValue::from_str(c).ok()) {
        h.insert(CLAIM_HEADER, v);
    }
}

/// When the 5-hour window is known to hold the accounts out until their return, its own
/// status and reset headers, as the upstream sends them on its own quota 429: `rejected`
/// until `reset`. A `seven_day` claim also stands for a model-scoped weekly bucket, so it
/// gets no window headers of its own.
fn set_window_headers(resp: &mut Response, reset: i64, ret: &Return) {
    if !ret.held_by_five_hour_window() {
        return;
    }
    let h = resp.headers_mut();
    h.insert("anthropic-ratelimit-unified-5h-status", HeaderValue::from_static("rejected"));
    h.insert("anthropic-ratelimit-unified-5h-reset", HeaderValue::from(reset));
}

/// The answer when no account served the request through `route`. With `name_other_pools`,
/// a request that found no signed-in account is told which pools outside the route hold
/// one; without it, the answer names `route` alone.
fn give_up(booking: Booking, last: Option<Failure>, route: &[String], name_other_pools: bool) -> Response {
    let provider = booking.record.provider;
    let pools = &format!("[{}]", route.join(", "));
    match last {
        Some(Failure::Upstream(m)) => booking.answer(
            StatusCode::BAD_GATEWAY,
            "api_error",
            &format!("poolgate: no account could be reached ({m})"),
        ),
        Some(Failure::Refused) => booking.answer(
            StatusCode::BAD_GATEWAY,
            "api_error",
            &format!("poolgate: the upstream refused every account tried in pools {pools}"),
        ),
        Some(Failure::ModelDenied(stored)) => {
            let Stored { head, body } = *stored;
            relay(head, Box::pin(futures_util::stream::once(std::future::ready(Ok(body)))), booking)
        }
        Some(Failure::Quota(ret)) => {
            let now = now_secs();
            let Some(at) = ret.at else {
                return booking.answer(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    &format!("poolgate: every account of pools {pools} is out of quota"),
                );
            };
            let back = at.max(now + 1);
            let message = format!(
                "poolgate: every account of pools {pools} is out of quota; the first one is back at {}",
                rfc3339(back)
            );
            let mut resp =
                booking.answer_until(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", &message, Some(back));
            let reset = set_retry_after(&mut resp, back, now);
            if provider == Provider::Anthropic {
                set_rejected_headers(&mut resp, reset, Some(ret.claim.as_deref().unwrap_or(DEFAULT_CLAIM)));
                set_window_headers(&mut resp, reset, &ret);
            }
            resp
        }
        Some(Failure::SpendCapped { scope, retry_at }) => {
            let now = now_secs();
            let message = format!("poolgate: daily spend limit reached ({})", scope.as_str());
            let mut resp =
                booking.answer_until(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", &message, Some(retry_at));
            let reset = set_retry_after(&mut resp, retry_at, now);
            if provider == Provider::Anthropic {
                set_rejected_headers(&mut resp, reset, None);
            }
            resp
        }
        Some(Failure::NeedsLogin) | None => {
            let label = provider_label(provider);
            let elsewhere = if name_other_pools {
                let pool = lock(&booking.st.pool);
                pools_outside_route(pool.accounts(), provider, route)
            } else {
                Vec::new()
            };
            let message = if elsewhere.is_empty() {
                format!("poolgate: no signed-in {label} account in pools {pools}")
            } else {
                tracing::warn!(
                    provider = provider.as_str(),
                    route = %pools,
                    pools_with_accounts = %elsewhere.join(","),
                    "a request found no signed-in account of its provider in its key's route, while some are signed in \
                     in other pools: add one of those pools to the key's route, or the account to a pool of the route"
                );
                format!(
                    "poolgate: no signed-in {label} account in pools {pools}; {label} accounts are signed in in pools \
                     [{}]: add one of them to this device key's route",
                    elsewhere.join(", ")
                )
            };
            let mut resp = booking.answer(StatusCode::SERVICE_UNAVAILABLE, "api_error", &message);
            resp.headers_mut().insert("x-should-retry", HeaderValue::from_static("false"));
            resp
        }
    }
}

/// What `relay` needs of an upstream response besides its body.
struct ResponseHead {
    status: StatusCode,
    headers: HeaderMap,
    content_type: String,
}

impl ResponseHead {
    fn of(resp: &reqwest::Response) -> Self {
        let content_type =
            resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        Self { status: resp.status(), headers: pg_upstream::client_response_headers(resp.headers()), content_type }
    }
}

fn relay(head: ResponseHead, body: ByteStream, mut booking: Booking) -> Response {
    let ResponseHead { status, headers, content_type } = head;
    let codex = booking.record.provider == Provider::Codex;
    let tap = Tap::for_answer(&content_type, codex);
    // A codex inference answer served whole is watched for a usage that never shows.
    let watch = (codex && booking.inference && status == StatusCode::OK).then(|| AnswerForm {
        content_type: header_label(headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok())),
        content_encoding: header_label(headers.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok())),
    });
    booking.record.status = status.as_u16();
    // Switched means served by another account than the request before; a relayed error
    // served nothing.
    booking.record.switched = booking.moved && status.as_u16() < 400;
    let stream = RelayStream { inner: body, tap, bytes: 0, watch, booking: Some(booking) };
    let mut out = Response::new(Body::from_stream(stream));
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out
}

/// The form of an answer, as the usage warning names it.
struct AnswerForm {
    content_type: String,
    content_encoding: String,
}

/// Reads the usage of an answer as it is relayed.
enum Tap {
    Sse(Box<UsageTap>),
    Responses(Box<ResponsesTap>),
    Json {
        buf: Vec<u8>,
        codex: bool,
    },
    /// The content type names neither a stream nor JSON: the first bytes decide.
    Undecided {
        codex: bool,
    },
    /// A JSON body larger than the tap keeps.
    TooLarge,
    None,
}

/// The SSE field names a stream can start with.
const SSE_FIELDS: [&[u8]; 5] = [b"event:", b"data:", b"id:", b"retry:", b":"];

impl Tap {
    /// The tap for an answer of `content_type` (lowercased): an event stream or JSON as
    /// named, anything else decided by its first bytes.
    fn for_answer(content_type: &str, codex: bool) -> Tap {
        if content_type.starts_with("text/event-stream") {
            Self::stream(codex)
        } else if content_type.starts_with("application/json") {
            Tap::Json { buf: Vec::new(), codex }
        } else {
            Tap::Undecided { codex }
        }
    }

    fn stream(codex: bool) -> Tap {
        if codex { Tap::Responses(Box::new(ResponsesTap::new())) } else { Tap::Sse(Box::new(UsageTap::new())) }
    }

    /// Most of a JSON body read for usage: a Responses body carries the whole output.
    fn json_cap(codex: bool) -> usize {
        if codex { MAX_RESPONSES_EVENT_BYTES } else { MAX_JSON_TAP_BYTES }
    }

    fn feed(&mut self, chunk: &[u8]) {
        if let Tap::Undecided { codex } = *self {
            let start = chunk.iter().position(|b| !b.is_ascii_whitespace()).map_or(&[][..], |i| &chunk[i..]);
            let start = start.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(start);
            if start.is_empty() {
                return;
            }
            let field = |f: &&[u8]| start.starts_with(f) || (start.len() < f.len() && f.starts_with(start));
            *self = if SSE_FIELDS.iter().any(field) {
                Self::stream(codex)
            } else if start[0] == b'{' {
                Tap::Json { buf: Vec::new(), codex }
            } else {
                Tap::None
            };
        }
        match self {
            Tap::Sse(t) => t.feed(chunk),
            Tap::Responses(t) => t.feed(chunk),
            Tap::Json { buf, codex } => {
                if buf.len() + chunk.len() <= Self::json_cap(*codex) {
                    buf.extend_from_slice(chunk);
                } else {
                    *self = Tap::TooLarge;
                }
            }
            Tap::Undecided { .. } | Tap::TooLarge | Tap::None => {}
        }
    }

    fn result(&self) -> (Usage, Option<String>) {
        match self {
            Tap::Sse(t) => (t.usage(), t.model().map(str::to_owned)),
            Tap::Responses(t) => (t.usage(), t.model().map(str::to_owned)),
            Tap::Json { buf, codex: false } if !buf.is_empty() => usage_from_json(buf).unwrap_or_default(),
            Tap::Json { buf, codex: true } if !buf.is_empty() => responses_usage_from_json(buf).unwrap_or_default(),
            _ => (Usage::default(), None),
        }
    }

    /// The error a stream that ended before its terminal event is booked with.
    fn truncated(&self) -> Option<&'static str> {
        match self {
            Tap::Sse(t) if !t.completed() => Some("stream ended before message_stop"),
            Tap::Responses(t) if !t.completed() => Some("stream ended before response.completed"),
            _ => None,
        }
    }

    /// What an answer whose usage was not found looked like, content left out.
    fn miss(&self, path: &str, form: &AnswerForm, bytes: u64, ended: &'static str) -> UsageMiss {
        let mut miss = UsageMiss {
            path: path.to_owned(),
            content_type: form.content_type.clone(),
            content_encoding: form.content_encoding.clone(),
            reader: "none",
            bytes,
            events: 0,
            unparsed_events: 0,
            last_event_types: Vec::new(),
            terminal_event: false,
            pending_event: false,
            ended,
        };
        match self {
            Tap::Responses(t) => {
                miss.reader = "sse";
                miss.events = t.events();
                miss.unparsed_events = t.unparsed_events();
                miss.last_event_types = t.recent_kinds();
                miss.terminal_event = t.completed();
                miss.pending_event = t.has_pending();
            }
            Tap::Sse(t) => {
                miss.reader = "sse";
                miss.events = t.events();
                miss.unparsed_events = t.unparsed_events();
                miss.last_event_types = t.recent_kinds();
                miss.terminal_event = t.completed();
                miss.pending_event = t.has_pending();
            }
            Tap::Json { .. } => miss.reader = "json",
            Tap::Undecided { .. } => miss.reader = "undecided",
            Tap::TooLarge => miss.reader = "json_too_large",
            Tap::None => {}
        }
        miss
    }

    /// What the answer says about its own cost: `usage.cost` and the message id.
    fn cost_hint(&self) -> CostHint {
        match self {
            Tap::Sse(t) => CostHint { reported: t.reported_cost(), message_id: t.message_id().map(str::to_owned) },
            Tap::Json { buf, codex: false } if !buf.is_empty() => {
                CostHint { reported: reported_cost_from_json(buf), message_id: json_message_id(buf) }
            }
            _ => CostHint::default(),
        }
    }
}

/// Top-level `id` of a non-streamed Messages API answer.
fn json_message_id(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    v.get("id").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(|s| s.chars().take(256).collect())
}

/// What a relayed answer said about its own cost.
#[derive(Debug, Clone, Default, PartialEq)]
struct CostHint {
    /// `usage.cost`, credits taken as USD.
    reported: Option<f64>,
    /// The message id, which names the OpenRouter generation.
    message_id: Option<String>,
}

/// How the cost of a paid request becomes known.
#[derive(Debug, Clone, PartialEq)]
enum CostPlan {
    /// Known when the request ends.
    Known(i64, CostSource),
    /// Read from OpenRouter's generation record after the request; `fallback` is the
    /// priced cost used when that record never answers.
    Generation {
        message_id: String,
        fallback: Option<i64>,
    },
    Unknown,
}

/// The first cost source that gives a figure: the reported cost; OpenRouter's generation
/// record for a served answer that reported none; the account's prices applied to the
/// tokens of `model`, the model the answer names. A served answer whose usage was never
/// seen has no priced figure: its tokens are unknown, not zero. A figure above
/// `MAX_REQUEST_COST_MICROS` counts as none.
fn plan_cost(api: Option<&ApiKeyConfig>, status: u16, hint: CostHint, model: Option<&str>, usage: &Usage) -> CostPlan {
    if let Some(cost) = hint.reported {
        match request_cost_micros(cost) {
            Some(micros) => return CostPlan::Known(micros, CostSource::Reported),
            None => tracing::warn!(cost, "the upstream reported a cost that is not believable; it is not booked"),
        }
    }
    let unseen = status < 400 && *usage == Usage::default();
    let priced = api.zip(model).filter(|_| !unseen).and_then(|(api, m)| price_micros(&api.prices, m, usage));
    if status < 400
        && api.is_some_and(|a| a.vendor == ApiVendor::Openrouter)
        && let Some(message_id) = hint.message_id
    {
        return CostPlan::Generation { message_id, fallback: priced };
    }
    priced.map_or(CostPlan::Unknown, |p| CostPlan::Known(p, CostSource::Priced))
}

/// A paid ledger row whose cost is read from OpenRouter's generation record.
struct GenerationFollowUp {
    row_id: i64,
    /// Unix second the request started: the cost counts on that UTC day.
    started_at: i64,
    account_id: String,
    key_id: String,
    message_id: String,
    fallback: Option<i64>,
    ended: std::time::Instant,
}

/// Reads the generation's cost at each of `limits.generation_retry_delays` after the
/// request ended, until one reading gives it; falls back to the priced cost. The cost goes
/// on the ledger row and into today's spend.
async fn follow_generation(st: Shared, f: GenerationFollowUp) {
    for delay in st.limits.generation_retry_delays {
        tokio::time::sleep_until(tokio::time::Instant::from_std(f.ended + delay)).await;
        if let Some(cost) = read_generation_cost(&st, &f.account_id, &f.message_id).await {
            match request_cost_micros(cost) {
                Some(micros) => {
                    settle_cost(&st, &f, micros, CostSource::Generation);
                    return;
                }
                None => {
                    tracing::warn!(account_id = %f.account_id, cost, "the generation record holds a cost that is not believable; it is not booked");
                    break;
                }
            }
        }
    }
    match f.fallback {
        Some(micros) => settle_cost(&st, &f, micros, CostSource::Priced),
        None => {
            tracing::info!(account_id = %f.account_id, row_id = f.row_id, "the cost of a paid request stays unknown")
        }
    }
}

/// One reading of the generation's cost with the account's key; `None` while OpenRouter
/// does not know it, or on any failure.
async fn read_generation_cost(st: &Shared, account_id: &str, message_id: &str) -> Option<f64> {
    let base = lock(&st.pool)
        .account(account_id)
        .and_then(|a| a.api.as_ref())
        .filter(|api| api.vendor == ApiVendor::Openrouter)
        .map(|api| api.upstream_base.clone())?;
    let key = st.access_token(account_id, None).await.ok()?;
    let reading = pg_upstream::read_openrouter_generation_cost(&st.upstream_client, &base, &key, message_id);
    match tokio::time::timeout(GENERATION_TIMEOUT, reading).await {
        Ok(Ok(cost)) => cost.filter(|c| c.is_finite()),
        Ok(Err(e)) => {
            tracing::debug!(account_id, error = %e, "generation reading failed");
            None
        }
        Err(_) => {
            tracing::debug!(account_id, "generation reading timed out");
            None
        }
    }
}

fn settle_cost(st: &Shared, f: &GenerationFollowUp, micros: i64, source: CostSource) {
    lock(&st.pool).record_spend(&f.account_id, &f.key_id, micros, f.started_at);
    let row_id = f.row_id;
    st.db_detached("save request cost", move |s| s.set_request_cost(row_id, micros, source));
}

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// The upstream body on its way to the client. Books the request when it ends, fails, or
/// is dropped because the client went away.
struct RelayStream {
    inner: ByteStream,
    tap: Tap,
    /// Bytes relayed so far.
    bytes: u64,
    /// Set for a codex inference answer with status 200: warn when it carried no usage.
    watch: Option<AnswerForm>,
    booking: Option<Booking>,
}

impl RelayStream {
    /// Books the request; `ended` says how the answer ended, `error` what the ledger row says.
    fn book(&mut self, ended: &'static str, error: Option<&str>) {
        if let Some(mut b) = self.booking.take() {
            let (usage, model) = self.tap.result();
            if usage == Usage::default()
                && let Some(form) = &self.watch
            {
                self.tap.miss(&b.record.path, form, self.bytes, ended).warn(&b.st.codex_usage_warn, now_secs());
            }
            // An inference answer that did not end with its usage is counted against the
            // key's tokens of the day from what was sent and relayed; its ledger row keeps
            // the usage that was read.
            if error.is_some() && b.inference && b.record.status < 400 {
                b.estimated_tokens = Some(estimated_tokens(&usage, b.request_bytes, self.bytes));
            }
            b.record.usage = usage;
            if model.is_some() {
                b.record.model = model;
            }
            b.record.error = error.map(str::to_owned);
            if b.record.paid {
                b.cost_hint = Some(self.tap.cost_hint());
            }
            b.finish();
        }
    }
}

impl Stream for RelayStream {
    type Item = reqwest::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.tap.feed(&chunk);
                this.bytes = this.bytes.saturating_add(chunk.len() as u64);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(e))) => {
                tracing::warn!(error = %e, "upstream stream broke");
                this.book(STREAM_BROKE, Some(STREAM_BROKE));
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                let truncated = this.tap.truncated();
                this.book("end", truncated);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for RelayStream {
    fn drop(&mut self) {
        self.book(CLIENT_GONE, Some(CLIENT_GONE));
    }
}

const STREAM_BROKE: &str = "upstream stream broke";
const CLIENT_GONE: &str = "client disconnected";

/// The ledger row of one client request, written exactly once.
struct Booking {
    st: Shared,
    started: Instant,
    record: RequestRecord,
    /// The pool's ticket for the attempt running now.
    ticket: Option<u64>,
    /// The attempt running now is on another account than the previous served request of
    /// its (session, bucket).
    moved: bool,
    /// The request is an inference call (`/v1/messages`, `/responses`), from its path.
    inference: bool,
    /// Set when a paid account's answer was relayed: what it said about its cost.
    cost_hint: Option<CostHint>,
    /// Counts the request against its key's requests in flight until the booking is dropped.
    in_flight: Option<InFlightSlot>,
    /// Holds the request's start among the ledger rows not written yet, until its row is.
    unwritten: Option<crate::ledger::UnwrittenRow>,
    /// Bytes of the request body, once read.
    request_bytes: u64,
    /// Tokens counted against the key for an answer that ended before it said its usage.
    estimated_tokens: Option<u64>,
    done: bool,
}

/// Status booked when the client went away before any answer was chosen.
const CLIENT_CLOSED: u16 = 499;

impl Booking {
    fn new(st: Shared, key: &DeviceKey, path: String, started: Instant) -> Self {
        let ts_ms = now_ms() - started.elapsed().as_millis() as i64;
        let unwritten = Some(st.unwritten.hold(ts_ms));
        let record = RequestRecord {
            id: 0,
            ts_ms,
            key_id: key.id.clone(),
            key_name: key.name.clone(),
            owner: key.owner.clone(),
            account_id: None,
            account_name: None,
            pool: None,
            model: None,
            session_id: None,
            path,
            status: CLIENT_CLOSED,
            duration_ms: 0,
            attempts: 0,
            usage: Usage::default(),
            error: Some("client disconnected".into()),
            switched: false,
            provider: Provider::Anthropic,
            paid: false,
            cost_micros: None,
            cost_source: None,
        };
        Self {
            st,
            started,
            record,
            ticket: None,
            moved: false,
            inference: false,
            cost_hint: None,
            in_flight: None,
            unwritten,
            request_bytes: 0,
            estimated_tokens: None,
            done: false,
        }
    }

    /// Tells the pool the current attempt is over, and whether its account served it.
    fn end_attempt(&mut self, served: bool) {
        if let Some(ticket) = self.ticket.take() {
            lock(&self.st.pool).request_ended(ticket, now_secs(), served);
        }
    }

    /// Books a poolgate-made failure and returns its answer, in the shape of the request's
    /// provider.
    fn answer(self, status: StatusCode, kind: &str, message: &str) -> Response {
        self.answer_until(status, kind, message, None)
    }

    /// Answers a request refused on its key's own limits. Its ledger row is written while
    /// the key has had fewer than `Limits::refusal_rows_per_minute` such rows within the
    /// minute; past that the answer is the same and no row is written.
    fn refuse(mut self, refusal: KeyRefusal) -> Response {
        let KeyRefusal { status, kind, message, retry_after } = refusal;
        let per_minute = self.st.limits.refusal_rows_per_minute;
        let row = self.st.refusal_rows.decide_at(&self.record.key_id, per_minute, std::time::Instant::now());
        let mut resp = match row {
            RefusalRow::Book => self.answer(status, kind, &message),
            RefusalRow::Skip { first } => {
                if first {
                    tracing::warn!(
                        key_id = %self.record.key_id,
                        rows_per_minute = per_minute,
                        "a device key keeps sending requests refused on its limits; the next ones within the minute \
                         are answered without a ledger row"
                    );
                }
                self.done = true;
                self.end_attempt(false);
                self.unwritten.take();
                error_response(self.record.provider, status, kind, &message, None)
            }
        };
        if let Some(secs) = retry_after {
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
        }
        resp
    }

    /// `answer` for a refusal that ends at `resets_at` (unix seconds), when known.
    fn answer_until(mut self, status: StatusCode, kind: &str, message: &str, resets_at: Option<i64>) -> Response {
        self.record.status = status.as_u16();
        self.record.error = Some(message.trim_start_matches("poolgate: ").chars().take(200).collect());
        self.finish();
        error_response(self.record.provider, status, kind, message, resets_at)
    }

    fn finish(&mut self) {
        // Only `relay` sets a status below 400: the upstream answered with it.
        let served = self.record.status < 400;
        self.end_attempt(served);
        if self.done {
            return;
        }
        self.done = true;
        let mut record = self.record.clone();
        record.duration_ms = self.started.elapsed().as_millis() as i64;
        for field in [&mut record.model, &mut record.session_id] {
            if let Some(v) = field.as_mut()
                && let Some((cut, _)) = v.char_indices().nth(MAX_LEDGER_FIELD_CHARS)
            {
                v.truncate(cut);
            }
        }
        tracing::info!(
            key_id = %record.key_id,
            account_id = record.account_id.as_deref().unwrap_or("-"),
            pool = record.pool.as_deref().unwrap_or("-"),
            model = record.model.as_deref().unwrap_or("-"),
            status = record.status,
            attempts = record.attempts,
            duration_ms = record.duration_ms,
            error = record.error.as_deref().unwrap_or(""),
            "request"
        );
        let tokens = request_tokens(&record.usage).max(self.estimated_tokens.unwrap_or_default());
        self.st.key_tokens.add(&record.key_id, utc_day(record.ts_ms.div_euclid(1000)), tokens);
        let row = self.unwritten.take();
        if record.paid {
            self.book_paid(record, row);
        } else {
            self.st.db_detached("record request", move |s| write_row(s, &record, row).map(|_| ()));
        }
    }

    /// Books a paid request with its cost: known now, read later from OpenRouter's
    /// generation record into the row whose id the write returns, or unknown. A known cost
    /// goes into today's spend at once, so the caps see it on the next selection. An
    /// answer relayed from the account also has its provider-side spend read.
    fn book_paid(&mut self, mut record: RequestRecord, row: Option<crate::ledger::UnwrittenRow>) {
        let Some(account_id) = record.account_id.clone() else {
            self.st.db_detached("record request", move |s| write_row(s, &record, row).map(|_| ()));
            return;
        };
        let hint = self.cost_hint.take();
        let answered = hint.is_some();
        let plan = match hint {
            Some(hint) => {
                let api = lock(&self.st.pool).account(&account_id).and_then(|a| a.api.clone());
                plan_cost(api.as_ref(), record.status, hint, record.model.as_deref(), &record.usage)
            }
            None => CostPlan::Unknown,
        };
        match plan {
            CostPlan::Known(micros, source) => {
                record.cost_micros = Some(micros);
                record.cost_source = Some(source);
                lock(&self.st.pool).record_spend(&account_id, &record.key_id, micros, record.ts_ms.div_euclid(1000));
                self.st.db_detached("record request", move |s| write_row(s, &record, row).map(|_| ()));
            }
            CostPlan::Unknown => {
                self.st.db_detached("record request", move |s| write_row(s, &record, row).map(|_| ()));
            }
            CostPlan::Generation { message_id, fallback } => {
                let st = self.st.clone();
                let follow = GenerationFollowUp {
                    row_id: 0,
                    started_at: record.ts_ms.div_euclid(1000),
                    account_id: account_id.clone(),
                    key_id: record.key_id.clone(),
                    message_id,
                    fallback,
                    ended: std::time::Instant::now(),
                };
                self.st.db_detached_then(
                    "record request",
                    move |s| write_row(s, &record, row),
                    move |row_id| match tokio::runtime::Handle::try_current() {
                        Ok(h) => {
                            h.spawn(follow_generation(st, GenerationFollowUp { row_id, ..follow }));
                        }
                        Err(_) => tracing::warn!(row_id, "no runtime to read the cost of a paid request"),
                    },
                );
            }
        }
        if answered {
            crate::spend::read_after_paid_request(&self.st, &account_id);
        }
    }
}

impl Drop for Booking {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The subscription a provider's accounts come from, as people know it.
fn provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "Claude",
        Provider::Codex => "ChatGPT",
    }
}

/// The pools outside `route` that hold a signed-in account of `provider`, sorted.
fn pools_outside_route(accounts: &[pg_core::Account], provider: Provider, route: &[String]) -> Vec<String> {
    let mut out: Vec<String> = accounts
        .iter()
        .filter(|a| a.provider == provider && a.enabled && a.status == pg_core::AccountStatus::Ready)
        .flat_map(|a| a.pools.iter())
        .filter(|p| !route.contains(p))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Writes a ledger row, then lets `row` go: the row is no longer one not written yet.
fn write_row(
    s: &pg_store::Store,
    record: &RequestRecord,
    row: Option<crate::ledger::UnwrittenRow>,
) -> pg_store::Result<i64> {
    let written = s.record_request(record);
    drop(row);
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_sources_take_ipv6_ranges_and_mapped_addresses() {
        let sources = ["2001:db8:1::/48".to_owned(), "192.168.1.10".to_owned()];
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(source_allowed(&sources, ip("2001:db8:1:2::5")));
        assert!(!source_allowed(&sources, ip("2001:db8:2::5")));
        assert!(source_allowed(&sources, ip("192.168.1.10")));
        assert!(!source_allowed(&sources, ip("100.64.0.5")));
        assert!(source_allowed(&[], ip("2001:db8:2::5")), "no sources is anywhere");
        assert!(!source_allowed(&["not a range".to_owned()], ip("192.168.1.10")), "a range that does not read");
    }

    #[test]
    fn sizes_read_in_mib_when_whole() {
        assert_eq!(size_text(64 << 20), "64 MiB");
        assert_eq!(size_text(1000), "1000 bytes");
        assert_eq!(size_text((1 << 20) + 1), "1048577 bytes");
    }

    #[test]
    fn a_body_buffer_grows_by_doubling_within_its_bounds() {
        const MAX: usize = 64 << 20;
        assert_eq!(body_capacity(0, 10, Some(1000), MAX), 1000, "the declared length");
        assert_eq!(body_capacity(0, 10, Some(64 << 20), MAX), MIN_BODY_BUFFER, "not what is declared");
        assert_eq!(body_capacity(1 << 20, (1 << 20) + 1, Some(3 << 20), MAX), 2 << 20);
        assert_eq!(body_capacity(2 << 20, (2 << 20) + 1, Some(3 << 20), MAX), 3 << 20, "never past the declared");
        assert_eq!(body_capacity(0, 10, None, MAX), MIN_BODY_BUFFER);
        assert_eq!(body_capacity(MIN_BODY_BUFFER, MIN_BODY_BUFFER + 1, None, MAX), 2 * MIN_BODY_BUFFER);
        assert_eq!(body_capacity(48 << 20, (48 << 20) + 1, None, MAX), MAX, "never past the largest body");
        assert_eq!(body_capacity(100, 50, None, MAX), 100, "room left: no growth");
        assert_eq!(body_capacity(0, 5000, Some(10), MAX), 5000, "never under what is needed");
    }

    /// A body of `chunks` sent without a length: what it holds of the budget.
    async fn held_for(chunks: &[usize], declared: Option<usize>) -> (usize, usize) {
        let limits = crate::Limits::default();
        let budget = BodyBudget::new(&limits);
        let parts: Vec<Result<Bytes, std::io::Error>> =
            chunks.iter().map(|&n| Ok(Bytes::from(vec![b'x'; n]))).collect();
        let body = Body::from_stream(futures_util::stream::iter(parts));
        let mut headers = HeaderMap::new();
        if let Some(n) = declared {
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(n));
        }
        let read =
            read_body(&headers, body, limits.body_max_bytes, Duration::from_secs(5), Duration::from_secs(5), &budget);
        let Ok((bytes, share)) = read.await else { panic!("the body was not read") };
        (bytes.len(), share.bytes())
    }

    #[tokio::test]
    async fn a_body_holds_the_memory_its_buffer_takes() {
        // Three small chunks of unknown total: the buffer is MIN_BODY_BUFFER bytes, all held.
        let (len, held) = held_for(&[100, 100, 100], None).await;
        assert_eq!(len, 300);
        assert!(held >= MIN_BODY_BUFFER, "{held}");
        // Past a doubling: what the buffer grew to, not what was sent.
        let (len, held) = held_for(&[MIN_BODY_BUFFER, 1], None).await;
        assert_eq!(len, MIN_BODY_BUFFER + 1);
        assert!(held >= 2 * MIN_BODY_BUFFER, "{held}");
        // A declared length is reserved exactly.
        let (len, held) = held_for(&[200, 100], Some(300)).await;
        assert_eq!((len, held >= 300), (300, true));
    }

    #[test]
    fn a_refusal_keeps_the_code_and_one_line_of_message() {
        let body = serde_json::json!({"type": "error", "error": {"type": "permission_error", "message": format!("On hold.\n\tContact {}", "x".repeat(400)), "details": {"error_code": "account_on_hold"}}});
        let r = refusal_of(400, body.to_string().as_bytes(), 42);
        assert_eq!((r.code.as_str(), r.at), ("account_on_hold", 42));
        assert!(r.message.starts_with("On hold. Contact xxx"), "{}", r.message);
        assert_eq!(r.message.chars().count(), MAX_REFUSAL_MESSAGE_CHARS);

        let r = refusal_of(403, br#"{"error":{"type":"permission_error","message":"Request not allowed"}}"#, 1);
        assert_eq!((r.code.as_str(), r.message.as_str()), ("http_403", "Request not allowed"));
        let r = refusal_of(403, b"<html>forbidden</html>", 1);
        assert_eq!(r.code, "http_403");
        assert_eq!(r.message, "the upstream refused the account (HTTP 403)");
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_800_000_000), "2027-01-15T08:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_798_761_599), "2026-12-31T23:59:59Z");
    }

    #[test]
    fn the_five_hour_headers_follow_only_a_return_at_that_windows_reset() {
        let ret = |at: i64, claim: &str, five: Option<i64>| Return {
            at: Some(at),
            claim: Some(claim.to_owned()),
            five_hour_reset: five,
        };
        let headers = |r: &Return| {
            let mut resp = Response::new(Body::empty());
            set_window_headers(&mut resp, 1_000, r);
            resp.headers().get("anthropic-ratelimit-unified-5h-reset").map(|v| v.to_str().unwrap().to_owned())
        };
        assert_eq!(headers(&ret(1_000, "five_hour", Some(1_000))).as_deref(), Some("1000"));
        assert_eq!(headers(&ret(9_000, "five_hour", Some(1_000))), None, "back long after the window resets");
        assert_eq!(headers(&ret(1_000, "five_hour", None)), None, "a reset nobody named");
        assert_eq!(headers(&ret(1_000, "seven_day", Some(1_000))), None);
        // The earlier of two returns keeps its own window reset.
        let early = ret(500, "five_hour", Some(500)).earliest(ret(900, "seven_day", Some(400)));
        assert!(early.held_by_five_hour_window());
        let late = ret(900, "five_hour", Some(400)).earliest(ret(950, "seven_day", None));
        assert!(!late.held_by_five_hour_window());
    }

    #[test]
    fn a_route_without_the_providers_accounts_names_the_pools_that_have_them() {
        let account = |id: &str, provider: Provider, pools: &[&str], ready: bool| pg_core::Account {
            id: id.into(),
            name: id.into(),
            email: None,
            account_uuid: String::new(),
            org_uuid: None,
            org_name: None,
            tier: None,
            pools: pools.iter().map(|p| (*p).to_owned()).collect(),
            priority: 0,
            enabled: true,
            status: if ready { pg_core::AccountStatus::Ready } else { pg_core::AccountStatus::NeedsLogin },
            quota: Default::default(),
            token_expires_at: None,
            created_at: 0,
            last_used_at: None,
            refresh_expires_at: None,
            refresh_expiry_assumed: false,
            refusal: None,
            last_probe: None,
            provider,
            kind: pg_core::AccountKind::Oauth,
            api: None,
            spend: None,
        };
        let accounts = [
            account("c", Provider::Codex, &["codex", "default"], true),
            account("d", Provider::Codex, &["laptop"], true),
            account("e", Provider::Codex, &["old"], false),
            account("a", Provider::Anthropic, &["team"], true),
        ];
        let route = ["team".to_owned()];
        assert_eq!(pools_outside_route(&accounts, Provider::Codex, &route), ["codex", "default", "laptop"]);
        assert!(pools_outside_route(&accounts, Provider::Anthropic, &route).is_empty());
        let route = ["default".to_owned()];
        assert_eq!(pools_outside_route(&accounts, Provider::Codex, &route), ["codex", "laptop"]);
        assert_eq!(provider_label(Provider::Codex), "ChatGPT");
    }

    #[test]
    fn the_earliest_return_keeps_its_claim() {
        let r = |at: Option<i64>, claim: Option<&str>| Return {
            at,
            claim: claim.map(str::to_owned),
            five_hour_reset: None,
        };
        assert_eq!(
            r(Some(10), Some("five_hour")).earliest(r(Some(20), Some("seven_day"))),
            r(Some(10), Some("five_hour"))
        );
        assert_eq!(r(Some(30), None).earliest(r(Some(20), Some("seven_day"))), r(Some(20), Some("seven_day")));
        assert_eq!(r(Some(20), None).earliest(r(Some(20), Some("seven_day"))), r(Some(20), Some("seven_day")));
        assert_eq!(r(None, Some("five_hour")).earliest(r(Some(5), None)), r(Some(5), None));
        assert_eq!(r(None, None).earliest(r(None, Some("x"))), r(None, Some("x")));
    }

    #[test]
    fn the_first_cost_source_with_a_figure_wins() {
        let api = |vendor: ApiVendor| ApiKeyConfig {
            vendor,
            upstream_base: "https://openrouter.ai/api".into(),
            auth_scheme: pg_core::AuthScheme::Bearer,
            models: vec![],
            direct_models: vec![],
            model_map: Default::default(),
            strip_request_fields: vec![],
            prices: vec![pg_core::PriceRule {
                pattern: "anthropic/*".into(),
                input: 3_000_000,
                output: 15_000_000,
                cache_read: 0,
                cache_write: 0,
            }],
            daily_cap_micros: 1_000_000,
        };
        let usage = Usage { input_tokens: 1000, output_tokens: 100, ..Usage::default() };
        let hint = |reported: Option<f64>, id: Option<&str>| CostHint { reported, message_id: id.map(str::to_owned) };
        let or = api(ApiVendor::Openrouter);
        let model = Some("anthropic/claude-sonnet-5");

        assert_eq!(
            plan_cost(Some(&or), 200, hint(Some(0.0123456), Some("gen-1")), model, &usage),
            CostPlan::Known(12_346, CostSource::Reported)
        );
        assert_eq!(
            plan_cost(Some(&or), 200, hint(None, Some("gen-1")), model, &usage),
            CostPlan::Generation { message_id: "gen-1".into(), fallback: Some(4_500) }
        );
        // An error answer has no generation to read.
        assert_eq!(
            plan_cost(Some(&or), 500, hint(None, Some("gen-1")), model, &usage),
            CostPlan::Known(4_500, CostSource::Priced)
        );
        assert_eq!(
            plan_cost(Some(&or), 200, hint(None, None), model, &usage),
            CostPlan::Known(4_500, CostSource::Priced)
        );
        let custom = api(ApiVendor::Custom);
        assert_eq!(
            plan_cost(Some(&custom), 200, hint(None, Some("m")), model, &usage),
            CostPlan::Known(4_500, CostSource::Priced)
        );
        assert_eq!(plan_cost(Some(&custom), 200, hint(None, Some("m")), Some("other"), &usage), CostPlan::Unknown);
        assert_eq!(plan_cost(None, 200, hint(None, None), model, &usage), CostPlan::Unknown);
    }

    #[test]
    fn a_cost_that_cannot_be_right_is_not_booked() {
        let api = ApiKeyConfig {
            vendor: ApiVendor::Openrouter,
            upstream_base: "https://openrouter.ai/api".into(),
            auth_scheme: pg_core::AuthScheme::Bearer,
            models: vec![],
            direct_models: vec![],
            model_map: Default::default(),
            strip_request_fields: vec![],
            prices: vec![pg_core::PriceRule {
                pattern: "*".into(),
                input: 3_000_000,
                output: 15_000_000,
                cache_read: 0,
                cache_write: 0,
            }],
            daily_cap_micros: 1_000_000,
        };
        let usage = Usage { input_tokens: 1000, output_tokens: 100, ..Usage::default() };
        let hint = |reported: Option<f64>, id: Option<&str>| CostHint { reported, message_id: id.map(str::to_owned) };
        let model = Some("anthropic/claude-sonnet-5");
        // An absurd reported cost falls through to the next source.
        assert_eq!(
            plan_cost(Some(&api), 200, hint(Some(1e13), None), model, &usage),
            CostPlan::Known(4_500, CostSource::Priced)
        );
        assert_eq!(
            plan_cost(Some(&api), 200, hint(Some(f64::MAX), Some("gen-1")), model, &usage),
            CostPlan::Generation { message_id: "gen-1".into(), fallback: Some(4_500) }
        );
        // A served answer whose usage was never seen is not priced at zero.
        assert_eq!(plan_cost(Some(&api), 200, hint(None, None), model, &Usage::default()), CostPlan::Unknown);
        assert_eq!(
            plan_cost(Some(&api), 200, hint(None, Some("gen-1")), model, &Usage::default()),
            CostPlan::Generation { message_id: "gen-1".into(), fallback: None }
        );
        // An error answer with no usage costs nothing by the prices.
        assert_eq!(
            plan_cost(Some(&api), 500, hint(None, None), model, &Usage::default()),
            CostPlan::Known(0, CostSource::Priced)
        );
    }

    #[test]
    fn codex_errors_have_the_chatgpt_backend_shape() {
        let v = error_body(Provider::Codex, "rate_limit_error", "poolgate: out", Some(42));
        assert_eq!(
            v,
            serde_json::json!({"error": {"type": "rate_limit_error", "message": "poolgate: out", "resets_at": 42}})
        );
        let v = error_body(Provider::Anthropic, "rate_limit_error", "poolgate: out", Some(42));
        assert_eq!(
            v,
            serde_json::json!({"type": "error", "error": {"type": "rate_limit_error", "message": "poolgate: out"}})
        );
    }

    #[test]
    fn device_paths_split_the_key_from_the_rest() {
        assert_eq!(device_path("/d/k.s/v1/models"), Some(("k.s", "/v1/models")));
        assert_eq!(device_path("/d/k.s/pool/redteam/v1/models"), Some(("k.s", "/v1/models")));
        assert_eq!(device_path("/d/k.s/pool/Not-A-Pool/backend-api/x"), Some(("k.s", "/backend-api/x")));
        assert_eq!(provider_of_path("/d/k.s/pool/redteam/backend-api/codex/other"), Provider::Codex);
        assert_eq!(provider_of_path("/d/k.s/pool/redteam/v1/models"), Provider::Anthropic);
        assert_eq!(device_path("/d/k.s"), None);
        assert_eq!(device_path("/d//v1/models"), None);
        assert_eq!(device_path("/v1/models"), None);
    }

    const CODEX_USAGE: &str = r#"{"input_tokens":30,"input_tokens_details":{"cached_tokens":10},"output_tokens":4}"#;

    fn codex_booked() -> Usage {
        Usage { input_tokens: 20, output_tokens: 4, cache_creation_input_tokens: 0, cache_read_input_tokens: 10 }
    }

    fn fed(content_type: &str, codex: bool, chunks: &[&[u8]]) -> Tap {
        let mut tap = Tap::for_answer(content_type, codex);
        for c in chunks {
            tap.feed(c);
        }
        tap
    }

    #[test]
    fn an_answer_with_no_usable_content_type_is_read_by_its_first_bytes() {
        let event = format!(
            "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{CODEX_USAGE}}}}}\n\n"
        );
        for (ct, chunks) in [
            ("", vec![&b"\r\n  "[..], event.as_bytes()]),
            ("text/plain", vec![event.as_bytes()]),
            ("application/octet-stream", vec![&b"ev"[..], &event.as_bytes()[2..]]),
            ("", vec![b"\xEF\xBB\xBF", event.as_bytes()]),
        ] {
            let tap = fed(ct, true, &chunks);
            assert!(matches!(tap, Tap::Responses(_)), "{ct:?}");
            assert_eq!(tap.result().0, codex_booked(), "{ct:?}");
        }
        let json = format!("{{\"object\":\"response\",\"usage\":{CODEX_USAGE}}}");
        let tap = fed("", true, &[json.as_bytes()]);
        assert_eq!(tap.result().0, codex_booked());
        let gzip: &[u8] = &[0x1f, 0x8b, 0x08, 0x00, 0x00];
        let tap = fed("text/event-stream", true, &[gzip]);
        assert_eq!(tap.result().0, Usage::default(), "compressed bytes read as nothing");
        let tap = fed("", true, &[gzip]);
        assert!(matches!(tap, Tap::None));
        let anthropic =
            fed("", false, &[b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n"]);
        assert_eq!(anthropic.result().0.input_tokens, 5);
    }

    #[test]
    fn a_codex_json_answer_is_read_up_to_the_responses_size() {
        let big = format!(
            "{{\"object\":\"response\",\"output\":[{{\"text\":\"{}\"}}],\"usage\":{CODEX_USAGE}}}",
            "x".repeat(3 << 20)
        );
        let chunks: Vec<&[u8]> = big.as_bytes().chunks(64 << 10).collect();
        assert_eq!(fed("application/json", true, &chunks).result().0, codex_booked());
        let anthropic = fed("application/json", false, &chunks);
        assert!(matches!(anthropic, Tap::TooLarge), "a Messages body keeps the 1 MiB cap");
    }

    #[test]
    fn a_usage_miss_names_the_form_of_the_answer_and_no_content() {
        let form = AnswerForm { content_type: "text/event-stream".into(), content_encoding: "-".into() };
        let secret_text = "SECRET-ANSWER-TEXT";
        let stream = format!(
            "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
             data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{secret_text}\"}}\n\n\
             event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"usage\":null}}}}\n\n\
             data: {{\"type\":\"response.cut"
        );
        let tap = fed("text/event-stream", true, &[stream.as_bytes()]);
        assert_eq!(tap.result().0, Usage::default());
        let miss = tap.miss("/backend-api/codex/responses", &form, 321, "end");
        assert_eq!(
            miss,
            UsageMiss {
                path: "/backend-api/codex/responses".into(),
                content_type: "text/event-stream".into(),
                content_encoding: "-".into(),
                reader: "sse",
                bytes: 321,
                events: 3,
                unparsed_events: 0,
                last_event_types: vec![
                    "response.created".into(),
                    "response.output_text.delta".into(),
                    "response.completed".into()
                ],
                terminal_event: true,
                pending_event: true,
                ended: "end",
            }
        );
        assert!(!format!("{miss:?}").contains(secret_text));
        let json = fed("application/json", true, &[b"{\"object\":\"response\"}"]);
        assert_eq!(json.miss("/p", &form, 22, CLIENT_GONE).reader, "json");
        let none = fed("", true, &[&[0x28, 0xb5, 0x2f, 0xfd][..]]);
        assert_eq!(none.miss("/p", &form, 4, STREAM_BROKE).reader, "none");
    }
}
