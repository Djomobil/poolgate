//! The admin listener: JSON API under `/api`, the web UI everywhere else.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, RawQuery, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use http::{HeaderName, HeaderValue, StatusCode, header};
use pg_core::api::{
    AccountRef, AccountState, AccountView, ApiError, ApiErrorBody, ApiKeyView, ApproveEnrollmentRequest,
    CreateApiKeyAccountRequest, CreateKeyRequest, CreateKeyResponse, EnrollmentView, GroupBy, KeyRequestWindow,
    KeyView, LoginFinishRequest, LoginStartRequest, LoginStartResponse, LoginStatusResponse, Overview,
    PatchAccountRequest, PatchKeyRequest, PatchSettingsRequest, PoolView, Secret, SettingsDto, SpendView,
};
use pg_core::spend::micros_to_usd;
use pg_core::{
    Account, AccountKind, AccountStatus, ApiKeyConfig, ApiVendor, Credentials, DEFAULT_POOL, DeviceKey, PoolSettings,
    ProbeRecord, Provider, ServerSettings, SpendReading,
};
use serde::de::DeserializeOwned;

use crate::guard::{Gate, retry_after_secs};
use crate::net::ClientAddr;
use crate::state::{
    SETTING_DISTRIBUTION, SETTING_KEY_REQUESTS, SETTING_LEDGER_RETENTION, SETTING_PUBLIC_URL, SETTING_QUOTA_PROBE,
    SETTING_SESSION_TTL, SETTING_THRESHOLD, Shared, StoreCallError, lock, now_ms, now_secs,
};
use crate::validate::{self, Invalid};
use crate::{SETTING_ADMIN_TOKEN_HASH, ui};

pub(crate) fn router(state: Shared) -> Router {
    let api = Router::new()
        .route("/api/health", get(health))
        .route("/api/overview", get(overview))
        .route("/api/accounts", get(list_accounts))
        .route("/api/accounts/apikey", post(create_api_key_account))
        .route("/api/accounts/login/start", post(login_start))
        .route("/api/accounts/login/finish", post(login_finish))
        .route("/api/accounts/login/{login_id}", get(login_status).delete(login_cancel))
        .route("/api/accounts/probe", post(probe_all))
        .route("/api/accounts/{id}", patch(patch_account).delete(delete_account))
        .route("/api/accounts/{id}/probe", post(probe_account))
        .route("/api/keys", get(list_keys).post(create_key))
        .route("/api/keys/{id}", patch(patch_key).delete(delete_key))
        .route("/api/keys/{id}/rotate", post(rotate_key))
        .route("/api/enrollments", get(list_enrollments))
        .route(
            "/api/enrollments/window",
            get(key_request_window).post(open_key_request_window).delete(close_key_request_window),
        )
        .route("/api/enrollments/{id}/approve", post(approve_enrollment))
        .route("/api/enrollments/{id}/deny", post(deny_enrollment))
        .route("/api/pools", get(list_pools))
        .route("/api/usage/summary", get(usage_summary))
        .route("/api/usage/series", get(usage_series))
        .route("/api/requests", get(crate::ledger::recent))
        .route("/api/requests/export", get(crate::ledger::export))
        .route("/api/settings", get(get_settings).patch(patch_settings));
    api.fallback(fallback)
        .layer(middleware::from_fn_with_state(state.clone(), require_admin))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// The policy of an answer that is not a page of the web UI: it loads nothing and is
/// never framed.
const API_CSP: &str = "default-src 'none'; frame-ancestors 'none'";

/// The headers every answer of the admin listener carries: never stored when under
/// `/api/`, never sniffed, framed or given a referrer, in a browsing context of its own.
/// The web UI's own policy is kept where it set one.
async fn security_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let api = path == "/api" || path.starts_with("/api/");
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    if api {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(HeaderName::from_static("cross-origin-opener-policy"), HeaderValue::from_static("same-origin"));
    h.entry(header::X_FRAME_OPTIONS).or_insert(HeaderValue::from_static("DENY"));
    h.entry(header::CONTENT_SECURITY_POLICY).or_insert(HeaderValue::from_static(API_CSP));
    r
}

/// An admin API error: HTTP status plus `ApiError` body.
#[derive(Debug, Clone)]
pub(crate) struct ApiErr {
    status: StatusCode,
    code: &'static str,
    message: String,
    field: Option<&'static str>,
    reason: Option<&'static str>,
    /// Boxed: it is rare and the error travels in every handler's `Result`.
    signed_in_as: Option<Box<AccountRef>>,
    /// With `sign_in_refused`: the provider's own line.
    detail: Option<String>,
}

impl ApiErr {
    pub(crate) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), field: None, reason: None, signed_in_as: None, detail: None }
    }

    /// Names the request field the error is about and the stable reason within `code`.
    pub(crate) fn about(mut self, field: &'static str, reason: &'static str) -> Self {
        self.field = Some(field);
        self.reason = Some(reason);
        self
    }

    /// With `account_mismatch`: the known account the browser was signed in to.
    pub(crate) fn signed_in_as(mut self, account: AccountRef) -> Self {
        self.signed_in_as = Some(Box::new(account));
        self
    }

    /// Carries what the provider said, apart from the message.
    pub(crate) fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub(crate) fn not_found(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", format!("{what} not found"))
    }

    pub(crate) fn internal(context: &str, e: impl std::fmt::Display) -> Self {
        tracing::error!(error = %e, "{context}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("{context}; see the server log"))
    }

    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    /// The error as the API body carries it.
    pub(crate) fn body(&self) -> ApiErrorBody {
        ApiErrorBody {
            code: self.code.to_owned(),
            message: self.message.clone(),
            field: self.field.map(str::to_owned),
            reason: self.reason.map(str::to_owned),
            signed_in_as: self.signed_in_as.as_deref().cloned(),
            detail: self.detail.clone(),
        }
    }
}

