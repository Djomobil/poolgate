//! The poolgate server: the device-facing data plane, the admin API and the web UI.
//!
//! Tests start it in-process through `start`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use pg_core::pool::Pool;
use pg_upstream::{CodexAuth, Endpoints, Forwarder, OAuth};
use tokio::sync::watch;

mod admin;
pub mod cli_login;
pub mod client;
mod conn;
mod data;
mod enroll;
mod guard;
mod housekeeping;
mod keylimits;
mod ledger;
mod login;
pub mod net;
pub mod ops;
mod plain_http;
mod probe;
mod spend;
mod state;
#[cfg(test)]
mod test_dir;
mod ui;
pub mod update;
mod usage_watch;
mod validate;

/// Store setting holding the hash of the admin token.
pub const SETTING_ADMIN_TOKEN_HASH: &str = "admin_token_hash";

/// Everything `start` needs.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Where devices connect. Port 0 picks a free one.
    pub listen: SocketAddr,
    /// Where the admin API and the web UI are served. Never the same listener as `listen`.
    pub admin_listen: SocketAddr,
    /// Holds the database, and the master key file unless `master_key_file` names another.
    /// `None` keeps everything in memory.
    pub data_dir: Option<PathBuf>,
    /// The master key file, when it is not `<data_dir>/master.key`: on another volume, or a
    /// container secret. Created there on a first start with an empty data folder.
    pub master_key_file: Option<PathBuf>,
    pub endpoints: Endpoints,
    /// True when `endpoints` point at pg-mock.
    pub mock: bool,
    /// Base of the URL handed to devices when the setting is not stored yet.
    pub public_url: Option<String>,
    /// Reverse proxies whose `X-Forwarded-For` names the client of a request. A connection
    /// from anywhere else is its own client.
    pub trusted_proxies: Vec<net::IpRange>,
    pub limits: Limits,
}

