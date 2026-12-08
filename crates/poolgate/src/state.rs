//! Server state shared by both listeners, startup checks, and account token handling.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use pg_core::pool::Pool;
use pg_core::{
    AccountKind, AccountRefusal, AccountStatus, Credentials, Distribution, KeyRequestMode, PoolSettings, Provider,
    ServerSettings,
};
use pg_store::{MasterKey, Store};
use pg_upstream::{CodexAuth, Endpoints, Forwarder, OAuth, TokenGrant};
use tokio::sync::watch;

use crate::enroll::KeyRequests;
use crate::guard::{AuthFailures, BodyBudget, InFlight, Listener};
use crate::login::SignIns;

/// Settings names in the store.
pub(crate) const SETTING_UPSTREAM: &str = "upstream_api_base";
pub(crate) const SETTING_THRESHOLD: &str = "switch_threshold";
pub(crate) const SETTING_DISTRIBUTION: &str = "distribute_sessions";
pub(crate) const SETTING_PUBLIC_URL: &str = "public_url";
pub(crate) const SETTING_SESSION_TTL: &str = "session_ttl_secs";
pub(crate) const SETTING_QUOTA_PROBE: &str = "quota_probe_secs";
pub(crate) const SETTING_LEDGER_RETENTION: &str = "ledger_retention_days";
/// `off`, `window` or `always`; the booleans `true` and `false` are also accepted and read
/// as `always` and `off`.
pub(crate) const SETTING_KEY_REQUESTS: &str = "key_requests";
/// A token expiring within this margin is refreshed before use.
const REFRESH_MARGIN_SECS: i64 = 5 * 60;
/// After a refresh failed for another reason than a refused grant, no refresh is tried
/// for this long (or the 429's `retry-after`) while the current token still works.
const REFRESH_HOLD_SECS: i64 = 60;
/// Longest hold a token endpoint's `retry-after` can impose.
const MAX_REFRESH_HOLD_SECS: i64 = 15 * 60;
/// `last_used_at` of a key is written at most this often.
const TOUCH_INTERVAL_SECS: i64 = 60;

pub(crate) fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Locks a std mutex; a poisoned one is still used, its data being plain values.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) type Shared = Arc<AppState>;

pub(crate) struct AppState {
    pub store: Store,
    pub pool: Mutex<Pool>,
    pub oauth: OAuth,
    /// Sign-in, refresh and usage reading of codex accounts.
    pub codex: CodexAuth,
    /// poolgate's own client (User-Agent `poolgate/<version>`) for the readings it makes on
    /// its own behalf that `OAuth` and `CodexAuth` do not cover (API-key spend readings).
    pub upstream_client: reqwest::Client,
    pub forwarder: Forwarder,
    pub endpoints: Endpoints,
    pub mock: bool,
    pub public_url: Mutex<String>,
    pub limits: crate::Limits,
    /// Sign-ins in progress and recently settled.
    pub sign_ins: SignIns,
    /// Laptops' requests for a device key, in memory only.
    pub key_requests: KeyRequests,
    /// Settings read by the background tasks; they watch it for changes.
    pub server_settings: watch::Sender<ServerSettings>,
    /// Wrong device keys, per source.
    pub device_auth: AuthFailures,
    /// Wrong admin tokens, per source.
    pub admin_auth: AuthFailures,
    /// Device request bodies held in memory.
    pub body_budget: BodyBudget,
    /// Device requests in flight, per key.
    pub in_flight: InFlight,
    /// Inference requests accepted within the last minute, per key with `requests_per_minute`.
    pub key_rates: crate::keylimits::RateWindows,
    /// Tokens of the UTC day, per key.
    pub key_tokens: crate::keylimits::DailyTokens,
    /// Ledger rows of the refusals on a key's own limits, per key and minute.
    pub refusal_rows: crate::keylimits::RefusalRows,
    /// Log lines of the requests of a key to paths poolgate does not serve, per key and minute.
    pub unserved_lines: crate::keylimits::RefusalRows,
    /// Paces the warning about codex answers whose usage could not be read.
    pub codex_usage_warn: crate::usage_watch::WarnGate,
    /// Device requests whose ledger rows are not written yet.
    pub unwritten: Arc<crate::ledger::Unwritten>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// account id -> instant before which a still-valid token is used without refreshing.
    refresh_held: Mutex<HashMap<String, i64>>,
    /// account id -> when its last refresh succeeded.
    refreshed_at: Mutex<HashMap<String, std::time::Instant>>,
    /// Refreshed credentials the store could not take: they hold the only live refresh token.
    unsaved: Mutex<HashMap<String, Credentials>>,
    touched: Mutex<HashMap<String, i64>>,
    /// account id -> when a spend reading after one of its paid requests last started.
    spend_read_at: Mutex<HashMap<String, std::time::Instant>>,
    writes: Arc<PendingWrites>,
}