impl std::fmt::Display for ApiErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.status.as_u16(), self.code, self.message)
    }
}

impl From<Invalid> for ApiErr {
    fn from(i: Invalid) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", i.message()).about(i.field, i.code)
    }
}

impl From<StoreCallError> for ApiErr {
    fn from(e: StoreCallError) -> Self {
        match e {
            StoreCallError::Store(pg_store::Error::NotFound) => Self::not_found("item"),
            StoreCallError::Store(pg_store::Error::Conflict(m)) => Self::new(StatusCode::CONFLICT, "conflict", m),
            other => Self::internal("storage error", other),
        }
    }
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.status, axum::Json(ApiError { error: self.body() })).into_response()
    }
}

type ApiResult<T> = Result<axum::Json<T>, ApiErr>;

fn ok<T>(v: T) -> ApiResult<T> {
    Ok(axum::Json(v))
}

/// Parses a JSON body; an empty body reads as `{}`.
fn parse_json<T: DeserializeOwned>(body: &Bytes) -> Result<T, ApiErr> {
    let raw: &[u8] = if body.iter().all(u8::is_ascii_whitespace) { b"{}" } else { body };
    serde_json::from_slice(raw)
        .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, "invalid_request", format!("body is not valid: {e}")))
}

/// Set on a request whose admin token was checked and is right.
#[derive(Debug, Clone, Copy)]
struct Owner;

/// Lets an API request through only with the admin token, except `/api/health`, which
/// answers with or without it. A wrong token counts as a failed authentication of the
/// client; a client locked out after too many gets a 429 before its token is hashed.
async fn require_admin(State(st): State<Shared>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if !path.starts_with("/api/") {
        return next.run(req).await;
    }
    let health = path == "/api/health";
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|v| v.trim().to_owned());
    let unauthorized = || ApiErr::new(StatusCode::UNAUTHORIZED, "unauthorized", "unauthorized").into_response();
    let Some(token) = presented else {
        return if health { next.run(req).await } else { unauthorized() };
    };
    let client = ClientAddr::of(&req);
    if let Gate::Locked(until) = st.admin_auth.check(client) {
        if health {
            return next.run(req).await;
        }
        let mut r = ApiErr::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many failed authentications from this address; try again later",
        )
        .into_response();
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(retry_after_secs(until, std::time::Instant::now())));
        return r;
    }
    match st.db(|s| s.get_setting(SETTING_ADMIN_TOKEN_HASH)).await {
        Ok(Some(hash)) if pg_core::keys::verify_admin_token(&token, &hash) => {
            req.extensions_mut().insert(Owner);
            next.run(req).await
        }
        Ok(_) => {
            st.admin_auth.failed(client);
            if health { next.run(req).await } else { unauthorized() }
        }
        Err(e) if health => {
            tracing::error!(error = %e, "admin token lookup failed");
            next.run(req).await
        }
        Err(e) => ApiErr::internal("admin token lookup failed", e).into_response(),
    }
}

async fn fallback(req: Request) -> Response {
    let path = req.uri().path();
    if path == "/api" || path.starts_with("/api/") {
        return ApiErr::new(StatusCode::NOT_FOUND, "not_found", "no such API route").into_response();
    }
    // Device requests and key requests belong to the device listener; the admin listener
    // never forwards them, and its answer tells a client it reached the wrong listener.
    if path == "/d" || path.starts_with("/d/") || path == "/enroll" || path.starts_with("/enroll/") {
        return ApiErr::new(StatusCode::NOT_FOUND, "not_found", "device requests go to the device listener")
            .into_response();
    }
    ui::serve(req.method(), path)
}

