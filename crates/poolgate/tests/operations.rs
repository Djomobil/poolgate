//! Running a server: the ledger paged and exported, `poolgate healthcheck`, `backup` and
//! `admin-token` run as the built binary, and what `serve` prints at start. Every binary runs
//! with a cleared environment and its own folders under the system temp dir.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::*;
use poolgate::Limits;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const EXE: &str = env!("CARGO_BIN_EXE_poolgate");
const MODEL: &str = "claude-opus-4-1";

/// A folder of the test's own, removed on drop.
struct Sandbox(TestDir);

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let root = TestDir::new(&format!("ops-{name}"));
        for d in ["home", "appdata", "localappdata", "client", "claude", "codex", "work"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        Sandbox(root)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// The binary with a cleared environment: only what Windows needs to start a process,
    /// and every configuration folder inside the sandbox.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(EXE);
        cmd.args(args).env_clear().current_dir(self.path("work"));
        for keep in ["SystemRoot", "windir", "ComSpec", "PATHEXT", "TEMP", "TMP", "SystemDrive"] {
            if let Some(v) = std::env::var_os(keep) {
                cmd.env(keep, v);
            }
        }
        cmd.env("POOLGATE_CLIENT_DIR", self.path("client"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .env("USERPROFILE", self.path("home"))
            .env("HOME", self.path("home"))
            .env("APPDATA", self.path("appdata"))
            .env("LOCALAPPDATA", self.path("localappdata"))
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null());
        cmd
    }
}

