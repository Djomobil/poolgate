//! Sign-in without copy and paste: the loopback listener, the pasted values `login/finish`
//! accepts, the one-exchange guarantee, the account mismatch rule and `poolgate login`.
//! A plain HTTP client plays the browser against pg-mock's authorize page.

mod common;

use std::collections::HashMap;
use std::io::BufRead;
use std::time::{Duration, Instant};

use common::{Env, TestDir, id};
use pg_mock::MockAuthorize;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const CODE_PAGE: &str = "https://console.anthropic.com/oauth/code/callback";

fn query(url: &str) -> HashMap<String, String> {
    url::Url::parse(url).unwrap().query_pairs().into_owned().collect()
}

async fn start_login(env: &Env, body: Value) -> Value {
    let (s, v) = env.api(Method::POST, "/api/accounts/login/start", Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn status(env: &Env, login_id: &Value) -> Value {
    env.get(&format!("/api/accounts/login/{}", login_id.as_str().unwrap())).await
}

async fn finish(env: &Env, login_id: &Value, code: &str) -> (StatusCode, Value) {
    env.api(Method::POST, "/api/accounts/login/finish", Some(json!({"login_id": login_id, "code": code}))).await
}

/// Opens the authorize `url` as a browser would, the account chosen at once; returns
/// where the authorize page sends the browser.
async fn browse(env: &Env, url: &str, account: Option<&str>) -> String {
    let url = match account {
        Some(a) => format!("{url}&account={a}"),
        None => url.to_owned(),
    };
    let r = env.http.get(url).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FOUND, "the authorize page redirects a loopback sign-in");
    r.headers()["location"].to_str().unwrap().to_owned()
}

/// The browser reaching a callback listener: status and page.
async fn land(env: &Env, location: &str) -> (StatusCode, String, reqwest::header::HeaderMap) {
    let r = env.http.get(location).send().await.unwrap();
    let (s, h) = (r.status(), r.headers().clone());
    (s, r.text().await.unwrap(), h)
}

/// Whether something still accepts connections on 127.0.0.1:`port`, waiting up to 3 s for
/// it to close.
async fn closes(port: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn redirect_port(browser_url: &str) -> u16 {
    let redirect = query(browser_url)["redirect_uri"].clone();
    url::Url::parse(&redirect).unwrap().port().unwrap()
}

/// A code the code page would show for the sign-in whose authorize URL is `authorize_url`.
fn code_page_code(env: &Env, account: &str, authorize_url: &str) -> String {
    let q = query(authorize_url);
    env.mock.control.issue_code_for(account, &q["state"], &q["code_challenge"], CODE_PAGE)
}

#[tokio::test]
async fn a_browser_on_this_machine_finishes_the_sign_in_by_itself() {
    let env = Env::start().await;
    env.mock.control.add_account("alpha");
    let start = start_login(&env, json!({"callback": "server", "pools": ["team"], "name": "Personal"})).await;
    let (authorize, browser) = (start["authorize_url"].as_str().unwrap(), start["browser_url"].as_str().unwrap());
    let (qa, qb) = (query(authorize), query(browser));
    assert_eq!(qa["redirect_uri"], CODE_PAGE);
    let port = redirect_port(browser);
    assert_eq!(qb["redirect_uri"], format!("http://localhost:{port}/callback"));
    for same in ["state", "code_challenge", "code_challenge_method", "client_id", "scope", "response_type", "code"] {
        assert_eq!(qa[same], qb[same], "{same}");
    }
    assert!(start["expires_at"].as_i64().unwrap() > 0);
    assert_eq!(status(&env, &start["login_id"]).await["status"], "pending");

    let location = browse(&env, browser, Some("alpha")).await;
    assert!(location.starts_with(&format!("http://localhost:{port}/callback?")), "{location}");
    let (s, page, headers) = land(&env, &location).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert!(page.contains("Personal"), "{page}");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["content-security-policy"], "default-src 'none'; style-src 'unsafe-inline'");

    let done = status(&env, &start["login_id"]).await;
    assert_eq!((done["status"].as_str(), done["created"].as_bool()), (Some("done"), Some(true)), "{done}");
    assert_eq!(done["account"]["name"], "Personal");
    assert_eq!(done["account"]["pools"], json!(["team"]));
    assert_eq!(done["account"]["refresh_expiry_assumed"], true);
    assert!(closes(port).await, "the listener closes once the sign-in is done");

    // Finishing a sign-in that is done answers its result and exchanges nothing.
    let calls = env.mock.control.token_calls();
    let (s, v) = finish(&env, &start["login_id"], "anything").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(id(&v), id(&done["account"]));
    assert_eq!(env.mock.control.token_calls(), calls);
}

#[tokio::test]
async fn a_paste_racing_the_listener_exchanges_one_code() {
    let env = Env::start().await;
    env.mock.control.add_account("alpha");
    let start = start_login(&env, json!({"callback": "server"})).await;
    let location = browse(&env, start["browser_url"].as_str().unwrap(), Some("alpha")).await;
    let pasted = code_page_code(&env, "alpha", start["authorize_url"].as_str().unwrap());
    env.mock.control.set_token_delay(Duration::from_millis(400));
    let calls = env.mock.control.token_calls();

    let (landed, (s, v)) = tokio::join!(land(&env, &location), finish(&env, &start["login_id"], &pasted));
    assert_eq!(landed.0, StatusCode::OK, "{}", landed.1);
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(env.mock.control.token_calls() - calls, 1, "exactly one code is exchanged");
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 1);
    let done = status(&env, &start["login_id"]).await;
    assert_eq!((done["status"].as_str(), id(&done["account"])), (Some("done"), id(&v)));
}