/// Background store writes not finished yet, so a shutdown can wait for them.
#[derive(Default)]
struct PendingWrites {
    count: AtomicUsize,
    idle: tokio::sync::Notify,
}

impl PendingWrites {
    fn done(&self) {
        if self.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle.notify_waiters();
        }
    }
}

/// Why a refresh gave no new token.
enum RefreshFailure {
    InvalidGrant,
    Other,
}

/// Why no access token could be had for an account.
pub(crate) enum TokenError {
    /// The refresh token was refused: the account needs a new sign-in.
    InvalidGrant,
    /// Anything else; the account is left as it is.
    Other(String),
}

/// Opens the store of `data_dir`, or an in-memory one. Its master key is read from
/// `master_key_file` when given, else from `<data_dir>/master.key`; a folder without a
/// database gets a new key there (see `ops::master_key::locate` for what is refused).
pub(crate) fn open_store(data_dir: Option<&Path>, master_key_file: Option<&Path>) -> anyhow::Result<Store> {
    match data_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir).with_context(|| format!("creating data directory {}", dir.display()))?;
            let (key_path, key) = crate::ops::master_key::locate(dir, master_key_file)?;
            let key = match key {
                Some(key) => key,
                None if dir.join("poolgate.db").exists() => match master_key_file {
                    None => bail!(
                        "{} holds a database but no master.key: the stored credentials cannot be opened without the \
                         key that sealed them. Put that master.key back, or use an empty --data-dir",
                        dir.display()
                    ),
                    Some(given) => bail!(
                        "{} holds a database but its master key file {} ({}) does not exist: the stored credentials \
                         cannot be opened without the key that sealed them. Put that key file back, or use an empty \
                         --data-dir",
                        dir.display(),
                        given.display(),
                        crate::ops::master_key::OPTION
                    ),
                },
                None => {
                    if let Some(parent) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)
                            .with_context(|| format!("creating the folder of the master key {}", parent.display()))?;
                    }
                    MasterKey::load_or_create(&key_path)
                        .with_context(|| format!("creating the master key {}", key_path.display()))?
                }
            };
            let store = Store::open(&dir.join("poolgate.db"), key)
                .with_context(|| format!("opening the database in {}", dir.display()))?;
            store.check_master_key().map_err(|e| wrong_master_key(e, &key_path, dir))?;
            if let Some(backup) = store.migration_backup() {
                tracing::info!(
                    backup = %backup.display(),
                    "the database schema was upgraded; the database as it was before is kept in the backup file"
                );
            }
            Ok(store)
        }
        None => {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            Store::open_in_memory(MasterKey::from_bytes(bytes)).context("opening the in-memory database")
        }
    }
}

/// The error of a master key check: a key that did not seal the data is named, never shown.
pub(crate) fn wrong_master_key(e: pg_store::Error, key_path: &Path, dir: &Path) -> anyhow::Error {
    match e {
        pg_store::Error::WrongMasterKey => anyhow::anyhow!(
            "the master key {} does not match the database in {}: its stored data was sealed with another key. Use \
             the master key this database was created with (a backup keeps it next to its poolgate.db)",
            key_path.display(),
            dir.display()
        ),
        e => anyhow::Error::new(e).context("checking the master key"),
    }
}

/// Refuses a store created for another upstream; records the upstream on a new store.
/// `upstream` is `mock` for the built-in mock, the API base otherwise.
pub(crate) fn check_upstream(store: &Store, upstream: &str) -> anyhow::Result<()> {
    match store.get_setting(SETTING_UPSTREAM)? {
        Some(stored) if stored != upstream => bail!(
            "this data directory belongs to the upstream {stored}, not {upstream}: use another --data-dir \
             (mock data and real accounts are kept apart)"
        ),
        Some(_) => Ok(()),
        None => {
            store.set_setting(SETTING_UPSTREAM, upstream)?;
            Ok(())
        }
    }
}

