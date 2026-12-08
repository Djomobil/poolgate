//! Account sign-in: the registry of sign-ins, what the admin routes `login/start`,
//! `login/{login_id}` and `login/finish` do, and the loopback callback listener, for the
//! two subscriptions poolgate signs in to: Claude (Anthropic) and ChatGPT (Codex).
//!
//! A sign-in is pending until a code is exchanged and stored (done), the listener sees it
//! fail (failed), or it outlives its time (expired). Exchanges of one sign-in run one at a
//! time under its gate, and a settled sign-in is never exchanged again: a paste that races
//! the listener gets the listener's result. A paste that fails leaves the sign-in pending
//! so the operator can paste another code. A code the token endpoint has taken is never
//! sent again: whatever failed after its exchange is the answer to it from then on.
//!
//! A ChatGPT sign-in always returns to `http://localhost:1455/auth/callback`, the one
//! redirect registered for its client: its `"server"` listener binds that fixed port, and
//! a pasted value must carry the state, so a bare code is refused.

mod listener;
pub(crate) mod page;
mod paste;

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::StatusCode;
use pg_core::api::{
    AccountRef, AccountView, CallbackMode, LoginCallback, LoginFinishRequest, LoginStartRequest, LoginStartResponse,
    LoginStatus, LoginStatusResponse,
};
use pg_core::{
    ASSUMED_REFRESH_LIFETIME_SECS, Account, AccountKind, AccountStatus, Credentials, DEFAULT_POOL, ProbeOutcome,
    Provider,
};
use pg_upstream::{CodexGrant, PendingLogin, Profile, RedirectKind, TokenGrant};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::admin::{ApiErr, account_view};
use crate::state::{Shared, lock, now_secs};
use crate::validate;
use paste::PasteError;

/// A sign-in still pending this long after it started expires.
const PENDING_LOGIN_TTL_SECS: i64 = 15 * 60;
/// The path of the loopback redirect of an Anthropic sign-in (`pg_upstream::loopback_redirect_uri`).
const ANTHROPIC_CALLBACK_PATH: &str = "/callback";
/// A settled sign-in stays readable this long.
const SETTLED_READABLE_SECS: i64 = 5 * 60;
/// Most sign-ins pending at once; starting one more expires the oldest.
const MAX_PENDING: usize = 8;
/// Most settled sign-ins kept; beyond, the oldest is forgotten early.
const MAX_SETTLED: usize = 64;
/// Most spent codes a pending sign-in remembers; beyond, the oldest is forgotten.
const MAX_SPENT_CODES: usize = 8;
/// Longest a sign-in waits for the quota reading it starts.
const SIGN_IN_QUOTA_WAIT: Duration = Duration::from_secs(6);
/// Readings taken again after a failed one at sign-in.
const SIGN_IN_READING_RETRIES: usize = 3;
/// Shortest and longest wait honoured from the usage endpoint's `retry-after`.
const SIGN_IN_READING_RETRY_BOUNDS: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(120));
/// Longest wait for an earlier ChatGPT listener to free the fixed callback port.
const LISTENER_CLOSE_WAIT: Duration = Duration::from_secs(3);
/// A ChatGPT `"server"` listener whose sign-in nobody has asked about for this long is
/// stopped, so the fixed port is not held for a dialog that was closed; the sign-in can
/// still be finished by paste.
const CODEX_LISTENER_IDLE_SECS: i64 = 3 * 60;
/// How often an idle ChatGPT listener is looked for.
const CODEX_LISTENER_IDLE_CHECK: Duration = Duration::from_secs(15);

/// What the sign-in applies when it creates or renews an account; finish overrides start.
#[derive(Debug, Clone, Default)]
struct Choice {
    account_id: Option<String>,
    pools: Option<Vec<String>>,
    name: Option<String>,
}

impl Choice {
    fn overridden_by(self, o: Choice) -> Choice {
        Choice {
            account_id: o.account_id.or(self.account_id),
            pools: o.pools.or(self.pools),
            name: o.name.or(self.name),
        }
    }
}

/// A sign-in that stored an account.
#[derive(Debug, Clone)]
pub(crate) struct Done {
    pub view: AccountView,
    pub created: bool,
}

enum Phase {
    Pending,
    Done(Box<Done>),
    Failed(ApiErr),
    Expired,
}

struct Entry {
    pending: PendingLogin,
    provider: Provider,
    /// Insertion order, to tell apart sign-ins started in the same second.
    seq: u64,
    started_at: i64,
    /// When the sign-in was started or its status last asked for.
    watched_at: i64,
    settled_at: Option<i64>,
    choice: Choice,
    phase: Phase,
    /// Held across an exchange: one at a time per sign-in.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// Set to stop the loopback listener; dropping it stops it too.
    listener: Option<watch::Sender<bool>>,
    /// Yields `None` once the loopback listener's sockets are all closed.
    listener_closed: Option<mpsc::Receiver<()>>,
    /// Codes the token endpoint took for a completion that then failed, with that failure.
    spent: Vec<(String, ApiErr)>,
}

impl Entry {
    fn new(
        pending: PendingLogin,
        provider: Provider,
        started_at: i64,
        choice: Choice,
        listener: Option<watch::Sender<bool>>,
    ) -> Self {
        Self {
            pending,
            provider,
            seq: 0,
            started_at,
            watched_at: started_at,
            settled_at: None,
            choice,
            phase: Phase::Pending,
            gate: Arc::default(),
            listener,
            listener_closed: None,
            spent: Vec::new(),
        }
    }

    /// The failure a completion with `code` ended with, when its exchange went through.
    fn spent_failure(&self, code: &str) -> Option<ApiErr> {
        self.spent.iter().find(|(c, _)| c == code).map(|(_, e)| e.clone())
    }

    fn remember_spent(&mut self, code: &str, err: &ApiErr) {
        if self.spent.len() >= MAX_SPENT_CODES {
            self.spent.remove(0);
        }
        self.spent.push((code.to_owned(), err.clone()));
    }

    fn is_pending(&self) -> bool {
        matches!(self.phase, Phase::Pending)
    }

    fn stop_listener(&mut self) {
        if let Some(stop) = self.listener.take() {
            let _ = stop.send(true);
        }
    }