#[tokio::test]
async fn a_wrong_state_on_the_listener_changes_nothing() {
    let env = Env::start().await;
    env.mock.control.add_account("alpha");
    let start = start_login(&env, json!({"callback": "server"})).await;
    let port = redirect_port(start["browser_url"].as_str().unwrap());
    for bad in [
        format!("http://localhost:{port}/callback?code=c1&state=not-this-one"),
        format!("http://localhost:{port}/callback?code=c1"),
        format!("http://localhost:{port}/callback?error=access_denied"),
    ] {
        let (s, page, headers) = land(&env, &bad).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {page}");
        assert_eq!(headers["cache-control"], "no-store");
    }
    let (s, _, _) = land(&env, &format!("http://localhost:{port}/elsewhere")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(env.mock.control.token_calls(), 0);
    assert_eq!(status(&env, &start["login_id"]).await["status"], "pending");

    // The real callback still works.
    let location = browse(&env, start["browser_url"].as_str().unwrap(), Some("alpha")).await;
    assert_eq!(land(&env, &location).await.0, StatusCode::OK);
    assert_eq!(status(&env, &start["login_id"]).await["status"], "done");
}

#[tokio::test]
async fn a_refusal_on_the_listener_fails_the_sign_in() {
    let env = Env::start().await;
    env.mock.control.add_account("alpha");
    env.mock.control.set_authorize(Some(MockAuthorize::Deny));
    let start = start_login(&env, json!({"callback": "server"})).await;
    let port = redirect_port(start["browser_url"].as_str().unwrap());
    let location = browse(&env, start["browser_url"].as_str().unwrap(), None).await;
    let (s, page, _) = land(&env, &location).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(page.contains("access_denied"), "{page}");

    let st = status(&env, &start["login_id"]).await;
    assert_eq!(st["status"], "failed", "{st}");
    assert_eq!(st["error"]["code"], "sign_in_refused");
    assert!(st["error"]["message"].as_str().unwrap().contains("access_denied (The user denied access)"), "{st}");
    assert!(closes(port).await);

    // A failed sign-in stays failed: a paste gets its error and exchanges nothing.
    env.mock.control.set_authorize(None);
    let pasted = code_page_code(&env, "alpha", start["authorize_url"].as_str().unwrap());
    let (s, v) = finish(&env, &start["login_id"], &pasted).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("sign_in_refused")), "{v}");
    assert_eq!(env.mock.control.token_calls(), 0);
}