/// Pool settings from the store, defaults for what is missing or unreadable.
pub(crate) fn load_pool_settings(store: &Store) -> anyhow::Result<PoolSettings> {
    let mut s = PoolSettings::default();
    if let Some(v) = store.get_setting(SETTING_THRESHOLD)? {
        match v.parse::<f64>() {
            Ok(t) if crate::validate::switch_threshold(t).is_ok() => s.switch_threshold = t,
            _ => tracing::warn!(value = %v, "ignoring stored switch_threshold"),
        }
    }
    if let Some(v) = store.get_setting(SETTING_DISTRIBUTION)? {
        match Distribution::parse(&v) {
            Some(d) => s.distribute_sessions = d,
            None => tracing::warn!(value = %v, "ignoring stored distribute_sessions"),
        }
    }
    if let Some(v) = store.get_setting(SETTING_SESSION_TTL)? {
        match v.parse::<i64>() {
            Ok(t) if crate::validate::session_ttl(t).is_ok() => s.session_ttl_secs = t,
            _ => tracing::warn!(value = %v, "ignoring stored session_ttl_secs"),
        }
    }
    Ok(s)
}

/// Server settings from the store, defaults for what is missing or unreadable.
pub(crate) fn load_server_settings(store: &Store) -> anyhow::Result<ServerSettings> {
    let mut s = ServerSettings::default();
    if let Some(v) = store.get_setting(SETTING_QUOTA_PROBE)? {
        match v.parse::<u32>() {
            Ok(n) if crate::validate::quota_probe_secs(n).is_ok() => s.quota_probe_secs = n,
            _ => tracing::warn!(value = %v, "ignoring stored quota_probe_secs"),
        }
    }
    if let Some(v) = store.get_setting(SETTING_LEDGER_RETENTION)? {
        match v.parse::<u32>() {
            Ok(n) if crate::validate::ledger_retention_days(n).is_ok() => s.ledger_retention_days = n,
            _ => tracing::warn!(value = %v, "ignoring stored ledger_retention_days"),
        }
    }
    if let Some(v) = store.get_setting(SETTING_KEY_REQUESTS)? {
        match KeyRequestMode::parse(&v) {
            Some(mode) => s.key_requests = mode,
            None => tracing::warn!(value = %v, "ignoring stored key_requests"),
        }
    }
    Ok(s)
}

/// Everything the state talks to upstreams with.
pub(crate) struct Upstreams {
    pub oauth: OAuth,
    pub codex: CodexAuth,
    /// poolgate's own client, User-Agent `poolgate/<version>`.
    pub client: reqwest::Client,
    pub forwarder: Forwarder,
}

impl AppState {
    /// `config` gives the endpoints, the mock flag and the limits.
    pub fn new(
        store: Store,
        pool: Pool,
        upstreams: Upstreams,
        config: &crate::ServerConfig,
        public_url: String,
        server_settings: ServerSettings,
    ) -> Self {
        let Upstreams { oauth, codex, client: upstream_client, forwarder } = upstreams;
        Self {
            store,
            pool: Mutex::new(pool),
            oauth,
            codex,
            upstream_client,
            forwarder,
            endpoints: config.endpoints.clone(),
            mock: config.mock,
            public_url: Mutex::new(public_url),
            limits: config.limits,
            sign_ins: SignIns::default(),
            key_requests: KeyRequests::default(),
            server_settings: watch::Sender::new(server_settings),
            device_auth: AuthFailures::new(Listener::Device, config.limits),
            admin_auth: AuthFailures::new(Listener::Admin, config.limits),
            body_budget: BodyBudget::new(&config.limits),
            in_flight: InFlight::default(),
            key_rates: crate::keylimits::RateWindows::default(),
            key_tokens: crate::keylimits::DailyTokens::new(now_ms()),
            refusal_rows: crate::keylimits::RefusalRows::default(),
            unserved_lines: crate::keylimits::RefusalRows::default(),
            codex_usage_warn: crate::usage_watch::WarnGate::default(),
            unwritten: Arc::default(),
            refresh_locks: Mutex::new(HashMap::new()),
            refresh_held: Mutex::new(HashMap::new()),
            refreshed_at: Mutex::new(HashMap::new()),
            unsaved: Mutex::new(HashMap::new()),
            touched: Mutex::new(HashMap::new()),
            spend_read_at: Mutex::new(HashMap::new()),
            writes: Arc::default(),
        }
    }