async fn output(mut cmd: Command) -> Output {
    tokio::task::spawn_blocking(move || cmd.output().unwrap()).await.unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A server with one signed-in account and one key; returns the key as presented.
async fn ready(limits: Limits, data_dir: Option<PathBuf>, key_name: &str) -> (Env, String) {
    let env = Env::start_with(limits, data_dir).await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key(key_name, None, &["default"]).await;
    (env, presented)
}

async fn send_requests(env: &Env, presented: &str, n: usize) {
    for i in 0..n {
        assert_eq!(env.ok(presented, MODEL, &format!("session-{i}")).await, StatusCode::OK);
    }
    env.ledger(n).await;
}

async fn admin_get(env: &Env, path: &str) -> reqwest::Response {
    env.http.get(env.admin(path)).bearer_auth(&env.token).send().await.unwrap()
}

/// The target of a `Link: <...>; rel="next"` header.
fn next_link(resp: &reqwest::Response) -> Option<String> {
    let link = resp.headers().get("link")?.to_str().unwrap().to_owned();
    assert!(link.ends_with("; rel=\"next\""), "{link}");
    Some(link[link.find('<').unwrap() + 1..link.find('>').unwrap()].to_owned())
}

// The ledger.

#[tokio::test]
async fn the_ledger_pages_towards_the_past_with_the_cursor_it_hands_out() {
    let (env, presented) = ready(Limits::default(), None, "laptop").await;
    send_requests(&env, &presented, 7).await;

    let resp = admin_get(&env, "/api/requests").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("link").is_none(), "everything fits on the first page");
    let all: Vec<Value> = resp.json().await.unwrap();
    assert_eq!(all.len(), 7);

    let mut paged = Vec::new();
    let mut next = Some("/api/requests?limit=3".to_owned());
    let mut pages = 0;
    while let Some(path) = next {
        let resp = admin_get(&env, &path).await;
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        next = next_link(&resp);
        let rows: Vec<Value> = resp.json().await.unwrap();
        assert!(!rows.is_empty() && rows.len() <= 3, "{path}");
        paged.extend(rows);
        pages += 1;
    }
    assert_eq!(pages, 3);
    assert_eq!(paged, all, "the pages put together are the whole ledger, most recent first");

    let oldest = all.last().unwrap()["ts_ms"].as_i64().unwrap();
    let older: Vec<Value> = admin_get(&env, &format!("/api/requests?before={oldest}")).await.json().await.unwrap();
    assert!(older.is_empty(), "nothing is older than the oldest row");

    let (s, e) = env.api(Method::GET, "/api/requests?before=yesterday", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!((e["error"]["code"].as_str(), e["error"]["field"].as_str()), (Some("invalid_request"), Some("before")));
}

async fn export(env: &Env, query: &str) -> (reqwest::header::HeaderMap, String) {
    let resp = admin_get(env, &format!("/api/requests/export{query}")).await;
    assert_eq!(resp.status(), StatusCode::OK, "{query}");
    let headers = resp.headers().clone();
    (headers, resp.text().await.unwrap())
}

#[tokio::test]
async fn the_export_streams_every_row_of_a_range_oldest_first() {
    let limits = Limits { export_chunk_rows: 2, ..Limits::default() };
    let (env, presented) = ready(limits, None, "=HYPERLINK(\"http://x\")").await;
    send_requests(&env, &presented, 5).await;
    let mut api_rows: Vec<Value> = env.get("/api/requests").await.as_array().unwrap().clone();
    api_rows.reverse();

    // JSON: one array, the rows of the API oldest first, across chunks of two.
    let (headers, body) = export(&env, "?format=json").await;
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["cache-control"], "no-store");
    let disposition = headers["content-disposition"].to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"poolgate-requests-") && disposition.ends_with(".json\""),
        "{disposition}"
    );
    assert!(headers.get("content-length").is_none(), "the answer is streamed");
    let rows: Vec<Value> = serde_json::from_str(&body).unwrap();
    assert_eq!(rows, api_rows);

    // CSV: a header line, then one line per row, CRLF, the formula disarmed.
    let (headers, body) = export(&env, "").await;
    assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(headers["content-disposition"].to_str().unwrap().ends_with(".csv\""));
    let lines: Vec<&str> = body.split_terminator("\r\n").collect();
    assert_eq!(lines.len(), 6, "{body}");
    assert!(lines[0].starts_with("id,ts_ms,key_id,key_name,"), "{}", lines[0]);
    for (line, row) in lines[1..].iter().zip(&api_rows) {
        assert!(line.starts_with(&format!("{},{},", row["id"], row["ts_ms"])), "{line}");
        assert!(line.contains(",\"'=HYPERLINK(\"\"http://x\"\")\","), "{line}");
    }

    // A range: from included, to excluded.
    let ts: Vec<i64> = api_rows.iter().map(|r| r["ts_ms"].as_i64().unwrap()).collect();
    let (from, to) = (ts[1], ts[3]);
    let (_, body) = export(&env, &format!("?format=json&from={from}&to={to}")).await;
    let rows: Vec<Value> = serde_json::from_str(&body).unwrap();
    let expected: Vec<Value> =
        api_rows.iter().filter(|r| (from..to).contains(&r["ts_ms"].as_i64().unwrap())).cloned().collect();
    assert_eq!(rows, expected);
    let (_, body) = export(&env, &format!("?format=json&from={}", ts[4] + 1)).await;
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!([]));
    let (_, body) = export(&env, &format!("?format=csv&to={}", ts[0])).await;
    assert_eq!(body.split_terminator("\r\n").count(), 1, "the header alone: {body}");

    for (query, field) in [("?format=xml", "format"), ("?from=x", "from"), ("?from=10&to=5", "to")] {
        let (s, e) = env.api(Method::GET, &format!("/api/requests/export{query}"), None).await;
        assert_eq!((s, e["error"]["field"].as_str()), (StatusCode::BAD_REQUEST, Some(field)), "{query}: {e}");
    }
    let anonymous = env.http.get(env.admin("/api/requests/export")).send().await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

// `poolgate healthcheck`.

