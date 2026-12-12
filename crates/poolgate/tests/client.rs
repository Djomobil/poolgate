//! The laptop commands (`poolgate setup`, `claude`, `codex`, `run`, `doctor`) run as the
//! built binary, each in a sandbox: POOLGATE_CLIENT_DIR, CLAUDE_CONFIG_DIR, CODEX_HOME, the
//! home directories and PATH all point at directories the test creates, and the rest of the
//! environment is cleared. The stub clients hand their arguments to `recorder` below, which
//! is this test binary started again: on Windows through a `.cmd` file, so the arguments
//! cross Rust's batch quoting, cmd.exe's `%*` and the C runtime's parsing, like an npm shim.

mod common;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::TestDir;
use serde_json::{Value, json};

const KEY: &str = "a1b2c3d4e5.S3cretS3cretS3cret_-xyz";
const EXE: &str = env!("CARGO_BIN_EXE_poolgate");

/// Started by the stub clients: writes the arguments after `--`, the poolgate variables and
/// its process id to PG_RECORD_TO, waits PG_RECORD_SLEEP seconds when that is set, then
/// exits with PG_RECORD_EXIT. Does nothing in a normal test run.
#[test]
fn recorder() {
    let Some(out) = std::env::var_os("PG_RECORD_TO") else { return };
    let args: Vec<String> = std::env::args().skip_while(|a| a != "--").skip(1).collect();
    let env: BTreeMap<String, String> = ["ANTHROPIC_BASE_URL", "NO_PROXY", "no_proxy", "POOLGATE_CODEX_BASE_URL"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| ((*k).to_owned(), v)))
        .collect();
    std::fs::write(out, serde_json::to_vec(&json!({"args": args, "env": env, "pid": std::process::id()})).unwrap())
        .unwrap();
    if let Some(secs) = std::env::var("PG_RECORD_SLEEP").ok().and_then(|s| s.parse().ok()) {
        std::thread::sleep(std::time::Duration::from_secs(secs));
    }
    let code = std::env::var("PG_RECORD_EXIT").ok().and_then(|c| c.parse().ok()).unwrap_or(0);
    std::process::exit(code);
}

struct Sandbox {
    root: TestDir,
    secret: String,
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let root = TestDir::new(&format!("client-{name}"));
        for d in ["client", "claude", "codex", "bin", "home", "appdata"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        Sandbox { root, secret: KEY.to_owned() }
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:9/d/{KEY}")
    }

    fn record_path(&self) -> PathBuf {
        self.root.path().join("record.json")
    }

    /// Installs a stub client named `name` in `bin`: it prints a version for `--version`
    /// and hands any other call to `recorder`.
    fn stub(&self, name: &str) {
        let bin = self.dir("bin");
        if cfg!(windows) {
            std::fs::write(
                bin.join(format!("{name}.cmd")),
                "@echo off\r\nif \"%~1\"==\"--version\" goto version\r\n\"%PG_TEST_EXE%\" --exact recorder -- %*\r\nexit /b %errorlevel%\r\n:version\r\necho 9.8.7 stub\r\n",
            )
            .unwrap();
        } else {
            let path = bin.join(name);
            std::fs::write(
                &path,
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"9.8.7 stub\"; exit 0; fi\nexec \"$PG_TEST_EXE\" --exact recorder -- \"$@\"\n",
            )
            .unwrap();
            make_executable(&path);
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_os(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    fn command_os(&self, args: &[OsString]) -> Command {
        let mut cmd = Command::new(EXE);
        cmd.args(args).env_clear().current_dir(self.root.path());
        for keep in ["SystemRoot", "windir", "ComSpec", "PATHEXT", "TEMP", "TMP", "SystemDrive"] {
            if let Some(v) = std::env::var_os(keep) {
                cmd.env(keep, v);
            }
        }
        let system: Vec<PathBuf> = if cfg!(windows) {
            vec![PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32")]
        } else {
            vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")]
        };
        let path = std::env::join_paths(std::iter::once(self.dir("bin")).chain(system)).unwrap();
        cmd.env("PATH", path)
            .env("POOLGATE_CLIENT_DIR", self.dir("client"))
            .env("CLAUDE_CONFIG_DIR", self.dir("claude"))
            .env("CODEX_HOME", self.dir("codex"))
            .env("USERPROFILE", self.dir("home"))
            .env("HOME", self.dir("home"))
            .env("APPDATA", self.dir("appdata"))
            .env("PG_TEST_EXE", std::env::current_exe().unwrap())
            .env("PG_RECORD_TO", self.record_path());
        cmd
    }

    /// Runs the command with stdin closed and checks that the key never appears in full.
    fn output(&self, mut cmd: Command) -> Output {
        let out = cmd.stdin(std::process::Stdio::null()).output().unwrap();
        for stream in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(&self.secret), "the key appears in the output:\n{text}");
        }
        out
    }

    fn run(&self, args: &[&str]) -> Output {
        self.output(self.command(args))
    }

    fn record(&self) -> Value {
        let bytes = std::fs::read(self.record_path()).expect("the stub client ran");
        std::fs::remove_file(self.record_path()).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Every file under the configuration directories, with its bytes.
    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for d in ["client", "claude", "codex"] {
            walk(&self.dir(d), &mut files);
        }
        files
    }
}

fn walk(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            files.insert(p.clone(), b"<dir>".to_vec());
            walk(&p, files);
        } else {
            files.insert(p.clone(), std::fs::read(&p).unwrap());
        }
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(not(unix))]
fn make_executable(_: &Path) {}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// A listener on 127.0.0.1 that answers every connection with one HTTP answer, as poolgate
/// answers `/api/hello`, until it is dropped.
struct Stub {
    origin: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The path of every request received, in order.
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Stub {
    /// Answers that the key is known.
    fn known() -> Stub {
        Stub::answering("200 OK", r#"{"ok":true,"poolgate":"9.9.9","key":"stub"}"#)
    }

    /// Answers that the key is unknown.
    fn unknown() -> Stub {
        Stub::answering(
            "400 Bad Request",
            r#"{"type":"error","error":{"type":"authentication_error","message":"poolgate: unknown key"}}"#,
        )
    }

    fn answering(status: &'static str, body: &'static str) -> Stub {
        Stub::by_path(move |_| (status, body))
    }

    /// Answers the plain `/api/hello` as a known key, and a path naming a pool with
    /// `status` and `body`.
    fn pooled(status: &'static str, body: &'static str) -> Stub {
        Stub::by_path(move |path| {
            if path.contains("/pool/") {
                (status, body)
            } else {
                ("200 OK", r#"{"ok":true,"poolgate":"9.9.9","key":"stub"}"#)
            }
        })
    }

    /// Answers each request with what `answer` gives for its path.
    fn by_path(answer: impl Fn(&str) -> (&'static str, &'static str) + Send + 'static) -> Stub {
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                if !reader.read_line(&mut request).is_ok_and(|n| n > 0) {
                    continue;
                }
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                    line.clear();
                }
                let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                let (status, body) = answer(&path);
                log.lock().unwrap().push(path);
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = reader.into_inner().write_all(answer.as_bytes());
            }
        });
        Stub { origin, stop, thread: Some(thread), seen }
    }

    /// The paths of the requests received so far, the key replaced by `<key>`.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter().map(|p| p.replace(KEY, "<key>")).collect()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.origin.trim_start_matches("http://"));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// An address on 127.0.0.1 where nothing listens: a connection there is refused.
fn closed_origin() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// Arguments that must reach the client exactly: spaces, quotes, cmd.exe's special
/// characters, `%` variables, trailing backslashes, an empty one and non-ASCII text. The
/// first one is plain because the Windows stub reads it to spot `--version`.
fn hard_args() -> Vec<String> {
    [
        "chat",
        "two words",
        "quote\"inside",
        "\"wrapped\"",
        "%PATH%",
        "%%",
        "!PATH!",
        "^&|<>()",
        "a & echo injected",
        "trailing\\",
        "trailing\\\\",
        "back\\\"slash",
        "",
        " ",
        "é ünïcode ✓",
        "--model",
        "k=v with \"q\"",
        "--",
        "-c",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

#[test]
fn claude_wrapper_passes_arguments_environment_and_exit_code() {
    let sb = Sandbox::new("claude-args");
    sb.stub("claude");
    let args = hard_args();
    let mut cmd = sb.command_os(
        &std::iter::once(OsString::from("claude")).chain(args.iter().map(OsString::from)).collect::<Vec<_>>(),
    );
    cmd.env("POOLGATE_URL", sb.url()).env("PG_RECORD_EXIT", "7");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(7), "{}", text(&out));
    let rec = sb.record();
    assert_eq!(rec["args"], json!(args));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], sb.url());
    assert!(rec["env"].get("NO_PROXY").is_none(), "no proxy, no NO_PROXY: {rec}");
    assert!(rec["env"].get("POOLGATE_CODEX_BASE_URL").is_none());
}

#[test]
fn a_leading_double_dash_reaches_the_client() {
    let sb = Sandbox::new("claude-dashdash");
    sb.stub("claude");
    let mut cmd = sb.command(&["claude", "--", "-x is a prompt"]);
    cmd.env("POOLGATE_URL", sb.url());
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(sb.record()["args"], json!(["--", "-x is a prompt"]));
}

#[test]
fn claude_wrapper_reads_the_client_file_and_adds_no_proxy() {
    let sb = Sandbox::new("claude-file");
    sb.stub("claude");
    let server = Stub::known();
    let url = format!("{}/d/{KEY}", server.origin);
    let out = sb.run(&["setup", "--offline", "--wrapper-only", "--yes", "--url", &url]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("Claude Code: run it with `poolgate claude`."), "{}", text(&out));
    let mut cmd = sb.command(&["claude", "go"]);
    cmd.env("HTTPS_PROXY", "http://proxy.example:3128").env("NO_PROXY", "localhost");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(out.stderr.is_empty(), "the first address answers: nothing to say\n{}", text(&out));
    let rec = sb.record();
    assert_eq!(rec["args"], json!(["go"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], url);
    assert_eq!(rec["env"]["NO_PROXY"], "localhost,127.0.0.1");
}

#[cfg(windows)]
#[test]
fn exit_codes_beyond_a_byte_come_back_on_windows() {
    let sb = Sandbox::new("claude-exit");
    sb.stub("claude");
    let mut cmd = sb.command(&["claude", "x"]);
    cmd.env("POOLGATE_URL", sb.url()).env("PG_RECORD_EXIT", "300");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(300));
}

