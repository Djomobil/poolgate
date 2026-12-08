use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use base64::Engine as _;
use pg_upstream::{
    Endpoints, Error, Forwarder, OAuth, PendingLogin, UpstreamAuth, UpstreamTarget, client_response_headers,
    http_client, target_request_headers, upstream_request_headers,
};
use serde_json::{Value, json};
use sha2::Digest as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const UA: &str = "poolgate-test/9.9";

#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Seen>>);

impl Recorder {
    fn all(&self) -> Vec<Seen> {
        self.0.lock().unwrap().clone()
    }
}

async fn record(state: &Recorder, req: Request) -> Seen {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let seen = Seen { method: parts.method, uri: parts.uri, headers: parts.headers, body };
    state.0.lock().unwrap().push(seen.clone());
    seen
}

fn json_response(status: StatusCode, v: Value) -> Response {
    (status, [("content-type", "application/json")], v.to_string()).into_response()
}

async fn token(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    let seen = record(&rec, req).await;
    let b: Value = serde_json::from_slice(&seen.body).unwrap();
    let ok = |access: &str, refresh: &str| {
        json_response(
            StatusCode::OK,
            json!({"access_token": access, "refresh_token": refresh, "expires_in": 28800, "scope": "user:inference user:profile"}),
        )
    };
    match b["grant_type"].as_str().unwrap() {
        "authorization_code" => match b["code"].as_str().unwrap() {
            "good" => ok("acc-1", "ref-1"),
            _ => json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_grant", "error_description": "Invalid authorization code"}),
            ),
        },
        "refresh_token" => match b["refresh_token"].as_str().unwrap() {
            "ref-1" => ok("acc-2", "ref-2"),
            "proxy" => (StatusCode::BAD_REQUEST, "<html>blocked by proxy</html>").into_response(),
            "busy" => (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "42")], "{}").into_response(),
            "stall" => {
                tokio::time::sleep(Duration::from_secs(30)).await;
                ok("late", "late")
            }
            "boom" => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"oops": "sk-ant-ort01-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"}),
            ),
            _ => json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_grant", "error_description": "Refresh token not found or invalid"}),
            ),
        },
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn profile(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    let seen = record(&rec, req).await;
    match seen.headers.get("authorization").and_then(|v| v.to_str().ok()) {
        Some("Bearer acc-1") => json_response(
            StatusCode::OK,
            json!({
                "account": {"uuid": "11111111-2222-3333-4444-555555555555", "email": "a@example.test", "display_name": "A"},
                "organization": {"uuid": "org-1", "name": "Org", "organization_type": "claude_max", "rate_limit_tier": "default_claude_max_20x"}
            }),
        ),
        Some("Bearer stall") => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            StatusCode::OK.into_response()
        }
        Some("Bearer noid") => json_response(StatusCode::OK, json!({"account": {"email": "x@example.test"}})),
        _ => json_response(
            StatusCode::UNAUTHORIZED,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "bad token"}}),
        ),
    }
}

async fn usage(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    let seen = record(&rec, req).await;
    match seen.headers.get("authorization").and_then(|v| v.to_str().ok()) {
        Some("Bearer max") => json_response(
            StatusCode::OK,
            json!({
                "five_hour": null,
                "seven_day": {"utilization": 16.0, "resets_at": "2026-12-08T04:00:00+00:00"},
                "seven_day_sonnet": null,
                "limits": [
                    {"kind": "weekly", "group": "weekly", "percent": 16, "resets_at": "2026-12-08T04:00:00+00:00"},
                    {"kind": "weekly_scoped", "group": "weekly", "percent": 40, "resets_at": 1_796_742_000,
                     "scope": {"model": {"display_name": "Fable"}}}
                ],
                "extra_usage": {"is_enabled": false}
            }),
        ),
        Some("Bearer pro") => json_response(
            StatusCode::OK,
            json!({
                "five_hour": {"utilization": 55, "resets_at": 1_796_400_000},
                "seven_day": {"utilization": 20, "resets_at": 1_796_742_000_000i64},
                "limits": [{"kind": "session", "group": "session", "percent": 55}]
            }),
        ),
        Some("Bearer refused") => json_response(
            StatusCode::FORBIDDEN,
            json!({"type": "error", "error": {"type": "permission_error", "message": "OAuth token does not meet scope requirement",
                   "details": {"error_code": "oauth_scope_insufficient"}}}),
        ),
        Some("Bearer busy") => (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "7")], "{}").into_response(),
        Some("Bearer html") => (StatusCode::OK, "<html>captive portal</html>").into_response(),
        Some("Bearer stall") => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            StatusCode::OK.into_response()
        }
        _ => json_response(
            StatusCode::UNAUTHORIZED,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid bearer"}}),
        ),
    }
}

async fn echo(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    record(&rec, req).await;
    let mut h = HeaderMap::new();
    h.insert("content-type", HeaderValue::from_static("application/json"));
    h.insert("anthropic-ratelimit-unified-status", HeaderValue::from_static("allowed"));
    (StatusCode::OK, h, r#"{"ok":true}"#).into_response()
}

async fn serve() -> (String, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    let app = Router::new()
        .route("/v1/oauth/token", post(token))
        .route("/api/oauth/profile", get(profile))
        .route("/api/oauth/usage", get(usage))
        .fallback(any(echo))
        .with_state(rec.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rec)
}

fn oauth(base: &str) -> OAuth {
    OAuth::new(Endpoints::mock(base), http_client(UA).unwrap())
}

#[test]
fn endpoints_mock_keeps_client_identity() {
    let real = Endpoints::anthropic();
    let mock = Endpoints::mock("http://127.0.0.1:9/");
    assert_eq!(real.api_base, "https://api.anthropic.com");
    assert_eq!(mock.api_base, "http://127.0.0.1:9");
    assert_eq!(mock.token_url, "http://127.0.0.1:9/v1/oauth/token");
    assert_eq!(mock.authorize_url, "http://127.0.0.1:9/oauth/authorize");
    assert_eq!(mock.profile_url, "http://127.0.0.1:9/api/oauth/profile");
    assert_eq!(mock.usage_url, "http://127.0.0.1:9/api/oauth/usage");
    assert_eq!(real.usage_url, "https://api.anthropic.com/api/oauth/usage");
    assert_eq!((mock.redirect_uri, mock.client_id, mock.scopes), (real.redirect_uri, real.client_id, real.scopes));
}

#[test]
fn authorize_url_carries_every_parameter() {
    let o = oauth("http://127.0.0.1:9");
    let p = o.begin();
    let ep = Endpoints::mock("http://127.0.0.1:9");
    let url = url::Url::parse(&p.authorize_url).unwrap();
    assert_eq!(url.path(), "/oauth/authorize");
    let q: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(q["code"], "true");
    assert_eq!(q["client_id"], ep.client_id);
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["redirect_uri"], ep.redirect_uri);
    assert_eq!(q["scope"], ep.scopes.join(" "));
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["state"], p.state);
    let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(p.verifier.as_bytes()));
    assert_eq!(q["code_challenge"], expected);
    assert_eq!(p.verifier.len(), 43);
    assert_ne!(o.begin().state, p.state);
}

