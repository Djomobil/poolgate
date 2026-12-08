use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// The pool a new account joins and a new key routes to when nothing else is said.
pub const DEFAULT_POOL: &str = "default";

/// The wire family a client speaks, and so which client path an account can serve.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    /// The Anthropic Messages API.
    #[default]
    Anthropic,
    /// The OpenAI Responses API as the ChatGPT Codex backend serves it.
    Codex,
}

impl Provider {
    pub const ALL: [Self; 2] = [Self::Anthropic, Self::Codex];

    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Codex => "codex",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == value)
    }
}

/// Whether an account is a subscription seat or capacity paid per token.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    /// Signed in through OAuth: a subscription.
    #[default]
    Oauth,
    /// An API key of a backend billed per token.
    ApiKey,
}

impl AccountKind {
    pub const ALL: [Self; 2] = [Self::Oauth, Self::ApiKey];

    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Oauth => "oauth",
            Self::ApiKey => "api_key",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == value)
    }
}

/// Whether poolgate serves accounts of this provider and kind: anthropic/oauth,
/// codex/oauth and anthropic/api_key.
pub fn supported_kind(provider: Provider, kind: AccountKind) -> bool {
    !(provider == Provider::Codex && kind == AccountKind::ApiKey)
}

/// Base of the OpenRouter Anthropic-compatible API: Claude Code appends `/v1/messages`.
pub const OPENROUTER_API_BASE: &str = "https://openrouter.ai/api";

/// The preset an API-key account was created from. It sets defaults and decides which
/// spend and cost readings apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiVendor {
    Openrouter,
    Custom,
}

impl ApiVendor {
    /// The upstream base the preset fixes, `None` when the operator gives it.
    pub fn default_upstream_base(self) -> Option<&'static str> {
        match self {
            Self::Openrouter => Some(OPENROUTER_API_BASE),
            Self::Custom => None,
        }
    }

    pub fn default_auth_scheme(self) -> AuthScheme {
        match self {
            Self::Openrouter => AuthScheme::Bearer,
            Self::Custom => AuthScheme::XApiKey,
        }
    }

    /// Top-level request fields the preset removes before sending: OpenRouter does not get
    /// the laptop's `metadata.user_id`.
    pub fn default_strip_request_fields(self) -> Vec<String> {
        match self {
            Self::Openrouter => vec!["metadata".to_owned()],
            Self::Custom => Vec::new(),
        }
    }
}

/// How an API key is presented to its upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    /// `authorization: Bearer <key>`.
    Bearer,
    /// `x-api-key: <key>`.
    XApiKey,
}

/// Price of the request models a glob pattern matches, in integer micro-USD per million
/// tokens. Used only when the upstream reports no cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceRule {
    pub pattern: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

/// Configuration of an API-key account. The key itself lives in the sealed credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyConfig {
    pub vendor: ApiVendor,
    /// Absolute URL, no query, fragment, userinfo or trailing slash; https, or http to a
    /// loopback host.
    pub upstream_base: String,
    pub auth_scheme: AuthScheme,
    /// Glob patterns of the request models the account may serve; empty means any.
    #[serde(default)]
    pub models: Vec<String>,
    /// Glob patterns of request models routed here before any subscription.
    #[serde(default)]
    pub direct_models: Vec<String>,
    /// Exact request model to upstream model. A key of the map counts as matching `models`.
    #[serde(default)]
    pub model_map: BTreeMap<String, String>,
    /// Top-level JSON fields removed from the request body before it is sent.
    #[serde(default)]
    pub strip_request_fields: Vec<String>,
    /// The first rule whose pattern matches the request model prices it.
    #[serde(default)]
    pub prices: Vec<PriceRule>,
    /// Spend allowed per UTC day, micro-USD, > 0.
    pub daily_cap_micros: i64,
}

/// The provider's own spend counter of an API-key account (OpenRouter `/api/v1/key`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendReading {
    /// The UTC day the reading is for: `floor(unix seconds / 86400)`.
    pub day: i64,
    /// Spent that day, micro-USD.
    pub usage_daily_micros: i64,
    /// What the key's own credit limit still allows, micro-USD; `None` without a limit.
    pub limit_remaining_micros: Option<i64>,
    /// Unix seconds of the reading.
    pub at: i64,
}

/// Where the cost of a paid request came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    /// `usage.cost` of the response itself.
    Reported,
    /// OpenRouter's generation record, read after the request.
    Generation,
    /// The account's price rules applied to the tokens.
    Priced,
}