    /// Runs a store call on the blocking pool.
    pub async fn db<T, F>(&self, f: F) -> Result<T, StoreCallError>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> pg_store::Result<T> + Send + 'static,
    {
        let store = self.store.clone();
        match tokio::task::spawn_blocking(move || f(&store)).await {
            Ok(r) => r.map_err(StoreCallError::Store),
            Err(e) => Err(StoreCallError::Join(e.to_string())),
        }
    }

    /// Runs a store write in the background; a failure is logged.
    pub fn db_detached<F>(&self, what: &'static str, f: F)
    where
        F: FnOnce(&Store) -> pg_store::Result<()> + Send + 'static,
    {
        self.db_detached_then(what, f, |()| {});
    }

    /// Runs a store write in the background, then hands its result to `then` on the same
    /// thread, inside the runtime when there is one. A failure is logged and skips `then`.
    /// A shutdown waits for both.
    pub fn db_detached_then<T, F, C>(&self, what: &'static str, f: F, then: C)
    where
        F: FnOnce(&Store) -> pg_store::Result<T> + Send + 'static,
        C: FnOnce(T) + Send + 'static,
    {
        let store = self.store.clone();
        let writes = self.writes.clone();
        writes.count.fetch_add(1, Ordering::AcqRel);
        let job = move || {
            match f(&store) {
                Ok(v) => then(v),
                Err(e) => tracing::error!(error = %e, "store write failed: {what}"),
            }
            writes.done();
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(job);
            }
            Err(_) => job(),
        }
    }

    /// Returns once every background store write queued so far has finished.
    pub async fn drain_writes(&self) {
        loop {
            let idle = self.writes.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.writes.count.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }

    pub fn public_url(&self) -> String {
        lock(&self.public_url).clone()
    }

    pub fn server_settings(&self) -> ServerSettings {
        *self.server_settings.borrow()
    }

    // Keys.

    /// Records the key's use, at most once a minute per key.
    pub fn touch_key(&self, key_id: &str, now: i64) {
        {
            let mut t = lock(&self.touched);
            if t.get(key_id).is_some_and(|&at| now - at < TOUCH_INTERVAL_SECS) {
                return;
            }
            t.insert(key_id.to_owned(), now);
        }
        let id = key_id.to_owned();
        self.db_detached("touch key", move |s| s.touch_key(&id, now));
    }

    // Accounts.

    /// Whether a spend reading of the account may start now: none started within
    /// `limits.spend_reading_interval`. A `true` counts as the start of one.
    pub fn spend_reading_due(&self, account_id: &str) -> bool {
        let mut at = lock(&self.spend_read_at);
        let now = std::time::Instant::now();
        if at.get(account_id).is_some_and(|t| now.duration_since(*t) < self.limits.spend_reading_interval) {
            return false;
        }
        at.insert(account_id.to_owned(), now);
        true
    }

    /// Writes the pool's current quota of the account to the store, in the background.
    pub fn persist_quota(&self, account_id: &str) {
        let quota = lock(&self.pool).account(account_id).map(|a| a.quota.clone());
        if let Some(quota) = quota {
            let id = account_id.to_owned();
            self.db_detached("save quota", move |s| s.save_quota(&id, &quota));
        }
    }

    /// Records what the upstream said when it refused the account, in the pool and in the
    /// store.
    pub fn record_refusal(&self, account_id: &str, refusal: AccountRefusal) {
        lock(&self.pool).set_refusal(account_id, Some(refusal.clone()));
        let id = account_id.to_owned();
        self.db_detached("save refusal", move |s| s.set_refusal(&id, Some(&refusal)));
    }

    /// Clears the account's refusal, in the pool and in the store.
    pub fn clear_refusal(&self, account_id: &str) {
        lock(&self.pool).set_refusal(account_id, None);
        let id = account_id.to_owned();
        self.db_detached("clear refusal", move |s| s.set_refusal(&id, None));
    }

    /// Takes the account out of rotation until it signs in again.
    pub async fn mark_needs_login(&self, account_id: &str) {
        tracing::warn!(account_id, "account needs a new sign-in");
        lock(&self.pool).mark_needs_login(account_id);
        let id = account_id.to_owned();
        let r = self
            .db(move |s| {
                let mut a = s.get_account(&id)?;
                a.status = AccountStatus::NeedsLogin;
                s.update_account(&a)
            })
            .await;
        if let Err(e) = r {
            tracing::error!(account_id, error = %e, "could not store the needs-login state");
        }
    }

    /// The lock a token refresh of the account holds from its credential read to its store
    /// write; a sign-in holds it too, so neither overwrites the other's credentials.
    pub(crate) fn refresh_lock(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.refresh_locks).entry(account_id.to_owned()).or_default().clone()
    }

    /// Forgets what token handling remembers about the account's previous credentials,
    /// once new ones are stored (a sign-in) or the account is gone.
    pub fn credentials_replaced(&self, account_id: &str) {
        lock(&self.unsaved).remove(account_id);
        lock(&self.refresh_held).remove(account_id);
    }

    /// The account's credentials: refreshed ones the store could not take, else the stored ones.
    async fn credentials(&self, account_id: &str) -> Result<Credentials, TokenError> {
        if let Some(c) = lock(&self.unsaved).get(account_id).cloned() {
            return Ok(c);
        }
        let id = account_id.to_owned();
        self.db(move |s| s.load_credentials(&id)).await.map_err(|e| {
            tracing::error!(account_id, error = %e, "credentials could not be loaded");
            TokenError::Other("credentials unavailable".into())
        })
    }

    fn refreshed_within_floor(&self, account_id: &str) -> bool {
        let floor = self.limits.forced_refresh_floor;
        lock(&self.refreshed_at).get(account_id).is_some_and(|at| at.elapsed() < floor)
    }

    /// Whether `creds` can be used as they are. `rejected` is the access token the upstream
    /// just refused: only a token other than that one will do.
    fn usable_as_is(&self, account_id: &str, creds: &Credentials, rejected: Option<&str>, now: i64) -> bool {
        match rejected {
            Some(r) => creds.access_token != r,
            None => {
                creds.expires_at > now + REFRESH_MARGIN_SECS
                    || (creds.expires_at > now && lock(&self.refresh_held).get(account_id).is_some_and(|&t| t > now))
            }
        }
    }

    /// The credential of the account: for an API-key account its key, as stored, never
    /// refreshed; for an oauth account an access token, refreshed through the account's
    /// provider (Anthropic or ChatGPT) when it expires within five minutes, or when
    /// `rejected` names the token the upstream just refused. A refresh that fails for
    /// another reason than a refused grant leaves a still-valid token in use.
    ///
    /// The refresh and the store write run in a task of their own: a request that goes
    /// away meanwhile cannot lose the rotated refresh token.
    pub async fn access_token(
        self: &Arc<Self>,
        account_id: &str,
        rejected: Option<&str>,
    ) -> Result<String, TokenError> {
        // The kind and provider are read once, before the credentials: an account no longer
        // in the pool has no token endpoint to send a refresh token to.
        let Some((kind, provider)) = self.account_kind(account_id) else {
            return Err(TokenError::Other("the account is gone".into()));
        };
        if kind == AccountKind::ApiKey {
            // A key replaced with its base is written under this lock (admin PATCH).
            let _replacing = self.refresh_lock(account_id).lock_owned().await;
            return self.credentials(account_id).await.map(|c| c.access_token);
        }
        let creds = self.credentials(account_id).await?;
        if self.usable_as_is(account_id, &creds, rejected, now_secs()) {
            return Ok(creds.access_token);
        }
        if rejected.is_some() && self.refreshed_within_floor(account_id) {
            return Err(TokenError::Other("token refused right after a refresh".into()));
        }

        let guard = self.refresh_lock(account_id).lock_owned().await;
        if self.account_kind(account_id).is_none() {
            return Err(TokenError::Other("the account is gone".into()));
        }
        // Another request may have refreshed while this one waited for the lock.
        let creds = self.credentials(account_id).await?;
        if self.usable_as_is(account_id, &creds, rejected, now_secs()) {
            return Ok(creds.access_token);
        }

        let st = self.clone();
        let id = account_id.to_owned();
        let refresh_token = creds.refresh_token.clone();
        let task = tokio::spawn(async move {
            let outcome = st.refresh_and_store(&id, provider, &refresh_token).await;
            drop(guard);
            outcome
        });
        match task.await {
            Ok(Ok(new)) => Ok(new.access_token),
            Ok(Err(RefreshFailure::InvalidGrant)) => Err(TokenError::InvalidGrant),
            Ok(Err(RefreshFailure::Other)) if rejected.is_none() && creds.expires_at > now_secs() => {
                tracing::warn!(account_id, "keeping the current access token until it expires");
                Ok(creds.access_token)
            }
            Ok(Err(RefreshFailure::Other)) => Err(TokenError::Other("token refresh failed".into())),
            Err(e) => {
                tracing::error!(account_id, error = %e, "token refresh task failed");
                Err(TokenError::Other("token refresh failed".into()))
            }
        }
    }

    /// The kind and provider of the account, as the pool holds it.
    fn account_kind(&self, account_id: &str) -> Option<(AccountKind, Provider)> {
        lock(&self.pool).account(account_id).map(|a| (a.kind, a.provider))
    }

    /// Trades a refresh token with the token endpoint of `provider`.
    async fn refresh_grant(&self, provider: Provider, refresh_token: &str) -> pg_upstream::Result<TokenGrant> {
        match provider {
            Provider::Anthropic => self.oauth.refresh(refresh_token, now_secs()).await,
            Provider::Codex => self.codex.refresh(refresh_token, now_secs()).await.map(|g| g.grant),
        }
    }

    /// Trades the refresh token for new credentials and keeps them: in the store, or in
    /// memory when the store refuses them.
    async fn refresh_and_store(
        &self,
        account_id: &str,
        provider: Provider,
        refresh_token: &str,
    ) -> Result<Credentials, RefreshFailure> {
        let (new, stated_refresh_expiry) = match self.refresh_grant(provider, refresh_token).await {
            Ok(g) => (g.credentials, g.refresh_expires_at),
            Err(pg_upstream::Error::InvalidGrant(_)) => return Err(RefreshFailure::InvalidGrant),
            Err(e) => {
                let hold = match &e {
                    pg_upstream::Error::Status { status: 429, retry_after_secs: Some(s), .. } => {
                        (*s).clamp(1, MAX_REFRESH_HOLD_SECS)
                    }
                    _ => REFRESH_HOLD_SECS,
                };
                tracing::warn!(account_id, error = %e, hold_secs = hold, "token refresh failed");
                lock(&self.refresh_held).insert(account_id.to_owned(), now_secs().saturating_add(hold));
                return Err(RefreshFailure::Other);
            }
        };
        lock(&self.refresh_held).remove(account_id);
        lock(&self.refreshed_at).insert(account_id.to_owned(), std::time::Instant::now());
        // The old refresh token is dead now: the new one must not be lost.
        let id = account_id.to_owned();
        let to_store = new.clone();
        let now = now_secs();
        let stored = match self
            .db(move |s| s.save_refreshed_credentials(&id, &to_store, stated_refresh_expiry, now))
            .await
        {
            Ok(expiry) => {
                lock(&self.unsaved).remove(account_id);
                Some(expiry)
            }
            Err(e) => {
                tracing::error!(account_id, error = %e, "refreshed credentials could not be stored; kept in memory");
                lock(&self.unsaved).insert(account_id.to_owned(), new.clone());
                None
            }
        };
        {
            let mut pool = lock(&self.pool);
            if let Some(mut a) = pool.account(account_id).cloned() {
                a.token_expires_at = Some(new.expires_at);
                (a.refresh_expires_at, a.refresh_expiry_assumed) = stored.unwrap_or_else(|| {
                    pg_core::refreshed_expiry(
                        a.refresh_expires_at,
                        a.refresh_expiry_assumed,
                        stated_refresh_expiry,
                        now,
                    )
                });
                pool.upsert_account(a);
            }
        }
        tracing::info!(account_id, "access token refreshed");
        Ok(new)
    }
}

#[derive(Debug)]
pub(crate) enum StoreCallError {
    Store(pg_store::Error),
    Join(String),
}

impl std::fmt::Display for StoreCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => write!(f, "{e}"),
            Self::Join(e) => write!(f, "store task failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pg_core::{Account, DEFAULT_POOL};

    struct Fixture {
        mock: pg_mock::MockUpstream,
        st: Shared,
        id: String,
    }

    /// A state on an in-memory store holding the mock account `alpha`, signed in through
    /// the mock, its access token expiring in `expires_in` seconds.
    async fn fixture(expires_in: i64) -> Fixture {
        let mock = pg_mock::start("127.0.0.1:0".parse().unwrap()).await.unwrap();
        mock.control.add_account("alpha");
        let endpoints = Endpoints::mock(&mock.base_url);
        let client = pg_upstream::http_client("poolgate-test").unwrap();
        let oauth = OAuth::new(endpoints.clone(), client.clone());
        let pending = oauth.begin();
        let url = url::Url::parse(&pending.authorize_url).unwrap();
        let challenge = url.query_pairs().find(|(k, _)| k == "code_challenge").unwrap().1.into_owned();
        let code = mock.control.issue_code("alpha", &pending.state, &challenge);
        let mut creds = oauth.finish(&pending, &code, now_secs()).await.unwrap().credentials;
        creds.expires_at = now_secs() + expires_in;
        let account = Account {
            id: "acc-alpha".into(),
            name: "alpha".into(),
            email: None,
            account_uuid: mock.control.accounts()[0].account_uuid.clone(),
            org_uuid: None,
            org_name: None,
            tier: None,
            pools: vec![DEFAULT_POOL.to_owned()],
            priority: 0,
            enabled: true,
            status: AccountStatus::Ready,
            quota: Default::default(),
            token_expires_at: Some(creds.expires_at),
            created_at: 0,
            last_used_at: None,
            refresh_expires_at: None,
            refresh_expiry_assumed: false,
            refusal: None,
            last_probe: None,
            provider: pg_core::Provider::Anthropic,
            kind: pg_core::AccountKind::Oauth,
            api: None,
            spend: None,
        };
        let store = open_store(None, None).unwrap();
        store.insert_account(&account, &creds).unwrap();
        let pool = Pool::new(PoolSettings::default(), vec![account]);
        let codex = CodexAuth::new(endpoints.codex.clone(), client.clone());
        let forwarder = Forwarder::new(client.clone());
        let config = crate::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin_listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: None,
            endpoints,
            mock: true,
            public_url: None,
            trusted_proxies: Vec::new(),
            master_key_file: None,
            limits: crate::Limits::default(),
        };
        let st = Arc::new(AppState::new(
            store,
            pool,
            Upstreams { oauth, codex, client, forwarder },
            &config,
            String::new(),
            Default::default(),
        ));
        Fixture { mock, st, id: "acc-alpha".into() }
    }