#[tokio::test]
async fn the_sign_in_link_pasted_back_is_refused_without_an_exchange() {
    let env = Env::start().await;
    let start = start_login(&env, json!({"callback": "server"})).await;
    for link in [start["authorize_url"].as_str().unwrap(), start["browser_url"].as_str().unwrap()] {
        let (s, v) = finish(&env, &start["login_id"], link).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(
            (v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
            (Some("code"), Some("is_authorize_link"))
        );
    }
    assert_eq!(env.mock.control.token_calls(), 0);
    assert_eq!(status(&env, &start["login_id"]).await["status"], "pending");
}

#[tokio::test]
async fn a_pasted_callback_address_or_bare_code_finishes_the_sign_in() {
    let env = Env::start().await;
    env.mock.control.add_account("alpha");
    env.mock.control.add_account("bravo");

    // A caller-run listener: poolgate binds nothing, the address is pasted.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let start = start_login(&env, json!({"callback": {"port": port}})).await;
    let browser = start["browser_url"].as_str().unwrap();
    assert_eq!(query(browser)["redirect_uri"], format!("http://localhost:{port}/callback"));
    let location = browse(&env, browser, Some("alpha")).await;
    // Exchanged under the loopback redirect, which the mock checks.
    let (s, v) = finish(&env, &start["login_id"], &format!("  {location}  ")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["email"], "alpha@mock.test");

    // The code alone, without its #state.
    let start = start_login(&env, json!({})).await;
    assert!(start.get("browser_url").is_none(), "{start}");
    let pasted = code_page_code(&env, "bravo", start["authorize_url"].as_str().unwrap());
    let bare = pasted.split('#').next().unwrap();
    let (s, v) = finish(&env, &start["login_id"], bare).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["email"], "bravo@mock.test");

    let (s, v) = env.api(Method::POST, "/api/accounts/login/start", Some(json!({"callback": {"port": 80}}))).await;
    assert_eq!((s, v["error"]["field"].as_str()), (StatusCode::BAD_REQUEST, Some("callback")), "{v}");
}