#[tokio::test]
async fn healthcheck_answers_with_its_exit_status() {
    let env = Env::start().await;
    let sandbox = Sandbox::new("health");
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    // A proxy in the environment is not used.
    let mut cmd = sandbox.command(&["healthcheck", "--url", &env.admin("")]);
    for var in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        cmd.env(var, format!("http://127.0.0.1:{closed}"));
    }
    let out = output(cmd).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!((text(&out.stdout), text(&out.stderr)), (String::new(), String::new()), "no output when healthy");

    // Without --url: 127.0.0.1 and the port of POOLGATE_ADMIN_LISTEN, even bound to every address.
    let mut cmd = sandbox.command(&["healthcheck"]);
    cmd.env("POOLGATE_ADMIN_LISTEN", format!("0.0.0.0:{}", env.gate.admin_addr.port()));
    let out = output(cmd).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(out.stdout.is_empty() && out.stderr.is_empty());

    // The device listener has no /api/health.
    let out = output(sandbox.command(&["healthcheck", "--url", &env.data("")])).await;
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("poolgate healthcheck: ") && err.contains("answered 404"), "{err}");

    let out = output(sandbox.command(&["healthcheck", "--url", &format!("http://127.0.0.1:{closed}")])).await;
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("could not connect to http://127.0.0.1:"), "{err}");

    // A listener that takes the connection and never answers: 3 seconds at most.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let started = std::time::Instant::now();
    let url = format!("http://{}", silent.local_addr().unwrap());
    let out = output(sandbox.command(&["healthcheck", "--url", &url])).await;
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert_eq!(err.trim_end(), format!("poolgate healthcheck: {url}/api/health gave no answer within 3 s"));
    assert!(started.elapsed() < std::time::Duration::from_secs(8), "{:?}", started.elapsed());
    drop(silent);

    let mut cmd = sandbox.command(&["healthcheck"]);
    cmd.env("POOLGATE_ADMIN_LISTEN", "bogus-value");
    let out = output(cmd).await;
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("POOLGATE_ADMIN_LISTEN") && !err.contains("bogus"), "{err}");
}

// `poolgate backup`, and a restore.

fn is_backup_name(name: &str) -> bool {
    let Some(stamp) = name.strip_prefix("poolgate-backup-") else { return false };
    let b = stamp.as_bytes();
    b.len() == 16
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'Z'
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_backup_taken_while_the_server_runs_restores_into_a_working_server() {
    let sandbox = Sandbox::new("backup");
    let data = sandbox.path("data");
    let (env, presented) = ready(Limits::default(), Some(data.clone()), "laptop").await;
    send_requests(&env, &presented, 3).await;

    // Requests keep being booked while the backup runs.
    let busy = {
        let (http, url, presented) = (env.http.clone(), env.data(""), presented.clone());
        tokio::spawn(async move {
            for i in 0..20 {
                let body = Env::message_body(MODEL, false, &format!("busy-{i}")).to_string();
                let resp = http
                    .post(format!("{url}/d/{presented}/v1/messages?beta=true"))
                    .header("anthropic-version", "2023-06-01")
                    .header("user-agent", LAPTOP_UA)
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .unwrap();
                resp.bytes().await.unwrap();
            }
        })
    };
    let mut cmd = sandbox.command(&["backup", "--to", sandbox.path("backups").to_str().unwrap()]);
    cmd.env("POOLGATE_DATA_DIR", &data);
    let out = output(cmd).await;
    busy.await.unwrap();
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    assert!(!stdout.contains(&presented) && !stdout.contains(&env.token));

    let folders = file_names(&sandbox.path("backups"));
    assert_eq!(folders.len(), 1);
    assert!(is_backup_name(&folders[0]), "{}", folders[0]);
    let folder = sandbox.path("backups").join(&folders[0]);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    assert_eq!(lines[0], format!("Backup written to {}", folder.display()));
    assert!(lines[1].contains("To restore: stop the server") && lines[1].contains("empty data folder"), "{stdout}");
    assert!(lines[2].contains("sign-ins as they were") && lines[2].contains("signed in again"), "{stdout}");
    assert!(lines[3].contains("Never run two servers on copies of the same data"), "{stdout}");
    assert_eq!(file_names(&folder), ["master.key", "poolgate.db"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&folder.join("master.key")), 0o600);
        assert_eq!(mode(&folder.join("poolgate.db")), 0o600);
    }
    assert_eq!(std::fs::read(folder.join("master.key")).unwrap(), std::fs::read(data.join("master.key")).unwrap());

    // A backup never writes into a folder that exists.
    let fixed = 1_733_580_000;
    poolgate::ops::backup::run(&data, None, &sandbox.path("again"), fixed).unwrap();
    let e = poolgate::ops::backup::run(&data, None, &sandbox.path("again"), fixed).unwrap_err().to_string();
    assert!(e.contains("already exists"), "{e}");

    // Restore: stop the server, put the two files in an empty folder, start on it.
    let Env { mock, gate, token, http } = env;
    gate.shutdown().await;
    let restored = sandbox.path("restored");
    std::fs::create_dir_all(&restored).unwrap();
    for f in ["poolgate.db", "master.key"] {
        std::fs::copy(folder.join(f), restored.join(f)).unwrap();
    }
    let gate = poolgate::start(config(&mock, Some(restored), Limits::default())).await.unwrap();
    assert!(gate.new_admin_token.is_none(), "the restored server keeps its admin token");
    let env = Env { mock, gate, token, http };
    let accounts = env.get("/api/accounts").await;
    assert_eq!(accounts.as_array().unwrap().len(), 1);
    assert!(env.ledger(3).await.len() >= 3, "the rows booked before the backup are restored");
    assert_eq!(env.ok(&presented, MODEL, "after-restore").await, StatusCode::OK, "the key still works");
    env.gate.shutdown().await;
}