    fn settle(&mut self, phase: Phase, at: i64) {
        self.phase = phase;
        self.settled_at = Some(at);
        self.stop_listener();
    }

    /// The result of a settled sign-in, as finish answers it.
    fn settled(&self) -> Option<Result<Done, ApiErr>> {
        match &self.phase {
            Phase::Pending => None,
            Phase::Done(d) => Some(Ok((**d).clone())),
            Phase::Failed(e) => Some(Err(e.clone())),
            Phase::Expired => Some(Err(gone())),
        }
    }
}

#[derive(Default)]
struct Registry {
    entries: HashMap<String, Entry>,
    next_seq: u64,
}

impl Registry {
    /// Expires the pending sign-ins past their time and forgets settled ones past theirs.
    fn sweep(&mut self, now: i64) {
        for e in self.entries.values_mut() {
            if e.is_pending() && now - e.started_at >= PENDING_LOGIN_TTL_SECS {
                e.settle(Phase::Expired, e.started_at + PENDING_LOGIN_TTL_SECS);
            }
        }
        self.entries.retain(|_, e| e.settled_at.is_none_or(|at| now - at < SETTLED_READABLE_SECS));
    }

    fn oldest(&self, pending: bool) -> Option<String> {
        self.entries
            .iter()
            .filter(|(_, e)| e.is_pending() == pending)
            .min_by_key(|(_, e)| if pending { (e.started_at, e.seq) } else { (e.settled_at.unwrap_or(0), e.seq) })
            .map(|(id, _)| id.clone())
    }

    fn count(&self, pending: bool) -> usize {
        self.entries.values().filter(|e| e.is_pending() == pending).count()
    }

    fn insert(&mut self, login_id: String, mut entry: Entry, now: i64) {
        self.sweep(now);
        while self.count(true) >= MAX_PENDING {
            let Some(id) = self.oldest(true) else { break };
            if let Some(e) = self.entries.get_mut(&id) {
                e.settle(Phase::Expired, now);
            }
        }
        while self.count(false) >= MAX_SETTLED {
            let Some(id) = self.oldest(false) else { break };
            self.entries.remove(&id);
        }
        entry.seq = self.next_seq;
        self.next_seq += 1;
        self.entries.insert(login_id, entry);
    }

    /// Stops the listener of every ChatGPT sign-in, which stay as they are otherwise (a
    /// pending one can still be finished by paste), and returns what tells when their
    /// sockets are closed.
    fn stop_codex_listeners(&mut self) -> Vec<mpsc::Receiver<()>> {
        self.entries
            .values_mut()
            .filter(|e| e.provider == Provider::Codex)
            .filter_map(|e| {
                e.stop_listener();
                e.listener_closed.take()
            })
            .collect()
    }
}

/// Sign-ins pending and recently settled, by login id.
#[derive(Default)]
pub(crate) struct SignIns {
    inner: Mutex<Registry>,
}

impl SignIns {
    fn insert(&self, login_id: String, entry: Entry, now: i64) {
        lock(&self.inner).insert(login_id, entry, now);
    }

    /// Runs `f` on the sign-in, once expired ones are swept; `None` when it is unknown.
    fn with<R>(&self, login_id: &str, now: i64, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        let mut r = lock(&self.inner);
        r.sweep(now);
        r.entries.get_mut(login_id).map(f)
    }

    /// What finishing the sign-in starts from: its sign-in data while it is pending, else
    /// its result.
    fn look(&self, login_id: &str, now: i64) -> Option<Look> {
        self.with(login_id, now, |e| match e.settled() {
            Some(result) => Look::Settled(Box::new(result)),
            None => Look::Open(Open { pending: e.pending.clone(), choice: e.choice.clone(), provider: e.provider }),
        })
    }

    /// Stops every ChatGPT listener and waits, a bounded time, for their sockets to close.
    async fn free_codex_port(&self) {
        let closing = lock(&self.inner).stop_codex_listeners();
        for mut closed in closing {
            let _ = tokio::time::timeout(LISTENER_CLOSE_WAIT, closed.recv()).await;
        }
    }

    /// Stops the listener of a pending ChatGPT sign-in whose status nobody asked for within
    /// `CODEX_LISTENER_IDLE_SECS`. Returns whether the listener still runs.
    fn stop_unwatched_listener(&self, login_id: &str, now: i64) -> bool {
        self.with(login_id, now, |e| {
            if e.listener.is_some() && e.is_pending() && now - e.watched_at >= CODEX_LISTENER_IDLE_SECS {
                tracing::info!(login_id, "nobody follows the ChatGPT sign-in any more: its callback listener stops");
                e.stop_listener();
            }
            e.listener.is_some()
        })
        .unwrap_or(false)
    }

    /// Ends every sign-in and stops its listener: the server is stopping.
    pub(crate) fn close_all(&self) {
        for (_, e) in lock(&self.inner).entries.drain() {
            if let Some(stop) = e.listener {
                let _ = stop.send(true);
            }
        }
    }
}

/// A pending sign-in as finishing it needs it.
struct Open {
    pending: PendingLogin,
    choice: Choice,
    provider: Provider,
}

/// A sign-in still pending, or the result it settled with.
enum Look {
    Open(Open),
    /// Boxed: the account view it carries is large.
    Settled(Box<Result<Done, ApiErr>>),
}

fn gone() -> ApiErr {
    ApiErr::new(StatusCode::NOT_FOUND, "not_found", "sign-in unknown or expired: start again")
}

/// How a start asks for the code to come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    Paste,
    /// poolgate listens on loopback itself.
    Server,
    /// The caller listens on this port.
    Port(u16),
}