    fn stored(f: &Fixture) -> Credentials {
        f.st.store.load_credentials(&f.id).unwrap()
    }

    #[tokio::test]
    async fn a_transient_refresh_failure_keeps_a_valid_token_and_holds_refreshes() {
        let f = fixture(60).await;
        let before = stored(&f);
        let calls = f.mock.control.token_calls();
        f.mock.control.fail_token_endpoint(5);

        let token = f.st.access_token(&f.id, None).await.ok().expect("the current token is still good");
        assert_eq!(token, before.access_token);
        assert_eq!(f.mock.control.token_calls(), calls + 1);
        // Held: the next request does not call the token endpoint again.
        assert_eq!(f.st.access_token(&f.id, None).await.ok(), Some(before.access_token.clone()));
        assert_eq!(f.mock.control.token_calls(), calls + 1);
        // A token the upstream refused is never handed out again: the forced refresh fails.
        assert!(matches!(f.st.access_token(&f.id, Some(&before.access_token)).await, Err(TokenError::Other(_))));
        assert_eq!(f.mock.control.token_calls(), calls + 2);

        // Once the endpoint is back, a forced refresh goes through and is stored.
        f.mock.control.fail_token_endpoint(0);
        let fresh = f.st.access_token(&f.id, Some(&before.access_token)).await.ok().expect("refreshed");
        assert_ne!(fresh, before.access_token);
        assert_eq!(stored(&f).access_token, fresh);
        assert_eq!(f.mock.control.current_refresh_token("alpha"), Some(stored(&f).refresh_token));
    }