impl CostSource {
    pub const ALL: [Self; 3] = [Self::Reported, Self::Generation, Self::Priced];

    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reported => "reported",
            Self::Generation => "generation",
            Self::Priced => "priced",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == value)
    }
}

/// A `model_denied` entry stops counting this long after it was set.
pub const MODEL_DENIED_TTL_SECS: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    Ready,
    /// The refresh token was refused: the account needs a new sign-in before it serves again.
    NeedsLogin,
}

/// One quota bucket as the upstream reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    /// Fraction used, 0.0 to 1.0 (can exceed 1.0). `None` until a response reported it.
    pub utilization: Option<f64>,
    /// Unix seconds at which the bucket resets.
    pub resets_at: Option<i64>,
    /// The upstream's status word for the bucket, when sent.
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaState {
    pub five_hour: QuotaWindow,
    pub seven_day: QuotaWindow,
    /// Other buckets the upstream reports, keyed by the bucket name found in the header.
    #[serde(default)]
    pub extra: BTreeMap<String, QuotaWindow>,
    /// Set by a quota 429: the account is not selected before this instant, whatever the model.
    pub blocked_until: Option<i64>,
    /// Model-scoped blocks: a spent per-model weekly cap benches the account for that model
    /// only. Anthropic accounts key it by `quota::model_family`, Codex accounts by the exact
    /// request model.
    #[serde(default)]
    pub model_blocked_until: BTreeMap<String, i64>,
    pub updated_at: Option<i64>,
    /// Last `anthropic-ratelimit-unified-status` the upstream sent, e.g. `allowed` or `rejected`.
    #[serde(default)]
    pub unified_status: Option<String>,
    /// Unix seconds at which `unified_status` was seen.
    #[serde(default)]
    pub unified_status_at: Option<i64>,
    /// Whether the plan has a 5-hour window: `Some(false)` once a served response named the
    /// weekly bucket and no 5-hour header, `Some(true)` once a 5-hour header was seen, `None`
    /// until either happened.
    #[serde(default)]
    pub session_window: Option<bool>,
    /// Codex accounts: request model to the unix second a 400 said the account's plan does
    /// not serve it. An entry older than `MODEL_DENIED_TTL_SECS` no longer counts.
    #[serde(default)]
    pub model_denied: BTreeMap<String, i64>,
}

impl QuotaState {
    /// Whether `model` is denied on this account at `now`.
    pub fn model_is_denied(&self, model: &str, now: i64) -> bool {
        self.model_denied.get(model).is_some_and(|&at| now.saturating_sub(at) < MODEL_DENIED_TTL_SECS)
    }
}

/// What the upstream said when it last refused the account itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRefusal {
    /// `error.details.error_code` of the answer, or `http_<status>` when it carried none.
    pub code: String,
    /// The upstream's message on one plain line, at most 200 characters.
    pub message: String,
    /// Unix seconds.
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOutcome {
    /// The usage endpoint answered and its readings were applied.
    Ok,
    /// The upstream refused the call (`http_status` says how).
    Refused,
    /// Transport error, timeout, unreadable answer or no usable token.
    Failed,
}

/// The last quota probe of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRecord {
    /// Unix seconds.
    pub at: i64,
    pub outcome: ProbeOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    /// Short reason when the outcome is not `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The weekly quota bucket a model's requests count against: session affinity is kept per
/// bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeeklyBucket {
    /// The account-wide 7-day bucket.
    #[default]
    Shared,
    /// The fable family's model-scoped weekly bucket (`7d_oi`) on top of the 7-day one.
    Fable,
}

impl WeeklyBucket {
    pub fn for_model(model: Option<&str>) -> Self {
        match model.and_then(crate::quota::model_family) {
            Some("fable") => Self::Fable,
            _ => Self::Shared,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Fable => "fable",
        }
    }
}

