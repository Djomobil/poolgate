//! `poolgate login`: adds or signs in again an account of a poolgate that runs elsewhere
//! (another machine, a container), through its admin API and a browser on this machine.
//!
//! It listens on `127.0.0.1` itself (and on `[::1]` with the same port when it can): on a
//! free port it names as the callback of a Claude sign-in, on the fixed port the start
//! answer gives for a ChatGPT sign-in. It opens the browser on the sign-in page and, once
//! the browser comes back, hands the whole callback address to `login/finish`. Nothing is
//! pasted.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::Router;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use axum::routing::any;
use http::{Method, StatusCode};
use pg_core::api::{AccountView, ApiError, ApiErrorBody, LoginStartResponse};
use serde_json::json;
use tokio::sync::{mpsc, oneshot, watch};

use crate::login::page;

/// Longest wait for the browser to come back.
const CALLBACK_WAIT: Duration = Duration::from_secs(10 * 60);
/// Variable read for the admin token when no `--token-file` is given.
const TOKEN_VAR: &str = "POOLGATE_ADMIN_TOKEN";

/// What `poolgate login` was given.
#[derive(Debug, Clone)]
pub struct LoginArgs {
    /// Base URL of the admin API, e.g. `http://192.168.1.10:8081`.
    pub server: String,
    /// File holding the admin token; `POOLGATE_ADMIN_TOKEN` is read when absent.
    pub token_file: Option<PathBuf>,
    /// Pools given to an account the sign-in creates.
    pub pools: Vec<String>,
    /// Signs this existing account in again.
    pub account: Option<String>,
    /// Prints the URL without opening a browser.
    pub no_browser: bool,
    /// Which subscription to sign in to.
    pub provider: pg_core::Provider,
    /// Sends the admin token over plain http even to a host that is not on a private
    /// network.
    pub insecure_http: bool,
}

/// What the callback listener saw that ends the wait.
enum Arrival {
    /// A request carrying a code: its query, and where to send the page to answer with.
    Code { query: String, answer: oneshot::Sender<Response> },
    /// The provider refused the sign-in: its query, and its line of text.
    Refused { query: String, line: String },
}

struct Ctx {
    state: String,
    arrivals: mpsc::Sender<Arrival>,
}