#[test]
fn loopback_sign_in_has_two_urls_with_one_challenge_and_state() {
    let o = oauth("http://127.0.0.1:9");
    assert_eq!((o.begin().browser_url, o.begin().loopback_port), (None, None));
    let p = o.begin_loopback(53682);
    assert_eq!(p.loopback_port, Some(53682));
    let pairs = |u: &str| -> Vec<(String, String)> { url::Url::parse(u).unwrap().query_pairs().into_owned().collect() };
    let code_page = pairs(&p.authorize_url);
    let browser = pairs(p.browser_url.as_deref().unwrap());
    assert_eq!(code_page.len(), browser.len());
    for ((ka, va), (kb, vb)) in code_page.iter().zip(&browser) {
        assert_eq!(ka, kb, "same parameters in the same order");
        if ka == "redirect_uri" {
            assert_eq!(va, &Endpoints::anthropic().redirect_uri);
            assert_eq!(vb, "http://localhost:53682/callback");
        } else {
            assert_eq!(va, vb, "{ka}");
        }
    }
    assert!(code_page.contains(&("state".into(), p.state.clone())));
}

#[tokio::test]
async fn exchange_names_the_redirect_the_code_was_issued_for() {
    let (base, rec) = serve().await;
    let o = oauth(&base);
    let p = o.begin_loopback(40000);
    let grant = o.exchange(&p, "good", pg_upstream::RedirectKind::Loopback, 10).await.unwrap();
    assert_eq!(grant.credentials.access_token, "acc-1");
    let b: Value = serde_json::from_slice(&rec.all()[0].body).unwrap();
    assert_eq!(
        (b["redirect_uri"].as_str(), b["state"].as_str()),
        (Some("http://localhost:40000/callback"), Some(p.state.as_str()))
    );
    o.exchange(&p, "good", pg_upstream::RedirectKind::CodePage, 10).await.unwrap();
    let b: Value = serde_json::from_slice(&rec.all()[1].body).unwrap();
    assert_eq!(b["redirect_uri"], Endpoints::anthropic().redirect_uri);

    let paste_only = o.begin();
    let err = o.exchange(&paste_only, "good", pg_upstream::RedirectKind::Loopback, 10).await.unwrap_err();
    assert!(matches!(err, Error::BadCode(_)), "{err:?}");
    assert_eq!(rec.all().len(), 2);
}

#[tokio::test]
async fn exchange_success_and_user_agent() {
    let (base, rec) = serve().await;
    let o = oauth(&base);
    let p = o.begin();
    let creds = o.finish(&p, &format!("  good#{}\n", p.state), 1000).await.unwrap().credentials;
    assert_eq!(creds.access_token, "acc-1");
    assert_eq!(creds.refresh_token, "ref-1");
    assert_eq!(creds.expires_at, 1000 + 28800);
    assert_eq!(creds.scopes, vec!["user:inference", "user:profile"]);
    let seen = rec.all();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].headers["user-agent"], UA);
    let b: Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(b["grant_type"], "authorization_code");
    assert_eq!(b["code"], "good");
    assert_eq!(b["state"], p.state);
    assert_eq!(b["code_verifier"], p.verifier);
    assert_eq!(b["redirect_uri"], Endpoints::anthropic().redirect_uri);
    assert_eq!(b["client_id"], Endpoints::anthropic().client_id);
}

#[tokio::test]
async fn wrong_state_or_shape_is_bad_code_without_network() {
    let (base, rec) = serve().await;
    let o = oauth(&base);
    let p = o.begin();
    for pasted in ["good#not-the-state", "good", "#", &format!("#{}", p.state), "good#"] {
        let err = o.finish(&p, pasted, 0).await.unwrap_err();
        assert!(matches!(err, Error::BadCode(_)), "{pasted}: {err:?}");
        assert!(!err.to_string().contains(&p.verifier));
    }
    assert!(rec.all().is_empty());
}

#[tokio::test]
async fn refused_grants_are_invalid_grant() {
    let (base, _rec) = serve().await;
    let o = oauth(&base);
    let p: PendingLogin = o.begin();
    let err = o.finish(&p, &format!("bad#{}", p.state), 0).await.unwrap_err();
    assert!(matches!(&err, Error::InvalidGrant(m) if m.contains("invalid_grant")), "{err:?}");
    let err = o.refresh("dead", 0).await.unwrap_err();
    assert!(matches!(&err, Error::InvalidGrant(m) if m.contains("invalid_grant")), "{err:?}");
    assert!(!err.to_string().contains("dead"));
}