/// A pooled upstream account. Credentials are stored apart from it and never serialized here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    /// Local id (uuid v4).
    pub id: String,
    pub name: String,
    pub email: Option<String>,
    /// The upstream identity: the Anthropic account uuid (written into `metadata.user_id`
    /// of forwarded requests), the ChatGPT account id of a codex account, or the local id
    /// of an API-key account.
    pub account_uuid: String,
    pub org_uuid: Option<String>,
    pub org_name: Option<String>,
    /// Plan as reported by the profile endpoint, e.g. `default_claude_max_20x`.
    pub tier: Option<String>,
    /// Pools (licences) this account serves. A key reaches the account only through one of them.
    pub pools: Vec<String>,
    /// Lower is preferred.
    pub priority: i32,
    pub enabled: bool,
    pub status: AccountStatus,
    pub quota: QuotaState,
    /// Unix seconds at which the stored access token expires.
    pub token_expires_at: Option<i64>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    /// Unix seconds after which the refresh token stops working and a new sign-in is needed.
    #[serde(default)]
    pub refresh_expires_at: Option<i64>,
    /// True when `refresh_expires_at` is an estimate (the token endpoint stated no lifetime).
    #[serde(default)]
    pub refresh_expiry_assumed: bool,
    /// Set when the upstream last refused the account; cleared by a served response or a sign-in.
    #[serde(default)]
    pub refusal: Option<AccountRefusal>,
    /// The last quota probe, when one ran.
    #[serde(default)]
    pub last_probe: Option<ProbeRecord>,
    #[serde(default)]
    pub provider: Provider,
    #[serde(default)]
    pub kind: AccountKind,
    /// Present exactly when `kind` is `api_key`. Not serialized with the account: the admin
    /// views carry it as `api` with the cap in USD.
    #[serde(skip)]
    pub api: Option<ApiKeyConfig>,
    /// The last provider-side spend reading. Not serialized with the account: the admin
    /// views carry the spend as `spend` in USD.
    #[serde(skip)]
    pub spend: Option<SpendReading>,
}

impl Account {
    pub fn is_api_key(&self) -> bool {
        self.kind == AccountKind::ApiKey
    }
}

/// A per-device key. The secret itself is shown once at creation; only its hash is stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceKey {
    /// Public id, the first half of the presented key.
    pub id: String,
    pub name: String,
    /// Who the device belongs to. Usage can be grouped by it.
    pub owner: Option<String>,
    /// Pools this key may use, in order of preference. A later pool is tried only when
    /// every account of the earlier ones is unusable. One entry means strict routing.
    pub route: Vec<String>,
    pub enabled: bool,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    /// Whether requests of this key may be served by API-key accounts, paid per token.
    #[serde(default)]
    pub allow_paid: bool,
    /// Most this key may spend on API-key accounts per UTC day, micro-USD, > 0. `None`
    /// leaves only the account caps.
    #[serde(default)]
    pub paid_daily_cap_micros: Option<i64>,
    /// The address ranges the key is accepted from, in CIDR notation as the server writes
    /// them (`192.168.1.0/24`, `2001:db8::/32`, a bare address as `/32` or `/128`); at most
    /// `MAX_ALLOWED_SOURCES`. Empty: from anywhere.
    #[serde(default)]
    pub allowed_sources: Vec<String>,
    /// Most requests of this key whose answer is not over yet, 1 to `MAX_KEY_IN_FLIGHT`.
    /// `None`: the server's bound for every key.
    #[serde(default)]
    pub max_in_flight: Option<u32>,
    /// Most inference requests of this key accepted within any 60 seconds, 1 to
    /// `MAX_REQUESTS_PER_MINUTE`. `None`: no such bound.
    #[serde(default)]
    pub requests_per_minute: Option<u32>,
    /// Most tokens of this key per UTC day, 1 to `MAX_TOKENS_PER_DAY`, counted as the usage
    /// screens count them: input, output, cache creation and cache read tokens of every
    /// request. `None`: no such bound.
    #[serde(default)]
    pub tokens_per_day: Option<u64>,
}

/// Most address ranges in `DeviceKey::allowed_sources`.
pub const MAX_ALLOWED_SOURCES: usize = 16;
/// Largest `DeviceKey::max_in_flight`.
pub const MAX_KEY_IN_FLIGHT: u32 = 1024;
/// Largest `DeviceKey::requests_per_minute`.
pub const MAX_REQUESTS_PER_MINUTE: u32 = 100_000;
/// Largest `DeviceKey::tokens_per_day`.
pub const MAX_TOKENS_PER_DAY: u64 = 1_000_000_000_000;

/// Credentials of one account: OAuth tokens, or for an API-key account the key as
/// `access_token`, an empty `refresh_token` and `expires_at` = `i64::MAX`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds.
    pub expires_at: i64,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_creation_input_tokens + self.cache_read_input_tokens
    }

    pub fn cache_state(&self) -> CacheState {
        cache_state(self.cache_read_input_tokens, self.cache_creation_input_tokens, self.input_tokens)
    }
}