/// The plan for `callback`, given the address the admin request comes from. A ChatGPT sign-in
/// only returns to `codex_port`, so a caller-run listener must be on that one.
fn plan(
    provider: Provider,
    callback: Option<LoginCallback>,
    peer: &SocketAddr,
    codex_port: u16,
) -> Result<Plan, ApiErr> {
    match callback {
        None | Some(LoginCallback::Mode(CallbackMode::Paste)) => Ok(Plan::Paste),
        Some(LoginCallback::Mode(CallbackMode::Server)) if validate::peer_is_loopback(peer) => Ok(Plan::Server),
        Some(LoginCallback::Mode(CallbackMode::Server)) => Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "loopback_unavailable",
            "callback \"server\" needs an admin connection from this machine: paste the code, or run `poolgate login`",
        )
        .about("callback", "loopback_unavailable")),
        Some(LoginCallback::Port { port }) => match provider {
            Provider::Anthropic => {
                validate::callback_port(port)?;
                Ok(Plan::Port(port))
            }
            Provider::Codex if port == codex_port => Ok(Plan::Port(port)),
            Provider::Codex => Err(ApiErr::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("callback: a ChatGPT sign-in always returns to port {codex_port}, its one registered redirect"),
            )
            .about("callback", "fixed_redirect_port")),
        },
    }
}

fn validate_choice(pools: Option<&Vec<String>>, name: Option<&String>) -> Result<Option<String>, ApiErr> {
    if let Some(pools) = pools {
        validate::pool_list("pools", pools)?;
    }
    Ok(name.map(|n| validate::name("name", n)).transpose()?)
}

/// `POST /api/accounts/login/start`. `peer` is the address the request comes from (`net::ClientAddr`).
pub(crate) async fn start(st: &Shared, req: LoginStartRequest, peer: SocketAddr) -> Result<LoginStartResponse, ApiErr> {
    let provider = req.provider;
    let name = validate_choice(req.pools.as_ref(), req.name.as_ref())?;
    if let Some(id) = &req.account_id {
        expected_uuid(st, id, provider)
            .map_err(|e| if e.status() == StatusCode::NOT_FOUND { e.about("account_id", "not_found") } else { e })?;
    }
    let codex = st.codex.endpoints();
    let plan = plan(provider, req.callback, &peer, codex.callback_port)?;
    let now = now_secs();
    let login_id = uuid::Uuid::new_v4().simple().to_string();
    let choice = Choice { account_id: req.account_id, pools: req.pools, name };
    let (pending, callback_path) = match provider {
        Provider::Anthropic => (start_anthropic(st, &login_id, plan, choice, now).await?, ANTHROPIC_CALLBACK_PATH),
        Provider::Codex => (start_codex(st, &login_id, plan, choice, now).await?, codex.callback_path.as_str()),
    };
    Ok(LoginStartResponse {
        login_id,
        authorize_url: pending.authorize_url,
        browser_url: pending.browser_url,
        expires_at: now + PENDING_LOGIN_TTL_SECS,
        callback_port: pending.loopback_port,
        callback_path: pending.loopback_port.map(|_| callback_path.to_owned()),
    })
}

fn pending_ttl() -> Duration {
    Duration::from_secs(PENDING_LOGIN_TTL_SECS as u64)
}

/// Starts a Claude sign-in. Its `"server"` listener takes a free loopback port.
async fn start_anthropic(
    st: &Shared,
    login_id: &str,
    plan: Plan,
    choice: Choice,
    now: i64,
) -> Result<PendingLogin, ApiErr> {
    let pending = match plan {
        Plan::Paste => st.oauth.begin(),
        Plan::Port(port) => st.oauth.begin_loopback(port),
        Plan::Server => {
            let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|e| ApiErr::internal("binding the sign-in callback listener", e))?;
            let port =
                v4.local_addr().map_err(|e| ApiErr::internal("reading the callback listener address", e))?.port();
            let sockets = with_v6(v4, port).await;
            let pending = st.oauth.begin_loopback(port);
            let entry = Entry::new(pending.clone(), Provider::Anthropic, now, choice, None);
            listen(st, login_id, entry, ANTHROPIC_CALLBACK_PATH, sockets);
            return Ok(pending);
        }
    };
    st.sign_ins.insert(login_id.to_owned(), Entry::new(pending.clone(), Provider::Anthropic, now, choice, None), now);
    Ok(pending)
}

/// Starts a ChatGPT sign-in. Its redirect is fixed, so a caller-run listener and a paste
/// start alike; a `"server"` listener binds the fixed callback port, after the listener of
/// any earlier ChatGPT sign-in is stopped (that sign-in stays open for paste).
async fn start_codex(
    st: &Shared,
    login_id: &str,
    plan: Plan,
    choice: Choice,
    now: i64,
) -> Result<PendingLogin, ApiErr> {
    if plan != Plan::Server {
        let pending = st.codex.begin();
        st.sign_ins.insert(login_id.to_owned(), Entry::new(pending.clone(), Provider::Codex, now, choice, None), now);
        return Ok(pending);
    }
    st.sign_ins.free_codex_port().await;
    let ep = st.codex.endpoints();
    let v4 = match TcpListener::bind((Ipv4Addr::LOCALHOST, ep.callback_port)).await {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied) => {
            tracing::warn!(port = ep.callback_port, error = %e, "the ChatGPT sign-in callback port is taken");
            return Err(port_in_use(ep.callback_port));
        }
        Err(e) => return Err(ApiErr::internal("binding the sign-in callback listener", e)),
    };
    let sockets = with_v6(v4, ep.callback_port).await;
    let pending = st.codex.begin();
    listen(st, login_id, Entry::new(pending.clone(), Provider::Codex, now, choice, None), &ep.callback_path, sockets);
    let (st, id) = (st.clone(), login_id.to_owned());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(CODEX_LISTENER_IDLE_CHECK).await;
            if !st.sign_ins.stop_unwatched_listener(&id, now_secs()) {
                break;
            }
        }
    });
    Ok(pending)
}

fn port_in_use(port: u16) -> ApiErr {
    ApiErr::new(
        StatusCode::CONFLICT,
        "port_in_use",
        format!(
            "port {port} of this machine is taken, probably by a running `codex login`: stop it and start again, \
             or paste the address of the localhost:{port} page the browser ends on"
        ),
    )
    .about("callback", "port_in_use")
}

/// `v4`, plus `[::1]` on the same port when it binds: `localhost` in the redirect may
/// resolve to ::1 first.
async fn with_v6(v4: TcpListener, port: u16) -> Vec<TcpListener> {
    let mut sockets = vec![v4];
    if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
        sockets.push(v6);
    }
    sockets
}