// `poolgate admin-token`.

#[tokio::test]
async fn admin_token_replaces_the_token_and_removes_a_leftover_file() {
    let sandbox = Sandbox::new("admintoken");
    let data = sandbox.path("data");
    let mock = pg_mock::start("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let gate = poolgate::start(config(&mock, Some(data.clone()), Limits::default())).await.unwrap();
    let old = gate.new_admin_token.clone().unwrap();
    gate.shutdown().await;
    std::fs::write(data.join("admin-token.txt"), format!("{old}\n")).unwrap();

    let mut cmd = sandbox.command(&["admin-token"]);
    cmd.env("POOLGATE_DATA_DIR", &data);
    let out = output(cmd).await;
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "New admin token (shown once, the previous one no longer works):");
    let new = lines[1].trim().to_owned();
    assert!(!new.is_empty() && new != old);
    assert_eq!(
        lines[2],
        format!("Removed {}: the token it held no longer works.", data.join("admin-token.txt").display())
    );
    assert!(!data.join("admin-token.txt").exists());

    let gate = poolgate::start(config(&mock, Some(data.clone()), Limits::default())).await.unwrap();
    let http = pg_upstream::http_client("poolgate-e2e").unwrap();
    let status = |token: String| {
        let (http, url) = (http.clone(), format!("http://{}/api/overview", gate.admin_addr));
        async move { http.get(url).bearer_auth(token).send().await.unwrap().status() }
    };
    assert_eq!(status(new.clone()).await, StatusCode::OK);
    assert_eq!(status(old).await, StatusCode::UNAUTHORIZED);
    gate.shutdown().await;

    // Without a leftover file, nothing is said about one.
    let mut cmd = sandbox.command(&["admin-token"]);
    cmd.env("POOLGATE_DATA_DIR", &data);
    let out = output(cmd).await;
    assert!(out.status.success());
    assert_eq!(text(&out.stdout).lines().count(), 2, "{}", text(&out.stdout));
}

// A master key file outside the data folder.

#[tokio::test]
async fn a_master_key_file_elsewhere_serves_backup_and_admin_token() {
    let sandbox = Sandbox::new("keyfile");
    let data = sandbox.path("data");
    std::fs::create_dir_all(sandbox.path("secrets")).unwrap();
    let key_file = sandbox.path("secrets").join("poolgate-master.key");
    let mock = pg_mock::start("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let with_key = || {
        let mut c = config(&mock, Some(data.clone()), Limits::default());
        c.master_key_file = Some(key_file.clone());
        c
    };
    let gate = poolgate::start(with_key()).await.unwrap();
    let old = gate.new_admin_token.clone().unwrap();
    gate.shutdown().await;
    assert!(key_file.is_file(), "the first start creates the key at the given path");
    assert!(!data.join("master.key").exists(), "and nowhere else");
    let key_text = std::fs::read_to_string(&key_file).unwrap();

    // Without the file, the server and the commands refuse the data folder.
    let e = poolgate::start(config(&mock, Some(data.clone()), Limits::default())).await.unwrap_err();
    assert!(format!("{e:#}").contains("holds a database but no master.key"), "{e:#}");
    let out = output(sandbox.command(&["backup", "--data-dir", data.to_str().unwrap(), "--to", "out"])).await;
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("no master.key"), "{}", text(&out.stderr));

    // backup reads the key from the variable, admin-token from the option.
    let mut cmd = sandbox.command(&["backup", "--data-dir", data.to_str().unwrap(), "--to", "out"]);
    cmd.env("POOLGATE_MASTER_KEY_FILE", &key_file);
    let out = output(cmd).await;
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    assert!(!stdout.contains(key_text.trim()), "{stdout}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "{stdout}");
    assert_eq!(
        lines[4],
        format!(
            "  This server reads its master key from {} (--master-key-file): to restore, put the backup's master.key \
             there rather than into the data folder.",
            key_file.display()
        )
    );
    // The folder is named relative to the command's working folder, as --to was given.
    let folder = sandbox.path("work").join(lines[0].strip_prefix("Backup written to ").unwrap());
    assert_eq!(std::fs::read_to_string(folder.join("master.key")).unwrap(), key_text);

    let out = output(sandbox.command(&[
        "admin-token",
        "--data-dir",
        data.to_str().unwrap(),
        "--master-key-file",
        key_file.to_str().unwrap(),
    ]))
    .await;
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    let new = stdout.lines().nth(1).unwrap().trim().to_owned();
    assert!(!new.is_empty() && new != old);
    assert!(!stdout.contains(key_text.trim()));

    // A different key left in the data folder is refused rather than guessed between.
    pg_store::MasterKey::load_or_create(&data.join("master.key")).unwrap();
    let e = poolgate::start(with_key()).await.unwrap_err();
    assert!(format!("{e:#}").contains("hold different master keys"), "{e:#}");
    std::fs::remove_file(data.join("master.key")).unwrap();

    let gate = poolgate::start(with_key()).await.unwrap();
    let http = pg_upstream::http_client("poolgate-e2e").unwrap();
    let url = format!("http://{}/api/overview", gate.admin_addr);
    assert_eq!(http.get(&url).bearer_auth(&new).send().await.unwrap().status(), StatusCode::OK);
    gate.shutdown().await;
}