/// How much of a request's prompt came from the prompt cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheState {
    /// No cache read and no cache write.
    None,
    /// At least 90 % of the prompt was read from the cache.
    Hit,
    /// At least 50 %.
    Partial,
    /// Less than 50 %.
    Miss,
}

/// Share of cache reads at and above which a request is a hit.
pub const CACHE_HIT_SHARE: f64 = 0.9;
/// Share of cache reads at and above which a request is a partial hit.
pub const CACHE_PARTIAL_SHARE: f64 = 0.5;

/// `read / (read + creation + input)`, `None` when the denominator is 0.
pub fn cache_hit_rate(read: u64, creation: u64, input: u64) -> Option<f64> {
    let denominator = read as f64 + creation as f64 + input as f64;
    (denominator > 0.0).then(|| read as f64 / denominator)
}

pub fn cache_state(read: u64, creation: u64, input: u64) -> CacheState {
    if read == 0 && creation == 0 {
        return CacheState::None;
    }
    match cache_hit_rate(read, creation, input) {
        Some(r) if r >= CACHE_HIT_SHARE => CacheState::Hit,
        Some(r) if r >= CACHE_PARTIAL_SHARE => CacheState::Partial,
        _ => CacheState::Miss,
    }
}

/// One row of the usage ledger. Holds no prompt or completion content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestRecord {
    /// Row id, 0 before insertion.
    pub id: i64,
    pub ts_ms: i64,
    pub key_id: String,
    /// Copied from the key so history survives its deletion.
    pub key_name: String,
    pub owner: Option<String>,
    pub account_id: Option<String>,
    pub account_name: Option<String>,
    pub pool: Option<String>,
    pub model: Option<String>,
    pub session_id: Option<String>,
    /// Upstream path without the device prefix or query, e.g. `/v1/messages`.
    pub path: String,
    pub status: u16,
    pub duration_ms: i64,
    /// How many accounts were tried.
    pub attempts: u32,
    pub usage: Usage,
    /// Short reason when poolgate itself produced the failure.
    pub error: Option<String>,
    /// The request was served by another account than the previous request of the same
    /// session and weekly bucket.
    #[serde(default)]
    pub switched: bool,
    /// The wire family of the request, from its path.
    #[serde(default)]
    pub provider: Provider,
    /// Served (or attempted last) on an API-key account.
    #[serde(default)]
    pub paid: bool,
    /// Cost of a paid request, micro-USD; `None` while unknown.
    #[serde(default)]
    pub cost_micros: Option<i64>,
    #[serde(default)]
    pub cost_source: Option<CostSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Distribution {
    /// Every new session lands on the pool's current account until it reaches the threshold.
    Off,
    /// New sessions go to the account with the fewest active sessions.
    Even,
    /// New sessions take the accounts with room in turn.
    RoundRobin,
    /// New sessions go where weekly quota would be lost soonest, weighted by plan size.
    Adaptive,
}

impl Distribution {
    pub const ALL: [Self; 4] = [Self::Off, Self::Even, Self::RoundRobin, Self::Adaptive];

    /// The wire and settings name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Even => "even",
            Self::RoundRobin => "round_robin",
            Self::Adaptive => "adaptive",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolSettings {
    /// Utilization (0.0 to 1.0) at which an account stops taking traffic while another has room.
    pub switch_threshold: f64,
    pub distribute_sessions: Distribution,
    /// A session with no request for this long loses its account affinity.
    pub session_ttl_secs: i64,
}

impl Default for PoolSettings {
    fn default() -> Self {
        Self { switch_threshold: 0.95, distribute_sessions: Distribution::Even, session_ttl_secs: 3600 }
    }
}

/// Lifetime given to a refresh token whose sign-in answer stated none: the expiry is then
/// marked as assumed.
pub const ASSUMED_REFRESH_LIFETIME_SECS: i64 = 30 * 86_400;

/// The refresh-token expiry an account holds after a refresh, from the one it held (`held`,
/// an estimate when `held_assumed`) and the one the token endpoint stated, if any. A
/// rotation never pushes the date later: a held date still ahead is kept when it comes
/// before the stated one. A held date already past was disproved by the refresh that just
/// succeeded and gives way to the stated one. Nothing stated leaves the held date as it is.
pub fn refreshed_expiry(held: Option<i64>, held_assumed: bool, stated: Option<i64>, now: i64) -> (Option<i64>, bool) {
    match (held, stated) {
        (_, None) => (held, held_assumed),
        (Some(h), Some(s)) if h > now && h <= s => (Some(h), held_assumed),
        (_, Some(s)) => (Some(s), false),
    }
}

/// Quota probe interval: 0 turns the probe off, any other value lies in this range.
pub const QUOTA_PROBE_MIN_SECS: u32 = 60;
pub const QUOTA_PROBE_MAX_SECS: u32 = 86_400;
/// Ledger rows older than this many days are pruned; 0 keeps everything.
pub const DEFAULT_LEDGER_RETENTION_DAYS: u32 = 90;
pub const MAX_LEDGER_RETENTION_DAYS: u32 = 3650;

/// When a laptop may ask for a device key through `POST /enroll`.
///
/// Written as `"off"`, `"window"` or `"always"`. A boolean is also accepted: `true` is
/// `Always`, `false` is `Off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyRequestMode {
    /// Every request is refused.
    Off,
    /// Requests are accepted only while the owner holds a window open.
    #[default]
    Window,
    /// Requests are accepted at any time.
    Always,
}