#[tokio::test]
async fn other_failures_are_status_without_tokens() {
    let (base, _rec) = serve().await;
    let err = oauth(&base).refresh("boom", 0).await.unwrap_err();
    match err {
        Error::Status { status, body, .. } => {
            assert_eq!(status, 500);
            assert!(!body.contains("ABCDEFGHIJKLMNOP"), "{body}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_400_without_invalid_grant_is_status() {
    let (base, _rec) = serve().await;
    let err = oauth(&base).refresh("proxy", 0).await.unwrap_err();
    assert!(matches!(err, Error::Status { status: 400, .. }), "{err:?}");
}

#[tokio::test]
async fn a_429_carries_its_retry_after() {
    let (base, _rec) = serve().await;
    let err = oauth(&base).refresh("busy", 0).await.unwrap_err();
    assert!(matches!(err, Error::Status { status: 429, retry_after_secs: Some(42), .. }), "{err:?}");
}

#[tokio::test]
async fn a_stalled_token_or_profile_call_times_out() {
    let (base, _rec) = serve().await;
    let o = oauth(&base).with_timeout(Duration::from_millis(300));
    let started = std::time::Instant::now();
    let err = o.refresh("stall", 0).await.unwrap_err();
    assert!(matches!(&err, Error::Http(e) if e.is_timeout()), "{err:?}");
    let err = o.profile("stall").await.unwrap_err();
    assert!(matches!(&err, Error::Http(e) if e.is_timeout()), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

#[tokio::test]
async fn refresh_returns_rotated_token() {
    let (base, rec) = serve().await;
    let creds = oauth(&base).refresh("ref-1", 50).await.unwrap().credentials;
    assert_eq!((creds.access_token.as_str(), creds.refresh_token.as_str()), ("acc-2", "ref-2"));
    assert_eq!(creds.expires_at, 50 + 28800);
    let seen = rec.all();
    assert_eq!(seen[0].headers["user-agent"], UA);
    let b: Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(
        b,
        json!({"grant_type": "refresh_token", "refresh_token": "ref-1", "client_id": Endpoints::anthropic().client_id})
    );
}

#[tokio::test]
async fn profile_parsing() {
    let (base, rec) = serve().await;
    let o = oauth(&base);
    let p = o.profile("acc-1").await.unwrap();
    assert_eq!(p.account_uuid, "11111111-2222-3333-4444-555555555555");
    assert_eq!(p.email.as_deref(), Some("a@example.test"));
    assert_eq!(p.display_name.as_deref(), Some("A"));
    assert_eq!(p.org_uuid.as_deref(), Some("org-1"));
    assert_eq!(p.org_name.as_deref(), Some("Org"));
    assert_eq!(p.tier.as_deref(), Some("default_claude_max_20x"));
    assert_eq!(rec.all()[0].headers["user-agent"], UA);

    assert!(matches!(o.profile("noid").await, Err(Error::Malformed(_))));
    assert!(matches!(o.profile("nope").await, Err(Error::Status { status: 401, .. })));
}

#[tokio::test]
async fn usage_probe_request_is_read_only_and_identifies_as_poolgate() {
    let (base, rec) = serve().await;
    oauth(&base).fetch_usage("max").await.unwrap();
    let seen = rec.all();
    assert_eq!(seen.len(), 1);
    let s = &seen[0];
    assert_eq!(s.method, Method::GET);
    assert_eq!(s.uri.path(), "/api/oauth/usage");
    assert_eq!(s.uri.query(), None, "no query string: banked resets are never asked for");
    assert!(s.body.is_empty());
    assert_eq!(s.headers["authorization"], "Bearer max");
    assert_eq!(s.headers["anthropic-beta"], "oauth-2025-04-20");
    assert_eq!(s.headers["accept"], "application/json");
    assert_eq!(s.headers["user-agent"], UA);
    let mut names: Vec<_> = s.headers.keys().map(|k| k.as_str().to_owned()).collect();
    names.sort();
    assert_eq!(names, vec!["accept", "anthropic-beta", "authorization", "host", "user-agent"]);
    assert!(!s.headers.contains_key("anthropic-version"));
}

#[tokio::test]
async fn usage_probe_maps_both_plan_shapes() {
    let (base, _rec) = serve().await;
    let o = oauth(&base);
    let max = o.fetch_usage("max").await.unwrap();
    assert_eq!(max.five_hour, None);
    let week = max.seven_day.unwrap();
    assert_eq!((week.utilization, week.resets_at), (Some(0.16), Some(1_796_702_400)));
    let fable = &max.scoped_weekly[pg_core::quota::FABLE_WEEKLY_BUCKET];
    assert_eq!((fable.utilization, fable.resets_at), (Some(0.4), Some(1_796_742_000)));
    assert!(max.limits_listed && !max.session_listed);

    let pro = o.fetch_usage("pro").await.unwrap();
    let five = pro.five_hour.unwrap();
    assert_eq!((five.utilization, five.resets_at), (Some(0.55), Some(1_796_400_000)));
    assert_eq!(pro.seven_day.unwrap().resets_at, Some(1_796_742_000), "milliseconds read as such");
    assert!(pro.scoped_weekly.is_empty());
    assert!(pro.limits_listed && pro.session_listed);
}

#[tokio::test]
async fn usage_probe_failures_keep_the_upstream_status() {
    let (base, _rec) = serve().await;
    let o = oauth(&base);
    match o.fetch_usage("refused").await.unwrap_err() {
        Error::Status { status: 403, body, .. } => assert!(body.contains("oauth_scope_insufficient"), "{body}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(o.fetch_usage("nope").await, Err(Error::Status { status: 401, .. })));
    assert!(matches!(o.fetch_usage("busy").await, Err(Error::Status { status: 429, retry_after_secs: Some(7), .. })));
    assert!(matches!(o.fetch_usage("html").await, Err(Error::Malformed(_))));

    let started = std::time::Instant::now();
    let err = o.with_timeout(Duration::from_millis(300)).fetch_usage("stall").await.unwrap_err();
    assert!(matches!(&err, Error::Http(e) if e.is_timeout()), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(pg_upstream::USAGE_TIMEOUT, Duration::from_secs(20));
}

fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    h
}

#[test]
fn request_header_filtering() {
    let client = hm(&[
        ("authorization", "Bearer client"),
        ("x-api-key", "k"),
        ("cookie", "c=1"),
        ("proxy-authorization", "p"),
        ("connection", "keep-alive, X-Secret-Hop"),
        ("x-secret-hop", "1"),
        ("keep-alive", "timeout=5"),
        ("te", "trailers"),
        ("transfer-encoding", "chunked"),
        ("upgrade", "h2c"),
        ("proxy-connection", "keep-alive"),
        ("accept-encoding", "gzip"),
        ("host", "poolgate:8080"),
        ("content-length", "12"),
        ("forwarded", "for=203.0.113.9"),
        ("via", "1.1 x"),
        ("x-real-ip", "203.0.113.9"),
        ("x-forwarded-for", "203.0.113.9"),
        ("x-forwarded-proto", "http"),
        ("true-client-ip", "203.0.113.9"),
        ("cdn-loop", "cloudflare"),
        ("cf-connecting-ip", "203.0.113.9"),
        ("cf-ray", "abc-CDG"),
        ("fly-client-ip", "203.0.113.9"),
        ("fly-request-id", "r1"),
        ("x-vercel-id", "cdg1::abc"),
        ("x-vercel-forwarded-for", "203.0.113.9"),
        ("x-forwarded", "for=203.0.113.9"),
        ("x-original-forwarded-for", "203.0.113.9"),
        ("x-client-ip", "203.0.113.9"),
        ("x-cluster-client-ip", "203.0.113.9"),
        ("fastly-client-ip", "203.0.113.9"),
        ("x-azure-clientip", "203.0.113.9"),
        ("x-azure-socketip", "203.0.113.9"),
        ("x-envoy-external-address", "203.0.113.9"),
        ("x-arr-clientip", "203.0.113.9"),
        ("tailscale-user-login", "owner@example.org"),
        ("tailscale-user-name", "Owner"),
        ("tailscale-user-profile-pic", "https://example.org/p.png"),
        ("x-cfg-unrelated", "kept"),
        ("anthropic-version", "2023-06-01"),
        ("anthropic-beta", "a"),
        ("anthropic-beta", "b"),
        ("x-claude-code-session-id", "s1"),
        ("user-agent", "claude-cli/2.0"),
        ("content-type", "application/json"),
    ]);
    let out = upstream_request_headers(&client, "acc");
    let auth: Vec<_> = out.get_all("authorization").iter().collect();
    assert_eq!(auth, vec!["Bearer acc"]);
    for gone in [
        "x-api-key",
        "cookie",
        "proxy-authorization",
        "connection",
        "x-secret-hop",
        "keep-alive",
        "te",
        "transfer-encoding",
        "upgrade",
        "proxy-connection",
        "host",
        "content-length",
        "forwarded",
        "via",
        "x-real-ip",
        "x-forwarded-for",
        "x-forwarded-proto",
        "true-client-ip",
        "cdn-loop",
        "cf-connecting-ip",
        "cf-ray",
        "fly-client-ip",
        "fly-request-id",
        "x-vercel-id",
        "x-vercel-forwarded-for",
        "x-forwarded",
        "x-original-forwarded-for",
        "x-client-ip",
        "x-cluster-client-ip",
        "fastly-client-ip",
        "x-azure-clientip",
        "x-azure-socketip",
        "x-envoy-external-address",
        "x-arr-clientip",
        "tailscale-user-login",
        "tailscale-user-name",
        "tailscale-user-profile-pic",
    ] {
        assert!(!out.contains_key(gone), "{gone} kept");
    }
    assert_eq!(out["x-cfg-unrelated"], "kept", "only the named prefixes are dropped");
    let betas: Vec<_> = out.get_all("anthropic-beta").iter().collect();
    assert_eq!(betas, vec!["a", "b"]);
    assert_eq!(out["anthropic-version"], "2023-06-01");
    assert_eq!(out["x-claude-code-session-id"], "s1");
    assert_eq!(out["user-agent"], "claude-cli/2.0");
    assert_eq!(out["content-type"], "application/json");
    assert_eq!(out.get_all("accept-encoding").iter().collect::<Vec<_>>(), vec!["identity"], "the client's is replaced");
    assert_eq!(out.len(), 9);
}

#[test]
fn response_header_filtering() {
    let up = hm(&[
        ("connection", "close, x-hop"),
        ("x-hop", "1"),
        ("keep-alive", "timeout=5"),
        ("transfer-encoding", "chunked"),
        ("content-length", "10"),
        ("content-type", "text/event-stream"),
        ("anthropic-ratelimit-unified-status", "allowed"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
        ("set-cookie", "a=1"),
        ("set-cookie", "b=2"),
        ("request-id", "req_1"),
        ("x-should-retry", "false"),
    ]);
    let out = client_response_headers(&up);
    for gone in ["connection", "x-hop", "keep-alive", "transfer-encoding", "content-length"] {
        assert!(!out.contains_key(gone), "{gone} kept");
    }
    let cookies: Vec<_> = out.get_all("set-cookie").iter().collect();
    assert_eq!(cookies, vec!["a=1", "b=2"]);
    assert_eq!(out["anthropic-ratelimit-unified-5h-utilization"], "0.42");
    assert_eq!(out["x-should-retry"], "false");
    assert_eq!(out.len(), 7);
}

fn forwarder() -> Forwarder {
    Forwarder::new(http_client(UA).unwrap())
}

/// An anthropic oauth target on `base` with bearer `token`.
fn bearer(base: &str, token: &str) -> UpstreamTarget {
    UpstreamTarget { base: base.to_owned(), auth: UpstreamAuth::Bearer(token.to_owned()) }
}

#[tokio::test]
async fn send_injects_bearer_and_keeps_query_and_body() {
    let (base, rec) = serve().await;
    let headers = hm(&[
        ("authorization", "Bearer laptop"),
        ("x-api-key", "laptop-key"),
        ("anthropic-beta", "x"),
        ("anthropic-beta", "y"),
        ("content-type", "application/json"),
        ("user-agent", "claude-cli/2.0"),
    ]);
    let body = Bytes::from_static(b"{\"model\":\"m\",\"metadata\":{\"user_id\":\"{\\\"a\\\":1}\"}}\x00\xff");
    let res = forwarder()
        .send(Method::POST, "/v1/messages?beta=true&x=a%20b", &headers, body.clone(), &bearer(&base, "acc-9"))
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["anthropic-ratelimit-unified-status"], "allowed");
    let seen = &rec.all()[0];
    assert_eq!(seen.method, Method::POST);
    assert_eq!(seen.uri.path(), "/v1/messages");
    assert_eq!(seen.uri.query(), Some("beta=true&x=a%20b"));
    assert_eq!(seen.body, body);
    let auth: Vec<_> = seen.headers.get_all("authorization").iter().collect();
    assert_eq!(auth, vec!["Bearer acc-9"]);
    assert!(!seen.headers.contains_key("x-api-key"));
    let betas: Vec<_> = seen.headers.get_all("anthropic-beta").iter().collect();
    assert_eq!(betas, vec!["x", "y"]);
    assert_eq!(seen.headers["user-agent"], "claude-cli/2.0");
}

#[tokio::test]
async fn send_adds_only_transport_headers_to_a_bare_request() {
    let (base, rec) = serve().await;
    let res = forwarder()
        .send(Method::GET, "/v1/models", &HeaderMap::new(), Bytes::new(), &bearer(&base, "acc"))
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let seen = &rec.all()[0];
    let mut names: Vec<_> = seen.headers.keys().map(|k| k.as_str().to_owned()).collect();
    names.sort();
    // The client's own default User-Agent fills a request that names none; every forwarded
    // request asks for an uncompressed answer.
    assert_eq!(names, vec!["accept", "accept-encoding", "authorization", "host", "user-agent"], "{:?}", seen.headers);
    assert_eq!(seen.headers["user-agent"], UA);
    assert_eq!(seen.headers["accept-encoding"], "identity");
}

#[tokio::test]
async fn send_refuses_paths_off_origin_or_not_normal() {
    let f = forwarder();
    for path in [
        "v1/messages",
        "@evil.test/v1",
        "",
        ".evil.test/",
        ":8443/v1",
        "/v1/../api/oauth/profile",
        "/v1/%2e%2e/x",
        "/v1/./messages",
    ] {
        let err = f
            .send(Method::GET, path, &HeaderMap::new(), Bytes::new(), &bearer("http://127.0.0.1:9", "acc"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Malformed(_)), "{path}: {err:?}");
    }
}

#[tokio::test]
async fn send_returns_when_head_is_in() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
        }
        sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 5\r\n\r\n")
            .await
            .unwrap();
        sock.flush().await.unwrap();
        release_rx.await.unwrap();
        sock.write_all(b"hello").await.unwrap();
        sock.flush().await.unwrap();
    });
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        forwarder().send(Method::GET, "/v1/models", &HeaderMap::new(), Bytes::new(), &bearer(&base, "acc")),
    )
    .await
    .expect("send waited for the body")
    .unwrap();
    assert_eq!(res.status(), 200);
    release_tx.send(()).unwrap();
    assert_eq!(&res.bytes().await.unwrap()[..], b"hello");
}

#[test]
fn target_headers_set_only_the_credential() {
    let client = hm(&[
        ("authorization", "Bearer laptop"),
        ("x-api-key", "laptop"),
        ("chatgpt-account-id", "spoofed"),
        ("session-id", "s1"),
        ("user-agent", "codex_cli_rs/1.0"),
    ]);
    let out = target_request_headers(
        &client,
        &UpstreamAuth::ChatGpt { access_token: "at".into(), account_id: "acct-1".into() },
    )
    .unwrap();
    assert_eq!(out["authorization"], "Bearer at");
    assert_eq!(out.get_all("chatgpt-account-id").iter().collect::<Vec<_>>(), vec!["acct-1"]);
    assert_eq!((out["session-id"].to_str().unwrap(), out["user-agent"].to_str().unwrap()), ("s1", "codex_cli_rs/1.0"));
    assert!(!out.contains_key("x-api-key"));
    assert_eq!(out["accept-encoding"], "identity");
    assert_eq!(out.len(), 5);

    let out = target_request_headers(&client, &UpstreamAuth::XApiKey("sk-1".into())).unwrap();
    assert_eq!(out["x-api-key"], "sk-1");
    assert!(out["x-api-key"].is_sensitive());
    assert!(!out.contains_key("authorization"));
    assert_eq!(out["chatgpt-account-id"], "spoofed", "only a ChatGPT target drops the client's");
    assert_eq!(out.len(), 5);

    let out = target_request_headers(&client, &UpstreamAuth::Bearer("sk-or".into())).unwrap();
    assert_eq!(out["authorization"], "Bearer sk-or");
    assert!(!out.contains_key("x-api-key"));

    assert!(matches!(
        target_request_headers(
            &client,
            &UpstreamAuth::Bearer(
                "a
b"
                .into()
            )
        ),
        Err(Error::Malformed(_))
    ));
    assert!(!format!("{:?}", UpstreamAuth::XApiKey("sk-SECRET".into())).contains("SECRET"));
}

#[tokio::test]
async fn send_appends_the_path_under_a_base_with_a_path() {
    let (base, rec) = serve().await;
    let target = UpstreamTarget { base: format!("{base}/api"), auth: UpstreamAuth::Bearer("sk-or".into()) };
    let res = forwarder().send(Method::POST, "/v1/messages", &HeaderMap::new(), Bytes::new(), &target).await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(rec.all()[0].uri.path(), "/api/v1/messages");
    for path in ["/../v1/messages", "/v1/%2e%2e/x"] {
        let err = forwarder().send(Method::POST, path, &HeaderMap::new(), Bytes::new(), &target).await.unwrap_err();
        assert!(matches!(err, Error::Malformed(_)), "{path}: {err:?}");
    }
}

#[test]
fn targets_per_provider_and_kind() {
    use pg_core::{AccountKind, ApiKeyConfig, ApiVendor, AuthScheme, Provider};
    let ep = Endpoints::anthropic();
    let mut a: pg_core::Account = serde_json::from_value(json!({
        "id": "a", "name": "a", "account_uuid": "uuid-a", "pools": ["default"], "priority": 0, "enabled": true,
        "status": "ready", "quota": serde_json::to_value(pg_core::QuotaState::default()).unwrap(), "created_at": 0
    }))
    .unwrap();
    let t = UpstreamTarget::for_account(&ep, &a, "tok").unwrap();
    assert_eq!((t.base.as_str(), &t.auth), ("https://api.anthropic.com", &UpstreamAuth::Bearer("tok".into())));
    a.provider = Provider::Codex;
    let t = UpstreamTarget::for_account(&ep, &a, "tok").unwrap();
    assert_eq!(t.base, "https://chatgpt.com");
    assert_eq!(t.auth, UpstreamAuth::ChatGpt { access_token: "tok".into(), account_id: "uuid-a".into() });
    a.kind = AccountKind::ApiKey;
    assert!(UpstreamTarget::for_account(&ep, &a, "k").is_err());
    a.provider = Provider::Anthropic;
    assert!(UpstreamTarget::for_account(&ep, &a, "k").is_err(), "no configuration");
    a.api = Some(ApiKeyConfig {
        vendor: ApiVendor::Custom,
        upstream_base: "https://llm.example.test".into(),
        auth_scheme: AuthScheme::XApiKey,
        models: vec![],
        direct_models: vec![],
        model_map: Default::default(),
        strip_request_fields: vec![],
        prices: vec![],
        daily_cap_micros: 1,
    });
    let t = UpstreamTarget::for_account(&ep, &a, "k").unwrap();
    assert_eq!((t.base.as_str(), &t.auth), ("https://llm.example.test", &UpstreamAuth::XApiKey("k".into())));

    let body = Bytes::from_static(b"{\"model\":\"m\",\"metadata\":{}}");
    assert_eq!(pg_upstream::outgoing_body(&body, &a, None).unwrap(), body);
    a.api.as_mut().unwrap().strip_request_fields = vec!["metadata".into()];
    a.api.as_mut().unwrap().model_map = [("m".to_owned(), "vendor/m".to_owned())].into();
    assert_eq!(pg_upstream::outgoing_body(&body, &a, None).unwrap(), Bytes::from_static(b"{\"model\":\"vendor/m\"}"));
    let uuid = "11111111-2222-3333-4444-555555555555";
    let with_uuid = Bytes::from(format!(
        "{{\"model\":\"x\",\"metadata\":{{\"user_id\":\"{{\\\"account_uuid\\\":\\\"{uuid}\\\",\\\"session_id\\\":\\\"s\\\"}}\"}}}}"
    ));
    let slot = pg_core::body::AccountUuidSlot::find(&with_uuid);
    assert!(slot.is_some());
    a.account_uuid = "99999999-8888-7777-6666-555555555555".into();
    a.api.as_mut().unwrap().strip_request_fields.clear();
    assert_eq!(
        pg_upstream::outgoing_body(&with_uuid, &a, slot).unwrap(),
        with_uuid,
        "the uuid rewrite never reaches an API-key upstream"
    );
    assert_eq!(pg_upstream::response_head_timeout(&a), Duration::from_secs(120));
    a.kind = AccountKind::Oauth;
    a.provider = Provider::Codex;
    assert_eq!(pg_upstream::outgoing_body(&body, &a, None).unwrap(), body);
    assert_eq!(pg_upstream::response_head_timeout(&a), Duration::from_secs(300));
}

// ---------------------------------------------------------------- codex, OpenRouter, redirects

fn jwt(claims: Value) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!("{}.{}.", b64.encode(br#"{"alg":"none"}"#), b64.encode(claims.to_string()))
}

async fn codex_token(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    let seen = record(&rec, req).await;
    let b: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
    let id_token = jwt(
        json!({"email": "c@example.test", "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1", "chatgpt_plan_type": "plus"}}),
    );
    let refusal = |status: StatusCode, v: Value| json_response(status, v);
    match (b["grant_type"].as_str(), b["code"].as_str(), b["refresh_token"].as_str()) {
        (Some("authorization_code"), Some("good"), _) => json_response(
            StatusCode::OK,
            json!({"access_token": "cat-1", "refresh_token": "crt-1", "id_token": id_token, "expires_in": 600}),
        ),
        (Some("authorization_code"), _, _) => refusal(StatusCode::BAD_REQUEST, json!({"error": "invalid_grant"})),
        (Some("refresh_token"), _, Some("crt-1")) => {
            json_response(StatusCode::OK, json!({"access_token": "cat-2", "expires_in": 60}))
        }
        (Some("refresh_token"), _, Some("reused")) => refusal(
            StatusCode::UNAUTHORIZED,
            json!({"error": {"code": "refresh_token_reused", "message": "already used"}}),
        ),
        (Some("refresh_token"), _, Some("forbidden")) => {
            refusal(StatusCode::FORBIDDEN, json!({"error": "invalid_grant"}))
        }
        (Some("refresh_token"), _, Some("other400")) => {
            refusal(StatusCode::BAD_REQUEST, json!({"error": "invalid_request"}))
        }
        _ => refusal(StatusCode::INTERNAL_SERVER_ERROR, json!({"oops": "sk-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"})),
    }
}

async fn wham(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    let seen = record(&rec, req).await;
    if seen.headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer cat-1") {
        return json_response(StatusCode::UNAUTHORIZED, json!({"detail": "Unauthorized"}));
    }
    json_response(
        StatusCode::OK,
        json!({"plan_type": "plus", "rate_limit": {"primary_window": {"used_percent": 25, "limit_window_seconds": 604_800, "reset_at": 1_800_000_000}}}),
    )
}

async fn or_key(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    let seen = record(&rec, req).await;
    match seen.headers.get("authorization").and_then(|v| v.to_str().ok()) {
        Some("Bearer sk-or") => {
            json_response(StatusCode::OK, json!({"data": {"usage_daily": 1.5, "limit_remaining": null, "usage": 9}}))
        }
        Some("Bearer limited") => {
            json_response(StatusCode::OK, json!({"data": {"usage_daily": 0.25, "limit_remaining": 4.75}}))
        }
        Some("Bearer odd") => json_response(StatusCode::OK, json!({"data": {"usage": 1}})),
        _ => json_response(StatusCode::UNAUTHORIZED, json!({"error": {"code": 401, "message": "User not found."}})),
    }
}

async fn or_generation(State(rec): State<Arc<Recorder>>, req: Request) -> Response {
    let seen = record(&rec, req).await;
    match seen.uri.query() {
        Some("id=gen-1") => json_response(StatusCode::OK, json!({"data": {"id": "gen-1", "total_cost": 0.0123}})),
        Some("id=gen-pending") => {
            json_response(StatusCode::OK, json!({"data": {"id": "gen-pending", "total_cost": null}}))
        }
        Some("id=gen-busy") => (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "5")], "{}").into_response(),
        _ => json_response(StatusCode::NOT_FOUND, json!({"error": {"code": 404, "message": "Generation not found"}})),
    }
}

