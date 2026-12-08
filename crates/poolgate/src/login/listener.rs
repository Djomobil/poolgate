//! The loopback listener of a sign-in with callback `"server"`: it serves `GET <path>`
//! (`/callback` for Anthropic, `/auth/callback` for Codex) for the browser the authorize
//! page redirects, and nothing else.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use axum::routing::any;
use http::Method;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use super::page;
use crate::state::Shared;

struct Ctx {
    st: Shared,
    login_id: String,
    state: String,
}

/// What a listener serves: the sign-in, its state and the callback path.
pub(super) struct Target {
    pub login_id: String,
    pub state: String,
    pub path: String,
}

/// Serves the callback on each socket until `stop` is set or dropped, or `ttl` has passed.
/// Every socket task holds a clone of `open`: its receiver yields `None` once they are all
/// closed and the port is free again.
pub(super) fn spawn(
    st: Shared,
    target: Target,
    sockets: Vec<TcpListener>,
    stop: watch::Receiver<bool>,
    open: mpsc::Sender<()>,
    ttl: Duration,
) {
    let ctx = Arc::new(Ctx { st, login_id: target.login_id, state: target.state });
    let app = Router::new().route(&target.path, any(callback)).fallback(not_found).with_state(ctx);
    for socket in sockets {
        let (app, mut stop, open) = (app.clone(), stop.clone(), open.clone());
        tokio::spawn(async move {
            let shutdown = async move {
                tokio::select! {
                    () = crate::stopped(&mut stop) => {}
                    () = tokio::time::sleep(ttl) => {}
                }
            };
            if let Err(e) = axum::serve(socket, app).with_graceful_shutdown(shutdown).await {
                tracing::warn!(error = %e, "sign-in callback listener failed");
            }
            drop(open);
        });
    }
}

async fn not_found() -> Response {
    page::not_found()
}

async fn callback(State(ctx): State<Arc<Ctx>>, method: Method, RawQuery(query): RawQuery) -> Response {
    if method != Method::GET {
        return page::method_not_allowed();
    }
    let params: HashMap<String, String> =
        url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()).into_owned().collect();
    // The state comes first: a request that is not this sign-in's changes nothing.
    if params.get("state").is_none_or(|s| *s != ctx.state) {
        return page::wrong_state();
    }
    let outcome = if let Some(error) = params.get("error").filter(|e| !e.is_empty()) {
        let line = page::provider_line(error, params.get("error_description").map(String::as_str));
        super::refuse(&ctx.st, &ctx.login_id, super::provider_refusal(&line)).await
    } else if let Some(code) = params.get("code").filter(|c| !c.is_empty()) {
        super::complete_from_listener(&ctx.st, &ctx.login_id, code).await
    } else {
        return page::no_code();
    };
    match outcome {
        Ok(done) => page::success(&done.view.account.name),
        Err(e) => page::failure(e.status(), &e.body()),
    }
}
