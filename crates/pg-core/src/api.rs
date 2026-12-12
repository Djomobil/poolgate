//! JSON shapes of the admin API. The web UI reads exactly these.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::model::{
    Account, ApiKeyConfig, ApiVendor, AuthScheme, CacheState, DeviceKey, Distribution, PriceRule, Provider,
    RequestRecord, WeeklyBucket,
};
use crate::pool::SelectReason;
use crate::spend::micros_to_usd;

/// A secret given to the admin API (an upstream API key): never shown by `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// For `Option<Option<T>>` fields: absent stays `None` (with `#[serde(default)]`), `null`
/// gives `Some(None)`, a value `Some(Some(v))`.
fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// Body of every admin API error, sent with the matching HTTP status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: ApiErrorBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorBody {
    /// Stable machine-readable code, e.g. `not_found`, `unauthorized`, `invalid_request`.
    pub code: String,
    pub message: String,
    /// The request field the error is about, e.g. `public_url`, `pools`, `code`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Stable reason within `code`, e.g. `trailing_slash`, `state_mismatch`, `invalid_grant`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// With `account_mismatch`: the known account the browser was signed in to. Its fresh
    /// credentials were stored on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_in_as: Option<AccountRef>,
    /// With `sign_in_refused`: what the provider said, on one plain line, for the caller to
    /// show in its own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// An account named in an answer about another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Ready,
    /// Past the switch threshold on some bucket, still accepted upstream.
    NearLimit,
    /// Benched until `state_until`.
    Exhausted,
    NeedsLogin,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountView {
    #[serde(flatten)]
    pub account: Account,
    pub state: AccountState,
    /// Unix seconds at which an `exhausted` account serves again.
    pub state_until: Option<i64>,
    pub active_sessions: u32,
    /// Requests running on the account now.
    #[serde(default)]
    pub in_flight: u32,
    /// API-key accounts: their configuration, the key left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<ApiKeyView>,
    /// API-key accounts: what they spent today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend: Option<SpendView>,
    /// Codex accounts: models the plan refused, with the unix second of the refusal, for
    /// the entries that still count.
    #[serde(default)]
    pub model_denied: BTreeMap<String, i64>,
}

/// `ApiKeyConfig` as the admin API shows it: the daily cap in USD.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiKeyView {
    pub vendor: ApiVendor,
    pub upstream_base: String,
    pub auth_scheme: AuthScheme,
    pub models: Vec<String>,
    pub direct_models: Vec<String>,
    pub model_map: BTreeMap<String, String>,
    pub strip_request_fields: Vec<String>,
    pub prices: Vec<PriceRule>,
    pub daily_cap_usd: f64,
}

impl From<&ApiKeyConfig> for ApiKeyView {
    fn from(c: &ApiKeyConfig) -> Self {
        Self {
            vendor: c.vendor,
            upstream_base: c.upstream_base.clone(),
            auth_scheme: c.auth_scheme,
            models: c.models.clone(),
            direct_models: c.direct_models.clone(),
            model_map: c.model_map.clone(),
            strip_request_fields: c.strip_request_fields.clone(),
            prices: c.prices.clone(),
            daily_cap_usd: micros_to_usd(c.daily_cap_micros),
        }
    }
}

/// An API-key account's spend today (UTC day), in USD (OpenRouter credits count as USD).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendView {
    /// The larger of poolgate's ledger and the provider's reading for today.
    pub today_usd: f64,
    pub cap_usd: f64,
    /// Unix seconds of the provider-side reading, when there is one.
    pub reading_at: Option<i64>,
    /// What the key's own credit limit still allows, when the provider states one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_remaining_usd: Option<f64>,
}