/// Records the sign-in `entry` and serves its callback at `path` on `sockets`.
fn listen(st: &Shared, login_id: &str, mut entry: Entry, path: &str, sockets: Vec<TcpListener>) {
    let (stop, stop_rx) = watch::channel(false);
    let (open, closed) = mpsc::channel(1);
    entry.listener = Some(stop);
    entry.listener_closed = Some(closed);
    let target =
        listener::Target { login_id: login_id.to_owned(), state: entry.pending.state.clone(), path: path.to_owned() };
    let now = entry.started_at;
    st.sign_ins.insert(login_id.to_owned(), entry, now);
    listener::spawn(st.clone(), target, sockets, stop_rx, open, pending_ttl());
}

/// `GET /api/accounts/login/{login_id}`.
pub(crate) fn status(st: &Shared, login_id: &str) -> Result<LoginStatusResponse, ApiErr> {
    let now = now_secs();
    let snapshot = st.sign_ins.with(login_id, now, |e| {
        e.watched_at = now;
        match &e.phase {
            Phase::Pending => (LoginStatus::Pending, None, None),
            Phase::Done(d) => (LoginStatus::Done, Some((**d).clone()), None),
            Phase::Failed(err) => (LoginStatus::Failed, None, Some(err.body())),
            Phase::Expired => (LoginStatus::Expired, None, None),
        }
    });
    let (status, done, error) = snapshot.ok_or_else(gone)?;
    let (account, created) = match done {
        Some(d) => (Some(account_view(st, &d.view.account.id).unwrap_or(d.view)), Some(d.created)),
        None => (None, None),
    };
    Ok(LoginStatusResponse { status, account, created, error })
}

/// `POST /api/accounts/login/finish`.
pub(crate) async fn finish(st: &Shared, req: LoginFinishRequest) -> Result<AccountView, ApiErr> {
    let now = now_secs();
    let Open { pending, choice: start_choice, provider } =
        match st.sign_ins.look(&req.login_id, now).ok_or_else(gone)? {
            Look::Open(open) => open,
            Look::Settled(settled) => return settled.map(|d| d.view),
        };
    let name = validate_choice(req.pools.as_ref(), req.name.as_ref())?;
    let overrides = Choice { account_id: req.account_id, pools: req.pools, name };
    let choice = start_choice.overridden_by(overrides.clone());
    if let Some(id) = &choice.account_id {
        expected_uuid(st, id, provider)?;
    }
    let authorize_url = match provider {
        Provider::Anthropic => st.endpoints.authorize_url.as_str(),
        Provider::Codex => st.codex.endpoints().authorize_url.as_str(),
    };
    let pasted = match paste::read(&req.code, &pending.state, pending.loopback_port, authorize_url) {
        Ok(pasted) => pasted,
        // The address the provider sent back, refusing this very sign-in: it is over.
        Err(PasteError::Refused(line)) => {
            return refuse(st, &req.login_id, provider_refusal(&line)).await.map(|d| d.view);
        }
        Err(e) => return Err(paste_err(e)),
    };
    if provider == Provider::Codex && !pasted.state_checked {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code: paste the whole address of the localhost page the browser ends on, not only the code: its state must be checked",
        )
        .about("code", "state_required"));
    }
    exchange(st, &req.login_id, &pasted.code, pasted.redirect, overrides, false).await.map(|d| d.view)
}

/// `DELETE /api/accounts/login/{login_id}`: ends a pending sign-in as failed with code
/// `cancelled` and stops its listener. A settled sign-in keeps its result.
pub(crate) async fn cancel(st: &Shared, login_id: &str) -> Result<LoginStatusResponse, ApiErr> {
    let cancelled = ApiErr::new(StatusCode::GONE, "cancelled", "the sign-in was cancelled");
    // Whatever it answers, the sign-in is settled now, or unknown: its status says which.
    let _ = refuse(st, login_id, cancelled).await;
    status(st, login_id)
}

/// A code the loopback listener received, with the choices made at start.
pub(crate) async fn complete_from_listener(st: &Shared, login_id: &str, code: &str) -> Result<Done, ApiErr> {
    exchange(st, login_id, code, RedirectKind::Loopback, Choice::default(), true).await
}

/// The error of a sign-in the provider refused with `line`.
pub(crate) fn provider_refusal(line: &str) -> ApiErr {
    ApiErr::new(StatusCode::BAD_REQUEST, "sign_in_refused", format!("the sign-in was refused: {line}"))
        .about("code", "provider_error")
        .detail(line)
}

/// Fails the sign-in with `err` unless it is already settled, whose result then stands.
pub(crate) async fn refuse(st: &Shared, login_id: &str, err: ApiErr) -> Result<Done, ApiErr> {
    let gate = gate_of(st, login_id)?;
    let _held = gate.lock().await;
    let settled = st.sign_ins.with(login_id, now_secs(), |e| match e.settled() {
        Some(result) => result,
        None => {
            e.settle(Phase::Failed(err.clone()), now_secs());
            Err(err)
        }
    });
    settled.unwrap_or_else(|| Err(gone()))
}

fn gate_of(st: &Shared, login_id: &str) -> Result<Arc<tokio::sync::Mutex<()>>, ApiErr> {
    st.sign_ins.with(login_id, now_secs(), |e| e.gate.clone()).ok_or_else(gone)
}

/// Exchanges `code` for the sign-in and stores the account, one exchange at a time per
/// sign-in. A sign-in settled meanwhile answers with its result and exchanges nothing, and
/// so does a code already exchanged for it, which answers with the failure that followed.
/// Success settles the sign-in; a failure settles it only when `settle_on_failure`.
async fn exchange(
    st: &Shared,
    login_id: &str,
    code: &str,
    redirect: RedirectKind,
    overrides: Choice,
    settle_on_failure: bool,
) -> Result<Done, ApiErr> {
    let gate = gate_of(st, login_id)?;
    let _held = gate.lock().await;
    let open = match st.sign_ins.look(login_id, now_secs()).ok_or_else(gone)? {
        Look::Open(open) => open,
        Look::Settled(settled) => return *settled,
    };
    let spent = st.sign_ins.with(login_id, now_secs(), |e| e.spent_failure(code)).flatten();
    let result = match spent {
        Some(err) => Err(Incomplete::after_exchange(err)),
        None => {
            let choice = open.choice.overridden_by(overrides);
            complete_sign_in(st, open.provider, &open.pending, code, redirect, &choice).await
        }
    };
    let now = now_secs();
    st.sign_ins.with(login_id, now, |e| match &result {
        Ok(done) => e.settle(Phase::Done(Box::new(done.clone())), now),
        Err(f) => {
            if f.code_spent && e.spent_failure(code).is_none() {
                e.remember_spent(code, &f.err);
            }
            if settle_on_failure {
                e.settle(Phase::Failed(f.err.clone()), now);
            }
        }
    });
    result.map_err(|f| f.err)
}