#[tokio::test]
async fn a_ninth_pending_sign_in_drops_the_oldest() {
    let env = Env::start().await;
    let mut started = Vec::new();
    for _ in 0..9 {
        started.push(start_login(&env, json!({"callback": "server"})).await);
    }
    let first = &started[0];
    assert_eq!(status(&env, &first["login_id"]).await["status"], "expired");
    assert!(closes(redirect_port(first["browser_url"].as_str().unwrap())).await, "its listener is closed");
    for s in &started[1..] {
        assert_eq!(status(&env, &s["login_id"]).await["status"], "pending");
    }
    let (s, v) = finish(&env, &first["login_id"], "x#y").await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")), "{v}");
    let (s, _) = env.api(Method::GET, "/api/accounts/login/unknown", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn signing_in_again_as_a_known_account_renews_that_one() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    assert_eq!(bravo["refresh_expiry_assumed"], true);
    env.mock.control.set_refresh_token_lifetime(Some(90 * 86_400));

    let start = start_login(&env, json!({"callback": "server", "account_id": id(&alpha)})).await;
    let location = browse(&env, start["browser_url"].as_str().unwrap(), Some("bravo")).await;
    let (s, page, _) = land(&env, &location).await;
    assert_eq!(s, StatusCode::CONFLICT, "{page}");
    assert!(page.contains("bravo"), "{page}");

    let st = status(&env, &start["login_id"]).await;
    assert_eq!(st["status"], "failed", "{st}");
    assert_eq!(st["error"]["code"], "account_mismatch");
    assert_eq!(st["error"]["signed_in_as"]["id"].as_str(), Some(id(&bravo).as_str()));
    // bravo's fresh credentials are stored on bravo; alpha is untouched.
    let b = env.account(&id(&bravo)).await;
    assert_eq!((b["state"].as_str(), b["refresh_expiry_assumed"].as_bool()), (Some("ready"), Some(false)), "{b}");
    let a = env.account(&id(&alpha)).await;
    assert_eq!(a["refresh_expiry_assumed"], true);
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn signing_in_again_as_an_unknown_account_stores_nothing() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    env.mock.control.add_account("charlie");
    let start = start_login(&env, json!({"callback": "server", "account_id": id(&alpha)})).await;
    let location = browse(&env, start["browser_url"].as_str().unwrap(), Some("charlie")).await;
    let (s, _, _) = land(&env, &location).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let st = status(&env, &start["login_id"]).await;
    assert_eq!(
        (st["status"].as_str(), st["error"]["code"].as_str()),
        (Some("failed"), Some("account_mismatch")),
        "{st}"
    );
    assert!(st["error"].get("signed_in_as").is_none(), "{st}");
    assert_eq!(env.get("/api/accounts").await.as_array().unwrap().len(), 1);

    // By paste, the account_id given at finish overrides the start's, and a mismatch leaves
    // the sign-in open for the right account.
    let start = start_login(&env, json!({})).await;
    let pasted = code_page_code(&env, "charlie", start["authorize_url"].as_str().unwrap());
    let (s, v) = env
        .api(
            Method::POST,
            "/api/accounts/login/finish",
            Some(json!({"login_id": start["login_id"], "code": pasted, "account_id": id(&alpha)})),
        )
        .await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("account_mismatch")), "{v}");
    assert_eq!(status(&env, &start["login_id"]).await["status"], "pending");
    let pasted = code_page_code(&env, "alpha", start["authorize_url"].as_str().unwrap());
    let (s, v) = env
        .api(
            Method::POST,
            "/api/accounts/login/finish",
            Some(json!({"login_id": start["login_id"], "code": pasted, "account_id": id(&alpha)})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(id(&v), id(&alpha));
}

#[tokio::test]
async fn settings_inputs_name_their_field() {
    let env = Env::start().await;
    for (body, field, reason) in [
        (json!({"distribute_sessions": "load"}), "distribute_sessions", "unknown_value"),
        (json!({"distribute_sessions": 3}), "distribute_sessions", "unknown_value"),
        (json!({"quota_probe_secs": 30}), "quota_probe_secs", "out_of_range"),
        (json!({"quota_probe_secs": -5}), "quota_probe_secs", "out_of_range"),
        (json!({"quota_probe_secs": 1.5}), "quota_probe_secs", "out_of_range"),
        (json!({"ledger_retention_days": 3651}), "ledger_retention_days", "out_of_range"),
        (json!({"ledger_retention_days": "90"}), "ledger_retention_days", "out_of_range"),
    ] {
        let (s, v) = env.api(Method::PATCH, "/api/settings", Some(body.clone())).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {v}");
        assert_eq!(
            (v["error"]["field"].as_str(), v["error"]["reason"].as_str()),
            (Some(field), Some(reason)),
            "{body}"
        );
    }
    let v = env.get("/api/settings").await;
    assert_eq!(
        (v["distribute_sessions"].as_str(), v["quota_probe_secs"].as_u64(), v["ledger_retention_days"].as_u64()),
        (Some("even"), Some(0), Some(90))
    );
    for mode in ["off", "even", "round_robin", "adaptive"] {
        assert_eq!(env.patch("/api/settings", json!({"distribute_sessions": mode})).await["distribute_sessions"], mode);
    }
    let v = env.patch("/api/settings", json!({"quota_probe_secs": 0, "ledger_retention_days": 0})).await;
    assert_eq!((v["quota_probe_secs"].as_u64(), v["ledger_retention_days"].as_u64()), (Some(0), Some(0)));
    let v = env.patch("/api/settings", json!({"distribute_sessions": null, "ledger_retention_days": 3650})).await;
    assert_eq!(
        (v["distribute_sessions"].as_str(), v["ledger_retention_days"].as_u64()),
        (Some("adaptive"), Some(3650))
    );
}

#[tokio::test]
async fn poolgate_login_adds_an_account_of_a_remote_poolgate() {
    let env = Env::start().await;
    env.mock.control.add_account("alpha");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_poolgate"))
        .args(["login", "--server", &env.admin(""), "--pool", "team", "--no-browser"])
        .env("POOLGATE_ADMIN_TOKEN", &env.token)
        .env("RUST_LOG", "warn")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (lines_tx, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = lines_tx.send(line);
        }
    });
    let mut printed = Vec::new();
    let browser_url = loop {
        let line =
            tokio::time::timeout(Duration::from_secs(30), lines.recv()).await.unwrap().expect("the CLI prints the URL");
        printed.push(line.clone());
        if let Some(url) = line.trim().strip_prefix("http") {
            break format!("http{url}");
        }
    };
    let location = browse(&env, &browser_url, Some("alpha")).await;
    let (s, page, _) = land(&env, &location).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert!(page.contains("alpha"), "{page}");

    let status = tokio::task::spawn_blocking(move || child.wait()).await.unwrap().unwrap();
    while let Ok(line) = lines.try_recv() {
        printed.push(line);
    }
    assert!(status.success(), "{printed:?}");
    assert!(printed.iter().any(|l| l.starts_with("Signed in: account")), "{printed:?}");
    assert!(!printed.iter().any(|l| l.contains(&env.token)), "the token is never printed");
    let accounts = env.get("/api/accounts").await;
    let accounts = accounts.as_array().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["pools"], json!(["team"]));
}