/// `PATCH /api/accounts/{id}`. The api fields apply to API-key accounts only; an oauth
/// account refuses them (400, reason `not_api_key`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatchAccountRequest {
    pub name: Option<String>,
    pub pools: Option<Vec<String>>,
    pub priority: Option<i32>,
    pub enabled: Option<bool>,
    #[serde(default)]
    pub upstream_base: Option<String>,
    /// A new key: replaces the sealed credential and clears `needs_login` and the refusal.
    #[serde(default)]
    pub api_key: Option<Secret>,
    #[serde(default)]
    pub auth_scheme: Option<AuthScheme>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub direct_models: Option<Vec<String>>,
    #[serde(default)]
    pub model_map: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub strip_request_fields: Option<Vec<String>>,
    #[serde(default)]
    pub prices: Option<Vec<PriceRule>>,
    #[serde(default)]
    pub daily_cap_usd: Option<f64>,
}

impl PatchAccountRequest {
    /// Whether the patch names any field that only an API-key account takes.
    pub fn has_api_fields(&self) -> bool {
        self.upstream_base.is_some()
            || self.api_key.is_some()
            || self.auth_scheme.is_some()
            || self.models.is_some()
            || self.direct_models.is_some()
            || self.model_map.is_some()
            || self.strip_request_fields.is_some()
            || self.prices.is_some()
            || self.daily_cap_usd.is_some()
    }
}

/// `POST /api/accounts/apikey`: answered 201 with an `AccountView`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateApiKeyAccountRequest {
    pub name: String,
    /// The wire family the account serves; only `anthropic` has API-key accounts.
    #[serde(default)]
    pub provider: Provider,
    pub vendor: ApiVendor,
    /// Required for `custom`; fixed by the preset for `openrouter`.
    #[serde(default)]
    pub upstream_base: Option<String>,
    pub api_key: Secret,
    /// Defaults to the vendor's scheme.
    #[serde(default)]
    pub auth_scheme: Option<AuthScheme>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub direct_models: Option<Vec<String>>,
    #[serde(default)]
    pub model_map: Option<BTreeMap<String, String>>,
    /// Defaults to the vendor's list (`["metadata"]` for OpenRouter).
    #[serde(default)]
    pub strip_request_fields: Option<Vec<String>>,
    #[serde(default)]
    pub prices: Option<Vec<PriceRule>>,
    /// > 0 and <= 10000, at most 6 decimals.
    pub daily_cap_usd: f64,
    #[serde(default)]
    pub pools: Option<Vec<String>>,
    #[serde(default)]
    pub priority: Option<i32>,
}

/// How the browser hands the authorization code back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallbackMode {
    /// The page shows `code#state` and the operator pastes it.
    Paste,
    /// poolgate listens on loopback for the redirect; only for an admin connection from loopback.
    Server,
}

/// `"paste"`, `"server"` or `{"port": N}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LoginCallback {
    Mode(CallbackMode),
    /// The caller listens on `http://localhost:<port>/callback` itself; poolgate binds nothing.
    Port {
        port: u16,
    },
}

/// Lowest port a caller-run callback listener may name.
pub const MIN_CALLBACK_PORT: u16 = 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoginStartRequest {
    /// Which subscription to sign in to; absent means `anthropic`.
    #[serde(default)]
    pub provider: Provider,
    /// Absent means `"paste"`.
    #[serde(default)]
    pub callback: Option<LoginCallback>,
    /// Set when signing an existing account in again.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Pools given to the account when the sign-in creates it.
    #[serde(default)]
    pub pools: Option<Vec<String>>,
    /// Name given to the account when the sign-in creates it.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginStartResponse {
    pub login_id: String,
    /// Opened by the operator in a browser; the page ends by showing a code to paste back.
    pub authorize_url: String,
    /// Same sign-in, redirecting to `http://localhost:<port>/callback`: present when a
    /// loopback callback applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_url: Option<String>,
    /// Unix seconds after which the sign-in is forgotten.
    pub expires_at: i64,
    /// The port of the loopback redirect, when one applies: the caller's or poolgate's own
    /// for anthropic, always 1455 for codex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_port: Option<u16>,
    /// The path of that redirect: `/callback` for anthropic, `/auth/callback` for codex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginFinishRequest {
    pub login_id: String,
    /// `code#state`, a bare code, or the whole callback URL the browser reached.
    pub code: String,
    /// Pools given to the account when the sign-in creates it. Defaults to `["default"]`.
    /// Overrides the pools given at start.
    #[serde(default)]
    pub pools: Option<Vec<String>>,
    /// Set when signing an existing account in again: a sign-in that lands on another
    /// account is refused with 409 `account_mismatch`. Overrides the one given at start.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Name given to the account when the sign-in creates it. Overrides the one given at start.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginStatus {
    Pending,
    Done,
    Failed,
    Expired,
}