/// `GET /api/health`: `{"ok":true}`, with the version for the owner only.
async fn health(req: Request) -> axum::Json<serde_json::Value> {
    if req.extensions().get::<Owner>().is_some() {
        axum::Json(serde_json::json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
    } else {
        axum::Json(serde_json::json!({ "ok": true }))
    }
}

// Views.

fn account_views(st: &Shared) -> Vec<AccountView> {
    let now = now_secs();
    let pool = lock(&st.pool);
    let mut views: Vec<AccountView> = pool.accounts().iter().map(|a| account_view_locked(&pool, a, now)).collect();
    views.sort_by(|x, y| x.account.priority.cmp(&y.account.priority).then_with(|| x.account.name.cmp(&y.account.name)));
    views
}

fn account_view_locked(pool: &pg_core::pool::Pool, a: &Account, now: i64) -> AccountView {
    let (state, state_until) = pool.account_state(&a.id, now).unwrap_or((AccountState::Ready, None));
    let spend = a.api.as_ref().map(|api| SpendView {
        today_usd: micros_to_usd(pool.account_spent_today(&a.id, now)),
        cap_usd: micros_to_usd(api.daily_cap_micros),
        reading_at: a.spend.map(|r| r.at),
        limit_remaining_usd: a.spend.and_then(|r| r.limit_remaining_micros).map(micros_to_usd),
    });
    let model_denied = a
        .quota
        .model_denied
        .iter()
        .filter(|(model, _)| a.quota.model_is_denied(model, now))
        .map(|(model, at)| (model.clone(), *at))
        .collect();
    AccountView {
        account: a.clone(),
        state,
        state_until,
        active_sessions: pool.active_sessions(&a.id, now),
        in_flight: pool.in_flight(&a.id),
        api: a.api.as_ref().map(ApiKeyView::from),
        spend,
        model_denied,
    }
}

pub(crate) fn account_view(st: &Shared, id: &str) -> Result<AccountView, ApiErr> {
    let now = now_secs();
    let pool = lock(&st.pool);
    let a = pool.account(id).ok_or_else(|| ApiErr::not_found("account"))?;
    Ok(account_view_locked(&pool, a, now))
}

fn pool_views(st: &Shared, keys: &[DeviceKey]) -> Vec<PoolView> {
    let mut views: BTreeMap<String, PoolView> =
        lock(&st.pool).pool_views(now_secs()).into_iter().map(|v| (v.name.clone(), v)).collect();
    for key in keys {
        for name in &key.route {
            let v = views.entry(name.clone()).or_insert_with(|| PoolView {
                name: name.clone(),
                account_ids: Vec::new(),
                key_ids: Vec::new(),
                usable_accounts: 0,
                utilization_5h: None,
                utilization_7d: None,
            });
            if !v.key_ids.contains(&key.id) {
                v.key_ids.push(key.id.clone());
            }
        }
    }
    views.into_values().collect()
}

async fn key_views(st: &Shared, keys: Vec<DeviceKey>) -> Result<Vec<KeyView>, ApiErr> {
    let since = now_ms() - 24 * 3600 * 1000;
    let rows = st.db(move |s| s.usage_summary(since, GroupBy::Key)).await?;
    let by_key: HashMap<String, (u64, u64)> = rows
        .into_iter()
        .map(|r| {
            let tokens = r.input_tokens + r.output_tokens + r.cache_creation_input_tokens + r.cache_read_input_tokens;
            (r.group, (r.requests, tokens))
        })
        .collect();
    let now = now_secs();
    let mut today: HashMap<String, u64> = HashMap::new();
    for key in keys.iter().filter(|k| k.tokens_per_day.is_some()) {
        let used = crate::keylimits::tokens_on_day(st, &key.id, pg_core::spend::utc_day(now)).await?;
        today.insert(key.id.clone(), used);
    }
    let instant = std::time::Instant::now();
    let pool = lock(&st.pool);
    Ok(keys
        .into_iter()
        .map(|key| {
            let (requests_24h, tokens_24h) = by_key.get(&key.id).copied().unwrap_or((0, 0));
            let paid_daily_cap_usd = key.paid_daily_cap_micros.map(micros_to_usd);
            let paid_spent_today_usd = micros_to_usd(pool.key_spent_today(&key.id, now));
            let in_flight = st.in_flight.count(&key.id) as u64;
            let tokens_today = today.get(&key.id).copied();
            let requests_last_minute = key.requests_per_minute.map(|_| st.key_rates.recent_at(&key.id, instant));
            KeyView {
                key,
                requests_24h,
                tokens_24h,
                paid_daily_cap_usd,
                paid_spent_today_usd,
                in_flight,
                tokens_today,
                requests_last_minute,
            }
        })
        .collect())
}

async fn overview(State(st): State<Shared>) -> ApiResult<Overview> {
    let keys = st.db(|s| s.list_keys()).await?;
    let since = now_ms() - 24 * 3600 * 1000;
    let totals_24h = st.db(move |s| s.totals(since)).await?;
    let now = now_secs();
    let (sessions, spent_today) = {
        let pool = lock(&st.pool);
        let spent = pool
            .accounts()
            .iter()
            .filter(|a| a.kind == AccountKind::ApiKey)
            .fold(0i64, |sum, a| sum.saturating_add(pool.account_spent_today(&a.id, now)));
        (pool.sessions(now), spent)
    };
    ok(Overview {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        upstream: validate::upstream_host(&st.endpoints.api_base),
        mock: st.mock,
        accounts: account_views(&st),
        pools: pool_views(&st, &keys),
        sessions,
        keys_total: keys.len() as u64,
        totals_24h,
        spend_today_usd: micros_to_usd(spent_today),
    })
}

// Accounts.

async fn list_accounts(State(st): State<Shared>) -> ApiResult<Vec<AccountView>> {
    ok(account_views(&st))
}

/// The credentials an API-key account stores: the key as the access token, nothing to
/// refresh, never expiring.
fn api_key_credentials(key: &str) -> Credentials {
    Credentials { access_token: key.to_owned(), refresh_token: String::new(), expires_at: i64::MAX, scopes: Vec::new() }
}

/// The API key of a request, trimmed and checked.
fn api_key_input(key: &Secret) -> Result<String, ApiErr> {
    let key = key.0.trim();
    validate::api_key(key)?;
    Ok(key.to_owned())
}

/// A key reading taken when an OpenRouter key is entered: the reading and its probe record.
struct KeyCheck {
    spend: Option<SpendReading>,
    record: ProbeRecord,
}

/// Reads the OpenRouter key once (zero-spend). The provider refusing it with 401 refuses the
/// input; any other failure is recorded and the key is kept.
async fn check_openrouter_key(st: &Shared, account_id: &str, base: &str, key: &str) -> Result<KeyCheck, ApiErr> {
    let now = now_secs();
    match pg_upstream::read_openrouter_key(&st.upstream_client, base, key, now).await {
        Ok(reading) => Ok(KeyCheck { spend: Some(reading), record: crate::probe::ok_record(now) }),
        Err(pg_upstream::Error::Status { status: 401, .. }) => {
            tracing::warn!(account_id, "the provider refused the API key");
            Err(ApiErr::new(StatusCode::BAD_REQUEST, "invalid_request", "api_key: the provider refused this key")
                .about("api_key", "invalid_api_key"))
        }
        Err(e) => Ok(KeyCheck { spend: None, record: crate::probe::error_record(account_id, e) }),
    }
}

/// `POST /api/accounts/apikey`: adds an account paid per token. An OpenRouter key is read
/// once first: a key the provider refuses is not stored.
async fn create_api_key_account(
    State(st): State<Shared>,
    body: Bytes,
) -> Result<(StatusCode, axum::Json<AccountView>), ApiErr> {
    let req: CreateApiKeyAccountRequest = parse_json(&body)?;
    validate::api_key_provider(req.provider)?;
    let name = validate::name("name", &req.name)?;
    let daily_cap_micros =
        validate::usd_amount("daily_cap_usd", req.daily_cap_usd, Some(validate::MAX_ACCOUNT_CAP_USD))?;
    let pools = req.pools.unwrap_or_else(|| vec![DEFAULT_POOL.to_owned()]);
    validate::pool_list("pools", &pools)?;
    let vendor = req.vendor;
    let Some(upstream_base) = req.upstream_base.or_else(|| vendor.default_upstream_base().map(str::to_owned)) else {
        return Err(Invalid::required("upstream_base", "is required for a custom upstream").into());
    };
    let api = ApiKeyConfig {
        vendor,
        upstream_base,
        auth_scheme: req.auth_scheme.unwrap_or_else(|| vendor.default_auth_scheme()),
        models: req.models.unwrap_or_default(),
        direct_models: req.direct_models.unwrap_or_default(),
        model_map: req.model_map.unwrap_or_default(),
        strip_request_fields: req.strip_request_fields.unwrap_or_else(|| vendor.default_strip_request_fields()),
        prices: req.prices.unwrap_or_default(),
        daily_cap_micros,
    };
    validate::api_config(&api)?;
    let key = api_key_input(&req.api_key)?;
    check_upstream_addresses(&api.upstream_base).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let check = match vendor {
        ApiVendor::Openrouter => Some(check_openrouter_key(&st, &id, &api.upstream_base, &key).await?),
        ApiVendor::Custom => None,
    };
    let now = now_secs();
    let account = Account {
        id: id.clone(),
        name,
        email: None,
        account_uuid: id.clone(),
        org_uuid: None,
        org_name: None,
        tier: None,
        pools,
        priority: req.priority.unwrap_or(0),
        enabled: true,
        status: AccountStatus::Ready,
        quota: Default::default(),
        token_expires_at: Some(i64::MAX),
        created_at: now,
        last_used_at: None,
        refresh_expires_at: None,
        refresh_expiry_assumed: false,
        refusal: None,
        last_probe: check.as_ref().map(|c| c.record.clone()),
        provider: Provider::Anthropic,
        kind: AccountKind::ApiKey,
        api: Some(api),
        spend: check.and_then(|c| c.spend),
    };
    let (to_store, creds) = (account.clone(), api_key_credentials(&key));
    st.db(move |s| s.insert_account(&to_store, &creds)).await?;
    lock(&st.pool).upsert_account(account);
    tracing::info!(account_id = %id, vendor = ?vendor, "API-key account added");
    Ok((StatusCode::CREATED, axum::Json(account_view(&st, &id)?)))
}

/// Longest wait for the lookup of an upstream base's host name.
const UPSTREAM_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Refuses an upstream base whose host name resolves, now, to an address that
/// `validate::forbidden_upstream_ip` refuses; an address written in the URL was checked by
/// `validate::upstream_base` already. A name that does not resolve within
/// `UPSTREAM_LOOKUP_TIMEOUT` is accepted: requests to it fail until it does, and a name can
/// change its addresses after this check anyway.
async fn check_upstream_addresses(base: &str) -> Result<(), ApiErr> {
    let Some((host, port)) = validate::upstream_lookup_target(base) else {
        return Ok(());
    };
    match tokio::time::timeout(UPSTREAM_LOOKUP_TIMEOUT, tokio::net::lookup_host((host.as_str(), port))).await {
        Ok(Ok(mut addrs)) => {
            if addrs.any(|a| validate::forbidden_upstream_ip(a.ip())) {
                tracing::warn!(host = %host, "API-key account refused: its upstream host resolves to a forbidden address");
                return Err(validate::upstream_resolves_to_forbidden().into());
            }
            Ok(())
        }
        Ok(Err(e)) => {
            tracing::info!(host = %host, error = %e, "the upstream host name does not resolve now; the base is kept");
            Ok(())
        }
        Err(_) => {
            tracing::info!(host = %host, "the upstream host name did not resolve in time; the base is kept");
            Ok(())
        }
    }
}

/// The origin (scheme, host, port) of a checked base URL.
fn origin_of(base: &str) -> Option<url::Origin> {
    url::Url::parse(base).ok().map(|u| u.origin())
}

/// The API fields of `req` applied to `api`, checked.
fn patched_api(mut api: ApiKeyConfig, req: &PatchAccountRequest) -> Result<ApiKeyConfig, ApiErr> {
    if let Some(b) = &req.upstream_base {
        api.upstream_base = b.clone();
    }
    if let Some(s) = req.auth_scheme {
        api.auth_scheme = s;
    }
    if let Some(m) = &req.models {
        api.models = m.clone();
    }
    if let Some(m) = &req.direct_models {
        api.direct_models = m.clone();
    }
    if let Some(m) = &req.model_map {
        api.model_map = m.clone();
    }
    if let Some(f) = &req.strip_request_fields {
        api.strip_request_fields = f.clone();
    }
    if let Some(p) = &req.prices {
        api.prices = p.clone();
    }
    if let Some(cap) = req.daily_cap_usd {
        api.daily_cap_micros = validate::usd_amount("daily_cap_usd", cap, Some(validate::MAX_ACCOUNT_CAP_USD))?;
    }
    validate::api_config(&api)?;
    Ok(api)
}

/// `PATCH /api/accounts/{id}`. The API fields apply to API-key accounts only; a new key
/// replaces the stored one and makes the account ready again, its refusal cleared.
async fn patch_account(State(st): State<Shared>, Path(id): Path<String>, body: Bytes) -> ApiResult<AccountView> {
    let req: PatchAccountRequest = parse_json(&body)?;
    let name = req.name.as_deref().map(|n| validate::name("name", n)).transpose()?;
    if let Some(pools) = &req.pools {
        validate::pool_list("pools", pools)?;
    }
    let base = lock(&st.pool).account(&id).cloned();
    let Some(mut account) = base else {
        return Err(ApiErr::not_found("account"));
    };
    let mut new_key = None;
    if req.has_api_fields() {
        let Some(api) = account.api.clone().filter(|_| account.kind == AccountKind::ApiKey) else {
            return Err(ApiErr::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "only an API-key account takes API fields",
            )
            .about("api", "not_api_key"));
        };
        let patched = patched_api(api.clone(), &req)?;
        if req.api_key.is_none() && origin_of(&patched.upstream_base) != origin_of(&api.upstream_base) {
            return Err(ApiErr::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "a base URL on another host needs that host's API key in the same change",
            )
            .about("api_key", "key_required_for_new_base"));
        }
        new_key = req.api_key.as_ref().map(api_key_input).transpose()?;
        if req.upstream_base.is_some() {
            check_upstream_addresses(&patched.upstream_base).await?;
        }
        account.api = Some(patched);
    }
    if let Some(n) = name {
        account.name = n;
    }
    if let Some(p) = req.pools {
        account.pools = p;
    }
    if let Some(p) = req.priority {
        account.priority = p;
    }
    if let Some(e) = req.enabled {
        account.enabled = e;
    }
    let check = match (&new_key, &account.api) {
        (Some(key), Some(api)) if api.vendor == ApiVendor::Openrouter => {
            Some(check_openrouter_key(&st, &id, &api.upstream_base, key).await?)
        }
        _ => None,
    };
    let to_store = account.clone();
    // A new key and its base reach the store and the pool under the account's refresh lock,
    // which a request holds while it loads the key: it never pairs one with the other's
    // predecessor.
    let _replacing = match &new_key {
        Some(_) => Some(st.refresh_lock(&id).lock_owned().await),
        None => None,
    };
    match &new_key {
        Some(key) => {
            account.status = AccountStatus::Ready;
            account.refusal = None;
            let (to_store, creds) = (account.clone(), api_key_credentials(key));
            st.db(move |s| s.save_sign_in(&to_store, &creds)).await?;
            st.credentials_replaced(&id);
            tracing::info!(account_id = %id, "API key replaced");
        }
        None => st.db(move |s| s.update_account(&to_store)).await?,
    }
    {
        let mut pool = lock(&st.pool);
        if !account.enabled {
            pool.forget_sessions(&id);
        }
        // Keep the quota and token expiry the pool holds now; take the patched fields.
        if let Some(mut live) = pool.account(&id).cloned() {
            live.name = account.name;
            live.pools = account.pools;
            live.priority = account.priority;
            live.enabled = account.enabled;
            live.api = account.api;
            if new_key.is_some() {
                live.status = AccountStatus::Ready;
                live.refusal = None;
            }
            pool.upsert_account(live);
        } else {
            pool.upsert_account(account);
        }
    }
    if let Some(check) = check {
        keep_key_check(&st, &id, check);
    }
    ok(account_view(&st, &id)?)
}