/// Why a completion failed, and whether the token endpoint had already taken the code.
struct Incomplete {
    err: ApiErr,
    code_spent: bool,
}

impl Incomplete {
    fn before_exchange(err: ApiErr) -> Self {
        Self { err, code_spent: false }
    }

    fn after_exchange(err: ApiErr) -> Self {
        Self { err, code_spent: true }
    }
}

fn paste_err(e: PasteError) -> ApiErr {
    let bad = |reason: &'static str, message: String| {
        ApiErr::new(StatusCode::BAD_REQUEST, "invalid_request", format!("code: {message}")).about("code", reason)
    };
    match e {
        PasteError::BadFormat => bad("bad_format", "paste everything the page shows, the part after # included".into()),
        PasteError::AuthorizeLink => bad(
            "is_authorize_link",
            "this is the sign-in link itself: open it, sign in, then paste the code the page shows".into(),
        ),
        PasteError::NoCode => {
            bad("no_code", "that address carries no code: paste the address the browser was sent to".into())
        }
        PasteError::NoState => {
            bad("no_state", "that address has no state: paste the whole address, not only the code".into())
        }
        PasteError::StateMismatch => bad(
            "state_mismatch",
            "that code is from another sign-in: open this sign-in's link and paste its code".into(),
        ),
        PasteError::Refused(line) => provider_refusal(&line),
    }
}

/// The sign-in error for an upstream failure.
fn upstream_err(e: pg_upstream::Error) -> ApiErr {
    match e {
        pg_upstream::Error::BadCode(m) => {
            ApiErr::new(StatusCode::BAD_REQUEST, "invalid_request", format!("code: {m}")).about("code", "bad_format")
        }
        pg_upstream::Error::InvalidGrant(_) => {
            ApiErr::new(StatusCode::BAD_REQUEST, "invalid_grant", "the upstream refused this code")
                .about("code", "invalid_grant")
        }
        other => {
            tracing::warn!(error = %other, "sign-in failed upstream");
            ApiErr::new(StatusCode::BAD_GATEWAY, "upstream_error", "the upstream could not complete the sign-in")
        }
    }
}

/// The upstream identity of the known account `id`, which must be a subscription account
/// of `provider`.
fn expected_uuid(st: &Shared, id: &str, provider: Provider) -> Result<String, ApiErr> {
    let pool = lock(&st.pool);
    let a = pool.account(id).ok_or_else(|| ApiErr::not_found("account"))?;
    if a.provider != provider || a.kind != AccountKind::Oauth {
        let what = match provider {
            Provider::Anthropic => "a Claude subscription account",
            Provider::Codex => "a ChatGPT subscription account",
        };
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("account_id: the account is not {what}"),
        )
        .about("account_id", "wrong_provider"));
    }
    Ok(a.account_uuid.clone())
}

fn truncate_name(s: &str) -> String {
    s.trim().chars().take(validate::MAX_NAME_CHARS).collect()
}

/// The refresh-token expiry a Claude sign-in records: the one the grant stated, else an estimate.
fn sign_in_refresh_expiry(grant: &TokenGrant, now: i64) -> (Option<i64>, bool) {
    match grant.refresh_expires_at {
        Some(at) => (Some(at), false),
        None => (Some(now.saturating_add(ASSUMED_REFRESH_LIFETIME_SECS)), true),
    }
}

/// Who a sign-in signed in as, whichever the provider.
struct Identity {
    provider: Provider,
    account_uuid: String,
    email: Option<String>,
    display_name: Option<String>,
    org_uuid: Option<String>,
    org_name: Option<String>,
    tier: Option<String>,
}

impl From<Profile> for Identity {
    fn from(p: Profile) -> Self {
        Self {
            provider: Provider::Anthropic,
            account_uuid: p.account_uuid,
            email: p.email,
            display_name: p.display_name,
            org_uuid: p.org_uuid,
            org_name: p.org_name,
            tier: p.tier,
        }
    }
}

/// What an exchanged code gave: the identity, the credentials and the refresh-token expiry
/// with whether it is an estimate.
struct SignedIn {
    identity: Identity,
    creds: Credentials,
    expiry: (Option<i64>, bool),
}

/// Exchanges a Claude code and reads the profile.
async fn anthropic_sign_in(
    st: &Shared,
    pending: &PendingLogin,
    code: &str,
    redirect: RedirectKind,
    now: i64,
) -> Result<SignedIn, Incomplete> {
    let grant = st
        .oauth
        .exchange(pending, code, redirect, now)
        .await
        .map_err(|e| Incomplete::before_exchange(upstream_err(e)))?;
    let expiry = sign_in_refresh_expiry(&grant, now);
    let profile = st
        .oauth
        .profile(&grant.credentials.access_token)
        .await
        .map_err(|e| Incomplete::after_exchange(upstream_err(e)))?;
    Ok(SignedIn { identity: profile.into(), creds: grant.credentials, expiry })
}