/// Runs the sign-in to its end: `Ok` once the account is stored.
///
/// A Claude sign-in listens on a free port and names it at start. A ChatGPT sign-in always
/// returns to the one port its redirect names: the start answer gives it, and it is bound
/// then.
pub async fn run(args: LoginArgs) -> anyhow::Result<()> {
    let server = admin_base(&args.server, args.insecure_http)?;
    let token = admin_token(args.token_file.as_deref())?;
    let http = pg_upstream::http_client(concat!("poolgate/", env!("CARGO_PKG_VERSION")))
        .context("building the HTTP client")?;

    let mut start = json!({ "provider": args.provider.as_str() });
    if let Some(id) = &args.account {
        start["account_id"] = json!(id);
    }
    if !args.pools.is_empty() {
        start["pools"] = json!(args.pools);
    }
    let (socket, started, path) = match args.provider {
        pg_core::Provider::Anthropic => {
            let socket =
                tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.context("listening on 127.0.0.1")?;
            start["callback"] = json!({ "port": socket.local_addr()?.port() });
            let started: LoginStartResponse = call(&http, &server, &token, "/api/accounts/login/start", &start).await?;
            (socket, started, "/callback".to_owned())
        }
        pg_core::Provider::Codex => {
            let started: LoginStartResponse = call(&http, &server, &token, "/api/accounts/login/start", &start).await?;
            let (Some(port), Some(path)) = (started.callback_port, started.callback_path.clone()) else {
                cancel(&http, &server, &token, &started.login_id).await;
                bail!("the server named no callback port: is it an older poolgate?");
            };
            match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
                Ok(socket) => (socket, started, path),
                Err(e) => {
                    cancel(&http, &server, &token, &started.login_id).await;
                    if matches!(e.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied) {
                        bail!("port {port} is in use (a running `codex login` holds it)");
                    }
                    return Err(e).with_context(|| format!("listening on 127.0.0.1:{port}"));
                }
            }
        }
    };
    let port = socket.local_addr()?.port();
    let browser_url = match (&started.browser_url, args.provider) {
        (Some(url), _) => url.clone(),
        (None, pg_core::Provider::Codex) => started.authorize_url.clone(),
        (None, pg_core::Provider::Anthropic) => {
            cancel(&http, &server, &token, &started.login_id).await;
            bail!("the server answered without a browser URL: is it an older poolgate?");
        }
    };
    let state = url::Url::parse(&browser_url)
        .ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == "state").map(|(_, v)| v.into_owned()))
        .context("the browser URL carries no state")?;

    let (arrivals, mut arrived) = mpsc::channel(4);
    let app = Router::new()
        .route(&path, any(callback))
        .fallback(|| async { page::not_found() })
        .with_state(std::sync::Arc::new(Ctx { state, arrivals }));
    let (stop, stop_rx) = watch::channel(false);
    // `localhost` in the redirect may resolve to ::1 first: the same port there serves too.
    if let Ok(v6) = tokio::net::TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
        let (app, mut stop_rx) = (app.clone(), stop_rx.clone());
        tokio::spawn(async move {
            let shutdown = async move { crate::stopped(&mut stop_rx).await };
            if let Err(e) = axum::serve(v6, app).with_graceful_shutdown(shutdown).await {
                tracing::debug!(error = %e, "callback listener on [::1] ended with an error");
            }
        });
    }
    let mut stop_rx = stop_rx;
    let server_task = tokio::spawn(async move {
        let shutdown = async move { crate::stopped(&mut stop_rx).await };
        axum::serve(socket, app).with_graceful_shutdown(shutdown).await
    });

    println!("Sign in with this address, in a browser on this machine:\n\n  {browser_url}\n");
    if !args.no_browser
        && let Err(e) = open_browser(&browser_url)
    {
        println!("The browser could not be opened ({e}): open the address above yourself.");
    }
    println!("Waiting for the browser (at most {} minutes)...", CALLBACK_WAIT.as_secs() / 60);

    let callback_url = |query: &str| format!("http://localhost:{port}{path}?{query}");
    let outcome = match tokio::time::timeout(CALLBACK_WAIT, arrived.recv()).await {
        Err(_) => {
            cancel(&http, &server, &token, &started.login_id).await;
            Err(anyhow::anyhow!("no sign-in came back within {} minutes", CALLBACK_WAIT.as_secs() / 60))
        }
        Ok(None) => {
            cancel(&http, &server, &token, &started.login_id).await;
            Err(anyhow::anyhow!("the callback listener stopped"))
        }
        Ok(Some(Arrival::Refused { query, line })) => {
            // The server ends its side of the sign-in on the provider's refusal.
            let finish = json!({ "login_id": started.login_id, "code": callback_url(&query) });
            if let Err(e) = call::<AccountView>(&http, &server, &token, "/api/accounts/login/finish", &finish).await {
                tracing::debug!(error = %e, "the server answered the refusal");
            }
            Err(anyhow::anyhow!("the sign-in was refused: {line}"))
        }
        Ok(Some(Arrival::Code { query, answer })) => {
            let finish = json!({ "login_id": started.login_id, "code": callback_url(&query) });
            let result: anyhow::Result<AccountView> =
                call(&http, &server, &token, "/api/accounts/login/finish", &finish).await;
            let shown = match &result {
                Ok(view) => page::success(&view.account.name),
                Err(e) => match e.downcast_ref::<ApiFailure>() {
                    Some(f) => page::failure(f.status, &f.body),
                    None => page::page(StatusCode::BAD_GATEWAY, false, "Sign-in failed", &e.to_string()),
                },
            };
            let _ = answer.send(shown);
            result
        }
    };
    let _ = stop.send(true);
    match tokio::time::timeout(Duration::from_secs(5), server_task).await {
        Ok(Ok(Err(e))) => tracing::debug!(error = %e, "callback listener ended with an error"),
        Ok(Err(e)) => tracing::debug!(error = %e, "callback listener task failed"),
        _ => {}
    }
    let view = outcome?;
    println!("Signed in: account \"{}\" ({}).", view.account.name, view.account.id);
    Ok(())
}