/// Time and size bounds of the server.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// A connection is closed when a request head is not complete this long after the
    /// connection opened, or after the first byte of a later request.
    pub header_read: Duration,
    /// A kept-alive connection with no request this long after its last answer is closed.
    pub idle_connection: Duration,
    /// A request body with no byte for this long is refused with a 408.
    pub body_gap: Duration,
    /// A request body not complete after this is refused with a 408.
    pub body_total: Duration,
    /// Longest wait for one OAuth call (token exchange, refresh, profile).
    pub oauth: Duration,
    /// After a refresh, a 401 on the new token does not refresh again for this long: the
    /// request fails over instead, so a client the upstream keeps refusing cannot rotate
    /// the refresh token on every request.
    pub forced_refresh_floor: Duration,
    /// Connections open on the device listener; one more is closed at once.
    pub max_connections: usize,
    /// Connections open on the admin listener, counted apart so that clients of the device
    /// listener can never take the owner's way in.
    pub admin_max_connections: usize,
    /// Connections one source (the socket peer's IPv4 address or IPv6 /64) holds on the
    /// device listener; one more is closed at once. A trusted proxy is held to the total only.
    pub device_connections_per_source: usize,
    /// The same on the admin listener.
    pub admin_connections_per_source: usize,
    /// Failed authentications (wrong device keys, and right ones from outside their allowed
    /// sources, on the device listener; wrong admin tokens on the admin one) of one source
    /// within `auth_failure_window` that lock it out. 0: no source is ever locked out.
    pub auth_failures: usize,
    pub auth_failure_window: Duration,
    /// How long a locked-out source is answered 429 on that listener, before any hashing.
    pub auth_lockout: Duration,
    /// Shortest interval between two log lines about the failures of one source.
    pub auth_failure_log_interval: Duration,
    /// Most log lines about failed authentications one listener writes per
    /// `auth_failure_log_interval`, over all sources; the lines held back are counted.
    pub auth_failure_log_lines: usize,
    /// Sources whose failures each listener remembers; the oldest one is dropped first.
    pub auth_failure_sources: usize,
    /// Largest request body a device request may have; it is held in memory so that it can
    /// be sent again to another account.
    pub body_max_bytes: usize,
    /// Request body bytes held in memory at one time over all requests.
    pub body_budget_bytes: usize,
    /// Longest wait for room in that budget; a request still without room gets a 503.
    pub body_budget_wait: Duration,
    /// Requests of one device key whose answer is not over yet, for a key without a
    /// `max_in_flight` of its own; one more gets a 429.
    pub key_in_flight: usize,
    /// Ledger rows booked per device key and minute for the requests refused on the key's own
    /// limits (allowed sources, requests in flight, requests per minute, tokens per day). The
    /// others get the same answer and no row.
    pub refusal_rows_per_minute: usize,
    /// How long a stop lets requests in flight finish before cutting them.
    pub shutdown_grace: Duration,
    /// When, after a paid OpenRouter request ended without a reported cost, its generation
    /// record is read: one try at each of these delays from the end of the request.
    pub generation_retry_delays: [Duration; 3],
    /// Shortest interval between two spend readings of one API-key account taken after
    /// its paid requests.
    pub spend_reading_interval: Duration,
    /// When the quota reading taken at a sign-in fails (anything but an answer or a
    /// refusal), it is taken again after the upstream's `retry-after`, kept within 5 s to
    /// 2 min, or after this when the upstream gave none.
    pub sign_in_reading_retry: Duration,
    /// A key request (`POST /enroll`) is forgotten this long after its creation, whatever
    /// its state; whole seconds.
    pub key_request_lifetime: Duration,
    /// An approved key request stays collectable at least this long after the approval.
    pub key_request_collect: Duration,
    /// The body of a key request (`POST /enroll`, 4 KiB at most) must arrive within this,
    /// all of it: a laptop sends it at once.
    pub key_request_body: Duration,
    /// Most key requests waiting, approved and not collected, or with their body still being
    /// read, from one source: an IPv4 address or an IPv6 /64. Behind a reverse proxy that is not trusted
    /// (`ServerConfig::trusted_proxies`), every laptop shares the proxy's.
    pub key_requests_per_source: usize,
    /// Ledger rows the export reads from the store at a time; the store is free for the
    /// requests being booked between two reads.
    pub export_chunk_rows: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_read: Duration::from_secs(10),
            idle_connection: Duration::from_secs(120),
            body_gap: Duration::from_secs(60),
            body_total: Duration::from_secs(10 * 60),
            oauth: pg_upstream::OAUTH_TIMEOUT,
            forced_refresh_floor: Duration::from_secs(10),
            max_connections: 1024,
            admin_max_connections: 128,
            // One laptop running several multi-agent sessions holds dozens of streamed answers
            // at once, all from one address and one key. A connection closed at once is a hard
            // error for the client, while a 429 is retried: this bound stays well above what one
            // machine opens, and `key_in_flight` below is what holds a key back.
            device_connections_per_source: 256,
            admin_connections_per_source: 16,
            auth_failures: 10,
            auth_failure_window: Duration::from_secs(60),
            auth_lockout: Duration::from_secs(60),
            auth_failure_log_interval: Duration::from_secs(10),
            auth_failure_log_lines: 20,
            auth_failure_sources: 10_000,
            body_max_bytes: 64 << 20,
            body_budget_bytes: 256 << 20,
            body_budget_wait: Duration::from_secs(10),
            // The same laptop's streams all count against its one key: room for several
            // multi-agent sessions at once.
            key_in_flight: 64,
            refusal_rows_per_minute: 60,
            shutdown_grace: Duration::from_secs(30),
            generation_retry_delays: [Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20)],
            spend_reading_interval: Duration::from_secs(30),
            sign_in_reading_retry: Duration::from_secs(30),
            key_request_lifetime: Duration::from_secs(600),
            key_request_collect: Duration::from_secs(60),
            key_request_body: Duration::from_secs(10),
            key_requests_per_source: 3,
            export_chunk_rows: 1000,
        }
    }
}

/// A running server. Dropping it stops both listeners in the background; `shutdown`
/// stops them and waits.
pub struct Running {
    pub addr: SocketAddr,
    pub admin_addr: SocketAddr,
    /// Base of the URL devices use, followed by `/d/<key>`.
    pub public_url: String,
    /// Set only when this start created the admin token: it is not recoverable afterwards.
    pub new_admin_token: Option<String>,
    stop: watch::Sender<bool>,
    servers: Vec<tokio::task::JoinHandle<()>>,
    state: state::Shared,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running")
            .field("addr", &self.addr)
            .field("admin_addr", &self.admin_addr)
            .finish_non_exhaustive()
    }
}

/// Longest wait for the ledger writes still queued once the listeners have stopped.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

impl Running {
    /// Stops accepting connections, lets requests in flight finish (cutting those still
    /// running after the grace period, which books them), and waits for the store writes.
    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        self.state.sign_ins.close_all();
        for server in std::mem::take(&mut self.servers) {
            if let Err(e) = server.await {
                tracing::error!(error = %e, "listener task failed");
            }
        }
        // Key requests do not outlive the server: the keys approved but never collected
        // have a secret nobody holds.
        enroll::forget_all(&self.state);
        if tokio::time::timeout(DRAIN_TIMEOUT, self.state.drain_writes()).await.is_err() {
            tracing::warn!("store writes still pending at shutdown");
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.state.sign_ins.close_all();
    }
}