/// Exchanges a ChatGPT code; the identity comes from the id_token of the answer. The
/// refresh-token expiry is the one the answer states, never an estimate.
async fn codex_sign_in(st: &Shared, pending: &PendingLogin, code: &str, now: i64) -> Result<SignedIn, Incomplete> {
    let CodexGrant { grant, id_token } =
        st.codex.exchange(pending, code, now).await.map_err(|e| Incomplete::before_exchange(upstream_err(e)))?;
    let spent = |e| Incomplete::after_exchange(upstream_err(e));
    let id_token =
        id_token.ok_or_else(|| spent(pg_upstream::Error::Malformed("the token answer carries no id_token".into())))?;
    let identity = pg_upstream::codex_identity(&id_token).map_err(spent)?;
    if identity.chatgpt_account_id.trim().is_empty() {
        return Err(spent(pg_upstream::Error::Malformed("the id_token names no ChatGPT account".into())));
    }
    Ok(SignedIn {
        identity: Identity {
            provider: Provider::Codex,
            account_uuid: identity.chatgpt_account_id,
            email: identity.email,
            display_name: None,
            org_uuid: None,
            org_name: None,
            tier: identity.plan_type,
        },
        creds: grant.credentials,
        expiry: (grant.refresh_expires_at, false),
    })
}

/// The completion every sign-in ends with, from a paste or from the listener: exchanges
/// `code` under `redirect` (Claude) or the fixed redirect (ChatGPT), reads who signed in,
/// checks it is the account `choice` names, stores the account and updates the pool, then
/// reads its quota.
///
/// A browser signed in to another account than `choice.account_id` is a 409
/// `account_mismatch`; when that other account is known, its fresh credentials are stored
/// on it and the error names it.
async fn complete_sign_in(
    st: &Shared,
    provider: Provider,
    pending: &PendingLogin,
    code: &str,
    redirect: RedirectKind,
    choice: &Choice,
) -> Result<Done, Incomplete> {
    let expected = choice
        .account_id
        .as_deref()
        .map(|id| expected_uuid(st, id, provider))
        .transpose()
        .map_err(Incomplete::before_exchange)?;
    let now = now_secs();
    let SignedIn { identity, creds, expiry } = match provider {
        Provider::Anthropic => anthropic_sign_in(st, pending, code, redirect, now).await?,
        Provider::Codex => codex_sign_in(st, pending, code, now).await?,
    };
    let spent = Incomplete::after_exchange;
    let uuid = identity.account_uuid.clone();
    let existing = st.db(move |s| s.find_account_by_uuid(&uuid)).await.map_err(|e| spent(e.into()))?;
    if existing.as_ref().is_some_and(|a| a.provider != provider || a.kind != AccountKind::Oauth) {
        return Err(spent(ApiErr::new(
            StatusCode::CONFLICT,
            "conflict",
            "the upstream identity of this sign-in is held by an account of another kind",
        )));
    }
    if expected.as_ref().is_some_and(|uuid| *uuid != identity.account_uuid) {
        let err = ApiErr::new(
            StatusCode::CONFLICT,
            "account_mismatch",
            "the browser was signed in to another account than the one to sign in again",
        )
        .about("account_id", "account_mismatch");
        return Err(spent(match existing {
            Some(other) => {
                let other = store_sign_in(st, other, &identity, &creds, expiry).await.map_err(spent)?;
                err.signed_in_as(AccountRef { id: other.id, name: other.name })
            }
            None => err,
        }));
    }
    let (account, created) = match existing {
        Some(a) => (store_sign_in(st, a, &identity, &creds, expiry).await.map_err(spent)?, false),
        None => (insert_account(st, choice, &identity, &creds, expiry, now).await.map_err(spent)?, true),
    };
    read_quota(st, &account.id).await;
    Ok(Done { view: account_view(st, &account.id).map_err(spent)?, created })
}

/// Reads the quota of the account just signed in, so that it shows its windows before its
/// first request. A first reading slower than `SIGN_IN_QUOTA_WAIT` goes on in the
/// background; its outcome is recorded on the account either way and never fails the
/// sign-in. A reading that failed (the usage endpoint is rate-limited, or did not answer)
/// is taken again in the background, at most `SIGN_IN_READING_RETRIES` times, until one
/// is answered or refused.
async fn read_quota(st: &Shared, account_id: &str) {
    let (st, id) = (st.clone(), account_id.to_owned());
    let (first_done, first) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut probed = crate::probe::probe_account(&st, &id).await;
        let _ = first_done.send(());
        for _ in 0..SIGN_IN_READING_RETRIES {
            let wait = match &probed {
                Ok(p) if p.record.outcome == ProbeOutcome::Failed => {
                    reading_retry_wait(p.retry_after_secs, st.limits.sign_in_reading_retry)
                }
                _ => break,
            };
            tokio::time::sleep(wait).await;
            if !still_unread(&st, &id) {
                return;
            }
            probed = crate::probe::probe_account(&st, &id).await;
        }
        if let Err(e) = probed {
            tracing::warn!(account_id = %id, error = %e, "quota not read at sign-in");
        }
    });
    let _ = tokio::time::timeout(SIGN_IN_QUOTA_WAIT, first).await;
}

/// The wait before reading again: the upstream's `retry-after` within
/// `SIGN_IN_READING_RETRY_BOUNDS`, else `default`.
fn reading_retry_wait(retry_after_secs: Option<i64>, default: Duration) -> Duration {
    let (low, high) = SIGN_IN_READING_RETRY_BOUNDS;
    retry_after_secs.map_or(default, |s| Duration::from_secs(u64::try_from(s).unwrap_or(0)).clamp(low, high))
}

/// The account is still signed in and its last reading is still a failed one: neither a
/// probe asked for meanwhile nor a sign-out changed that.
fn still_unread(st: &Shared, account_id: &str) -> bool {
    lock(&st.pool).account(account_id).is_some_and(|a| {
        a.status == AccountStatus::Ready && a.last_probe.as_ref().is_some_and(|p| p.outcome == ProbeOutcome::Failed)
    })
}