async fn callback(State(ctx): State<std::sync::Arc<Ctx>>, method: Method, RawQuery(query): RawQuery) -> Response {
    if method != Method::GET {
        return page::method_not_allowed();
    }
    let query = query.unwrap_or_default();
    let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    // The state comes first: a request that is not this sign-in's changes nothing.
    if params.get("state").is_none_or(|s| *s != ctx.state) {
        return page::wrong_state();
    }
    if let Some(error) = params.get("error").filter(|e| !e.is_empty()) {
        let line = page::provider_line(error, params.get("error_description").map(String::as_str));
        let body = crate::login::provider_refusal(&line).body();
        let _ = ctx.arrivals.send(Arrival::Refused { query, line }).await;
        return page::failure(StatusCode::BAD_REQUEST, &body);
    }
    if params.get("code").is_none_or(|c| c.is_empty()) {
        return page::no_code();
    }
    let (answer, answered) = oneshot::channel();
    if ctx.arrivals.send(Arrival::Code { query, answer }).await.is_err() {
        return page::page(StatusCode::GONE, false, "Sign-in over", "This sign-in is already over.");
    }
    answered
        .await
        .unwrap_or_else(|_| page::page(StatusCode::GONE, false, "Sign-in over", "This sign-in is already over."))
}

/// The admin token: the trimmed content of `token_file`, else `POOLGATE_ADMIN_TOKEN`.
fn admin_token(token_file: Option<&std::path::Path>) -> anyhow::Result<String> {
    let token = match token_file {
        Some(path) => {
            std::fs::read_to_string(path).with_context(|| format!("reading the token file {}", path.display()))?
        }
        None => {
            std::env::var(TOKEN_VAR).with_context(|| format!("no admin token: pass --token-file or set {TOKEN_VAR}"))?
        }
    };
    let token = token.trim().to_owned();
    if token.is_empty() {
        bail!("the admin token is empty");
    }
    Ok(token)
}

/// The admin base URL without its trailing slash; http or https only. Over http the admin
/// token travels in clear, so http is refused unless the host is on this machine or a
/// private network (`plain_http::is_private_host`), or `insecure_http` is set.
fn admin_base(server: &str, insecure_http: bool) -> anyhow::Result<String> {
    let base = server.trim().trim_end_matches('/');
    let url = url::Url::parse(base).with_context(|| format!("--server {base:?} is not a URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("--server must be an http:// or https:// address, e.g. http://192.168.1.10:8081");
    }
    if !insecure_http && crate::plain_http::is_public_http(&url) {
        bail!(crate::plain_http::refusal("--server", "the admin token"));
    }
    Ok(base.to_owned())
}

/// An admin API refusal, kept whole so the browser page can say why.
#[derive(Debug)]
struct ApiFailure {
    status: StatusCode,
    body: ApiErrorBody,
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.body.code[..], &self.body.signed_in_as) {
            ("account_mismatch", Some(other)) => write!(
                f,
                "the browser was signed in to account \"{}\", not the one to sign in again; that account's credentials were \
                 renewed. Switch accounts in the browser and run this again",
                other.name
            ),
            ("account_mismatch", None) => write!(
                f,
                "the browser was signed in to an account poolgate does not know, not the one to sign in again; nothing was \
                 stored. Switch accounts in the browser and run this again"
            ),
            ("unauthorized", _) => write!(f, "the server refused the admin token"),
            _ => write!(f, "the server answered {} {}: {}", self.status.as_u16(), self.body.code, self.body.message),
        }
    }
}

impl std::error::Error for ApiFailure {}