    #[tokio::test]
    async fn an_account_gone_from_the_pool_is_never_refreshed() {
        let f = fixture(-10).await;
        let calls = f.mock.control.token_calls();
        lock(&f.st.pool).remove_account(&f.id);
        assert!(matches!(f.st.access_token(&f.id, None).await, Err(TokenError::Other(_))));
        assert_eq!(f.mock.control.token_calls(), calls);
    }

    #[tokio::test]
    async fn an_expired_token_is_not_kept_when_the_refresh_fails() {
        let f = fixture(-10).await;
        f.mock.control.fail_token_endpoint(1);
        assert!(matches!(f.st.access_token(&f.id, None).await, Err(TokenError::Other(_))));
    }

    #[tokio::test]
    async fn a_401_on_a_token_already_replaced_does_not_refresh_again() {
        let f = fixture(3600).await;
        let calls = f.mock.control.token_calls();
        let current = stored(&f).access_token;
        // Another request already refreshed past the token this one saw refused.
        assert_eq!(f.st.access_token(&f.id, Some("an-older-token")).await.ok(), Some(current.clone()));
        assert_eq!(f.mock.control.token_calls(), calls);
        // Refusing the current token does refresh, once.
        let fresh = f.st.access_token(&f.id, Some(&current)).await.ok().unwrap();
        assert_ne!(fresh, current);
        assert_eq!(f.st.access_token(&f.id, Some(&current)).await.ok(), Some(fresh));
        assert_eq!(f.mock.control.token_calls(), calls + 1);
    }