/// Stores a sign-in of the known account `a`: fresh credentials, identity fields, refresh
/// expiry; the account is ready again and its refusal is cleared. Its quota, pools,
/// priority and name stay.
async fn store_sign_in(
    st: &Shared,
    mut a: Account,
    identity: &Identity,
    creds: &Credentials,
    (refresh_expires_at, refresh_expiry_assumed): (Option<i64>, bool),
) -> Result<Account, ApiErr> {
    a.status = AccountStatus::Ready;
    a.email = identity.email.clone().or(a.email);
    a.org_uuid = identity.org_uuid.clone().or(a.org_uuid);
    a.org_name = identity.org_name.clone().or(a.org_name);
    a.tier = identity.tier.clone().or(a.tier);
    a.token_expires_at = Some(creds.expires_at);
    a.refresh_expires_at = refresh_expires_at;
    a.refresh_expiry_assumed = refresh_expiry_assumed;
    a.refusal = None;
    // A refresh of the previous credentials still running finishes before these are
    // written, and one that starts later reads these.
    let _refreshing = st.refresh_lock(&a.id).lock_owned().await;
    let (to_store, c) = (a.clone(), creds.clone());
    st.db(move |s| s.save_sign_in(&to_store, &c)).await?;
    st.credentials_replaced(&a.id);
    let mut pool = lock(&st.pool);
    let merged = match pool.account(&a.id).cloned() {
        Some(mut live) => {
            live.status = AccountStatus::Ready;
            live.email = a.email.clone();
            live.org_uuid = a.org_uuid.clone();
            live.org_name = a.org_name.clone();
            live.tier = a.tier.clone();
            live.token_expires_at = a.token_expires_at;
            live.refresh_expires_at = a.refresh_expires_at;
            live.refresh_expiry_assumed = a.refresh_expiry_assumed;
            live.refusal = None;
            live
        }
        None => a.clone(),
    };
    pool.upsert_account(merged);
    tracing::info!(account_id = %a.id, provider = a.provider.as_str(), "account signed in again");
    Ok(a)
}