impl KeyRequestMode {
    pub const ALL: [KeyRequestMode; 3] = [Self::Off, Self::Window, Self::Always];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Window => "window",
            Self::Always => "always",
        }
    }

    /// The mode a stored or sent text names: one of the three names, or `true` / `false`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" | "false" => Some(Self::Off),
            "window" => Some(Self::Window),
            "always" | "true" => Some(Self::Always),
            _ => None,
        }
    }

    /// The mode of a JSON value: one of the three names, or a boolean.
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::Bool(true) => Some(Self::Always),
            serde_json::Value::Bool(false) => Some(Self::Off),
            serde_json::Value::String(s) if s != "true" && s != "false" => Self::parse(s),
            _ => None,
        }
    }
}

impl Serialize for KeyRequestMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for KeyRequestMode {
    /// The error never quotes the value it was given.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_json(&value)
            .ok_or_else(|| serde::de::Error::custom("key_requests must be \"off\", \"window\" or \"always\""))
    }
}

/// Server-wide settings that are not about selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSettings {
    /// Seconds between two quota probes of every account; 0 = off.
    pub quota_probe_secs: u32,
    /// Days of ledger kept; 0 = everything.
    pub ledger_retention_days: u32,
    /// When a laptop may ask for a device key through `POST /enroll`.
    pub key_requests: KeyRequestMode,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            quota_probe_secs: 0,
            ledger_retention_days: DEFAULT_LEDGER_RETENTION_DAYS,
            key_requests: KeyRequestMode::Window,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_states() {
        assert_eq!(cache_state(0, 0, 100), CacheState::None);
        assert_eq!(cache_state(90, 0, 10), CacheState::Hit);
        assert_eq!(cache_state(89, 1, 10), CacheState::Partial);
        assert_eq!(cache_state(50, 25, 25), CacheState::Partial);
        assert_eq!(cache_state(0, 7812, 2), CacheState::Miss);
        assert_eq!(cache_hit_rate(0, 0, 0), None);
        assert_eq!(cache_hit_rate(1, 1, 2), Some(0.25));
    }

    #[test]
    fn a_refresh_never_moves_the_refresh_expiry_later() {
        let now = 1_000;
        // Nothing stated: the held date stays, estimate or not.
        assert_eq!(refreshed_expiry(Some(5_000), true, None, now), (Some(5_000), true));
        assert_eq!(refreshed_expiry(None, false, None, now), (None, false));
        // A later stated date does not push a held one that is still ahead.
        assert_eq!(refreshed_expiry(Some(5_000), true, Some(9_000), now), (Some(5_000), true));
        assert_eq!(refreshed_expiry(Some(5_000), false, Some(9_000), now), (Some(5_000), false));
        // An earlier stated date wins and is no estimate.
        assert_eq!(refreshed_expiry(Some(5_000), true, Some(3_000), now), (Some(3_000), false));
        // A held date already past, or none, gives way to the stated one.
        assert_eq!(refreshed_expiry(Some(900), true, Some(9_000), now), (Some(9_000), false));
        assert_eq!(refreshed_expiry(None, false, Some(9_000), now), (Some(9_000), false));
    }

    #[test]
    fn distribution_names() {
        for d in Distribution::ALL {
            assert_eq!(Distribution::parse(d.as_str()), Some(d));
            assert_eq!(serde_json::to_value(d).unwrap(), serde_json::Value::String(d.as_str().into()));
        }
        assert_eq!(Distribution::parse("load"), None);
    }

    #[test]
    fn weekly_buckets() {
        assert_eq!(WeeklyBucket::for_model(Some("claude-fable-1")), WeeklyBucket::Fable);
        assert_eq!(WeeklyBucket::for_model(Some("claude-opus-5-5")), WeeklyBucket::Shared);
        assert_eq!(WeeklyBucket::for_model(None), WeeklyBucket::Shared);
    }

    #[test]
    fn account_json_without_optional_fields_reads() {
        let minimal = serde_json::json!({
            "id": "a", "name": "n", "email": null, "account_uuid": "u", "org_uuid": null, "org_name": null,
            "tier": null, "pools": ["default"], "priority": 0, "enabled": true, "status": "ready",
            "quota": {"five_hour": {"utilization": null, "resets_at": null, "status": null},
                      "seven_day": {"utilization": null, "resets_at": null, "status": null},
                      "blocked_until": null, "updated_at": null},
            "token_expires_at": null, "created_at": 1, "last_used_at": null
        });
        let a: Account = serde_json::from_value(minimal).unwrap();
        assert_eq!(
            (a.refresh_expires_at, a.refresh_expiry_assumed, a.refusal, a.last_probe),
            (None, false, None, None)
        );
        assert_eq!(a.quota.session_window, None);
        assert_eq!((a.provider, a.kind, a.api, a.spend), (Provider::Anthropic, AccountKind::Oauth, None, None));
        assert!(a.quota.model_denied.is_empty());
    }

    #[test]
    fn key_and_record_json_without_optional_fields_read() {
        let key: DeviceKey = serde_json::from_value(serde_json::json!({
            "id": "k", "name": "n", "owner": null, "route": ["default"], "enabled": true, "created_at": 1, "last_used_at": null
        }))
        .unwrap();
        assert_eq!((key.allow_paid, key.paid_daily_cap_micros), (false, None));
        assert!(key.allowed_sources.is_empty());
        assert_eq!((key.max_in_flight, key.requests_per_minute, key.tokens_per_day), (None, None, None));
        let r: RequestRecord = serde_json::from_value(serde_json::json!({
            "id": 1, "ts_ms": 2, "key_id": "k", "key_name": "n", "owner": null, "account_id": null, "account_name": null,
            "pool": null, "model": null, "session_id": null, "path": "/v1/messages", "status": 200, "duration_ms": 3,
            "attempts": 1, "usage": {"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
            "error": null
        }))
        .unwrap();
        assert_eq!((r.provider, r.paid, r.cost_micros, r.cost_source), (Provider::Anthropic, false, None, None));
    }

    #[test]
    fn wire_names() {
        for p in Provider::ALL {
            assert_eq!(Provider::parse(p.as_str()), Some(p));
            assert_eq!(serde_json::to_value(p).unwrap(), serde_json::Value::String(p.as_str().into()));
        }
        for k in AccountKind::ALL {
            assert_eq!(AccountKind::parse(k.as_str()), Some(k));
            assert_eq!(serde_json::to_value(k).unwrap(), serde_json::Value::String(k.as_str().into()));
        }
        for c in CostSource::ALL {
            assert_eq!(CostSource::parse(c.as_str()), Some(c));
            assert_eq!(serde_json::to_value(c).unwrap(), serde_json::Value::String(c.as_str().into()));
        }
        assert_eq!(serde_json::to_value(AuthScheme::XApiKey).unwrap(), "x_api_key");
        assert_eq!(serde_json::to_value(ApiVendor::Openrouter).unwrap(), "openrouter");
        assert!(supported_kind(Provider::Anthropic, AccountKind::ApiKey));
        assert!(supported_kind(Provider::Codex, AccountKind::Oauth));
        assert!(!supported_kind(Provider::Codex, AccountKind::ApiKey));
    }

    #[test]
    fn denied_models_expire_after_a_day() {
        let mut q = QuotaState::default();
        q.model_denied.insert("gpt-x".into(), 1_000);
        assert!(q.model_is_denied("gpt-x", 1_000));
        assert!(q.model_is_denied("gpt-x", 1_000 + MODEL_DENIED_TTL_SECS - 1));
        assert!(!q.model_is_denied("gpt-x", 1_000 + MODEL_DENIED_TTL_SECS));
        assert!(!q.model_is_denied("other", 1_000));
    }
}