/// POSTs `body` to the admin API and reads the answer as `T`.
async fn call<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    server: &str,
    token: &str,
    path: &str,
    body: &serde_json::Value,
) -> anyhow::Result<T> {
    let res = http
        .post(format!("{server}{path}"))
        .bearer_auth(token)
        .json(body)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .with_context(|| format!("reaching {server}"))?;
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let text = res.text().await.with_context(|| format!("reading the answer of {path}"))?;
    if status.is_success() {
        return serde_json::from_str(&text).with_context(|| format!("the answer of {path} is not what poolgate sends"));
    }
    match serde_json::from_str::<ApiError>(&text) {
        Ok(e) => Err(ApiFailure { status, body: e.error }.into()),
        Err(_) => bail!("the server answered {} to {path}", status.as_u16()),
    }
}

/// Asks the server to end the pending sign-in `login_id`, so it does not hold a slot until
/// it expires. A failure only goes to the debug log: the sign-in expires anyway.
async fn cancel(http: &reqwest::Client, server: &str, token: &str, login_id: &str) {
    let sent = http
        .delete(format!("{server}/api/accounts/login/{login_id}"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(30))
        .send()
        .await;
    match sent {
        Ok(res) if res.status().is_success() => {}
        Ok(res) => tracing::debug!(status = res.status().as_u16(), "the server did not cancel the sign-in"),
        Err(e) => tracing::debug!(error = %e, "the sign-in could not be cancelled"),
    }
}

/// Opens `url` in the system browser. The URL is one argument of the program, never part
/// of a shell line.
fn open_browser(url: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_base_urls() {
        assert_eq!(admin_base(" http://10.0.0.5:8081/ ", false).unwrap(), "http://10.0.0.5:8081");
        assert_eq!(
            admin_base("https://gateway.example.org/poolgate", false).unwrap(),
            "https://gateway.example.org/poolgate"
        );
        assert!(admin_base("10.0.0.5:8081", false).is_err());
        assert!(admin_base("ftp://host", false).is_err());
        assert!(admin_base("ftp://host", true).is_err(), "--insecure-http allows http, nothing else");
    }

    #[test]
    fn plain_http_is_for_this_machine_and_private_networks() {
        for ok in [
            "http://127.0.0.1:8081",
            "http://localhost:8081",
            "http://[::1]:8081",
            "http://10.1.2.3:8081",
            "http://172.16.0.1:8081",
            "http://172.31.255.254:8081",
            "http://192.168.1.10:8081",
            "http://100.64.0.1:8081",
            "http://100.127.255.254:8081",
            "http://169.254.10.10:8081",
            "http://[fd12::1]:8081",
            "http://[fc00::1]:8081",
            "http://[fe80::1]:8081",
            "http://[::ffff:192.168.1.10]:8081",
            "http://homeserver:8081",
            "http://HOMESERVER.:8081",
            "http://homeserver.local:8081",
            "http://homeserver.lan:8081",
            "http://x.home.arpa:8081",
            "http://homeserver.internal:8081",
            "https://gateway.example.org",
            "https://203.0.113.5:8443",
        ] {
            assert!(admin_base(ok, false).is_ok(), "{ok}");
        }
        for refused in [
            "http://172.32.0.1:8081",
            "http://172.15.255.255:8081",
            "http://100.128.0.1:8081",
            "http://100.63.255.255:8081",
            "http://11.0.0.1:8081",
            "http://203.0.113.5:8081",
            "http://[2001:db8::1]:8081",
            "http://gateway.example.org:8081",
            "http://homeserver.local.example.org:8081",
        ] {
            let e = admin_base(refused, false).unwrap_err().to_string();
            assert!(e.contains("would cross the network in clear") && e.contains("--insecure-http"), "{refused}: {e}");
            assert!(!e.contains(refused), "{e}");
            assert_eq!(admin_base(refused, true).unwrap(), refused, "{refused} with --insecure-http");
        }
    }

    #[test]
    fn the_token_file_is_trimmed_and_must_not_be_empty() {
        let folder = crate::test_dir::TestDir::new("login-token");
        let dir = folder.path();
        let file = dir.join("token");
        std::fs::write(&file, "  pga_example \n").unwrap();
        assert_eq!(admin_token(Some(&file)).unwrap(), "pga_example");
        std::fs::write(&file, " \n").unwrap();
        assert!(admin_token(Some(&file)).is_err());
        assert!(admin_token(Some(&dir.join("missing"))).is_err());
    }
}