#[cfg(windows)]
#[test]
fn the_client_ends_when_the_wrapper_is_killed_on_windows() {
    use std::time::{Duration, Instant};
    let sb = Sandbox::new("claude-job");
    sb.stub("claude");
    let mut cmd = sb.command(&["claude", "x"]);
    cmd.env("POOLGATE_URL", sb.url()).env("PG_RECORD_SLEEP", "60");
    let mut wrapper = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let pid = loop {
        let pid = std::fs::read(sb.record_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["pid"].as_u64());
        if let Some(pid) = pid {
            break pid;
        }
        assert!(Instant::now() < deadline, "the stub client never started");
        std::thread::sleep(Duration::from_millis(50));
    };
    let alive = |pid: u64| {
        let out =
            Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    };
    assert!(alive(pid));
    wrapper.kill().unwrap();
    wrapper.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!alive(pid), "the client outlived the wrapper");
}

#[test]
fn a_line_break_is_refused_before_a_batch_shim() {
    if !cfg!(windows) {
        return;
    }
    let sb = Sandbox::new("claude-newline");
    sb.stub("claude");
    let mut cmd = sb.command(&["claude", "ok", "two\nlines"]);
    cmd.env("POOLGATE_URL", sb.url());
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(1));
    let t = text(&out).to_ascii_lowercase();
    assert!(t.contains("argument 2") && t.contains("claude.cmd"), "{t}");
    assert!(!sb.record_path().exists(), "the stub must not run");
}

#[cfg(windows)]
#[test]
fn exe_and_powershell_clients_on_windows() {
    let sb = Sandbox::new("claude-kinds");
    std::fs::copy(std::env::current_exe().unwrap(), sb.dir("bin").join("claude.exe")).unwrap();
    let args = hard_args();
    let mut all = vec![OsString::from("claude"), "--exact".into(), "recorder".into(), "--".into()];
    all.extend(args.iter().map(OsString::from));
    let mut cmd = sb.command_os(&all);
    cmd.env("POOLGATE_URL", sb.url()).env("PG_RECORD_EXIT", "3");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    assert_eq!(sb.record()["args"], json!(args));

    std::fs::remove_file(sb.dir("bin").join("claude.exe")).unwrap();
    std::fs::write(
        sb.dir("bin").join("claude.ps1"),
        "if ($args.Count -gt 0 -and $args[0] -eq '--version') { '9.8.7 ps1'; exit 0 }\r\n& $env:PG_TEST_EXE --exact recorder '--' @args\r\nexit $LASTEXITCODE\r\n",
    )
    .unwrap();
    let ps_args = ["chat", "two words", "it's", "$HOME", "%PATH%", "a&b|c", "trail\\", "é ✓", "--model"];
    let mut cmd = sb.command(&[&["claude"][..], &ps_args[..]].concat());
    cmd.env("POOLGATE_URL", sb.url()).env("PG_RECORD_EXIT", "5");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    assert_eq!(sb.record()["args"], json!(ps_args));

    let mut cmd = sb.command(&["claude", "has \"quote\""]);
    cmd.env("POOLGATE_URL", sb.url());
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("double quote"), "{}", text(&out));

    let out = sb.run(&["setup", "--offline", "--dry-run", "--url", &sb.url()]);
    assert!(text(&out).contains("Claude Code 9.8.7 ps1"), "{}", text(&out));
}