pub async fn start(config: ServerConfig) -> anyhow::Result<Running> {
    let data_dir = config.data_dir.clone();
    let master_key_file = config.master_key_file.clone();
    // A mock store is tied to "the mock" rather than to the mock's address, which changes
    // with its port.
    let upstream_marker = if config.mock { "mock".to_owned() } else { config.endpoints.api_base.clone() };
    let spend_day = pg_core::spend::utc_day(state::now_secs());
    let (store, settings, server_settings, accounts, seeds, stored_url, new_admin_token, spent_today) =
        tokio::task::spawn_blocking(move || {
            let store = state::open_store(data_dir.as_deref(), master_key_file.as_deref())?;
            state::check_upstream(&store, &upstream_marker)?;
            let settings = state::load_pool_settings(&store)?;
            let server_settings = state::load_server_settings(&store)?;
            let accounts = store.list_accounts().context("loading accounts")?;
            let seed_since_ms = state::now_secs().saturating_sub(settings.session_ttl_secs).saturating_mul(1000);
            let seeds = store
                .session_seeds(seed_since_ms, u32::try_from(pg_core::pool::MAX_SESSIONS).unwrap_or(u32::MAX))
                .context("reading recent sessions from the ledger")?;
            let spent_today = store.spent_today(spend_day).context("reading today's paid spend from the ledger")?;
            let stored_url = store.get_setting(state::SETTING_PUBLIC_URL)?;
            let new_admin_token = if store.get_setting(SETTING_ADMIN_TOKEN_HASH)?.is_none() {
                let (token, hash) = pg_core::keys::new_admin_token();
                store.set_setting(SETTING_ADMIN_TOKEN_HASH, &hash)?;
                Some(token)
            } else {
                None
            };
            anyhow::Ok((store, settings, server_settings, accounts, seeds, stored_url, new_admin_token, spent_today))
        })
        .await
        .context("startup task failed")??;

    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("binding the device listener on {}", config.listen))?;
    let admin_listener = tokio::net::TcpListener::bind(config.admin_listen)
        .await
        .with_context(|| format!("binding the admin listener on {}", config.admin_listen))?;
    let addr = listener.local_addr()?;
    let admin_addr = admin_listener.local_addr()?;
    if addr == admin_addr {
        bail!("the device and admin listeners must differ");
    }

    let public_url = stored_url.or(config.public_url.clone()).unwrap_or_else(|| format!("http://{addr}"));
    let client = pg_upstream::http_client(concat!("poolgate/", env!("CARGO_PKG_VERSION")))
        .context("building the upstream HTTP client")?;
    let forward_client = pg_upstream::forward_client().context("building the forwarding HTTP client")?;
    let oauth = OAuth::new(config.endpoints.clone(), client.clone()).with_timeout(config.limits.oauth);
    let codex = CodexAuth::new(config.endpoints.codex.clone(), client.clone()).with_timeout(config.limits.oauth);
    let forwarder = Forwarder::new(forward_client);
    let account_count = accounts.len();
    let mut pool = Pool::new(settings, accounts);
    let (spent_accounts, spent_keys) = spent_today;
    pool.load_spend(spend_day, spent_accounts, spent_keys);
    // Sessions keep their accounts across a restart, and a move after it is seen as one.
    pool.seed_sessions(&seeds, state::now_secs());
    let shared = Arc::new(state::AppState::new(
        store,
        pool,
        state::Upstreams { oauth, codex, client, forwarder },
        &config,
        public_url.clone(),
        server_settings,
    ));

    let (stop, stop_rx) = watch::channel(false);
    let limits = config.limits;
    let connections = guard::Connections::new(limits);
    let trusted: Arc<[net::IpRange]> = config.trusted_proxies.clone().into();
    let forwarders = Arc::new(net::UntrustedForwarders::default());
    let on = |kind| Listening {
        kind,
        connections: connections.clone(),
        trusted: trusted.clone(),
        forwarders: forwarders.clone(),
        limits,
    };
    let servers = vec![
        tokio::spawn(serve(on(guard::Listener::Device), listener, data::router(shared.clone()), stop_rx.clone())),
        tokio::spawn(serve(on(guard::Listener::Admin), admin_listener, admin::router(shared.clone()), stop_rx.clone())),
        tokio::spawn(probe::run_scheduler(shared.clone(), stop_rx.clone())),
        tokio::spawn(housekeeping::run_retention(shared.clone(), stop_rx.clone())),
        tokio::spawn(housekeeping::run_key_request_expiry(shared.clone(), stop_rx)),
    ];
    // The provider-side spend of the OpenRouter accounts, read once in the background.
    tokio::spawn(spend::read_all(shared.clone()));
    tracing::info!(%addr, %admin_addr, accounts = account_count, mock = config.mock, "poolgate started");

    Ok(Running { addr, admin_addr, public_url, new_admin_token, stop, servers, state: shared })
}