/// Stores the new account a sign-in created.
async fn insert_account(
    st: &Shared,
    choice: &Choice,
    identity: &Identity,
    creds: &Credentials,
    (refresh_expires_at, refresh_expiry_assumed): (Option<i64>, bool),
    now: i64,
) -> Result<Account, ApiErr> {
    let name = choice.name.clone().unwrap_or_else(|| {
        [&identity.display_name, &identity.email]
            .into_iter()
            .flatten()
            .map(|s| truncate_name(s))
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| "account".to_owned())
    });
    let a = Account {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        email: identity.email.clone(),
        account_uuid: identity.account_uuid.clone(),
        org_uuid: identity.org_uuid.clone(),
        org_name: identity.org_name.clone(),
        tier: identity.tier.clone(),
        pools: choice.pools.clone().unwrap_or_else(|| vec![DEFAULT_POOL.to_owned()]),
        priority: 0,
        enabled: true,
        status: AccountStatus::Ready,
        quota: Default::default(),
        token_expires_at: Some(creds.expires_at),
        created_at: now,
        last_used_at: None,
        refresh_expires_at,
        refresh_expiry_assumed,
        refusal: None,
        last_probe: None,
        provider: identity.provider,
        kind: AccountKind::Oauth,
        api: None,
        spend: None,
    };
    let (to_store, c) = (a.clone(), creds.clone());
    st.db(move |s| s.insert_account(&to_store, &c)).await?;
    lock(&st.pool).upsert_account(a.clone());
    tracing::info!(account_id = %a.id, provider = a.provider.as_str(), "account added");
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(state: &str) -> PendingLogin {
        PendingLogin {
            authorize_url: String::new(),
            browser_url: None,
            loopback_port: None,
            state: state.into(),
            verifier: String::new(),
        }
    }

    fn entry(started_at: i64, listener: Option<watch::Sender<bool>>) -> Entry {
        Entry::new(pending("s"), Provider::Anthropic, started_at, Choice::default(), listener)
    }

    fn phase(r: &mut Registry, id: &str, now: i64) -> Option<&'static str> {
        r.sweep(now);
        r.entries.get(id).map(|e| match e.phase {
            Phase::Pending => "pending",
            Phase::Done(_) => "done",
            Phase::Failed(_) => "failed",
            Phase::Expired => "expired",
        })
    }

    #[test]
    fn a_pending_sign_in_expires_and_stays_readable_for_five_minutes() {
        let mut r = Registry::default();
        r.insert("a".into(), entry(1000, None), 1000);
        assert_eq!(phase(&mut r, "a", 1000 + PENDING_LOGIN_TTL_SECS - 1), Some("pending"));
        assert_eq!(phase(&mut r, "a", 1000 + PENDING_LOGIN_TTL_SECS), Some("expired"));
        let gone_at = 1000 + PENDING_LOGIN_TTL_SECS + SETTLED_READABLE_SECS;
        assert_eq!(phase(&mut r, "a", gone_at - 1), Some("expired"));
        assert_eq!(phase(&mut r, "a", gone_at), None);
    }

    #[test]
    fn expiry_stops_the_listener() {
        let mut r = Registry::default();
        let (stop, rx) = watch::channel(false);
        r.insert("a".into(), entry(0, Some(stop)), 0);
        assert!(!*rx.borrow());
        r.sweep(PENDING_LOGIN_TTL_SECS);
        assert!(*rx.borrow());
    }

    #[test]
    fn a_settled_sign_in_is_readable_for_five_minutes() {
        let mut r = Registry::default();
        r.insert("a".into(), entry(0, None), 0);
        let err = ApiErr::new(StatusCode::BAD_REQUEST, "sign_in_refused", "no");
        r.entries.get_mut("a").unwrap().settle(Phase::Failed(err), 100);
        assert_eq!(phase(&mut r, "a", 100 + SETTLED_READABLE_SECS - 1), Some("failed"));
        assert_eq!(phase(&mut r, "a", 100 + SETTLED_READABLE_SECS), None);
    }

    #[test]
    fn a_failed_reading_is_taken_again_after_the_upstreams_wait_within_bounds() {
        let default = Duration::from_secs(30);
        assert_eq!(reading_retry_wait(None, default), default);
        assert_eq!(reading_retry_wait(Some(42), default), Duration::from_secs(42));
        assert_eq!(reading_retry_wait(Some(0), default), Duration::from_secs(5));
        assert_eq!(reading_retry_wait(Some(-3), default), Duration::from_secs(5));
        assert_eq!(reading_retry_wait(Some(86_400), default), Duration::from_secs(120));
    }

    #[test]
    fn an_unwatched_chatgpt_listener_stops_and_the_sign_in_stays() {
        let sign_ins = SignIns::default();
        let (stop, mut stopped) = watch::channel(false);
        sign_ins.insert(
            "c".into(),
            Entry::new(pending("s"), Provider::Codex, 1000, Choice::default(), Some(stop)),
            1000,
        );
        assert!(sign_ins.stop_unwatched_listener("c", 1000 + CODEX_LISTENER_IDLE_SECS - 1));
        // Asking for its status keeps it.
        sign_ins.with("c", 1100, |e| e.watched_at = 1100);
        assert!(sign_ins.stop_unwatched_listener("c", 1000 + CODEX_LISTENER_IDLE_SECS));
        assert!(!sign_ins.stop_unwatched_listener("c", 1100 + CODEX_LISTENER_IDLE_SECS));
        assert!(*stopped.borrow_and_update());
        assert_eq!(sign_ins.with("c", 1100 + CODEX_LISTENER_IDLE_SECS, |e| e.is_pending()), Some(true));
        assert!(!sign_ins.stop_unwatched_listener("gone", 0));
    }

    #[test]
    fn a_ninth_pending_sign_in_expires_the_oldest() {
        let mut r = Registry::default();
        let mut stops = Vec::new();
        for i in 0..=MAX_PENDING {
            let (stop, rx) = watch::channel(false);
            stops.push(rx);
            // All in the same second: insertion order decides which is oldest.
            r.insert(format!("s{i}"), entry(50, Some(stop)), 50);
        }
        assert_eq!(r.count(true), MAX_PENDING);
        assert_eq!(phase(&mut r, "s0", 50), Some("expired"));
        assert!(*stops[0].borrow(), "the dropped sign-in's listener is told to stop");
        for (i, stop) in stops.iter().enumerate().skip(1) {
            assert_eq!(phase(&mut r, &format!("s{i}"), 50), Some("pending"), "s{i}");
            assert!(!*stop.borrow());
        }
    }

    #[test]
    fn settled_sign_ins_are_bounded() {
        let mut r = Registry::default();
        for i in 0..(MAX_SETTLED + 3) {
            let id = format!("s{i}");
            r.insert(id.clone(), entry(0, None), 0);
            r.entries.get_mut(&id).unwrap().settle(Phase::Expired, 0);
        }
        assert!(r.entries.len() <= MAX_SETTLED);
        assert!(r.entries.contains_key(&format!("s{}", MAX_SETTLED + 2)));
    }

    #[test]
    fn stopping_the_codex_listeners_leaves_the_sign_ins_open() {
        let mut r = Registry::default();
        let (codex_stop, codex_rx) = watch::channel(false);
        let (_open, closed) = mpsc::channel::<()>(1);
        let mut codex = Entry::new(pending("c"), Provider::Codex, 0, Choice::default(), Some(codex_stop));
        codex.listener_closed = Some(closed);
        r.insert("codex".into(), codex, 0);
        let (claude_stop, claude_rx) = watch::channel(false);
        r.insert("claude".into(), entry(0, Some(claude_stop)), 0);

        assert_eq!(r.stop_codex_listeners().len(), 1);
        assert!(*codex_rx.borrow(), "the codex listener is told to stop");
        assert!(!*claude_rx.borrow(), "a Claude listener is left alone");
        assert_eq!(phase(&mut r, "codex", 0), Some("pending"), "the codex sign-in stays open for paste");
        assert!(r.stop_codex_listeners().is_empty());
    }

    #[test]
    fn callback_plans() {
        let peer = |s: &str| s.parse::<SocketAddr>().unwrap();
        let claude = |callback, p: &str| plan(Provider::Anthropic, callback, &peer(p), 1455);
        let server = Some(LoginCallback::Mode(CallbackMode::Server));
        assert_eq!(claude(None, "10.0.0.2:1").unwrap(), Plan::Paste);
        assert_eq!(claude(Some(LoginCallback::Mode(CallbackMode::Paste)), "10.0.0.2:1").unwrap(), Plan::Paste);
        assert_eq!(claude(server, "127.0.0.1:1").unwrap(), Plan::Server);
        assert_eq!(claude(server, "[::1]:1").unwrap(), Plan::Server);
        for remote in ["192.168.1.10:5000", "[::ffff:10.0.0.1]:5000", "[2001:db8::1]:5000"] {
            let body = claude(server, remote).unwrap_err().body();
            assert_eq!(
                (body.code.as_str(), body.field.as_deref(), body.reason.as_deref()),
                ("loopback_unavailable", Some("callback"), Some("loopback_unavailable")),
                "{remote}"
            );
        }
        assert_eq!(claude(Some(LoginCallback::Port { port: 4567 }), "10.0.0.2:1").unwrap(), Plan::Port(4567));
        let low = claude(Some(LoginCallback::Port { port: 80 }), "127.0.0.1:1").unwrap_err().body();
        assert_eq!(low.field.as_deref(), Some("callback"));
    }

    #[test]
    fn a_codex_caller_listener_must_be_on_the_fixed_port() {
        let peer = "10.0.0.2:1".parse::<SocketAddr>().unwrap();
        let codex = |port| plan(Provider::Codex, Some(LoginCallback::Port { port }), &peer, 1455);
        assert_eq!(codex(1455).unwrap(), Plan::Port(1455));
        let other = codex(4567).unwrap_err().body();
        assert_eq!((other.field.as_deref(), other.reason.as_deref()), (Some("callback"), Some("fixed_redirect_port")));
        assert_eq!(plan(Provider::Codex, None, &peer, 1455).unwrap(), Plan::Paste);
        let remote = plan(Provider::Codex, Some(LoginCallback::Mode(CallbackMode::Server)), &peer, 1455).unwrap_err();
        assert_eq!(remote.body().code, "loopback_unavailable");
    }

    #[test]
    fn finish_overrides_start() {
        let start = Choice { account_id: Some("a".into()), pools: Some(vec!["p".into()]), name: Some("n".into()) };
        let merged = start.clone().overridden_by(Choice { pools: Some(vec!["q".into()]), ..Choice::default() });
        assert_eq!(merged.account_id.as_deref(), Some("a"));
        assert_eq!(merged.pools, Some(vec!["q".to_owned()]));
        assert_eq!(merged.name.as_deref(), Some("n"));
    }
}