#[test]
fn codex_wrapper_adds_overrides_unless_the_block_is_in_place() {
    let sb = Sandbox::new("codex");
    sb.stub("codex");
    let base = format!("{}/backend-api/codex", sb.url());
    let mut cmd = sb.command(&["codex", "exec", "say \"hi\""]);
    cmd.env("POOLGATE_URL", sb.url());
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(
        sb.record()["args"],
        json!([
            "-c",
            "model_provider=\"poolgate\"",
            "-c",
            "model_providers.poolgate.name=\"poolgate\"",
            "-c",
            format!("model_providers.poolgate.base_url=\"{base}\""),
            "-c",
            "model_providers.poolgate.wire_api=\"responses\"",
            "-c",
            "model_providers.poolgate.supports_websockets=false",
            "exec",
            "say \"hi\""
        ])
    );

    let server = Stub::known();
    let url = format!("{}/d/{KEY}", server.origin);
    let out = sb.run(&["setup", "--offline", "--yes", "--client", "codex", "--url", &url]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let out = sb.run(&["codex", "exec", "x"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let rec = sb.record();
    assert_eq!(rec["args"], json!(["exec", "x"]));
    assert!(rec["env"].get("ANTHROPIC_BASE_URL").is_none());
}

#[test]
fn run_sets_both_variables() {
    let sb = Sandbox::new("run");
    sb.stub("tool");
    let mut cmd = sb.command(&["run", "--", "tool", "--flag", "a b"]);
    cmd.env("POOLGATE_URL", sb.url()).env("PG_RECORD_EXIT", "4");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out));
    let rec = sb.record();
    assert_eq!(rec["args"], json!(["--flag", "a b"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], sb.url());
    assert_eq!(rec["env"]["POOLGATE_CODEX_BASE_URL"], format!("{}/backend-api/codex", sb.url()));
    let out = sb.run(&["run", "--", "no-such-tool"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn wrappers_without_a_device_url_name_setup() {
    let sb = Sandbox::new("nourl");
    sb.stub("claude");
    for cmd in [&["claude", "x"][..], &["codex", "x"], &["run", "--", "claude"]] {
        let out = sb.run(cmd);
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out).contains("poolgate setup"), "{}", text(&out));
    }
    let mut cmd = sb.command(&["claude"]);
    cmd.env("POOLGATE_URL", format!("http://h/d/{KEY}?q=1"));
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("POOLGATE_URL is not a valid device URL"), "{}", text(&out));
}

#[test]
fn detection_with_stub_clients() {
    let sb = Sandbox::new("detect");
    sb.stub("claude");
    let out = sb.run(&["setup", "--offline", "--dry-run", "--url", &sb.url()]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("Claude Code 9.8.7 stub ("), "{t}");
    assert!(t.contains("Codex CLI: not installed, skipped"), "{t}");
    assert!(t.contains("http://127.0.0.1:9/d/a1b2…"), "{t}");
    sb.stub("codex");
    let t = text(&sb.run(&["setup", "--offline", "--dry-run", "--url", &sb.url()]));
    assert!(t.contains("Codex CLI 9.8.7 stub ("), "{t}");
    let t = text(&sb.run(&["setup", "--offline", "--dry-run", "--client", "codex", "--url", &sb.url()]));
    assert!(!t.contains("Claude Code"), "{t}");
}

const SETTINGS: &str = "{\r\n  \"model\": \"opus\",\r\n  \"env\": {\r\n    \"ANTHROPIC_BASE_URL\": \"https://old.example\",\r\n    \"ANTHROPIC_API_KEY\": \"sk-never-printed\"\r\n  }\r\n}\r\n";
const CONFIG: &str = "\u{feff}model = \"gpt-5.5\"\nmodel_provider = \"openai\"\n\n[tui]\nnotifications = true\n";

fn seed(sb: &Sandbox) {
    sb.stub("claude");
    sb.stub("codex");
    std::fs::write(sb.dir("claude").join("settings.json"), SETTINGS).unwrap();
    std::fs::write(sb.dir("claude").join(".credentials.json"), "{}").unwrap();
    std::fs::write(sb.dir("codex").join("config.toml"), CONFIG).unwrap();
}

#[test]
fn dry_run_writes_nothing() {
    let sb = Sandbox::new("dry");
    seed(&sb);
    let before = sb.snapshot();
    let out = sb.run(&["setup", "--offline", "--dry-run", "--url", &sb.url()]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("set env.ANTHROPIC_BASE_URL to http://127.0.0.1:9/d/a1b2… (was https://old.example)"), "{t}");
    assert!(t.contains("warning: env.ANTHROPIC_API_KEY"), "{t}");
    assert!(!t.contains("sk-never-printed"), "{t}");
    assert!(t.contains("replaces `model_provider = \"openai\"`"), "{t}");
    assert!(t.contains("Dry run: nothing was written."), "{t}");
    assert_eq!(sb.snapshot(), before);
}

#[test]
fn setup_then_undo_leaves_every_file_as_it_was() {
    for (name, seeded) in [("undo-seeded", true), ("undo-fresh", false)] {
        let sb = Sandbox::new(name);
        if seeded {
            seed(&sb);
        } else {
            sb.stub("claude");
            sb.stub("codex");
            std::fs::remove_dir(sb.dir("claude")).unwrap();
            std::fs::remove_dir(sb.dir("client")).unwrap();
        }
        let before = sb.snapshot();
        let out = sb.run(&["setup", "--offline", "--yes", "--url", &sb.url()]);
        let t = text(&out);
        assert_eq!(out.status.code(), Some(0), "{t}");
        assert!(t.contains("Claude Code: ready, run `claude` as usual"), "{t}");
        assert!(t.contains("Codex CLI: ready, run `codex` as usual"), "{t}");
        let settings: Value =
            serde_json::from_slice(&std::fs::read(sb.dir("claude").join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings["env"]["ANTHROPIC_BASE_URL"], sb.url());
        let config = String::from_utf8(std::fs::read(sb.dir("codex").join("config.toml")).unwrap()).unwrap();
        assert!(config.contains("[model_providers.poolgate]") && config.contains("model_provider = \"poolgate\""));
        assert!(!config.contains("env_key"));
        if seeded {
            assert_eq!(
                std::fs::read(sb.dir("claude").join("settings.json.poolgate-bak")).unwrap(),
                SETTINGS.as_bytes()
            );
            assert_eq!(std::fs::read(sb.dir("codex").join("config.toml.poolgate-bak")).unwrap(), CONFIG.as_bytes());
        }
        let applied = sb.snapshot();

        let out = sb.run(&["setup", "--offline", "--yes", "--url", &sb.url()]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert_eq!(sb.snapshot(), applied, "a second setup changes no file");

        let doctor = sb.run(&["doctor"]);
        let t = text(&doctor);
        assert!(t.contains("Claude Code: ready with `claude`"), "{t}");
        assert!(t.contains("Codex CLI: ready with `codex`"), "{t}");

        let out = sb.run(&["setup", "--undo", "--yes", "--dry-run"]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(sb.snapshot(), applied, "an undo dry run writes nothing");

        let out = sb.run(&["setup", "--undo", "--yes"]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        let mut after = sb.snapshot();
        let mut expected = before.clone();
        if !seeded {
            // The test created and removed these two directories itself; setup recreated
            // and undo removed them, so neither snapshot lists them.
            expected.retain(|p, _| !p.starts_with(sb.dir("claude")) && !p.starts_with(sb.dir("client")));
            after.retain(|p, _| !p.starts_with(sb.dir("claude")) && !p.starts_with(sb.dir("client")));
            assert!(
                !sb.dir("claude").exists() && !sb.dir("client").exists(),
                "undo removes the directories setup created"
            );
        }
        assert_eq!(after, expected);
        assert_eq!(sb.run(&["setup", "--undo", "--yes"]).status.code(), Some(0), "nothing left to undo");
        // Undone, the computer is not set up, and the doctor says so without a "ready".
        let t = text(&sb.run(&["doctor"]));
        assert!(t.contains("Claude Code: not set up on this computer: run `poolgate setup`"), "{t}");
        assert!(!t.contains("ready with"), "{t}");
    }
}

#[test]
fn undo_keeps_edits_made_after_setup() {
    let sb = Sandbox::new("undo-edits");
    seed(&sb);
    assert_eq!(sb.run(&["setup", "--offline", "--yes", "--url", &sb.url()]).status.code(), Some(0));
    let settings = sb.dir("claude").join("settings.json");
    let edited = String::from_utf8(std::fs::read(&settings).unwrap()).unwrap().replace("\"opus\"", "\"sonnet\"");
    std::fs::write(&settings, &edited).unwrap();
    let config = sb.dir("codex").join("config.toml");
    let mut c = std::fs::read(&config).unwrap();
    c.extend_from_slice(b"\n[profiles.mine]\nmodel = \"o3\"\n");
    std::fs::write(&config, &c).unwrap();

    let out = sb.run(&["setup", "--undo", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(
        String::from_utf8(std::fs::read(&settings).unwrap()).unwrap(),
        SETTINGS.replace("\"opus\"", "\"sonnet\"")
    );
    assert_eq!(
        String::from_utf8(std::fs::read(&config).unwrap()).unwrap(),
        format!("{CONFIG}\n[profiles.mine]\nmodel = \"o3\"\n")
    );
    assert!(!sb.dir("claude").join("settings.json.poolgate-bak").exists());
    assert!(!sb.dir("client").join("client.json").exists());
}

#[test]
fn undo_after_a_second_setup_keeps_edits_made_between_the_two() {
    for (name, original) in [("resetup-created", None), ("resetup-existing", Some("{\n  \"model\": \"sonnet\"\n}\n"))] {
        let sb = Sandbox::new(name);
        sb.stub("claude");
        sb.stub("codex");
        let settings = sb.dir("claude").join("settings.json");
        let config = sb.dir("codex").join("config.toml");
        if let Some(o) = original {
            std::fs::write(&settings, o).unwrap();
        }
        assert_eq!(sb.run(&["setup", "--offline", "--yes", "--url", &sb.url()]).status.code(), Some(0));

        // The user (or the client itself) edits both files after the first setup.
        let s = String::from_utf8(std::fs::read(&settings).unwrap()).unwrap();
        std::fs::write(&settings, s.replacen("{\n", "{\n  \"permissions\": {\"allow\": [\"Bash(ls)\"]},\n", 1))
            .unwrap();
        let mut c = std::fs::read(&config).unwrap();
        c.extend_from_slice(b"\n[profiles.mine]\nmodel = \"o3\"\n");
        std::fs::write(&config, &c).unwrap();

        let moved = format!("http://127.0.0.2:9/d/{KEY}");
        let out = sb.run(&["setup", "--offline", "--yes", "--url", &moved]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        let out = sb.run(&["setup", "--undo", "--yes"]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));

        let v: Value = serde_json::from_slice(&std::fs::read(&settings).expect("settings.json is kept")).unwrap();
        assert_eq!(v["permissions"], json!({"allow": ["Bash(ls)"]}), "{v}");
        assert!(v.get("env").is_none(), "{v}");
        if original.is_some() {
            assert_eq!(v["model"], "sonnet");
        }
        let c = String::from_utf8(std::fs::read(&config).expect("config.toml is kept")).unwrap();
        assert!(c.contains("[profiles.mine]\nmodel = \"o3\"\n"), "{c}");
        assert!(!c.contains("poolgate"), "{c}");
        assert!(!sb.dir("claude").join("settings.json.poolgate-bak").exists());
    }
}

#[test]
fn another_base_url_in_the_settings_is_overridden_and_a_profile_provider_is_not_ready() {
    let sb = Sandbox::new("not-ready");
    sb.stub("claude");
    sb.stub("codex");
    std::fs::write(
        sb.dir("claude").join("settings.json"),
        "{\"env\": {\"ANTHROPIC_BASE_URL\": \"https://other.example\"}}",
    )
    .unwrap();
    std::fs::write(
        sb.dir("codex").join("config.toml"),
        "profile = \"work\"\n\n[profiles.work]\nmodel_provider = \"openai\"\n",
    )
    .unwrap();

    let out = sb.run(&["setup", "--offline", "--yes", "--wrapper-only", "--url", &sb.url()]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(
        t.contains("Claude Code: run it with `poolgate claude`; ")
            && t.contains("sends plain `claude` to another URL, and `poolgate claude` overrides it with a --settings file of its own"),
        "{t}"
    );

    let out = sb.run(&["setup", "--offline", "--yes", "--client", "codex", "--url", &sb.url()]);
    let t = text(&out);
    assert!(t.contains("warning: the profile `work`") && t.contains("model_provider `openai`"), "{t}");

    let t = text(&sb.run(&["doctor"]));
    assert!(
        t.contains("plain `claude` goes there; `poolgate claude` overrides it with a --settings file of its own"),
        "{t}"
    );
    assert!(t.contains("Claude Code: ready with `poolgate claude`"), "{t}");
    assert!(t.contains("Codex CLI: not ready: the profile `work`"), "{t}");
}

#[test]
fn wrapper_only_writes_only_the_client_file() {
    let sb = Sandbox::new("wrapper-only");
    seed(&sb);
    let before = sb.snapshot();
    let out = sb.run(&["setup", "--offline", "--yes", "--wrapper-only", "--url", &sb.url()]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    // The seeded settings.json sets another base URL, which `poolgate claude` overrides; the
    // seeded config.toml leaves the wrapper free to choose the provider.
    assert!(
        t.contains("Claude Code: run it with `poolgate claude`; ") && t.contains("sends plain `claude` to another URL"),
        "{t}"
    );
    assert!(t.contains("Codex CLI: run it with `poolgate codex`."), "{t}");
    let mut after = sb.snapshot();
    let client = after.remove(&sb.dir("client").join("client.json")).expect("the client file is written");
    assert_eq!(after, before);
    let file: Value = serde_json::from_slice(&client).unwrap();
    assert_eq!(file["device_url"], sb.url());
}

#[test]
fn unsafe_files_are_left_alone() {
    let sb = Sandbox::new("refuse");
    sb.stub("claude");
    sb.stub("codex");
    std::fs::write(sb.dir("claude").join("settings.json"), "{\"env\": \"not an object\"}").unwrap();
    std::fs::write(sb.dir("codex").join("config.toml"), "[model_providers.poolgate]\nname = \"mine\"\n").unwrap();
    let before = sb.snapshot();
    let out = sb.run(&["setup", "--offline", "--yes", "--url", &sb.url()]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("left alone, its env is not an object; run it with `poolgate claude` instead"), "{t}");
    assert!(t.contains("defines the poolgate provider outside the poolgate markers"), "{t}");
    assert!(t.contains("Codex CLI: run it with `poolgate codex`."), "{t}");
    let mut after = sb.snapshot();
    after.remove(&sb.dir("client").join("client.json"));
    assert_eq!(after, before);
}

#[test]
fn setup_refuses_a_bad_url_or_no_url_without_a_terminal() {
    let sb = Sandbox::new("badurl");
    let out = sb.run(&["setup", "--offline", "--yes", "--url", &format!("http://h/d/{KEY}#frag")]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("--url is not a valid device URL"), "{}", text(&out));
    let out = sb.run(&["setup", "--offline", "--yes"]);
    assert_eq!(out.status.code(), Some(1));
    let t = text(&out);
    assert!(t.contains("pass --url \"http://<server>:8080/d/<key>\"") && t.contains("when a key is created"), "{t}");
    assert!(t.contains("Or pass --server http://<server>:8080"), "{t}");
    let out = sb.run(&["setup", "--offline", "--url", &sb.url()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("add --yes"), "{}", text(&out));
    assert!(sb.snapshot().is_empty());
}

/// Runs a blocking command from inside the async tests.
async fn blocking(sb: &Sandbox, cmd: Command) -> Output {
    let secret = sb.secret.clone();
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = cmd;
        cmd.stdin(std::process::Stdio::null()).output().unwrap()
    })
    .await
    .unwrap();
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(&secret), "the key appears in the output");
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_and_setup_against_a_server() {
    let env = common::Env::start().await;
    let (_, presented) = env.key("laptop-1", None, &["default"]).await;
    let good = format!("http://{}/d/{presented}", env.gate.addr);
    let mut sb = Sandbox::new("doctor");
    sb.secret = presented.clone();
    sb.stub("claude");

    let mut cmd = sb.command(&["doctor"]);
    cmd.env("POOLGATE_URL", &good);
    let out = blocking(&sb, cmd).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(
        t.contains(&format!("[ok  ] the server answers: poolgate {}, key \"laptop-1\"", env!("CARGO_PKG_VERSION"))),
        "{t}"
    );
    assert!(t.contains("Claude Code: ready with `poolgate claude`"), "{t}");
    assert!(t.contains("Codex CLI: not installed"), "{t}");

    let unknown_presented = "0000000000.UnknownUnknownUnknown";
    let unknown = format!("http://{}/d/{unknown_presented}", env.gate.addr);
    let mut sb_unknown = Sandbox::new("doctor-unknown");
    sb_unknown.secret = unknown_presented.to_owned();
    let mut cmd = sb_unknown.command(&["doctor"]);
    cmd.env("POOLGATE_URL", &unknown);
    let out = blocking(&sb_unknown, cmd).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(t.contains("[FAIL] the server does not know this key or it is disabled"), "{t}");

    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut cmd = sb.command(&["doctor"]);
    cmd.env("POOLGATE_URL", format!("http://127.0.0.1:{port}/d/{presented}"));
    let out = blocking(&sb, cmd).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(t.contains("[FAIL] the server cannot be reached"), "{t}");

    let out = blocking(&sb, sb.command(&["doctor"])).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("[FAIL] no device URL: run `poolgate setup` first"), "{}", text(&out));

    // Setup checks the key first and writes nothing when the server refuses it.
    let out = blocking(&sb_unknown, sb_unknown.command(&["setup", "--yes", "--url", &unknown])).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out).contains("the server does not know this key or it is disabled. Nothing was written."),
        "{}",
        text(&out)
    );
    assert!(sb_unknown.snapshot().is_empty());

    let out = blocking(&sb, sb.command(&["setup", "--yes", "--url", &good])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("Server: poolgate") && t.contains("key \"laptop-1\""), "{t}");
    let file: Value = serde_json::from_slice(&std::fs::read(sb.dir("client").join("client.json")).unwrap()).unwrap();
    assert_eq!(file["device_url"], good);
}

/// A device URL on the admin listener's address is named as the web UI's address, from the
/// admin listener's answer, by setup (which writes nothing) and by doctor.
#[tokio::test(flavor = "multi_thread")]
async fn the_admin_address_is_named_as_such() {
    let env = common::Env::start().await;
    let (_, presented) = env.key("laptop-admin", None, &["default"]).await;
    let on_admin = format!("http://{}/d/{presented}", env.gate.admin_addr);
    let mut sb = Sandbox::new("admin-address");
    sb.secret = presented.clone();
    sb.stub("claude");

    let out = blocking(&sb, sb.command(&["setup", "--yes", "--url", &on_admin])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains("this is the address of the poolgate web UI (the admin listener); devices use the server's device listener, port 8080 by default. Nothing was written."),
        "{t}"
    );
    assert!(sb.snapshot().is_empty());

    let mut cmd = sb.command(&["doctor"]);
    cmd.env("POOLGATE_URL", &on_admin);
    let out = blocking(&sb, cmd).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(t.contains("[FAIL] this is the address of the poolgate web UI"), "{t}");
}

/// Setup, doctor and the wrappers in a row against poolgate on pg-mock, then requests sent
/// to the addresses the clients were given, as the clients themselves would send them.
#[tokio::test(flavor = "multi_thread")]
async fn setup_doctor_and_wrappers_lead_the_clients_to_the_server() {
    let env = common::Env::start().await;
    env.sign_in("alpha", &["default"]).await;
    let (_, presented) = env.key("laptop-2", None, &["default"]).await;
    let device = format!("http://{}/d/{presented}", env.gate.addr);
    let mut sb = Sandbox::new("journey");
    sb.secret = presented.clone();
    sb.stub("claude");
    sb.stub("codex");

    let out = blocking(&sb, sb.command(&["setup", "--yes", "--url", &device])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("key \"laptop-2\""), "{t}");

    let out = blocking(&sb, sb.command(&["doctor"])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("Claude Code: ready with `claude`") && t.contains("Codex CLI: ready with `codex`"), "{t}");

    // Claude Code reads the address from its settings, the wrapper gives the same one.
    let settings: Value =
        serde_json::from_slice(&std::fs::read(sb.dir("claude").join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_BASE_URL"], device);
    let out = blocking(&sb, sb.command(&["claude", "-p", "hello"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let rec = sb.record();
    assert_eq!(rec["args"], json!(["-p", "hello"]));
    let base = rec["env"]["ANTHROPIC_BASE_URL"].as_str().unwrap().to_owned();
    assert_eq!(base, device);
    let resp = env
        .http
        .post(format!("{base}/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(common::Env::message_body("claude-sonnet-4-5", false, "journey").to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(common::served_by(&env.seen()), ["alpha"]);

    // The Codex CLI reads its provider from config.toml; the wrapper adds nothing then.
    let config = String::from_utf8(std::fs::read(sb.dir("codex").join("config.toml")).unwrap()).unwrap();
    let codex_base = format!("{device}/backend-api/codex");
    assert!(config.contains(&format!("base_url = \"{codex_base}\"")), "{config}");
    let out = blocking(&sb, sb.command(&["codex", "exec", "hi"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(sb.record()["args"], json!(["exec", "hi"]));
    let resp = env.http.get(format!("{codex_base}/models")).send().await.unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "the path is served; no ChatGPT account is signed in"
    );
    let v: Value = resp.json().await.unwrap();
    assert!(v["error"]["message"].as_str().unwrap().contains("no signed-in ChatGPT account"), "{v}");

    let out = blocking(&sb, sb.command(&["setup", "--undo", "--yes"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!sb.dir("client").join("client.json").exists());
}

/// What the test does, as the server's owner, with the key request `setup` sends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Approve,
    Deny,
    /// Lets the request wait.
    Nothing,
}

/// Runs `cmd` (a `setup` that sends a key request) while the test acts as the owner: it
/// waits for the request to be listed in the admin API, then answers it. Returns the output
/// and the request as the admin API listed it.
async fn with_owner(env: &common::Env, cmd: Command, owner: Owner) -> (Output, Option<Value>) {
    use std::time::{Duration, Instant};
    let run = tokio::task::spawn_blocking(move || {
        let mut cmd = cmd;
        cmd.stdin(std::process::Stdio::null()).output().unwrap()
    });
    let mut row = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while row.is_none() && !run.is_finished() && Instant::now() < deadline {
        row = env.get("/api/enrollments").await.as_array().unwrap().first().cloned();
        if row.is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    if let Some(r) = &row {
        let id = r["id"].as_str().unwrap();
        let answer = match owner {
            Owner::Approve => Some(("approve", Some(json!({})))),
            Owner::Deny => Some(("deny", None)),
            Owner::Nothing => None,
        };
        if let Some((what, body)) = answer {
            let (s, v) = env.api(reqwest::Method::POST, &format!("/api/enrollments/{id}/{what}"), body).await;
            assert!(s.is_success(), "{what}: {s} {v}");
        }
    }
    (run.await.unwrap(), row)
}

/// The key the client file holds, after checking that the output shows neither it nor its
/// secret.
fn delivered_key(sb: &Sandbox, out: &Output, server: &str) -> String {
    let file: Value = serde_json::from_slice(&std::fs::read(sb.dir("client").join("client.json")).unwrap()).unwrap();
    let device = file["device_url"].as_str().unwrap();
    let presented = device.strip_prefix(&format!("{server}/d/")).unwrap_or_else(|| panic!("{device}")).to_owned();
    let secret = presented.split_once('.').unwrap().1;
    for stream in [&out.stdout, &out.stderr] {
        let t = String::from_utf8_lossy(stream);
        assert!(!t.contains(&presented) && !t.contains(secret), "the key appears in the output:\n{t}");
    }
    presented
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_request_approved_in_the_web_ui_sets_the_computer_up() {
    let env = common::Env::start().await;
    env.open_key_requests().await;
    env.sign_in("alpha", &["default"]).await;
    let server = format!("http://{}", env.gate.addr);
    let sb = Sandbox::new("request-approved");
    sb.stub("claude");
    sb.stub("codex");
    let mut cmd = sb.command(&["setup", "--yes", "--server", &env.gate.addr.to_string()]);
    cmd.env("COMPUTERNAME", "LAPTOP-7");
    let (out, row) = with_owner(&env, cmd, Owner::Approve).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    let row = row.expect("the request was listed");
    assert_eq!(row["name"], "LAPTOP-7");
    for line in [
        format!("Asking {server} for a key named \"LAPTOP-7\" ...\n"),
        "Approve this computer in the poolgate web UI: page \"Keys\", under \"Key requests\".\n".to_owned(),
        format!("The code shown there must be:  {}\n", row["code"].as_str().unwrap()),
        "Waiting for the approval (10 minutes at most, Ctrl+C to give up) ...\n".to_owned(),
        "Approved: key \"LAPTOP-7\".\n".to_owned(),
        "Saved the key in poolgate's client file ".to_owned(),
        format!("Device URL: {server}/d/"),
        "key \"LAPTOP-7\"".to_owned(),
        "Claude Code: ready, run `claude` as usual".to_owned(),
        "Codex CLI: ready, run `codex` as usual".to_owned(),
    ] {
        assert!(t.contains(&line), "{line}\n{t}");
    }
    let presented = delivered_key(&sb, &out, &server);
    let device = format!("{server}/d/{presented}");
    let settings: Value =
        serde_json::from_slice(&std::fs::read(sb.dir("claude").join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_BASE_URL"], device);
    let config = String::from_utf8(std::fs::read(sb.dir("codex").join("config.toml")).unwrap()).unwrap();
    assert!(config.contains(&format!("base_url = \"{device}/backend-api/codex\"")), "{config}");
    assert!(env.get("/api/enrollments").await.as_array().unwrap().is_empty(), "the key was collected");

    // The delivered key works, and the request is gone.
    assert_eq!(env.ok(&presented, "claude-sonnet-4-5", "request-approved").await, reqwest::StatusCode::OK);
    assert_eq!(common::served_by(&env.seen()), ["alpha"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_request_refused_in_the_web_ui_writes_nothing() {
    let env = common::Env::start().await;
    env.open_key_requests().await;
    let sb = Sandbox::new("request-denied");
    seed(&sb);
    let before = sb.snapshot();
    let cmd =
        sb.command(&["setup", "--yes", "--name", "work laptop", "--server", &format!("http://{}", env.gate.addr)]);
    let (out, row) = with_owner(&env, cmd, Owner::Deny).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert_eq!(row.expect("the request was listed")["name"], "work laptop");
    assert!(
        t.contains("poolgate setup: the key request was refused in the poolgate web UI. Nothing was written."),
        "{t}"
    );
    assert_eq!(sb.snapshot(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_request_nobody_approves_expires_and_writes_nothing() {
    use std::time::Duration;
    let limits = poolgate::Limits {
        key_request_lifetime: Duration::from_secs(2),
        key_request_collect: Duration::from_secs(1),
        ..poolgate::Limits::default()
    };
    let env = common::Env::start_with(limits, None).await;
    env.open_key_requests().await;
    let sb = Sandbox::new("request-expired");
    let mut cmd = sb.command(&["setup", "--yes", "--server", &format!("http://{}", env.gate.addr)]);
    cmd.env("HOSTNAME", "  homeserver-7\n");
    let (out, row) = with_owner(&env, cmd, Owner::Nothing).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert_eq!(row.expect("the request was listed")["name"], "homeserver-7");
    assert!(t.contains("(2 seconds at most, Ctrl+C to give up)"), "{t}");
    assert!(t.contains("the key request expired before it was approved") && t.contains("Nothing was written."), "{t}");
    assert!(sb.snapshot().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn endings_that_send_no_request_or_get_no_key_write_nothing() {
    let env = common::Env::start().await;
    let sb = Sandbox::new("request-refusals");
    seed(&sb);
    let before = sb.snapshot();
    let device = format!("http://{}", env.gate.addr);

    // --dry-run says what would be asked and asks nothing.
    let mut cmd = sb.command(&["setup", "--dry-run", "--server", &device]);
    cmd.env("COMPUTERNAME", "LAPTOP-7");
    let out = blocking(&sb, cmd).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "Dry run: a key named \"LAPTOP-7\" would be requested from {device}; nothing was requested or written.\n"
        )
    );

    // The web UI's address.
    let out =
        blocking(&sb, sb.command(&["setup", "--yes", "--server", &format!("http://{}", env.gate.admin_addr)])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains("this is the address of the poolgate web UI (the admin listener); devices use the server's device listener, port 8080 by default. Nothing was written."),
        "{t}"
    );

    // A server that cannot be reached, here on this computer.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--server", &format!("127.0.0.1:{port}")])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains(&format!(
            "poolgate setup: http://127.0.0.1:{port} is this computer, and no poolgate answers there ("
        )),
        "{t}"
    );
    assert!(t.contains("Give the address of the computer that runs poolgate, as in `poolgate setup --server http://192.168.1.10:8080`. Nothing was written."), "{t}");

    // Key requests are closed until the server's owner opens them.
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--server", &device])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains(
            "poolgate setup: key requests are closed on this server right now: ask its owner to click \"Add a computer\" \
             on the Keys page of the poolgate web UI, which opens them for a few minutes, then run this command again. \
             Nothing was written."
        ),
        "{t}"
    );

    // The server's owner turned key requests off.
    env.patch("/api/settings", json!({"key_requests": false})).await;
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--server", &device])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(t.contains("this server has key requests turned off: create a key in the poolgate web UI"), "{t}");
    assert!(t.contains("--url") && t.contains("Nothing was written."), "{t}");

    // Options that make no sense together are refused before anything is sent.
    for args in [
        &["setup", "--server", &device, "--url", "http://h/d/0123456789.abc"][..],
        &["setup", "--server", &device, "--offline"],
    ] {
        let out = blocking(&sb, sb.command(args)).await;
        assert_eq!(out.status.code(), Some(2), "{}", text(&out));
        assert!(text(&out).contains("cannot be used with"), "{}", text(&out));
    }
    let mut cmd = sb.command(&["setup", "--yes", "--name", "laptop"]);
    cmd.env("POOLGATE_URL", format!("{device}/d/{KEY}"));
    let out = blocking(&sb, cmd).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("--name names the key a key request asks for, and this setup sends none"),
        "{}",
        text(&out)
    );

    assert!(env.get("/api/enrollments").await.as_array().unwrap().is_empty(), "no request was sent");
    assert_eq!(sb.snapshot(), before);
}

/// Without --yes and without a terminal to confirm, the delivered key stays in the client
/// file and nothing else is written; `--undo` then removes the client file.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivered_key_is_kept_when_the_changes_are_not_confirmed() {
    let env = common::Env::start().await;
    env.open_key_requests().await;
    let server = format!("http://{}", env.gate.addr);
    let sb = Sandbox::new("request-kept");
    seed(&sb);
    let before = sb.snapshot();
    let cmd = sb.command(&["setup", "--server", &server]);
    let (out, _) = with_owner(&env, cmd, Owner::Approve).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains("the Claude Code and Codex CLI files were left alone: add --yes to change them without a terminal"),
        "{t}"
    );
    assert!(t.contains("The new key stays in ") && t.contains("`poolgate claude` and `poolgate codex` use it."), "{t}");
    // The seeded settings.json sends plain `claude` elsewhere; `poolgate claude` overrides it.
    assert!(
        t.contains("Claude Code: ")
            && t.contains("sends plain `claude` to another URL, and `poolgate claude` overrides it"),
        "{t}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).ends_with("To undo: poolgate setup --undo\n"), "{t}");
    assert!(!t.contains("Nothing was written"), "{t}");
    let presented = delivered_key(&sb, &out, &server);
    let mut after = sb.snapshot();
    assert!(after.remove(&sb.dir("client").join("client.json")).is_some());
    assert_eq!(after, before, "only the client file is written");

    // The wrapper uses the key at once.
    let out = sb.run(&["claude", "-p", "hi"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(sb.record()["env"]["ANTHROPIC_BASE_URL"], format!("{server}/d/{presented}"));

    // Asking for another key would replace the one in the client file: without a terminal,
    // only --yes agrees to it, and nothing is sent before.
    let kept = sb.snapshot();
    let out = sb.run(&["setup", "--server", &server]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(t.contains("poolgate setup: this computer's client file already holds a device URL ("), "{t}");
    assert!(t.contains("add --yes to replace it without a terminal. Nothing was written."), "{t}");
    assert!(!t.contains(&presented), "{t}");
    assert!(env.get("/api/enrollments").await.as_array().unwrap().is_empty(), "no request was sent");
    assert_eq!(sb.snapshot(), kept);

    let out = sb.run(&["setup", "--undo", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(sb.snapshot(), before);
}

/// The files of Claude Code's and the Codex CLI's configuration directories, which no launch
/// may change.
fn client_files(sb: &Sandbox) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = sb.snapshot();
    files.retain(|p, _| !p.starts_with(sb.dir("client")));
    files
}

/// The settings file `poolgate claude` wrote in the client directory: the only one there.
fn claude_settings(sb: &Sandbox) -> PathBuf {
    let found: Vec<PathBuf> = std::fs::read_dir(sb.dir("client"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("claude-settings-"))
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.into_iter().next().unwrap()
}

/// The launchers' state file, read as JSON.
fn launch_state(sb: &Sandbox) -> Value {
    serde_json::from_slice(&std::fs::read(sb.dir("client").join("launch-state.json")).expect("the state file")).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn launchers_try_the_addresses_in_order_and_remember_the_one_that_answered() {
    let env = common::Env::start().await;
    let (_, presented) = env.key("laptop-3", None, &["default"]).await;
    let up = format!("http://{}", env.gate.addr);
    let down = closed_origin();
    let mut sb = Sandbox::new("fallback");
    sb.secret = presented.clone();
    for name in ["claude", "codex", "tool"] {
        sb.stub(name);
    }
    // The first address does not answer, so it is set up without the check.
    let first = format!("{down}/d/{presented}");
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--offline", "--url", &first, "--add-address", &up])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains(&format!("Other address {up}: not checked (--offline)")), "{t}");
    assert!(t.contains(&format!("  other addresses: {up}\n")), "{t}");
    assert!(
        t.contains(
            "Claude Code's and the Codex CLI's own files hold the first address only: plain `claude` and `codex` do \
             not fall back when it does not answer; `poolgate claude` and `poolgate codex` do."
        ),
        "{t}"
    );
    let files = client_files(&sb);
    let client_json = std::fs::read(sb.dir("client").join("client.json")).unwrap();
    let good = format!("{up}/d/{presented}");

    // Claude Code's settings.json names the first address: a --settings file names the one
    // that answered, before the arguments.
    let out = blocking(&sb, sb.command(&["claude", "-p", "hi"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stderr), format!("poolgate: using the poolgate server at {up}\n"));
    let rec = sb.record();
    let settings = claude_settings(&sb);
    assert_eq!(rec["args"], json!(["--settings", settings.to_str().unwrap(), "-p", "hi"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], good);
    let written: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(written, json!({"env": {"ANTHROPIC_BASE_URL": good}}));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(&settings).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(launch_state(&sb), json!({"last_answered": up}));

    // config.toml names the first address: the overrides name the one that answers.
    let out = blocking(&sb, sb.command(&["codex", "exec", "x"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let args = sb.record()["args"].clone();
    assert!(
        args.as_array()
            .unwrap()
            .contains(&json!(format!("model_providers.poolgate.base_url=\"{good}/backend-api/codex\""))),
        "{args}"
    );
    assert_eq!(args.as_array().unwrap()[10..], [json!("exec"), json!("x")]);

    let out = blocking(&sb, sb.command(&["run", "--", "tool", "a"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let rec = sb.record();
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], good);
    assert_eq!(rec["env"]["POOLGATE_CODEX_BASE_URL"], format!("{good}/backend-api/codex"));
    assert_eq!(client_files(&sb), files, "a launch changes no file of the clients");
    assert_eq!(std::fs::read(sb.dir("client").join("client.json")).unwrap(), client_json);

    // The doctor reports each address and the one the launchers would use.
    let out = blocking(&sb, sb.command(&["doctor"])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    for line in [
        format!("[warn] first address {down}: the server cannot be reached"),
        format!("[ok  ] other address {up}: the server answers: poolgate"),
        format!("[ok  ] the launchers would use {up} now, the one that answered last"),
        "[info] if no server answers: stop: the launchers stop and say which servers they tried".to_owned(),
        "Claude Code: ready with `poolgate claude` now; plain `claude` goes to the first address, which does not \
         answer"
            .to_owned(),
    ] {
        assert!(t.contains(&line), "{line}\n{t}");
    }

    // Undo deletes the launchers' files with the client file.
    let out = blocking(&sb, sb.command(&["setup", "--undo", "--yes"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(std::fs::read_dir(sb.dir("client")).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_does_not_know_the_key_ends_the_launch() {
    let env = common::Env::start().await;
    let up = format!("http://{}", env.gate.addr);
    let unknown = "0000000000.UnknownUnknownUnknown";
    let mut sb = Sandbox::new("unknown-key");
    sb.secret = unknown.to_owned();
    sb.stub("claude");
    let first = format!("{}/d/{unknown}", closed_origin());
    let out = blocking(
        &sb,
        sb.command(&[
            "setup",
            "--yes",
            "--offline",
            "--wrapper-only",
            "--url",
            &first,
            "--add-address",
            &up,
            "--if-down",
            "direct",
        ]),
    )
    .await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let out = blocking(&sb, sb.command(&["claude", "x"])).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("poolgate: {up}: the server does not know this key or it is disabled\n")
    );
    assert!(!sb.record_path().exists(), "the client must not start");
    let t = text(&blocking(&sb, sb.command(&["doctor"])).await);
    assert!(t.contains(&format!("[FAIL] other address {up}: the server does not know this key")), "{t}");
    assert!(t.contains("the launchers would stop: a server does not know this key"), "{t}");
}

#[test]
fn when_no_server_answers_the_launchers_stop_or_start_on_the_computers_own_sign_in() {
    let sb = Sandbox::new("if-down");
    for name in ["claude", "codex", "tool"] {
        sb.stub(name);
    }
    let (a, b) = (closed_origin(), closed_origin());
    let first = format!("{a}/d/{KEY}");
    let out = sb.run(&["setup", "--yes", "--offline", "--url", &first, "--add-address", &b]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let files = client_files(&sb);

    let out = sb.run(&["claude", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let t = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        t.starts_with(&format!("poolgate: no poolgate server answered:\n  {a}: the server cannot be reached")),
        "{t}"
    );
    assert!(t.contains(&format!("\n  {b}: the server cannot be reached")), "{t}");
    assert!(t.contains("`poolgate setup --if-down direct`"), "{t}");
    assert!(!sb.record_path().exists(), "the client must not start");

    // Choosing direct changes the client file only.
    let out = sb.run(&["setup", "--yes", "--offline", "--if-down", "direct"]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("client.json: update it") && t.contains("if no server answers: direct:"), "{t}");
    assert_eq!(client_files(&sb), files);
    let out = sb.run(&["setup", "--yes", "--offline"]);
    assert!(text(&out).contains("\nNothing to change.\n"), "{}", text(&out));
    let client_json = std::fs::read(sb.dir("client").join("client.json")).unwrap();
    let out = sb.run(&["doctor"]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains("[warn] no address answers: the launchers would start the clients on this computer's own sign-in"),
        "{t}"
    );
    assert!(t.contains("[info] if no server answers: direct: "), "{t}");

    let mut cmd = sb.command(&["claude", "x"]);
    cmd.env("ANTHROPIC_BASE_URL", "http://inherited.example");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "poolgate: no poolgate server answered ({a}, {b}); Claude Code starts on this computer's own sign-in\n"
        )
    );
    let rec = sb.record();
    let settings = claude_settings(&sb);
    assert_eq!(rec["args"], json!(["--settings", settings.to_str().unwrap(), "x"]));
    assert!(rec["env"].get("ANTHROPIC_BASE_URL").is_none(), "{rec}");
    let written: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(written, json!({"env": {"ANTHROPIC_BASE_URL": "https://api.anthropic.com"}}));

    // A --settings of the user's own is never doubled.
    let out = sb.run(&["claude", "--settings", "mine.json", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("the arguments already hold --settings"), "{}", text(&out));
    assert!(!sb.record_path().exists());

    let out = sb.run(&["codex", "exec", "x"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("the Codex CLI starts on this computer's own sign-in"), "{}", text(&out));
    assert_eq!(sb.record()["args"], json!(["-c", "model_provider=\"openai\"", "exec", "x"]));

    let mut cmd = sb.command(&["run", "--", "tool", "a"]);
    cmd.env("ANTHROPIC_BASE_URL", "http://inherited.example")
        .env("POOLGATE_CODEX_BASE_URL", "http://inherited.example");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        text(&out).contains("the command runs without ANTHROPIC_BASE_URL and POOLGATE_CODEX_BASE_URL"),
        "{}",
        text(&out)
    );
    let rec = sb.record();
    assert_eq!(rec["args"], json!(["a"]));
    assert!(rec["env"].get("ANTHROPIC_BASE_URL").is_none() && rec["env"].get("POOLGATE_CODEX_BASE_URL").is_none());
    assert_eq!(client_files(&sb), files, "a launch changes no file of the clients");
    assert_eq!(std::fs::read(sb.dir("client").join("client.json")).unwrap(), client_json);

    // POOLGATE_URL means that address alone, started without a check.
    let mut cmd = sb.command(&["claude", "y"]);
    cmd.env("POOLGATE_URL", &first);
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(out.stderr.is_empty(), "{}", text(&out));
    assert_eq!(sb.record()["env"]["ANTHROPIC_BASE_URL"], first);
    let mut cmd = sb.command(&["doctor"]);
    cmd.env("POOLGATE_URL", &first);
    let t = text(&sb.output(cmd));
    assert!(
        t.contains("[info] POOLGATE_URL is set: the launchers use its address alone, without a check or a fallback"),
        "{t}"
    );
    assert!(!t.contains("other address"), "{t}");
}

#[test]
fn an_address_that_never_answers_is_given_up_after_the_bound() {
    let sb = Sandbox::new("silent");
    sb.stub("claude");
    // Accepts connections and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_origin = format!("http://{}", silent.local_addr().unwrap());
    let server = Stub::known();
    let first = format!("{silent_origin}/d/{KEY}");
    let out =
        sb.run(&["setup", "--yes", "--offline", "--wrapper-only", "--url", &first, "--add-address", &server.origin]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let started = std::time::Instant::now();
    let out = sb.run(&["claude", "x"]);
    let took = started.elapsed();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains(&format!("using the poolgate server at {}", server.origin)), "{}", text(&out));
    assert!(took < std::time::Duration::from_secs(8), "{took:?}");
    assert_eq!(sb.record()["env"]["ANTHROPIC_BASE_URL"], format!("{}/d/{KEY}", server.origin));
    drop(silent);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setup_run_again_changes_only_what_it_is_asked() {
    let env = common::Env::start().await;
    let (_, presented) = env.key("laptop-4", None, &["default"]).await;
    let port = env.gate.addr.port();
    let up = format!("http://127.0.0.1:{port}");
    let good = format!("{up}/d/{presented}");
    let mut sb = Sandbox::new("rerun");
    sb.secret = presented.clone();
    seed(&sb);
    let before = sb.snapshot();

    let out = blocking(&sb, sb.command(&["setup", "--yes", "--url", &good])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let client = std::fs::read_to_string(sb.dir("client").join("client.json")).unwrap();
    assert!(!client.contains("addresses") && !client.contains("if_down"), "{client}");
    let applied = sb.snapshot();
    let out = blocking(&sb, sb.command(&["setup", "--yes"])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("client.json: unchanged") && t.contains("\nNothing to change.\n"), "{t}");
    assert_eq!(sb.snapshot(), applied);

    // Another address of the same server for the same key: the key stays, the files move.
    let alias = format!("http://localhost:{port}");
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--address", &alias])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains("key \"laptop-4\""), "{t}");
    let file: Value = serde_json::from_slice(&std::fs::read(sb.dir("client").join("client.json")).unwrap()).unwrap();
    assert_eq!(file["device_url"], format!("{alias}/d/{presented}"));
    let settings: Value =
        serde_json::from_slice(&std::fs::read(sb.dir("claude").join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_BASE_URL"], format!("{alias}/d/{presented}"));

    // Adding addresses: checked with the key, refused over plain http to a public host.
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--add-address", &up])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains(&format!("Other address {up}: the server answers: poolgate")), "{t}");
    let kept = sb.snapshot();
    let down = closed_origin();
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--add-address", &down])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains(&format!("--add-address {down}: the server cannot be reached"))
            && t.contains("Nothing was written."),
        "{t}"
    );
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--add-address", "http://203.0.113.5:8080"])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains(
            "poolgate setup: --add-address is an http:// address of a host that is not on this machine or a private \
             network: the device key, which travels in the URL, would cross the network in clear."
        ) && t.contains("add --insecure-http")
            && !t.contains("203.0.113.5"),
        "{t}"
    );
    assert_eq!(sb.snapshot(), kept);

    let out = blocking(&sb, sb.command(&["setup", "--list-addresses"])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains(&format!("  1. {alias}  (Claude Code's")), "{t}");
    assert!(t.contains(&format!("  2. {up}\n")), "{t}");
    assert!(!t.contains("/d/"), "{t}");
    assert!(t.contains("If no server answers: stop, the default: "), "{t}");

    // Removing the first address makes the next one first.
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--remove-address", &alias])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    assert!(t.contains(&format!("First address {alias}: removed; {up} becomes the first")), "{t}");
    let file: Value = serde_json::from_slice(&std::fs::read(sb.dir("client").join("client.json")).unwrap()).unwrap();
    assert_eq!(file["device_url"], good);
    assert!(file.get("addresses").is_none(), "{file}");

    // The undo record of the first run puts back the state from before poolgate.
    let out = blocking(&sb, sb.command(&["setup", "--undo", "--yes"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(sb.snapshot(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_address_whose_server_does_not_know_the_key_names_the_key_request() {
    let env = common::Env::start().await;
    let other = common::Env::start().await;
    let (_, presented) = env.key("laptop-5", None, &["default"]).await;
    let mut sb = Sandbox::new("address-unknown");
    sb.secret = presented.clone();
    sb.stub("claude");
    let good = format!("http://{}/d/{presented}", env.gate.addr);
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--wrapper-only", "--url", &good])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let kept = sb.snapshot();
    let elsewhere = format!("http://{}", other.gate.addr);
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--address", &elsewhere])).await;
    let t = text(&out);
    assert_eq!(out.status.code(), Some(1), "{t}");
    assert!(
        t.contains(&format!(
            "the server at {elsewhere} does not know this computer's key, or it is disabled there: ask it for a key \
             with `poolgate setup --server {elsewhere}`. Nothing was written."
        )),
        "{t}"
    );
    assert_eq!(sb.snapshot(), kept);
}

/// What another routing tool leaves in config.toml.
const ROUTED: &str = "model = \"other-model-1\"\nmodel_provider = \"router\"\nmodel_catalog_json = \"catalog.json\"\n\
                      model_reasoning_effort = \"high\"\n\n[model_providers.router]\nname = \"router\"\n";

#[test]
fn setup_sets_aside_what_another_routing_tool_left_for_the_codex_cli() {
    let sb = Sandbox::new("routed");
    sb.stub("codex");
    let config = sb.dir("codex").join("config.toml");
    std::fs::write(&config, ROUTED).unwrap();
    let out = sb.run(&["setup", "--yes", "--offline", "--client", "codex", "--url", &sb.url()]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(0), "{t}");
    for key in
        ["model = \"other-model-1\"", "model_catalog_json = \"catalog.json\"", "model_reasoning_effort = \"high\""]
    {
        assert!(
            t.contains(&format!("comment out `{key}`, left from the provider `router` that poolgate's replaces")),
            "{key}\n{t}"
        );
    }
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(
        written
            .starts_with("# set aside by poolgate setup: model = \"other-model-1\"\nmodel_provider = \"poolgate\"\n"),
        "{written}"
    );
    let doctor = text(&sb.run(&["doctor"]));
    assert!(!doctor.contains("model_catalog_json") && !doctor.contains("still sets"), "{doctor}");
    let out = sb.run(&["setup", "--yes", "--offline"]);
    assert!(text(&out).contains("\nNothing to change.\n"), "{}", text(&out));

    // A model catalog put back by hand while poolgate's provider is selected fails the
    // doctor; setup looked once already, so it leaves the keys set since to the user.
    std::fs::write(&config, written.replace("# set aside by poolgate setup: model_catalog_json", "model_catalog_json"))
        .unwrap();
    let doctor = text(&sb.run(&["doctor"]));
    assert!(
        doctor.contains("[FAIL] ")
            && doctor.contains("sets model_catalog_json at the top level while it selects the poolgate provider"),
        "{doctor}"
    );
    assert!(doctor.contains("To fix it, put a # in front of it"), "{doctor}");
    // A model the user sets after setup is the user's own: neither the doctor nor setup
    // takes it for the replaced provider's.
    let own = format!("model = \"gpt-5-codex\"\n{written}");
    std::fs::write(&config, &own).unwrap();
    let doctor = text(&sb.run(&["doctor"]));
    assert!(!doctor.contains("still sets"), "{doctor}");
    let out = sb.run(&["setup", "--yes", "--offline"]);
    assert!(text(&out).contains("\nNothing to change.\n"), "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), own);
    std::fs::write(&config, &written).unwrap();

    let out = sb.run(&["setup", "--undo", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), ROUTED);
}

#[test]
fn an_unknown_key_at_the_first_address_is_never_passed_over() {
    let sb = Sandbox::new("unknown-first");
    sb.stub("codex");
    let (unknown, known) = (Stub::unknown(), Stub::known());
    let first = format!("{}/d/{KEY}", unknown.origin);
    let out =
        sb.run(&["setup", "--yes", "--offline", "--wrapper-only", "--url", &first, "--add-address", &known.origin]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let out = sb.run(&["codex", "exec", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("poolgate: {}: the server does not know this key or it is disabled\n", unknown.origin)
    );
    assert!(!sb.record_path().exists(), "the client must not start");
    assert!(!sb.dir("client").join("launch-state.json").exists());
}

#[test]
fn only_an_answer_that_is_poolgates_counts() {
    let sb = Sandbox::new("not-poolgate");
    sb.stub("claude");
    let known = Stub::known();
    // A web server that answers every path, then one that answers 400 to everything: they
    // are passed over for the poolgate behind them.
    for stranger in [
        Stub::answering("200 OK", "<html>router login</html>"),
        Stub::answering("400 Bad Request", "<html>Bad Request</html>"),
    ] {
        let first = format!("{}/d/{KEY}", stranger.origin);
        let out =
            sb.run(&["setup", "--yes", "--offline", "--wrapper-only", "--url", &first, "--add-address", &known.origin]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        let out = sb.run(&["claude", "x"]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            format!("poolgate: using the poolgate server at {}\n", known.origin)
        );
        assert_eq!(sb.record()["env"]["ANTHROPIC_BASE_URL"], format!("{}/d/{KEY}", known.origin));
        // Nor is such a server taken as another address of this computer's.
        let first = format!("{}/d/{KEY}", known.origin);
        let out = sb.run(&["setup", "--yes", "--offline", "--wrapper-only", "--url", &first]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        let out = sb.run(&["setup", "--yes", "--add-address", &stranger.origin]);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(text(&out).contains("Nothing was written."), "{}", text(&out));
    }
}

/// What poolgate answers to a key used from outside its allowed sources.
const OUTSIDE: &str = r#"{"type":"error","error":{"type":"permission_error","message":"poolgate: this device key is not accepted from this address"}}"#;

#[test]
fn a_server_that_refuses_the_key_from_here_is_passed_over_but_never_for_direct() {
    let sb = Sandbox::new("refused");
    sb.stub("claude");
    let (refusing, known) = (Stub::answering("403 Forbidden", OUTSIDE), Stub::known());
    let first = format!("{}/d/{KEY}", refusing.origin);
    let out = sb.run(&[
        "setup",
        "--yes",
        "--offline",
        "--wrapper-only",
        "--url",
        &first,
        "--add-address",
        &known.origin,
        "--if-down",
        "direct",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let out = sb.run(&["claude", "x"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("poolgate: using the poolgate server at {}\n", known.origin)
    );
    assert_eq!(sb.record()["env"]["ANTHROPIC_BASE_URL"], format!("{}/d/{KEY}", known.origin));

    // Alone, the refusal ends the launch, though no server is up for the client either.
    let out = sb.run(&["setup", "--yes", "--offline", "--remove-address", &known.origin]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let out = sb.run(&["claude", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "poolgate: {}: the server refuses this key from here (HTTP 403): this device key is not accepted from \
             this address\n",
            refusing.origin
        )
    );
    assert!(!sb.record_path().exists(), "the client must not start");
    let t = text(&sb.run(&["doctor"]));
    assert!(
        t.contains(&format!("[FAIL] the launchers would stop: {} refuses this key from here", refusing.origin)),
        "{t}"
    );
}

/// What poolgate answers to the pool check when the key's route holds the pool.
const POOL_HELLO: &str = r#"{"ok":true,"poolgate":"9.9.9","key":"stub","pool":"redteam"}"#;
/// What poolgate answers to a path it does not serve, the pool check of a server that
/// predates the pool chosen at launch included.
const NO_ROUTE: &str = r#"{"type":"error","error":{"type":"not_found_error","message":"poolgate: no such route"}}"#;
/// The rule a pool name follows, as the launchers say it.
const POOL_RULE: &str = "must name a pool of 1 to 32 characters: a to z, 0 to 9, - and _";

#[test]
fn a_pool_goes_with_the_launchers_only_and_a_bad_name_stops_before_anything_is_contacted() {
    let sb = Sandbox::new("pool-cli");
    for name in ["claude", "codex", "tool"] {
        sb.stub(name);
    }
    let server = Stub::pooled("200 OK", POOL_HELLO);
    let first = format!("{}/d/{KEY}", server.origin);
    let out = sb.run(&["setup", "--yes", "--offline", "--wrapper-only", "--url", &first]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let files = sb.snapshot();

    for args in [
        &["--pool", "redteam", "setup", "--yes", "--offline"][..],
        &["--pool", "redteam", "setup", "--undo", "--yes"],
        &["--pool", "redteam", "doctor"],
        &["--pool=redteam", "serve"],
        &["--pool", "redteam", "update", "--check"],
        &["--pool", "redteam", "help"],
        &["--pool", "redteam", "help", "doctor"],
        &["--pool", "redteam", "--version"],
        &["--pool=redteam", "--help"],
    ] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}\n{}", text(&out));
        assert_eq!(String::from_utf8_lossy(&out.stderr), "poolgate: --pool goes with claude, codex and run\n");
        assert!(out.stdout.is_empty(), "{args:?}\n{}", text(&out));
    }
    assert_eq!(sb.snapshot(), files);

    let long = "a".repeat(33);
    for (args, var, source) in [
        (&["--pool", "Red", "claude", "x"][..], None, "--pool"),
        (&["--pool=", "codex", "exec"], None, "--pool"),
        (&["--pool", long.as_str(), "run", "--", "tool"], None, "--pool"),
        (&["--pool", KEY, "claude"], None, "--pool"),
        (&["claude", "x"], Some("red team"), "POOLGATE_POOL"),
        (&["codex", "exec"], Some("redteam/../x"), "POOLGATE_POOL"),
        (&["run", "--", "tool"], Some("Bad!"), "POOLGATE_POOL"),
    ] {
        let mut cmd = sb.command(args);
        if let Some(v) = var {
            cmd.env("POOLGATE_POOL", v);
        }
        let out = sb.output(cmd);
        assert_eq!(out.status.code(), Some(1), "{args:?}\n{}", text(&out));
        assert_eq!(String::from_utf8_lossy(&out.stderr), format!("poolgate: {source} {POOL_RULE}\n"), "{args:?}");
        assert!(!sb.record_path().exists(), "the client must not start: {args:?}");
    }
    assert!(server.seen().is_empty(), "nothing is contacted before the name is checked: {:?}", server.seen());
    assert_eq!(sb.snapshot(), files);

    // The other commands do not read POOLGATE_POOL.
    let mut cmd = sb.command(&["setup", "--yes", "--offline", "--wrapper-only", "--url", &first]);
    cmd.env("POOLGATE_POOL", "Bad!");
    let out = sb.output(cmd);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let plain = text(&sb.run(&["doctor"]));
    let mut cmd = sb.command(&["doctor"]);
    cmd.env("POOLGATE_POOL", "Bad!");
    let t = text(&sb.output(cmd));
    assert_eq!(t, plain);
    assert!(!server.seen().iter().any(|p| p.contains("/pool/")), "{:?}", server.seen());
}

#[test]
fn a_pool_from_the_option_or_the_variable_goes_into_the_base_urls() {
    let sb = Sandbox::new("pool-base");
    for name in ["claude", "codex", "tool"] {
        sb.stub(name);
    }
    let launch = |args: &[&str], pool_var: Option<&str>| {
        let mut cmd = sb.command(args);
        cmd.env("POOLGATE_URL", sb.url());
        if let Some(v) = pool_var {
            cmd.env("POOLGATE_POOL", v);
        }
        let out = sb.output(cmd);
        assert_eq!(out.status.code(), Some(0), "{args:?}\n{}", text(&out));
        (String::from_utf8_lossy(&out.stderr).into_owned(), sb.record())
    };
    let uses = |pool: &str| format!("poolgate: this launch uses the pool \"{pool}\" only\n");
    let pooled = format!("{}/pool/redteam", sb.url());

    // POOLGATE_URL is used without a check (nothing listens there), the pool in its address.
    let (stderr, rec) = launch(&["--pool", "redteam", "claude", "-p", "hi"], None);
    assert_eq!(stderr, uses("redteam"));
    assert_eq!(rec["args"], json!(["-p", "hi"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], pooled);
    assert!(rec["env"].get("POOLGATE_CODEX_BASE_URL").is_none(), "{rec}");
    let (stderr, rec) = launch(&["claude", "x"], Some("redteam"));
    assert_eq!(stderr, uses("redteam"));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], pooled);
    // The option wins over the variable, which is then not checked.
    let (stderr, rec) = launch(&["--pool=red_team-2", "claude", "x"], Some("Bad!"));
    assert_eq!(stderr, uses("red_team-2"));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], format!("{}/pool/red_team-2", sb.url()));
    // An empty variable is no pool.
    let (stderr, rec) = launch(&["claude", "x"], Some(""));
    assert_eq!(stderr, "");
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], sb.url());
    // After the subcommand, --pool is Claude Code's own option.
    let (stderr, rec) = launch(&["claude", "--pool", "x"], None);
    assert_eq!(stderr, "");
    assert_eq!(rec["args"], json!(["--pool", "x"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], sb.url());
    let (stderr, rec) = launch(&["--pool", "redteam", "claude", "--", "--pool", "x"], None);
    assert_eq!(stderr, uses("redteam"));
    assert_eq!(rec["args"], json!(["--", "--pool", "x"]));

    let (stderr, rec) = launch(&["--pool", "redteam", "codex", "exec", "--pool"], None);
    assert_eq!(stderr, uses("redteam"));
    assert_eq!(
        rec["args"],
        json!([
            "-c",
            "model_provider=\"poolgate\"",
            "-c",
            "model_providers.poolgate.name=\"poolgate\"",
            "-c",
            format!("model_providers.poolgate.base_url=\"{pooled}/backend-api/codex\""),
            "-c",
            "model_providers.poolgate.wire_api=\"responses\"",
            "-c",
            "model_providers.poolgate.supports_websockets=false",
            "exec",
            "--pool"
        ])
    );

    let (stderr, rec) = launch(&["run", "--", "tool", "a"], Some("redteam"));
    assert_eq!(stderr, uses("redteam"));
    assert_eq!(rec["args"], json!(["a"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], pooled);
    assert_eq!(rec["env"]["POOLGATE_CODEX_BASE_URL"], format!("{pooled}/backend-api/codex"));
    let (stderr, rec) = launch(&["--pool", "redteam", "run", "--", "tool", "--pool", "y"], None);
    assert_eq!(stderr, uses("redteam"));
    assert_eq!(rec["args"], json!(["--pool", "y"]));
    assert_eq!(rec["env"]["POOLGATE_CODEX_BASE_URL"], format!("{pooled}/backend-api/codex"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_with_a_pool_is_checked_by_the_server_and_served_by_that_pool_alone() {
    let env = common::Env::start().await;
    let (_, presented) = env.key("laptop-pool", None, &["default", "redteam"]).await;
    let up = format!("http://{}", env.gate.addr);
    let good = format!("{up}/d/{presented}");
    let pooled = format!("{good}/pool/redteam");
    let mut sb = Sandbox::new("pool-server");
    sb.secret = presented.clone();
    seed(&sb);
    sb.stub("tool");
    let before = sb.snapshot();
    // Claude Code's settings.json and config.toml then name the plain device URL.
    let out = blocking(&sb, sb.command(&["setup", "--yes", "--url", &good])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let files = client_files(&sb);
    let uses = "poolgate: this launch uses the pool \"redteam\" only\n";

    // settings.json names the plain device URL, which Claude Code applies over the
    // environment: a --settings file names the pool's.
    let out = blocking(&sb, sb.command(&["--pool", "redteam", "claude", "-p", "hi"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stderr), uses);
    let rec = sb.record();
    let settings = claude_settings(&sb);
    assert_eq!(rec["args"], json!(["--settings", settings.to_str().unwrap(), "-p", "hi"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], pooled);
    let written: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(written, json!({"env": {"ANTHROPIC_BASE_URL": pooled}}));
    assert!(!settings.file_name().unwrap().to_string_lossy().contains(&presented));
    // A launch without a pool needs no such file and is not given the pool's.
    let out = blocking(&sb, sb.command(&["claude", "x"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(out.stderr.is_empty(), "{}", text(&out));
    let rec = sb.record();
    assert_eq!(rec["args"], json!(["x"]));
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], good);

    // config.toml's block names the plain device URL: the overrides name the pool's.
    let out = blocking(&sb, sb.command(&["--pool", "redteam", "codex", "exec", "x"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stderr), uses);
    let args = sb.record()["args"].clone();
    assert!(
        args.as_array()
            .unwrap()
            .contains(&json!(format!("model_providers.poolgate.base_url=\"{pooled}/backend-api/codex\""))),
        "{args}"
    );
    assert_eq!(args.as_array().unwrap()[10..], [json!("exec"), json!("x")]);
    let out = blocking(&sb, sb.command(&["codex", "exec", "x"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(sb.record()["args"], json!(["exec", "x"]), "the plain launch uses config.toml's block");

    let mut cmd = sb.command(&["run", "--", "tool", "a"]);
    cmd.env("POOLGATE_POOL", "redteam");
    let out = blocking(&sb, cmd).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stderr), uses);
    let rec = sb.record();
    assert_eq!(rec["env"]["ANTHROPIC_BASE_URL"], pooled);
    assert_eq!(rec["env"]["POOLGATE_CODEX_BASE_URL"], format!("{pooled}/backend-api/codex"));

    // A pool outside the key's route ends the launch with the server's word for it.
    let refused = format!(
        "poolgate: {up}: this device key's route does not include the pool \"other\"; add the pool to this key's \
         route on the Keys screen of the poolgate web UI, with the edit button of the Route column\n"
    );
    let out = blocking(&sb, sb.command(&["--pool", "other", "claude", "x"])).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stderr), refused);
    let mut cmd = sb.command(&["run", "--", "tool", "a"]);
    cmd.env("POOLGATE_POOL", "other");
    let out = blocking(&sb, cmd).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stderr), refused);
    let out = blocking(&sb, sb.command(&["--pool", "other", "codex", "exec"])).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stderr), refused);
    assert!(!sb.record_path().exists(), "the client must not start");
    assert_eq!(client_files(&sb), files, "a launch changes no file of the clients");

    // Undo removes the settings file of the launch with a pool too.
    let out = blocking(&sb, sb.command(&["setup", "--undo", "--yes"])).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!settings.exists());
    assert_eq!(sb.snapshot(), before);
}

#[test]
fn the_pool_is_asked_of_the_address_picked_and_an_older_server_is_named() {
    let sb = Sandbox::new("pool-stub");
    sb.stub("claude");
    // Each case starts on a computer set up for its addresses alone, with no address that
    // answered at an earlier launch.
    let set_up = |first: &str, other: Option<&str>| {
        std::fs::remove_dir_all(sb.dir("client")).unwrap();
        std::fs::create_dir(sb.dir("client")).unwrap();
        let url = format!("{first}/d/{KEY}");
        let mut args = vec!["setup", "--yes", "--offline", "--wrapper-only", "--url", &url];
        if let Some(o) = other {
            args.extend(["--add-address", o]);
        }
        let out = sb.run(&args);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    };

    // The first address does not answer: the pool is asked of the one that does.
    let down = closed_origin();
    let server = Stub::pooled("200 OK", POOL_HELLO);
    set_up(&down, Some(&server.origin));
    let out = sb.run(&["--pool", "redteam", "claude", "x"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "poolgate: using the poolgate server at {}\npoolgate: this launch uses the pool \"redteam\" only\n",
            server.origin
        )
    );
    assert_eq!(server.seen(), ["/d/<key>/api/hello", "/d/<key>/pool/redteam/api/hello"]);
    assert_eq!(sb.record()["env"]["ANTHROPIC_BASE_URL"], format!("{}/d/{KEY}/pool/redteam", server.origin));

    // A server that predates the pool chosen at launch answers its "no such route".
    let older = Stub::pooled("404 Not Found", NO_ROUTE);
    set_up(&older.origin, None);
    let out = sb.run(&["--pool", "redteam", "claude", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "poolgate: {}: this poolgate server does not serve a pool chosen at launch: it must be upgraded\n",
            older.origin
        )
    );
    assert!(!sb.record_path().exists(), "the client must not start");
    let out = sb.run(&["claude", "x"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(out.stderr.is_empty(), "without a pool the older server serves as before\n{}", text(&out));
    assert_eq!(older.seen(), ["/d/<key>/api/hello", "/d/<key>/pool/redteam/api/hello", "/d/<key>/api/hello"]);
    sb.record();

    // What answers the pool path with the plain hello did not read the pool: the launch stops.
    let deaf = Stub::known();
    set_up(&deaf.origin, None);
    let out = sb.run(&["--pool", "redteam", "claude", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "poolgate: {}: asked about the pool \"redteam\", the server answered without naming it: nothing says \
             this launch would be served by that pool alone\n",
            deaf.origin
        )
    );
    assert_eq!(deaf.seen(), ["/d/<key>/api/hello", "/d/<key>/pool/redteam/api/hello"]);
    assert!(!sb.record_path().exists(), "the client must not start");

    // Any other answer is told in the words of the plain check, without the route advice.
    let refusing = Stub::pooled("403 Forbidden", OUTSIDE);
    set_up(&refusing.origin, None);
    let out = sb.run(&["--pool", "redteam", "claude", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "poolgate: {}: asked about the pool \"redteam\", the server refuses this key from here (HTTP 403): this \
             device key is not accepted from this address\n",
            refusing.origin
        )
    );
    let broken = Stub::pooled("502 Bad Gateway", "{}");
    set_up(&broken.origin, None);
    let out = sb.run(&["--pool", "redteam", "claude", "x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("poolgate: {}: asked about the pool \"redteam\", the server answered HTTP 502\n", broken.origin)
    );
    assert!(!sb.record_path().exists(), "the client must not start");
}

#[test]
fn a_launch_with_a_pool_never_starts_on_the_computers_own_sign_in() {
    let sb = Sandbox::new("pool-down");
    for name in ["claude", "codex", "tool"] {
        sb.stub(name);
    }
    let (a, b) = (closed_origin(), closed_origin());
    let first = format!("{a}/d/{KEY}");
    let out = sb.run(&[
        "setup",
        "--yes",
        "--offline",
        "--wrapper-only",
        "--url",
        &first,
        "--add-address",
        &b,
        "--if-down",
        "direct",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let files = sb.snapshot();
    let mut pooled_run = sb.command(&["run", "--", "tool", "a"]);
    pooled_run.env("POOLGATE_POOL", "redteam");
    for cmd in [
        sb.command(&["--pool", "redteam", "claude", "x"]),
        sb.command(&["--pool", "redteam", "codex", "exec"]),
        pooled_run,
    ] {
        let out = sb.output(cmd);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        let t = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            t.starts_with(&format!("poolgate: no poolgate server answered:\n  {a}: the server cannot be reached")),
            "{t}"
        );
        assert!(t.contains(&format!("\n  {b}: the server cannot be reached")), "{t}");
        assert!(
            t.ends_with(
                "\n`poolgate doctor` checks this computer's set-up; a launch with a pool never falls back to this \
                 computer's own sign-in.\n"
            ),
            "{t}"
        );
        assert!(!sb.record_path().exists(), "the client must not start");
        assert_eq!(sb.snapshot(), files, "no settings file for the vendor's own service either");
    }
}