/// `GET /api/accounts/login/{login_id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginStatusResponse {
    pub status: LoginStatus,
    /// With `done`: the account signed in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountView>,
    /// With `done`: true when the sign-in created the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<bool>,
    /// With `failed`: why, in the shape of an API error body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiErrorBody>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyView {
    #[serde(flatten)]
    pub key: DeviceKey,
    pub requests_24h: u64,
    pub tokens_24h: u64,
    /// `paid_daily_cap_micros` in USD.
    #[serde(default)]
    pub paid_daily_cap_usd: Option<f64>,
    /// Paid spend of the key today (UTC day), USD.
    #[serde(default)]
    pub paid_spent_today_usd: f64,
    /// Requests of the key whose answer is not over yet.
    #[serde(default)]
    pub in_flight: u64,
    /// Tokens of the key today (UTC day), counted as `tokens_per_day` counts them; `null`
    /// when the key has no `tokens_per_day`.
    #[serde(default)]
    pub tokens_today: Option<u64>,
    /// Inference requests of the key accepted within the last 60 seconds, as
    /// `requests_per_minute` counts them; `null` when the key has no `requests_per_minute`.
    #[serde(default)]
    pub requests_last_minute: Option<u64>,
}

/// The limits a device key may carry, as `POST /api/keys` and the approval of a key request
/// take them. Each is read as raw JSON and checked by the server, which names the field and
/// never repeats the value in its refusal. Absent or `null`: no such limit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KeyLimitsInput {
    /// A list of address ranges (`192.168.1.0/24`, `2001:db8::/32`) or addresses, at most
    /// 16; an empty list is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_sources: Option<serde_json::Value>,
    /// A whole number from 1 to 1024.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_in_flight: Option<serde_json::Value>,
    /// A whole number from 1 to 100000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_minute: Option<serde_json::Value>,
    /// A whole number from 1 to 10^12.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_day: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateKeyRequest {
    pub name: String,
    #[serde(default)]
    pub owner: Option<String>,
    /// Defaults to `["default"]`.
    #[serde(default)]
    pub route: Option<Vec<String>>,
    #[serde(default)]
    pub allow_paid: bool,
    /// > 0, at most 6 decimals; absent leaves only the account caps.
    #[serde(default)]
    pub paid_daily_cap_usd: Option<f64>,
    #[serde(flatten)]
    pub limits: KeyLimitsInput,
}