/// Keeps a key reading taken on an existing account, in the pool and in the store.
fn keep_key_check(st: &Shared, account_id: &str, check: KeyCheck) {
    {
        let mut pool = lock(&st.pool);
        pool.record_probe(account_id, check.record.clone());
        if let Some(reading) = check.spend {
            pool.set_spend_reading(account_id, reading);
        }
    }
    let id = account_id.to_owned();
    st.db_detached("save key reading", move |s| {
        s.set_last_probe(&id, &check.record)?;
        match check.spend {
            Some(reading) => s.set_spend_reading(&id, &reading),
            None => Ok(()),
        }
    });
}

async fn delete_account(State(st): State<Shared>, Path(id): Path<String>) -> Result<StatusCode, ApiErr> {
    let del = id.clone();
    st.db(move |s| s.delete_account(&del)).await.map_err(|e| match e {
        StoreCallError::Store(pg_store::Error::NotFound) => ApiErr::not_found("account"),
        other => other.into(),
    })?;
    lock(&st.pool).remove_account(&id);
    st.credentials_replaced(&id);
    tracing::info!(account_id = %id, "account deleted");
    Ok(StatusCode::NO_CONTENT)
}

async fn login_start(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::Extension(ClientAddr(client)): axum::Extension<ClientAddr>,
    body: Bytes,
) -> ApiResult<LoginStartResponse> {
    let req: LoginStartRequest = parse_json(&body)?;
    ok(crate::login::start(&st, req, SocketAddr::new(client, peer.port())).await?)
}