/// Resolves once the stop flag is set, or its sender is gone.
pub(crate) async fn stopped(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// What `serve` needs to know of its listener.
struct Listening {
    kind: guard::Listener,
    /// Shared by both listeners, each held to its own bounds.
    connections: Arc<guard::Connections>,
    trusted: Arc<[net::IpRange]>,
    /// Shared by both listeners.
    forwarders: Arc<net::UntrustedForwarders>,
    limits: Limits,
}

/// Shortest interval between two log lines about connections closed at once on a listener.
const REFUSED_CONNECTION_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Serves `app` on `listener` until stopped: HTTP/1.1, with the connection bounds of
/// `Limits` (a connection over them is closed at once) and the clocks of `conn`. Handlers
/// read the socket peer through `axum::extract::ConnectInfo<SocketAddr>`, and the client
/// address through `net::ClientAddr`.
async fn serve(spec: Listening, listener: tokio::net::TcpListener, app: axum::Router, mut stop: watch::Receiver<bool>) {
    let name = spec.kind.name();
    let limits = spec.limits;
    let local = listener.local_addr().map_or_else(|_| "-".to_owned(), |a| a.to_string());
    let mut builder = hyper::server::conn::http1::Builder::new();
    // The head and idle clocks are `conn::TimedIo`'s.
    builder.timer(TokioTimer::new()).header_read_timeout(None);
    let graceful = GracefulShutdown::new();
    let mut connections = tokio::task::JoinSet::new();
    let mut refusal_logged_at: Option<std::time::Instant> = None;
    loop {
        let (tcp, peer) = tokio::select! {
            () = stopped(&mut stop) => break,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    // Typically out of file descriptors: wait for some to be released.
                    tracing::warn!(listener = name, error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let peer_ip = peer.ip().to_canonical();
        let slot = match spec.connections.admit(spec.kind, peer_ip, net::is_trusted(&spec.trusted, peer_ip)) {
            Ok(slot) => slot,
            Err(full) => {
                drop(tcp);
                if refusal_logged_at.is_none_or(|at| at.elapsed() >= REFUSED_CONNECTION_LOG_INTERVAL) {
                    refusal_logged_at = Some(std::time::Instant::now());
                    let bound = match full {
                        guard::Full::Total => "connections in all",
                        guard::Full::Source => "connections per source",
                    };
                    tracing::warn!(listener = name, peer = %peer_ip, bound, "connection closed at once: too many open connections");
                }
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let clock = conn::ConnClock::new(limits.header_read, limits.idle_connection);
        let io = TokioIo::new(conn::TimedIo::new(tcp, clock.clone()));
        let trusted = spec.trusted.clone();
        let forwarders = spec.forwarders.clone();
        let local = local.clone();
        let per_connection = axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| {
                let active = clock.begin();
                if net::forwarded_for_ignored(peer.ip(), req.headers(), &trusted) && forwarders.first_time(peer_ip) {
                    tracing::warn!(
                        listener = name,
                        local = %local,
                        peer = %peer_ip,
                        "a request carries X-Forwarded-For from a peer that is not a trusted proxy: every client behind \
                         it counts as this one address, and shares its connection caps and its lock after failed \
                         authentications. If it is your reverse proxy, name it with --trusted-proxy \
                         (POOLGATE_TRUSTED_PROXIES)"
                    );
                }
                let client = net::client_addr(peer.ip(), req.headers(), &trusted);
                req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
                req.extensions_mut().insert(net::ClientAddr(client));
                async move { next.run(req).await.map(|body| conn::TrackedBody::wrap(body, active)) }
            },
        );
        let service = app.clone().layer(per_connection);
        let conn = builder.serve_connection(io, TowerToHyperService::new(service));
        let conn = graceful.watch(conn);
        connections.spawn(async move {
            if let Err(e) = conn.await {
                tracing::debug!(listener = name, error = %e, "connection ended with an error");
            }
            drop(slot);
        });
        while connections.try_join_next().is_some() {}
    }
    drop(listener);
    if tokio::time::timeout(limits.shutdown_grace, graceful.shutdown()).await.is_err() {
        tracing::warn!(listener = name, "requests still running at the end of the grace period are cut");
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

/// Issues a new admin token for the store in `data_dir`, whose master key is
/// `master_key_file` when given (the previous token stops working), and returns it. The
/// data directory must already hold a poolgate database.
pub fn issue_admin_token(data_dir: &Path, master_key_file: Option<&Path>) -> anyhow::Result<String> {
    if !data_dir.join("poolgate.db").exists() {
        bail!("no poolgate database in {}: start `poolgate serve` with this --data-dir first", data_dir.display());
    }
    let store = state::open_store(Some(data_dir), master_key_file)?;
    let (token, hash) = pg_core::keys::new_admin_token();
    store.set_setting(SETTING_ADMIN_TOKEN_HASH, &hash)?;
    Ok(token)
}