/// Answer to creating or rotating a key: the only time the secret is shown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateKeyResponse {
    pub key: DeviceKey,
    /// `<key_id>.<secret>`.
    pub presented: String,
    /// The value for `ANTHROPIC_BASE_URL` on the device: `<public_url>/d/<presented>`.
    pub base_url: String,
    /// `<base_url>/backend-api/codex`, the Codex CLI's provider `base_url`.
    #[serde(default)]
    pub codex_base_url: String,
    /// The `config.toml` snippet declaring poolgate as the Codex CLI's provider.
    #[serde(default)]
    pub codex_config: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatchKeyRequest {
    pub name: Option<String>,
    /// `Some(None)` is not expressible in JSON here: send an empty string to clear the owner.
    pub owner: Option<String>,
    pub route: Option<Vec<String>>,
    pub enabled: Option<bool>,
    #[serde(default)]
    pub allow_paid: Option<bool>,
    /// Absent leaves the cap, `null` clears it, a number sets it.
    #[serde(default, deserialize_with = "double_option")]
    pub paid_daily_cap_usd: Option<Option<f64>>,
    /// The limits of `KeyLimitsInput`, each one: absent leaves it, `null` clears it (as does
    /// an empty `allowed_sources`), a value sets it.
    #[serde(default, deserialize_with = "double_option")]
    pub allowed_sources: Option<Option<serde_json::Value>>,
    #[serde(default, deserialize_with = "double_option")]
    pub max_in_flight: Option<Option<serde_json::Value>>,
    #[serde(default, deserialize_with = "double_option")]
    pub requests_per_minute: Option<Option<serde_json::Value>>,
    #[serde(default, deserialize_with = "double_option")]
    pub tokens_per_day: Option<Option<serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolView {
    pub name: String,
    /// Ids of the accounts carrying this pool.
    pub account_ids: Vec<String>,
    /// Ids of the keys whose route names this pool.
    pub key_ids: Vec<String>,
    pub usable_accounts: u32,
    /// Mean utilization of the usable accounts, 0.0 to 1.0. `None` when unknown.
    pub utilization_5h: Option<f64>,
    pub utilization_7d: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionView {
    pub session_id: String,
    /// The weekly bucket this affinity is for: one session has one per bucket it used.
    #[serde(default)]
    pub bucket: WeeklyBucket,
    pub account_id: String,
    pub pool: String,
    pub reason: SelectReason,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub requests: u64,
    /// Requests of this session and bucket running now.
    #[serde(default)]
    pub in_flight: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    Key,
    Owner,
    Account,
    Model,
    Pool,
    Provider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Requests,
    /// Input, output and cache tokens together.
    Tokens,
}

/// Usage of one group over a window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    /// The group's stable value: key id, owner, account id, model or pool. Empty when the
    /// requests carry none (for instance no owner).
    pub group: String,
    /// What to display: key name, owner, account name, model or pool.
    pub label: String,
    pub requests: u64,
    /// Requests answered with a status of 400 or above.
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub last_ts_ms: Option<i64>,
    /// `cache_read / (cache_read + cache_creation + input)`, `None` when that is 0 / 0.
    #[serde(default)]
    pub cache_hit_rate: Option<f64>,
    /// Requests served by another account than the previous one of their session and bucket.
    #[serde(default)]
    pub switched: u64,
    /// Sum of the known costs, micro-USD; an unknown cost counts as 0.
    #[serde(default)]
    pub cost_micros: i64,
    /// `cost_micros` in USD.
    #[serde(default)]
    pub cost_usd: f64,
    /// Requests booked as paid.
    #[serde(default)]
    pub paid_requests: u64,
    /// Paid requests whose cost is unknown.
    #[serde(default)]
    pub unknown_cost_requests: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSeries {
    pub metric: Metric,
    /// Unix milliseconds of the first bucket's start.
    pub start_ms: i64,
    pub bucket_secs: i64,
    /// One entry per group, each with one value per bucket, oldest first.
    pub groups: Vec<SeriesGroup>,
    /// Totals over the whole series span, every group together.
    #[serde(default)]
    pub totals: Totals,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeriesGroup {
    pub group: String,
    pub label: String,
    pub points: Vec<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub requests: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    /// Distinct keys that sent a request in the window.
    pub active_keys: u64,
    /// `cache_read / (cache_read + cache_creation + input)`, `None` when that is 0 / 0.
    #[serde(default)]
    pub cache_hit_rate: Option<f64>,
    /// Requests served by another account than the previous one of their session and bucket.
    #[serde(default)]
    pub switched: u64,
    /// Sum of the known costs, micro-USD; an unknown cost counts as 0.
    #[serde(default)]
    pub cost_micros: i64,
    /// `cost_micros` in USD.
    #[serde(default)]
    pub cost_usd: f64,
    /// Requests booked as paid.
    #[serde(default)]
    pub paid_requests: u64,
    /// Paid requests whose cost is unknown.
    #[serde(default)]
    pub unknown_cost_requests: u64,
}

/// One row of `GET /api/requests`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestView {
    #[serde(flatten)]
    pub record: RequestRecord,
    pub cache_state: CacheState,
    /// `cost_micros` in USD.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

impl From<RequestRecord> for RequestView {
    fn from(record: RequestRecord) -> Self {
        let cache_state = record.usage.cache_state();
        let cost_usd = record.cost_micros.map(micros_to_usd);
        Self { record, cache_state, cost_usd }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Overview {
    pub version: String,
    /// Host of the upstream API in use.
    pub upstream: String,
    /// True when the upstream is the built-in mock: nothing reaches a real account.
    pub mock: bool,
    pub accounts: Vec<AccountView>,
    pub pools: Vec<PoolView>,
    pub sessions: Vec<SessionView>,
    pub keys_total: u64,
    pub totals_24h: Totals,
    /// Paid spend today (UTC day) over every API-key account, USD.
    #[serde(default)]
    pub spend_today_usd: f64,
}

/// `GET /d/<key>/api/hello`: which server and which key a laptop reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResponse {
    pub ok: bool,
    /// poolgate's version.
    pub poolgate: String,
    /// The device key's name.
    pub key: String,
    /// The pool the path named, `GET /d/<key>/pool/<pool>/api/hello`, once checked to be in
    /// the key's route; absent for the plain path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
}

/// `POST /enroll` on the device listener: a laptop asks for a device key. Any other field
/// is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollRequest {
    /// The key name proposed; the owner may change it when approving.
    pub name: String,
    /// Lowercase hex SHA-256 of the verifier the laptop keeps and later sends as
    /// `Authorization: Bearer <verifier>` to read the answer.
    pub verifier_hash: String,
}

/// Answer (201) to `POST /enroll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollResponse {
    /// What `GET /enroll/<id>` is asked about.
    pub id: String,
    /// `XXXX-XXXX`: shown on the laptop and in the web UI, for the owner to compare.
    pub code: String,
    /// Seconds the request lives from now, whatever happens to it.
    pub expires_in: u64,
    /// Seconds between two readings of `GET /enroll/<id>`.
    pub interval: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollStatus {
    Pending,
    Denied,
    Approved,
}

/// Answer (200) to `GET /enroll/<id>`. `approved` is given once and carries the key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollPollResponse {
    pub status: EnrollStatus,
    /// With `approved`: `<key_id>.<secret>`, the device key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presented: Option<String>,
    /// With `approved`: the key's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl fmt::Debug for EnrollPollResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollPollResponse")
            .field("status", &self.status)
            .field("presented", &self.presented.as_ref().map(|_| "<redacted>"))
            .field("key", &self.key)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentState {
    /// Waiting for the owner.
    Pending,
    /// Approved, its key not yet collected by the laptop.
    Approved,
}

/// One row of `GET /api/enrollments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentView {
    pub id: String,
    /// The key name the laptop proposed.
    pub name: String,
    /// `XXXX-XXXX`, as the laptop shows it.
    pub code: String,
    pub state: EnrollmentState,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds after which the request is forgotten (and the key of an approved,
    /// uncollected request deleted).
    pub expires_at: i64,
    /// The IP address the request came from, as the device listener saw it.
    pub remote: Option<String>,
}

/// `POST /api/enrollments/{id}/approve`: the key to create, as `CreateKeyRequest` takes
/// it; `name` defaults to the one the laptop proposed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApproveEnrollmentRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    /// Defaults to `["default"]`.
    #[serde(default)]
    pub route: Option<Vec<String>>,
    /// Defaults to false.
    #[serde(default)]
    pub allow_paid: Option<bool>,
    #[serde(default)]
    pub paid_daily_cap_usd: Option<f64>,
    #[serde(flatten)]
    pub limits: KeyLimitsInput,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsDto {
    pub switch_threshold: f64,
    pub distribute_sessions: Distribution,
    /// Base of the URL handed to devices, e.g. `http://192.168.1.10:8080`.
    pub public_url: String,
    /// A session with no request for this long loses its account affinity.
    pub session_ttl_secs: i64,
    /// Seconds between two quota probes; 0 = off.
    #[serde(default)]
    pub quota_probe_secs: u32,
    /// Days of ledger kept; 0 = everything.
    #[serde(default = "default_retention")]
    pub ledger_retention_days: u32,
    /// When laptops may ask for a key through `POST /enroll`: `off`, `window` (while the
    /// owner holds a window open, see `KeyRequestWindow`) or `always`. Requests already
    /// filed can still be approved until they expire, whatever the mode becomes.
    #[serde(default)]
    pub key_requests: crate::model::KeyRequestMode,
}

fn default_retention() -> u32 {
    crate::model::DEFAULT_LEDGER_RETENTION_DAYS
}

/// Answer of `GET`, `POST` and `DELETE /api/enrollments/window`: the window in which key
/// requests are accepted when the mode is `window`. It lives in memory only: a restart
/// closes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRequestWindow {
    /// The `key_requests` setting.
    pub key_requests: crate::model::KeyRequestMode,
    /// True while the window is open.
    pub open: bool,
    /// Unix seconds at which the window closes; `null` when it is closed.
    pub open_until: Option<i64>,
    /// Seconds left before it closes, rounded up; 0 when closed. A browser counts down from
    /// this rather than from `open_until`, its own clock being possibly off.
    pub seconds_left: u64,
    /// True when key requests are accepted now: the mode is `always`, or `window` with the
    /// window open.
    pub accepting: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatchSettingsRequest {
    pub switch_threshold: Option<f64>,
    pub distribute_sessions: Option<Distribution>,
    pub public_url: Option<String>,
    pub session_ttl_secs: Option<i64>,
    /// 0, or 60 to 86400.
    #[serde(default)]
    pub quota_probe_secs: Option<u32>,
    /// 0 to 3650.
    #[serde(default)]
    pub ledger_retention_days: Option<u32>,
    /// `"off"`, `"window"` or `"always"`; the booleans `true` and `false` are also accepted
    /// and mean `"always"` and `"off"`.
    #[serde(default)]
    pub key_requests: Option<crate::model::KeyRequestMode>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_callback_shapes() {
        let parse = |v: serde_json::Value| serde_json::from_value::<LoginStartRequest>(v).unwrap().callback;
        assert_eq!(parse(serde_json::json!({})), None);
        assert_eq!(parse(serde_json::json!({"callback": "paste"})), Some(LoginCallback::Mode(CallbackMode::Paste)));
        assert_eq!(parse(serde_json::json!({"callback": "server"})), Some(LoginCallback::Mode(CallbackMode::Server)));
        assert_eq!(parse(serde_json::json!({"callback": {"port": 4567}})), Some(LoginCallback::Port { port: 4567 }));
        assert!(serde_json::from_value::<LoginStartRequest>(serde_json::json!({"callback": "other"})).is_err());
        assert!(serde_json::from_value::<LoginStartRequest>(serde_json::json!({"callback": {"port": 70000}})).is_err());
        let provider = |v: serde_json::Value| serde_json::from_value::<LoginStartRequest>(v).unwrap().provider;
        assert_eq!(provider(serde_json::json!({})), Provider::Anthropic);
        assert_eq!(provider(serde_json::json!({"provider": "codex"})), Provider::Codex);
        assert!(serde_json::from_value::<LoginStartRequest>(serde_json::json!({"provider": "openai"})).is_err());
    }

    #[test]
    fn a_key_cap_patch_tells_absent_from_null() {
        let cap = |v: serde_json::Value| serde_json::from_value::<PatchKeyRequest>(v).unwrap().paid_daily_cap_usd;
        assert_eq!(cap(serde_json::json!({})), None);
        assert_eq!(cap(serde_json::json!({"paid_daily_cap_usd": null})), Some(None));
        assert_eq!(cap(serde_json::json!({"paid_daily_cap_usd": 2.5})), Some(Some(2.5)));
    }

    #[test]
    fn enroll_shapes() {
        let req: EnrollRequest =
            serde_json::from_value(serde_json::json!({"name": "n", "verifier_hash": "h"})).unwrap();
        assert_eq!(req.name, "n");
        assert!(
            serde_json::from_value::<EnrollRequest>(serde_json::json!({"name": "n", "verifier_hash": "h", "x": 1}))
                .is_err()
        );
        let pending = EnrollPollResponse { status: EnrollStatus::Pending, presented: None, key: None };
        assert_eq!(serde_json::to_value(&pending).unwrap(), serde_json::json!({"status": "pending"}));
        let approved = EnrollPollResponse {
            status: EnrollStatus::Approved,
            presented: Some("0123456789.SECRET".into()),
            key: Some("laptop".into()),
        };
        assert!(!format!("{approved:?}").contains("SECRET"));
        let settings: SettingsDto = serde_json::from_value(serde_json::json!({
            "switch_threshold": 0.9, "distribute_sessions": "even", "public_url": "http://h", "session_ttl_secs": 60
        }))
        .unwrap();
        assert_eq!(settings.key_requests, crate::KeyRequestMode::Window, "an answer without the field reads as window");
    }

    #[test]
    fn key_request_modes_read_names_and_booleans() {
        use crate::KeyRequestMode;
        let patch = |v: serde_json::Value| {
            serde_json::from_value::<PatchSettingsRequest>(serde_json::json!({ "key_requests": v }))
                .map(|p| p.key_requests)
        };
        assert_eq!(patch(serde_json::json!("off")).unwrap(), Some(KeyRequestMode::Off));
        assert_eq!(patch(serde_json::json!("window")).unwrap(), Some(KeyRequestMode::Window));
        assert_eq!(patch(serde_json::json!("always")).unwrap(), Some(KeyRequestMode::Always));
        assert_eq!(patch(serde_json::json!(true)).unwrap(), Some(KeyRequestMode::Always));
        assert_eq!(patch(serde_json::json!(false)).unwrap(), Some(KeyRequestMode::Off));
        assert_eq!(patch(serde_json::Value::Null).unwrap(), None);
        for bad in [serde_json::json!("SNEAKY"), serde_json::json!("true"), serde_json::json!(1)] {
            let e = patch(bad).unwrap_err().to_string();
            assert!(!e.contains("SNEAKY"), "{e}");
        }
        for mode in KeyRequestMode::ALL {
            assert_eq!(serde_json::to_value(mode).unwrap(), serde_json::json!(mode.as_str()));
            assert_eq!(KeyRequestMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(KeyRequestMode::parse("true"), Some(KeyRequestMode::Always), "a stored boolean reads as a mode");
        assert_eq!(KeyRequestMode::parse("false"), Some(KeyRequestMode::Off));
        assert_eq!(KeyRequestMode::parse("on"), None);
    }

    #[test]
    fn api_keys_never_show_in_debug_output() {
        let req: CreateApiKeyAccountRequest = serde_json::from_value(serde_json::json!({
            "name": "or", "vendor": "openrouter", "api_key": "sk-or-v1-SECRETSECRET", "daily_cap_usd": 5
        }))
        .unwrap();
        assert_eq!(req.api_key.0, "sk-or-v1-SECRETSECRET");
        assert!(!format!("{req:?}").contains("SECRET"));
        let patch: PatchAccountRequest = serde_json::from_value(serde_json::json!({"api_key": "sk-SECRET"})).unwrap();
        assert!(patch.has_api_fields());
        assert!(!format!("{patch:?}").contains("SECRET"));
        assert!(!PatchAccountRequest { name: Some("n".into()), ..Default::default() }.has_api_fields());
    }
}