// What `serve` prints at start.

/// Reads the child's standard output line by line until a line starts with `last`.
#[cfg(feature = "mock")]
fn read_until(child: &mut std::process::Child, last: &str) -> Vec<String> {
    use std::io::BufRead;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut lines = Vec::new();
    loop {
        let line =
            rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap_or_else(|_| panic!("no {last:?} in {lines:?}"));
        let done = line.starts_with(last);
        lines.push(line);
        if done {
            return lines;
        }
    }
}

#[cfg(feature = "mock")]
#[test]
fn serve_prints_the_addresses_people_use_and_files_the_first_token() {
    let sandbox = Sandbox::new("serve");
    let data = sandbox.path("data");
    let mut cmd =
        sandbox.command(&["serve", "--mock", "--admin-listen", "127.0.0.1:0", "--mock-listen", "127.0.0.1:0"]);
    cmd.env("POOLGATE_LISTEN", "127.0.0.1:0")
        .env("POOLGATE_DATA_DIR", &data)
        .env("POOLGATE_PUBLIC_URL", "")
        .env("POOLGATE_ADMIN_URL", "https://admin.example.org/")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let lines = read_until(&mut child, "  admin token");
    child.kill().unwrap();
    child.wait().unwrap();

    let lines: Vec<&str> = lines.iter().map(String::as_str).skip_while(|l| !l.starts_with("poolgate ")).collect();
    assert_eq!(lines[0], format!("poolgate {}", env!("CARGO_PKG_VERSION")));
    let devices = lines[1].strip_prefix("  devices use         http://127.0.0.1:").unwrap();
    let device_port = devices.strip_suffix("/d/<key>").unwrap();
    assert_eq!(lines[2], "  web UI and admin    https://admin.example.org/");
    let listening = lines[3].strip_prefix("  listening on        ").unwrap();
    assert!(listening.starts_with(&format!("127.0.0.1:{device_port} (devices), 127.0.0.1:")), "{listening}");
    assert!(listening.ends_with(" (web UI and admin)"), "{listening}");
    assert_eq!(lines[4], format!("  data directory      {}", data.display()));
    assert!(lines[5].starts_with("  mock upstream       http://127.0.0.1:"), "{lines:?}");
    let file = data.join("admin-token.txt");
    assert_eq!(
        lines[6],
        format!(
            "  admin token         written to {} (first start only: copy it, then delete the file)",
            file.display()
        )
    );
    assert_eq!(lines.len(), 7, "no warning for loopback listeners: {lines:?}");

    let token = std::fs::read_to_string(&file).unwrap();
    assert!(token.ends_with('\n') && token.trim().len() > 20);
    assert!(lines.iter().all(|l| !l.contains(token.trim())), "the token is not printed");
}