#[tokio::test]
async fn poolgate_login_without_a_token_fails_clearly() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_poolgate"))
        .args(["login", "--server", "http://127.0.0.1:9", "--no-browser"])
        .env_remove("POOLGATE_ADMIN_TOKEN")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("POOLGATE_ADMIN_TOKEN"), "{err}");
}

#[tokio::test]
async fn poolgate_login_keeps_the_token_off_plain_http_to_a_public_host() {
    let login = |extra: &[&str]| {
        let mut args = vec!["login", "--server", "http://203.0.113.5:9", "--no-browser"];
        args.extend_from_slice(extra);
        std::process::Command::new(env!("CARGO_BIN_EXE_poolgate"))
            .args(args)
            .env("POOLGATE_ADMIN_TOKEN", "pga_never-sent")
            .env("RUST_LOG", "warn")
            .output()
            .unwrap()
    };
    let out = login(&[]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("the admin token would cross the network in clear"), "{err}");
    assert!(err.contains("--insecure-http") && !err.contains("pga_never-sent"), "{err}");

    // With the option the address is taken; the empty token file then stops it before any call.
    let folder = TestDir::new("login-empty");
    let empty = folder.path().join("token");
    std::fs::write(&empty, "").unwrap();
    let out = login(&["--insecure-http", "--token-file", empty.to_str().unwrap()]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("the admin token is empty") && !err.contains("in clear"), "{err}");
}

#[tokio::test]
async fn shutting_the_server_down_closes_the_callback_listener() {
    let env = Env::start().await;
    let start = start_login(&env, json!({"callback": "server"})).await;
    let port = redirect_port(start["browser_url"].as_str().unwrap());
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok(), "the listener is up");
    let Env { gate, mock, .. } = env;
    gate.shutdown().await;
    assert!(closes(port).await);
    drop(mock);
}