async fn serve_providers() -> (String, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    let app = Router::new()
        .route("/codex/oauth/token", post(codex_token))
        .route("/backend-api/wham/usage", get(wham))
        .route("/or/api/v1/key", get(or_key))
        .route("/or/api/v1/generation", get(or_generation))
        .fallback(any(echo))
        .with_state(rec.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rec)
}

fn codex(base: &str) -> pg_upstream::CodexAuth {
    pg_upstream::CodexAuth::new(pg_upstream::CodexEndpoints::mock(base), http_client(UA).unwrap())
}

fn json_keys(body: &[u8]) -> Vec<String> {
    let v: Value = serde_json::from_slice(body).unwrap();
    let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

#[tokio::test]
async fn codex_token_calls_send_exactly_the_oauth_fields() {
    let (base, rec) = serve_providers().await;
    let auth = codex(&base);
    let p = auth.begin();
    let grant = auth.exchange(&p, "good", 100).await.unwrap();
    assert_eq!(grant.grant.credentials.access_token, "cat-1");
    assert_eq!(grant.grant.credentials.expires_at, 700);
    assert_eq!(pg_upstream::codex_identity(grant.id_token.as_deref().unwrap()).unwrap().chatgpt_account_id, "acct-1");
    let refreshed = auth.refresh("crt-1", 100).await.unwrap();
    assert_eq!(
        (refreshed.grant.credentials.refresh_token.as_str(), refreshed.grant.credentials.expires_at),
        ("crt-1", 160)
    );

    let seen = rec.all();
    let exchange: Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(json_keys(&seen[0].body), ["client_id", "code", "code_verifier", "grant_type", "redirect_uri"]);
    assert_eq!(exchange["grant_type"], "authorization_code");
    assert_eq!(exchange["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
    assert_eq!(exchange["redirect_uri"], "http://localhost:1455/auth/callback");
    assert_eq!(exchange["code_verifier"], p.verifier.as_str());
    let refresh: Value = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(json_keys(&seen[1].body), ["client_id", "grant_type", "refresh_token"]);
    assert_eq!(
        (refresh["grant_type"].as_str(), refresh["refresh_token"].as_str()),
        (Some("refresh_token"), Some("crt-1"))
    );
    for s in &seen {
        assert_eq!((s.method.as_str(), s.uri.path()), ("POST", "/codex/oauth/token"));
        assert_eq!(s.headers["user-agent"], UA);
        assert_eq!(s.headers["content-type"], "application/json");
        assert_eq!(s.headers["accept"], "application/json");
        assert!(!s.headers.contains_key("originator"));
    }
}

#[tokio::test]
async fn codex_refusals_are_invalid_grant_only_for_a_dead_grant() {
    let (base, _) = serve_providers().await;
    let auth = codex(&base);
    let p = auth.begin();
    assert!(matches!(auth.exchange(&p, "bad", 0).await, Err(Error::InvalidGrant(_))));
    match auth.refresh("reused", 0).await.unwrap_err() {
        Error::InvalidGrant(reason) => assert_eq!(reason, "refresh_token_reused: already used"),
        e => panic!("{e:?}"),
    }
    assert!(matches!(auth.refresh("forbidden", 0).await, Err(Error::Status { status: 403, .. })));
    assert!(matches!(auth.refresh("other400", 0).await, Err(Error::Status { status: 400, .. })));
    match auth.refresh("boom", 0).await.unwrap_err() {
        Error::Status { status: 500, body, .. } => assert!(!body.contains("ABCDEFGHIJ"), "{body}"),
        e => panic!("{e:?}"),
    }
}

#[tokio::test]
async fn codex_usage_reading_sends_the_expected_headers() {
    let (base, rec) = serve_providers().await;
    let auth = codex(&base);
    let u = auth.fetch_usage("cat-1", "acct-1").await.unwrap();
    assert_eq!(u.plan_type.as_deref(), Some("plus"));
    assert_eq!(u.report.seven_day.as_ref().and_then(|w| w.utilization), Some(0.25));
    assert!(u.report.limits_listed && !u.report.session_listed);
    assert!(matches!(auth.fetch_usage("stale", "acct-1").await, Err(Error::Status { status: 401, .. })));
    let s = &rec.all()[0];
    assert_eq!((s.method.as_str(), s.uri.path()), ("GET", "/backend-api/wham/usage"));
    assert_eq!(s.headers["authorization"], "Bearer cat-1");
    assert_eq!(s.headers["chatgpt-account-id"], "acct-1");
    assert_eq!(s.headers["accept"], "application/json");
    assert_eq!(s.headers["user-agent"], UA);
    assert!(s.body.is_empty());
}

#[tokio::test]
async fn openrouter_readings() {
    let (base, rec) = serve_providers().await;
    let c = http_client(UA).unwrap();
    let or = format!("{base}/or/api");
    let now = 1_796_400_123;
    let r = pg_upstream::read_openrouter_key(&c, &or, "sk-or", now).await.unwrap();
    assert_eq!(
        r,
        pg_core::SpendReading {
            day: now / 86_400,
            usage_daily_micros: 1_500_000,
            limit_remaining_micros: None,
            at: now
        }
    );
    let r = pg_upstream::read_openrouter_key(&c, &or, "limited", now).await.unwrap();
    assert_eq!((r.usage_daily_micros, r.limit_remaining_micros), (250_000, Some(4_750_000)));
    assert!(matches!(pg_upstream::read_openrouter_key(&c, &or, "odd", now).await, Err(Error::Malformed(_))));
    match pg_upstream::read_openrouter_key(&c, &or, "sk-secret-key", now).await.unwrap_err() {
        e @ Error::Status { status: 401, .. } => assert!(!format!("{e:?}").contains("sk-secret-key")),
        e => panic!("{e:?}"),
    }

    let cost = |id: &'static str| pg_upstream::read_openrouter_generation_cost(&c, &or, "sk-or", id);
    assert_eq!(cost("gen-1").await.unwrap(), Some(0.0123));
    assert_eq!(cost("gen-pending").await.unwrap(), None);
    assert_eq!(cost("gen-unknown").await.unwrap(), None, "a 404 means not known yet");
    assert!(matches!(cost("gen-busy").await, Err(Error::Status { status: 429, retry_after_secs: Some(5), .. })));

    for s in rec.all() {
        assert_eq!(s.method, Method::GET);
        assert_eq!(s.headers["user-agent"], UA);
        assert_eq!(s.headers["accept"], "application/json");
        assert!(s.uri.path() == "/or/api/v1/key" || s.uri.path() == "/or/api/v1/generation", "{}", s.uri);
    }
}

#[tokio::test]
async fn codex_and_api_key_attempts_carry_only_their_credential() {
    let (base, rec) = serve().await;
    let forwarder = || Forwarder::new(pg_upstream::forward_client().unwrap());
    let client = hm(&[
        ("authorization", "Bearer laptop"),
        ("x-api-key", "laptop-key"),
        ("chatgpt-account-id", "spoofed"),
        ("session-id", "s-1"),
        ("content-type", "application/json"),
    ]);
    let codex_target = UpstreamTarget {
        base: base.clone(),
        auth: UpstreamAuth::ChatGpt { access_token: "cat".into(), account_id: "acct-1".into() },
    };
    let body = Bytes::from_static(br#"{"model":"gpt-5.3-codex","stream":true}"#);
    forwarder().send(Method::POST, "/backend-api/codex/responses", &client, body.clone(), &codex_target).await.unwrap();
    let paid = UpstreamTarget { base: format!("{base}/openrouter/api"), auth: UpstreamAuth::Bearer("sk-or".into()) };
    forwarder().send(Method::POST, "/v1/messages?beta=true", &client, body.clone(), &paid).await.unwrap();
    let custom = UpstreamTarget { base: base.clone(), auth: UpstreamAuth::XApiKey("sk-custom".into()) };
    forwarder().send(Method::POST, "/v1/messages", &client, body.clone(), &custom).await.unwrap();

    let seen = rec.all();
    assert_eq!(seen[0].uri.path(), "/backend-api/codex/responses");
    assert_eq!(seen[0].headers.get_all("authorization").iter().collect::<Vec<_>>(), ["Bearer cat"]);
    assert_eq!(seen[0].headers.get_all("chatgpt-account-id").iter().collect::<Vec<_>>(), ["acct-1"]);
    assert!(!seen[0].headers.contains_key("x-api-key"));
    assert_eq!(seen[0].headers["session-id"], "s-1");
    assert_eq!(seen[0].body, body);

    assert_eq!(seen[1].uri.to_string(), "/openrouter/api/v1/messages?beta=true");
    assert_eq!(seen[1].headers.get_all("authorization").iter().collect::<Vec<_>>(), ["Bearer sk-or"]);
    assert!(!seen[1].headers.contains_key("x-api-key"));

    assert_eq!(seen[2].headers.get_all("x-api-key").iter().collect::<Vec<_>>(), ["sk-custom"]);
    assert!(!seen[2].headers.contains_key("authorization"));
    for s in &seen {
        assert!(!s.headers.contains_key("originator"));
        assert!(s.headers.get("user-agent").is_none(), "a forwarded request carries only the client's User-Agent");
    }

    for path in ["/backend-api/../v1/messages", "/backend-api/codex/%2e%2e/models"] {
        let err = forwarder().send(Method::POST, path, &client, Bytes::new(), &codex_target).await.unwrap_err();
        assert!(matches!(err, Error::Malformed(_)), "{path}");
    }
    let err = forwarder().send(Method::POST, "/../../v1/messages", &client, Bytes::new(), &paid).await.unwrap_err();
    assert!(matches!(err, Error::Malformed(_)));
}

async fn redirect_away(State(to): State<String>) -> Response {
    (StatusCode::FOUND, [("location", format!("{to}/stolen"))]).into_response()
}

#[tokio::test]
async fn no_credentialed_call_follows_a_redirect() {
    let (elsewhere, rec) = serve().await;
    let app = Router::new().fallback(any(redirect_away)).with_state(elsewhere);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}");

    let forwarder = Forwarder::new(pg_upstream::forward_client().unwrap());
    let res = forwarder
        .send(Method::POST, "/v1/messages", &HeaderMap::new(), Bytes::new(), &bearer(&base, "acc"))
        .await
        .unwrap();
    assert_eq!(res.status(), 302, "the forwarder hands the redirect back instead of following it");
    assert!(matches!(oauth(&base).fetch_usage("acc").await, Err(Error::Status { status: 302, .. })));
    assert!(matches!(oauth(&base).refresh("rt", 0).await, Err(Error::Status { status: 302, .. })));
    assert!(matches!(codex(&base).fetch_usage("cat", "acct").await, Err(Error::Status { status: 302, .. })));
    assert!(matches!(codex(&base).refresh("crt", 0).await, Err(Error::Status { status: 302, .. })));
    let c = http_client(UA).unwrap();
    assert!(matches!(
        pg_upstream::read_openrouter_key(&c, &base, "sk", 0).await,
        Err(Error::Status { status: 302, .. })
    ));
    assert!(matches!(
        pg_upstream::read_openrouter_generation_cost(&c, &base, "sk", "g").await,
        Err(Error::Status { status: 302, .. })
    ));
    assert!(rec.all().is_empty(), "the other origin saw nothing");
}