    #[tokio::test]
    async fn a_database_without_its_master_key_is_refused() {
        let folder = crate::test_dir::TestDir::new("state");
        let dir = folder.path().to_owned();
        drop(open_store(Some(&dir), None).unwrap());
        std::fs::remove_file(dir.join("master.key")).unwrap();
        let err = open_store(Some(&dir), None).err().expect("refused");
        assert!(err.to_string().contains("master.key"), "{err}");
        assert!(!dir.join("master.key").exists(), "no new key was written");
    }

    #[test]
    fn a_master_key_file_elsewhere_is_created_once_then_required() {
        let root = crate::test_dir::TestDir::new("state");
        let (dir, secrets) = (root.path().join("data"), root.path().join("secrets"));
        let given = secrets.join("poolgate.key");

        // First start on an empty folder: the key goes to the given path, whose folder is made
        // when missing, and nowhere else.
        let store = open_store(Some(&dir), Some(&given)).unwrap();
        store.set_setting("probe", "sealed").unwrap();
        drop(store);
        assert!(given.is_file() && !dir.join("master.key").exists());
        let store = open_store(Some(&dir), Some(&given)).unwrap();
        assert_eq!(store.get_setting("probe").unwrap().as_deref(), Some("sealed"));
        drop(store);

        // Without the option, the data folder has a database and no key of its own.
        let e = open_store(Some(&dir), None).err().expect("refused").to_string();
        assert!(e.contains("holds a database but no master.key"), "{e}");
        // The given file gone: refused as a missing key, and no new one written.
        let held = std::fs::read(&given).unwrap();
        std::fs::remove_file(&given).unwrap();
        let e = open_store(Some(&dir), Some(&given)).err().expect("refused").to_string();
        assert!(e.contains("holds a database but its master key file") && e.contains("--master-key-file"), "{e}");
        assert!(!given.exists(), "no new key was written");

        // The same key in both places opens; two different ones are refused.
        std::fs::write(&given, &held).unwrap();
        std::fs::write(dir.join("master.key"), &held).unwrap();
        drop(open_store(Some(&dir), Some(&given)).unwrap());
        std::fs::remove_file(dir.join("master.key")).unwrap();
        MasterKey::load_or_create(&dir.join("master.key")).unwrap();
        let e = open_store(Some(&dir), Some(&given)).err().expect("refused").to_string();
        assert!(e.contains("hold different master keys"), "{e}");

        // Another key alone, where the data folder holds none: refused before anything is used.
        std::fs::remove_file(dir.join("master.key")).unwrap();
        std::fs::remove_file(&given).unwrap();
        MasterKey::load_or_create(&given).unwrap();
        let e = open_store(Some(&dir), Some(&given)).err().expect("refused").to_string();
        assert!(e.contains("does not match the database") && e.contains(&given.display().to_string()), "{e}");
        let shown = std::fs::read_to_string(&given).unwrap();
        assert!(!e.contains(shown.trim()), "{e}");
    }

    #[test]
    fn the_key_request_setting_reads_the_three_modes_and_the_booleans() {
        let store = open_store(None, None).unwrap();
        assert_eq!(load_server_settings(&store).unwrap().key_requests, KeyRequestMode::Window, "the default");
        for (stored, mode) in [
            ("off", KeyRequestMode::Off),
            ("window", KeyRequestMode::Window),
            ("always", KeyRequestMode::Always),
            ("true", KeyRequestMode::Always),
            ("false", KeyRequestMode::Off),
        ] {
            store.set_setting(SETTING_KEY_REQUESTS, stored).unwrap();
            assert_eq!(load_server_settings(&store).unwrap().key_requests, mode, "{stored}");
        }
        store.set_setting(SETTING_KEY_REQUESTS, "sometimes").unwrap();
        assert_eq!(load_server_settings(&store).unwrap().key_requests, KeyRequestMode::Window, "unreadable: default");
    }
}