#[tokio::test]
async fn probe_routes_answer_with_account_views() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let path = format!("/api/accounts/{}/probe", id(&alpha));
    let (s, v) = env.api(Method::POST, &path, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((id(&v), v["last_probe"]["outcome"].as_str()), (id(&alpha), Some("ok")), "{v}");

    // A refusal reads as the upstream's, with its status.
    env.mock.control.fail_usage(403, 1);
    let (s, v) = env.api(Method::POST, &path, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["last_probe"]["outcome"].as_str(), v["last_probe"]["http_status"].as_u64()),
        (Some("refused"), Some(403)),
        "{v}"
    );

    let (s, v) = env.api(Method::POST, "/api/accounts/probe", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v.as_array().map(Vec::len), Some(1), "{v}");
    let (s, v) = env.api(Method::POST, "/api/accounts/nope/probe", None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")), "{v}");
}
#[tokio::test]
async fn a_code_already_exchanged_is_never_sent_again() {
    let env = Env::start().await;
    let alpha = env.sign_in("alpha", &["default"]).await;
    let bravo = env.sign_in("bravo", &["default"]).await;
    let start = start_login(&env, json!({"account_id": id(&alpha)})).await;
    let pasted = code_page_code(&env, "bravo", start["authorize_url"].as_str().unwrap());
    let calls = env.mock.control.token_calls();
    let (s, v) = finish(&env, &start["login_id"], &pasted).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("account_mismatch")), "{v}");
    assert_eq!(v["error"]["signed_in_as"]["id"].as_str(), Some(id(&bravo).as_str()));
    assert_eq!(env.mock.control.token_calls(), calls + 1);

    // The same code again, pasted or reaching a listener: the same answer, no exchange.
    let (s, v) = finish(&env, &start["login_id"], &pasted).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("account_mismatch")), "{v}");
    assert_eq!(v["error"]["signed_in_as"]["id"].as_str(), Some(id(&bravo).as_str()));
    let bare = pasted.split('#').next().unwrap();
    assert_eq!(finish(&env, &start["login_id"], bare).await.0, StatusCode::CONFLICT);
    assert_eq!(env.mock.control.token_calls(), calls + 1, "exactly one exchange of that code");
    // A new code for the right account still finishes the sign-in.
    assert_eq!(status(&env, &start["login_id"]).await["status"], "pending");
    let right = code_page_code(&env, "alpha", start["authorize_url"].as_str().unwrap());
    let (s, v) = finish(&env, &start["login_id"], &right).await;
    assert_eq!((s, id(&v)), (StatusCode::OK, id(&alpha)), "{v}");
}

#[tokio::test]
async fn a_sign_in_of_an_unknown_account_is_refused_at_start() {
    let env = Env::start().await;
    let (s, v) = env
        .api(Method::POST, "/api/accounts/login/start", Some(json!({"account_id": "acc-wrong", "callback": "server"})))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(
        (v["error"]["code"].as_str(), v["error"]["field"].as_str()),
        (Some("not_found"), Some("account_id")),
        "{v}"
    );
}

#[tokio::test]
async fn the_providers_refusal_pasted_back_fails_the_sign_in() {
    let env = Env::start().await;
    let start = start_login(&env, json!({"callback": {"port": 45678}})).await;
    let state = query(start["browser_url"].as_str().unwrap())["state"].clone();
    let refused =
        format!("http://localhost:45678/callback?error=access_denied&error_description=No%0Away&state={state}");
    let (s, v) = finish(&env, &start["login_id"], &refused).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("sign_in_refused")), "{v}");
    assert_eq!(v["error"]["detail"], "access_denied (No way)");
    let st = status(&env, &start["login_id"]).await;
    assert_eq!(
        (st["status"].as_str(), st["error"]["detail"].as_str()),
        (Some("failed"), Some("access_denied (No way)")),
        "{st}"
    );
    assert_eq!(env.mock.control.token_calls(), 0);
}

#[tokio::test]
async fn a_pending_sign_in_can_be_cancelled() {
    let env = Env::start().await;
    let start = start_login(&env, json!({"callback": "server"})).await;
    let port = redirect_port(start["browser_url"].as_str().unwrap());
    let path = format!("/api/accounts/login/{}", start["login_id"].as_str().unwrap());
    let (s, v) = env.api(Method::DELETE, &path, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["status"].as_str(), v["error"]["code"].as_str()), (Some("failed"), Some("cancelled")), "{v}");
    assert!(closes(port).await, "its listener is closed");
    // Cancelling again keeps the result; an unknown sign-in is not found.
    assert_eq!(env.api(Method::DELETE, &path, None).await.1["error"]["code"], "cancelled");
    assert_eq!(env.api(Method::DELETE, "/api/accounts/login/unknown", None).await.0, StatusCode::NOT_FOUND);

    // A sign-in that is done stays done.
    let alpha = env.sign_in("alpha", &["default"]).await;
    let start = start_login(&env, json!({"account_id": id(&alpha)})).await;
    let pasted = code_page_code(&env, "alpha", start["authorize_url"].as_str().unwrap());
    assert_eq!(finish(&env, &start["login_id"], &pasted).await.0, StatusCode::OK);
    let path = format!("/api/accounts/login/{}", start["login_id"].as_str().unwrap());
    assert_eq!(env.api(Method::DELETE, &path, None).await.1["status"], "done");
}