async fn login_status(State(st): State<Shared>, Path(login_id): Path<String>) -> ApiResult<LoginStatusResponse> {
    ok(crate::login::status(&st, &login_id)?)
}

async fn login_cancel(State(st): State<Shared>, Path(login_id): Path<String>) -> ApiResult<LoginStatusResponse> {
    ok(crate::login::cancel(&st, &login_id).await?)
}

async fn login_finish(State(st): State<Shared>, body: Bytes) -> ApiResult<AccountView> {
    let req: LoginFinishRequest = parse_json(&body)?;
    ok(crate::login::finish(&st, req).await?)
}

async fn probe_account(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<AccountView> {
    account_view(&st, &id)?;
    crate::probe::probe_account(&st, &id).await?;
    ok(account_view(&st, &id)?)
}

async fn probe_all(State(st): State<Shared>) -> ApiResult<Vec<AccountView>> {
    crate::probe::probe_all(&st).await?;
    ok(account_views(&st))
}

// Keys.

fn base_url(st: &Shared, presented: &str) -> String {
    format!("{}/d/{presented}", st.public_url())
}

async fn list_keys(State(st): State<Shared>) -> ApiResult<Vec<KeyView>> {
    let keys = st.db(|s| s.list_keys()).await?;
    ok(key_views(&st, keys).await?)
}

async fn create_key(State(st): State<Shared>, body: Bytes) -> ApiResult<CreateKeyResponse> {
    let req: CreateKeyRequest = parse_json(&body)?;
    let (key, presented) = insert_key(&st, req).await?;
    ok(key_response(&st, key, presented))
}

/// Checks `req`, then creates and stores the key it describes; returns the key and its
/// presented form `<key_id>.<secret>`.
pub(crate) async fn insert_key(st: &Shared, req: CreateKeyRequest) -> Result<(DeviceKey, String), ApiErr> {
    let name = validate::name("name", &req.name)?;
    let owner = match req.owner.as_deref() {
        Some(o) => validate::owner(o)?,
        None => None,
    };
    let route = req.route.unwrap_or_else(|| vec![DEFAULT_POOL.to_owned()]);
    validate::pool_list("route", &route)?;
    let paid_daily_cap_micros =
        req.paid_daily_cap_usd.map(|usd| validate::usd_amount("paid_daily_cap_usd", usd, None)).transpose()?;
    let limits = validate::key_limits(&req.limits)?;
    let secret = pg_core::keys::generate();
    let key = DeviceKey {
        id: secret.key_id.clone(),
        name,
        owner,
        route,
        enabled: true,
        created_at: now_secs(),
        last_used_at: None,
        allow_paid: req.allow_paid,
        paid_daily_cap_micros,
        allowed_sources: limits.allowed_sources,
        max_in_flight: limits.max_in_flight,
        requests_per_minute: limits.requests_per_minute,
        tokens_per_day: limits.tokens_per_day,
    };
    let (to_store, hash) = (key.clone(), secret.secret_hash.clone());
    st.db(move |s| s.insert_key(&to_store, &hash)).await?;
    tracing::info!(key_id = %key.id, "device key created");
    Ok((key, secret.presented))
}

/// The answer that shows a device key's secret, with what a laptop needs to use it.
fn key_response(st: &Shared, key: DeviceKey, presented: String) -> CreateKeyResponse {
    let base_url = base_url(st, &presented);
    let codex_base_url = format!("{base_url}/backend-api/codex");
    let codex_config = codex_config(&codex_base_url);
    CreateKeyResponse { key, presented, base_url, codex_base_url, codex_config }
}

/// The Codex CLI `config.toml` snippet declaring poolgate as its provider.
pub(crate) fn codex_config(codex_base_url: &str) -> String {
    format!(
        "model_provider = \"poolgate\"\n\n[model_providers.poolgate]\nname = \"poolgate\"\nbase_url = \"{codex_base_url}\"\n\
         wire_api = \"responses\"\nsupports_websockets = false\n"
    )
}

pub(crate) async fn key_view(st: &Shared, key: DeviceKey) -> Result<KeyView, ApiErr> {
    key_views(st, vec![key]).await?.pop().ok_or_else(|| ApiErr::internal("key view", "empty result"))
}

async fn patch_key(State(st): State<Shared>, Path(id): Path<String>, body: Bytes) -> ApiResult<KeyView> {
    let req: PatchKeyRequest = parse_json(&body)?;
    let name = req.name.as_deref().map(|n| validate::name("name", n)).transpose()?;
    let owner = req.owner.as_deref().map(validate::owner).transpose()?;
    if let Some(route) = &req.route {
        validate::pool_list("route", route)?;
    }
    let paid_cap = req
        .paid_daily_cap_usd
        .map(|cap| cap.map(|usd| validate::usd_amount("paid_daily_cap_usd", usd, None)).transpose())
        .transpose()?;
    let null = serde_json::Value::Null;
    let sources =
        req.allowed_sources.as_ref().map(|v| validate::allowed_sources(v.as_ref().unwrap_or(&null))).transpose()?;
    let max_in_flight = req
        .max_in_flight
        .as_ref()
        .map(|v| validate::key_limit_u32("max_in_flight", v.as_ref().unwrap_or(&null), pg_core::MAX_KEY_IN_FLIGHT))
        .transpose()?;
    let per_minute = req
        .requests_per_minute
        .as_ref()
        .map(|v| {
            validate::key_limit_u32(
                "requests_per_minute",
                v.as_ref().unwrap_or(&null),
                pg_core::MAX_REQUESTS_PER_MINUTE,
            )
        })
        .transpose()?;
    let per_day = req
        .tokens_per_day
        .as_ref()
        .map(|v| validate::key_limit("tokens_per_day", v.as_ref().unwrap_or(&null), pg_core::MAX_TOKENS_PER_DAY))
        .transpose()?;
    let lookup = id.clone();
    let mut key = st.db(move |s| s.get_key(&lookup)).await.map_err(|e| not_found_as(e, "key"))?;
    if let Some(n) = name {
        key.name = n;
    }
    if let Some(o) = owner {
        key.owner = o;
    }
    if let Some(r) = req.route {
        key.route = r;
    }
    if let Some(e) = req.enabled {
        key.enabled = e;
    }
    if let Some(a) = req.allow_paid {
        key.allow_paid = a;
    }
    if let Some(cap) = paid_cap {
        key.paid_daily_cap_micros = cap;
    }
    if let Some(sources) = sources {
        key.allowed_sources = sources;
    }
    if let Some(n) = max_in_flight {
        key.max_in_flight = n;
    }
    if let Some(n) = per_minute {
        key.requests_per_minute = n;
    }
    if let Some(n) = per_day {
        key.tokens_per_day = n;
    }
    let to_store = key.clone();
    st.db(move |s| s.update_key(&to_store)).await?;
    if key.requests_per_minute.is_none() {
        st.key_rates.forget(&key.id);
    }
    if req.enabled == Some(false) {
        crate::enroll::forget_approval_of(&st, &key.id);
    }
    ok(key_view(&st, key).await?)
}

async fn rotate_key(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<CreateKeyResponse> {
    let lookup = id.clone();
    let key = st.db(move |s| s.get_key(&lookup)).await.map_err(|e| not_found_as(e, "key"))?;
    let secret = pg_core::keys::regenerate(&key.id);
    let (kid, hash) = (key.id.clone(), secret.secret_hash.clone());
    st.db(move |s| s.set_key_secret(&kid, &hash)).await?;
    tracing::info!(key_id = %key.id, "device key rotated");
    crate::enroll::forget_approval_of(&st, &key.id);
    ok(key_response(&st, key, secret.presented))
}

async fn delete_key(State(st): State<Shared>, Path(id): Path<String>) -> Result<StatusCode, ApiErr> {
    let del = id.clone();
    st.db(move |s| s.delete_key(&del)).await.map_err(|e| not_found_as(e, "key"))?;
    tracing::info!(key_id = %id, "device key deleted");
    crate::enroll::forget_approval_of(&st, &id);
    st.key_rates.forget(&id);
    Ok(StatusCode::NO_CONTENT)
}

// Key requests.

async fn list_enrollments(State(st): State<Shared>) -> ApiResult<Vec<EnrollmentView>> {
    ok(crate::enroll::list(&st))
}

/// `GET /api/enrollments/window`: the window in which key requests are accepted.
async fn key_request_window(State(st): State<Shared>) -> ApiResult<KeyRequestWindow> {
    ok(crate::enroll::window(&st))
}

/// `POST /api/enrollments/window` with `{"minutes": N}` (1 to 60, 10 when absent or null):
/// opens the window, or moves its end, to N minutes from now.
async fn open_key_request_window(State(st): State<Shared>, body: Bytes) -> ApiResult<KeyRequestWindow> {
    let minutes = validate::window_minutes(&parse_json::<serde_json::Value>(&body)?)?;
    ok(crate::enroll::open_window(&st, minutes)?)
}

/// `DELETE /api/enrollments/window`: closes the window; closing a closed one is not an error.
async fn close_key_request_window(State(st): State<Shared>) -> ApiResult<KeyRequestWindow> {
    ok(crate::enroll::close_window(&st))
}

/// `POST /api/enrollments/{id}/approve`: creates the key as `POST /api/keys` does and
/// hands it to the laptop; answers the key, never its secret.
async fn approve_enrollment(State(st): State<Shared>, Path(id): Path<String>, body: Bytes) -> ApiResult<KeyView> {
    let req: ApproveEnrollmentRequest = parse_json(&body)?;
    let key = crate::enroll::approve(&st, &id, req).await?;
    ok(key_view(&st, key).await?)
}

async fn deny_enrollment(State(st): State<Shared>, Path(id): Path<String>) -> Result<StatusCode, ApiErr> {
    crate::enroll::deny(&st, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn not_found_as(e: StoreCallError, what: &str) -> ApiErr {
    match e {
        StoreCallError::Store(pg_store::Error::NotFound) => ApiErr::not_found(what),
        other => other.into(),
    }
}

// Pools and usage.

async fn list_pools(State(st): State<Shared>) -> ApiResult<Vec<PoolView>> {
    let keys = st.db(|s| s.list_keys()).await?;
    ok(pool_views(&st, &keys))
}

/// Query parameters; a malformed pair is ignored rather than refused.
pub(crate) struct Params(HashMap<String, String>);

impl Params {
    pub(crate) fn from_raw(raw: RawQuery) -> Self {
        let pairs = raw.0.unwrap_or_default();
        Self(url::form_urlencoded::parse(pairs.as_bytes()).into_owned().collect())
    }

    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

async fn usage_summary(State(st): State<Shared>, raw: RawQuery) -> ApiResult<Vec<pg_core::api::UsageRow>> {
    let q = Params::from_raw(raw);
    let window = validate::parse_window(q.get("window"))?;
    let group_by = validate::parse_group_by(q.get("group_by"))?;
    let tz = validate::parse_tz_offset(q.get("tz_offset_min"))?;
    let since = validate::series_start_ms(window, now_ms(), tz);
    ok(st.db(move |s| s.usage_summary(since, group_by)).await?)
}

async fn usage_series(State(st): State<Shared>, raw: RawQuery) -> ApiResult<pg_core::api::UsageSeries> {
    let q = Params::from_raw(raw);
    let window = validate::parse_window(q.get("window"))?;
    let group_by = validate::parse_group_by(q.get("group_by"))?;
    let metric = validate::parse_metric(q.get("metric"))?;
    let tz = validate::parse_tz_offset(q.get("tz_offset_min"))?;
    let start = validate::series_start_ms(window, now_ms(), tz);
    ok(st.db(move |s| s.usage_series(start, window.bucket_secs, window.buckets, group_by, metric)).await?)
}

// Settings.

fn settings_dto(st: &Shared) -> SettingsDto {
    let s = lock(&st.pool).settings().clone();
    let server = st.server_settings();
    SettingsDto {
        switch_threshold: s.switch_threshold,
        distribute_sessions: s.distribute_sessions,
        public_url: st.public_url(),
        session_ttl_secs: s.session_ttl_secs,
        quota_probe_secs: server.quota_probe_secs,
        ledger_retention_days: server.ledger_retention_days,
        key_requests: server.key_requests,
    }
}

async fn get_settings(State(st): State<Shared>) -> ApiResult<SettingsDto> {
    ok(settings_dto(&st))
}

async fn patch_settings(State(st): State<Shared>, body: Bytes) -> ApiResult<SettingsDto> {
    validate::settings_shape(&parse_json::<serde_json::Value>(&body)?)?;
    let req: PatchSettingsRequest = parse_json(&body)?;
    if let Some(t) = req.switch_threshold {
        validate::switch_threshold(t)?;
    }
    if let Some(u) = &req.public_url {
        validate::public_url(u)?;
    }
    if let Some(t) = req.session_ttl_secs {
        validate::session_ttl(t)?;
    }
    if let Some(p) = req.quota_probe_secs {
        validate::quota_probe_secs(p)?;
    }
    if let Some(d) = req.ledger_retention_days {
        validate::ledger_retention_days(d)?;
    }
    let (threshold, distribution, url, ttl, probe, retention, key_requests) = (
        req.switch_threshold,
        req.distribute_sessions,
        req.public_url.clone(),
        req.session_ttl_secs,
        req.quota_probe_secs,
        req.ledger_retention_days,
        req.key_requests,
    );
    st.db(move |s| {
        if let Some(t) = threshold {
            s.set_setting(SETTING_THRESHOLD, &t.to_string())?;
        }
        if let Some(d) = distribution {
            s.set_setting(SETTING_DISTRIBUTION, d.as_str())?;
        }
        if let Some(u) = &url {
            s.set_setting(SETTING_PUBLIC_URL, u)?;
        }
        if let Some(t) = ttl {
            s.set_setting(SETTING_SESSION_TTL, &t.to_string())?;
        }
        if let Some(p) = probe {
            s.set_setting(SETTING_QUOTA_PROBE, &p.to_string())?;
        }
        if let Some(d) = retention {
            s.set_setting(SETTING_LEDGER_RETENTION, &d.to_string())?;
        }
        if let Some(k) = key_requests {
            s.set_setting(SETTING_KEY_REQUESTS, k.as_str())?;
        }
        Ok(())
    })
    .await?;
    {
        let mut pool = lock(&st.pool);
        let current = pool.settings().clone();
        pool.set_settings(PoolSettings {
            switch_threshold: req.switch_threshold.unwrap_or(current.switch_threshold),
            distribute_sessions: req.distribute_sessions.unwrap_or(current.distribute_sessions),
            session_ttl_secs: req.session_ttl_secs.unwrap_or(current.session_ttl_secs),
        });
    }
    if let Some(u) = req.public_url {
        *lock(&st.public_url) = u;
    }
    if probe.is_some() || retention.is_some() || key_requests.is_some() {
        st.server_settings.send_if_modified(|current| {
            let next = ServerSettings {
                quota_probe_secs: probe.unwrap_or(current.quota_probe_secs),
                ledger_retention_days: retention.unwrap_or(current.ledger_retention_days),
                key_requests: key_requests.unwrap_or(current.key_requests),
            };
            let changed = next != *current;
            *current = next;
            changed
        });
    }
    if let Some(mode) = key_requests {
        crate::enroll::mode_changed(&st, mode);
    }
    ok(settings_dto(&st))
}
