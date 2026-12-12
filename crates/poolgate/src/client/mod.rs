//! Laptop commands: `poolgate setup`, `claude`, `codex`, `run` and `doctor`. They point the
//! official clients at a poolgate device URL; they need no admin token and never talk to the
//! admin listener.
//!
//! Only `Ctx::from_env` reads the process environment; everything below it takes a `Ctx`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

mod device;
mod doctor;
pub(crate) mod hello;
mod jsonedit;
mod keyrequest;
mod launch;
mod record;
mod route;
mod setup;
mod tomledit;

use device::DeviceUrl;

/// A client `poolgate setup` can configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// Claude Code.
    Claude,
    /// The Codex CLI.
    Codex,
}

impl ClientKind {
    const ALL: [ClientKind; 2] = [ClientKind::Claude, ClientKind::Codex];

    /// The program name on PATH.
    fn program(self) -> &'static str {
        match self {
            ClientKind::Claude => "claude",
            ClientKind::Codex => "codex",
        }
    }

    /// The name shown to the user.
    fn label(self) -> &'static str {
        match self {
            ClientKind::Claude => "Claude Code",
            ClientKind::Codex => "Codex CLI",
        }
    }
}

/// What `poolgate claude`, `poolgate codex` and `poolgate run` do when no address of the
/// server answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IfDown {
    /// Stop and say which servers were tried.
    #[default]
    Stop,
    /// Start the client on this computer's own sign-in, without poolgate.
    Direct,
}

impl IfDown {
    fn name(self) -> &'static str {
        match self {
            IfDown::Stop => "stop",
            IfDown::Direct => "direct",
        }
    }

    /// One sentence saying what the launchers then do.
    fn explained(self) -> &'static str {
        match self {
            IfDown::Stop => "the launchers stop and say which servers they tried",
            IfDown::Direct => {
                "the launchers start the client on this computer's own sign-in, which talks to its vendor directly"
            }
        }
    }
}

/// `poolgate setup`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupArgs {
    /// The device URL, `<public URL>/d/<key>`.
    pub url: Option<String>,
    /// The server's device address: setup asks it for a key (a key request).
    pub server: Option<String>,
    /// A new first address for the key already set up.
    pub address: Option<String>,
    /// Server addresses to add after the others, for the same key.
    pub add_addresses: Vec<String>,
    /// Server addresses to remove.
    pub remove_addresses: Vec<String>,
    /// Lists the addresses and writes nothing.
    pub list_addresses: bool,
    /// What the launchers do when no address answers.
    pub if_down: Option<IfDown>,
    /// Accepts an http:// address of a host that is not on a private network.
    pub insecure_http: bool,
    /// The name a key request proposes for this computer's key.
    pub name: Option<String>,
    /// The clients to configure; empty means every one found.
    pub clients: Vec<ClientKind>,
    /// Writes only poolgate's own client file.
    pub wrapper_only: bool,
    /// Skips the check that the server knows the key.
    pub offline: bool,
    /// Applies without asking.
    pub yes: bool,
    /// Prints the plan and writes nothing.
    pub dry_run: bool,
    /// Puts back what an earlier setup changed.
    pub undo: bool,
}

/// Variable that holds the device URL and takes precedence over the client file.
const URL_VAR: &str = "POOLGATE_URL";
/// Variable that overrides the client directory.
const CLIENT_DIR_VAR: &str = "POOLGATE_CLIENT_DIR";
/// Variable `poolgate run` sets to the Codex base URL.
const CODEX_BASE_VAR: &str = "POOLGATE_CODEX_BASE_URL";
/// Variable that names the pool a launch is served by when `--pool` is not given.
const POOL_VAR: &str = "POOLGATE_POOL";
/// The option of `poolgate` that names the pool a launch is served by.
const POOL_OPTION: &str = "--pool";

/// What the laptop commands read from the process environment.
#[derive(Debug, Clone, Default)]
struct Ctx {
    /// Where the client file lives.
    client_dir: Option<PathBuf>,
    /// Claude Code's configuration directory.
    claude_dir: Option<PathBuf>,
    /// The Codex CLI's configuration directory.
    codex_dir: Option<PathBuf>,
    path: Option<OsString>,
    pathext: Option<OsString>,
    /// `POOLGATE_URL`, when set and not empty.
    url_var: Option<String>,
    /// `POOLGATE_POOL`, when set and not empty; only the launchers use it.
    pool_var: Option<String>,
    /// A proxy variable with a value is set.
    proxy_set: bool,
    /// `NO_PROXY`, else `no_proxy`.
    no_proxy: Option<String>,
    /// Standard input is a terminal.
    interactive: bool,
    /// This computer's name: `COMPUTERNAME`, else `HOSTNAME`, else `/etc/hostname`.
    host_name: Option<String>,
}

impl Ctx {
    fn from_env() -> Ctx {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let home =
            if cfg!(windows) { var("USERPROFILE").or_else(|| var("HOME")) } else { var("HOME") }.map(PathBuf::from);
        let client_dir = var(CLIENT_DIR_VAR).map(PathBuf::from).or_else(|| {
            if cfg!(windows) {
                var("APPDATA").map(|a| PathBuf::from(a).join("poolgate"))
            } else {
                var("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .or_else(|| home.as_ref().map(|h| h.join(".config")))
                    .map(|c| c.join("poolgate"))
            }
        });
        let proxy_set = std::env::vars_os()
            .any(|(k, v)| k.to_str().is_some_and(device::is_proxy_var) && !v.to_string_lossy().trim().is_empty());
        let no_proxy = ["NO_PROXY", "no_proxy"].iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()));
        let host_name = ["COMPUTERNAME", "HOSTNAME"]
            .iter()
            .find_map(|n| var(n).map(|v| v.to_string_lossy().into_owned()))
            .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
            .filter(|h| !h.trim().is_empty());
        Ctx {
            client_dir,
            claude_dir: var("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|h| h.join(".claude"))),
            codex_dir: var("CODEX_HOME").map(PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".codex"))),
            path: var("PATH"),
            pathext: var("PATHEXT"),
            url_var: var(URL_VAR).map(|v| v.to_string_lossy().into_owned()),
            pool_var: var(POOL_VAR).map(|v| v.to_string_lossy().into_owned()),
            proxy_set,
            no_proxy,
            interactive: std::io::IsTerminal::is_terminal(&std::io::stdin()),
            host_name,
        }
    }

    /// The pool a launch is served by: `option`, the value of `--pool`, else `POOLGATE_POOL`;
    /// `None` when neither names one. A name outside the pool-name rule is refused with the
    /// option or variable it came from, without repeating it.
    fn pool(&self, option: Option<OsString>) -> Result<Option<String>, String> {
        let (source, name) = match option {
            Some(value) => (POOL_OPTION, value.into_string().ok()),
            None => match &self.pool_var {
                Some(value) => (POOL_VAR, Some(value.clone())),
                None => return Ok(None),
            },
        };
        match name.filter(|n| crate::validate::is_pool_name(n)) {
            Some(name) => Ok(Some(name)),
            None => Err(format!("{source} must name a pool of 1 to 32 characters: a to z, 0 to 9, - and _")),
        }
    }

    fn find(&self, name: &str) -> Option<launch::Program> {
        launch::find(name, self.path.as_deref(), self.pathext.as_deref())
    }

    fn powershell(&self) -> Option<PathBuf> {
        launch::powershell(self.path.as_deref(), self.pathext.as_deref())
    }

    /// Where the device URL comes from: `POOLGATE_URL`, else the client file.
    fn device(&self) -> Result<(DeviceUrl, String), String> {
        if let Some(v) = &self.url_var {
            return DeviceUrl::parse(v)
                .map(|d| (d, URL_VAR.to_owned()))
                .map_err(|why| format!("{URL_VAR} is not a valid device URL: {why}"));
        }
        let dir = self.client_dir.as_ref().ok_or("no configuration directory is known: set POOLGATE_CLIENT_DIR")?;
        let file = record::load(dir)?;
        let url = file
            .and_then(|f| f.device_url)
            .ok_or_else(|| format!("no device URL: run `poolgate setup` first, or set {URL_VAR}"))?;
        let path = dir.join(record::FILE_NAME);
        DeviceUrl::parse(&url)
            .map(|d| (d, path.display().to_string()))
            .map_err(|why| format!("the device URL in {} is not valid: {why}", path.display()))
    }

    /// The addresses the launchers try: `POOLGATE_URL` alone, else the client file's first
    /// address followed by its other ones.
    fn addresses(&self) -> Result<Addresses, String> {
        let (first, source) = self.device()?;
        if self.url_var.is_some() {
            return Ok(Addresses { all: vec![first], if_down: IfDown::Stop, from_var: true });
        }
        let file = self.client_dir.as_ref().map(|d| record::load(d)).transpose()?.flatten().unwrap_or_default();
        let mut all = vec![first.clone()];
        for origin in &file.addresses {
            let device = first
                .at(origin)
                .map_err(|why| format!("an address in {source} is not a valid server address: {why}"))?;
            if !all.contains(&device) {
                all.push(device);
            }
        }
        Ok(Addresses { all, if_down: file.if_down.unwrap_or_default(), from_var: false })
    }

    /// The `NO_PROXY` variables a child needs so that it reaches the poolgate host directly;
    /// empty when no proxy variable is set or the current list already covers the host.
    /// Windows has one variable whatever the letter case; Unix programs read either.
    fn no_proxy_env(&self, device: &DeviceUrl) -> Vec<(String, OsString)> {
        if !self.proxy_set {
            return Vec::new();
        }
        let Some(list) = device::no_proxy_with(self.no_proxy.as_deref(), device.host()) else { return Vec::new() };
        let names: &[&str] = if cfg!(windows) { &["NO_PROXY"] } else { &["NO_PROXY", "no_proxy"] };
        names.iter().map(|n| ((*n).to_owned(), OsString::from(&list))).collect()
    }
}

/// The addresses the launchers try.
struct Addresses {
    /// The first address, then the other ones, all with the same key.
    all: Vec<DeviceUrl>,
    if_down: IfDown,
    /// Taken from `POOLGATE_URL`: that address alone, started without a check.
    from_var: bool,
}

/// Claude Code's base URL for its vendor's own service.
const ANTHROPIC_DIRECT: &str = "https://api.anthropic.com";
/// Variable that points Claude Code at a base URL.
const ANTHROPIC_VAR: &str = "ANTHROPIC_BASE_URL";

/// Finds `client` on PATH, or says it is missing.
fn program(ctx: &Ctx, client: ClientKind) -> Result<launch::Program, ExitCode> {
    ctx.find(client.program()).ok_or_else(|| {
        eprintln!("poolgate: `{}` ({}) was not found on PATH", client.program(), client.label());
        ExitCode::FAILURE
    })
}

/// Points the clients found on this machine at the device URL, or undoes it.
pub fn setup(args: SetupArgs) -> ExitCode {
    setup::run(&Ctx::from_env(), args)
}

/// The environment of a launcher and the pool it is served by, from `pool`, the value of
/// `--pool`, else `POOLGATE_POOL`; the exit code after saying why the name is refused.
/// Nothing is contacted before the name is checked.
fn launch_ctx(pool: Option<OsString>) -> Result<(Ctx, Option<String>), ExitCode> {
    let ctx = Ctx::from_env();
    match ctx.pool(pool) {
        Ok(pool) => Ok((ctx, pool)),
        Err(why) => {
            eprintln!("poolgate: {why}");
            Err(ExitCode::FAILURE)
        }
    }
}

/// Says, just before the client starts, that the launch is served by `pool` alone.
fn announce(pool: Option<&str>) {
    if let Some(pool) = pool {
        eprintln!("poolgate: this launch uses the pool \"{pool}\" only");
    }
}

/// Runs `claude` with `args` unchanged, pointed at the address `route` picks through
/// `ANTHROPIC_BASE_URL`, or at its vendor's service on this computer's own sign-in. With
/// `pool` (`--pool`, else `POOLGATE_POOL`), the base URL ends with `/pool/<pool>` and the
/// launch is served by that pool alone. When Claude Code's settings.json names another base
/// URL, which it applies over the environment, a `--settings` file naming the one to use
/// goes before `args`.
pub fn claude(pool: Option<OsString>, args: Vec<OsString>) -> ExitCode {
    let (ctx, pool) = match launch_ctx(pool) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let pool = pool.as_deref();
    let addresses = match route::addresses(&ctx) {
        Ok(a) => a,
        Err(code) => return code,
    };
    let program = match program(&ctx, ClientKind::Claude) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let first = addresses.all[0].full();
    let picked = match route::pick(&ctx, addresses, "Claude Code starts on this computer's own sign-in", pool) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let (target, used, env, remove) = match &picked {
        route::Route::Server(device) => {
            let base = device.client_base(pool);
            let mut env = vec![(ANTHROPIC_VAR.to_owned(), OsString::from(&base))];
            env.extend(ctx.no_proxy_env(device));
            let used = match pool {
                Some(pool) => format!("the pool \"{pool}\" of the poolgate server at {}", device.origin()),
                None => format!("the poolgate server at {}", device.origin()),
            };
            (base, used, env, Vec::new())
        }
        route::Route::Direct => {
            (ANTHROPIC_DIRECT.to_owned(), "Claude Code's own sign-in".to_owned(), Vec::new(), vec![ANTHROPIC_VAR])
        }
    };
    let mut full = Vec::with_capacity(args.len() + 2);
    match claude_settings_override(&ctx, &target, pool, Clash { first: &first, used: &used }, &args) {
        Ok(Some(file)) => {
            full.push(OsString::from("--settings"));
            full.push(file.into_os_string());
        }
        Ok(None) => {}
        Err(why) => {
            eprintln!("poolgate: {why}");
            return ExitCode::FAILURE;
        }
    }
    full.extend(args);
    announce(pool);
    launch::run(&program, &full, &env, &remove, ctx.powershell().as_deref())
}

/// What the refusal of a `--settings` argument names: the first address, which setup writes
/// into Claude Code's settings.json, and where this launch goes instead.
struct Clash<'a> {
    first: &'a str,
    used: &'a str,
}

/// The `--settings` file that makes Claude Code use `target` as its base URL, written in the
/// client directory, when its settings.json names another one or cannot be read with
/// certainty; `None` when the environment is enough. `pool` is the pool `target` names, if
/// any. The client directory is never created here, and a file that already holds these
/// bytes is left as it is.
fn claude_settings_override(
    ctx: &Ctx,
    target: &str,
    pool: Option<&str>,
    clash: Clash<'_>,
    args: &[OsString],
) -> Result<Option<PathBuf>, String> {
    let Some(settings) = ctx.claude_dir.as_ref().map(|d| d.join("settings.json")) else { return Ok(None) };
    let Ok(bytes) = std::fs::read(&settings) else { return Ok(None) };
    let named = jsonedit::inspect(&bytes).map(|view| view.base_url);
    if named.as_ref().is_ok_and(|url| url.as_deref().is_none_or(|u| u == target)) {
        return Ok(None);
    }
    let given = args.iter().any(|a| a.to_str().is_some_and(|a| a == "--settings" || a.starts_with("--settings=")));
    if given {
        return Err(settings_clash(&settings, named.as_ref().ok().cloned().flatten().as_deref(), clash));
    }
    let dir = ctx.client_dir.as_ref().filter(|d| d.is_dir()).ok_or_else(|| {
        format!(
            "{} sets env.ANTHROPIC_BASE_URL to another address, which Claude Code applies over the environment, \
                 and poolgate's client directory, where `poolgate claude` writes the settings file that overrides \
                 it, does not exist: run `poolgate setup`",
            settings.display()
        )
    })?;
    let file = dir.join(record::claude_settings_name(target, pool));
    let mut body = serde_json::to_vec_pretty(&serde_json::json!({ "env": { ANTHROPIC_VAR: target } }))
        .expect("a JSON object always serialises");
    body.push(b'\n');
    if std::fs::read(&file).is_ok_and(|current| current == body) {
        return Ok(Some(file));
    }
    record::write_private(&file, &body).map_err(|e| format!("cannot write {} ({e})", file.display()))?;
    Ok(Some(file))
}

/// Why `poolgate claude` cannot add its own `--settings` file when the arguments hold one,
/// by what Claude Code's settings.json at `settings` names: `named` is its base URL, `None`
/// when it cannot be read with certainty.
fn settings_clash(settings: &std::path::Path, named: Option<&str>, clash: Clash<'_>) -> String {
    let path = settings.display();
    let over = "Claude Code applies it over the environment, so `poolgate claude` would override it with a \
                --settings file of its own, and the arguments already hold --settings";
    match named {
        Some(url) if url == clash.first => format!(
            "{path} sets env.ANTHROPIC_BASE_URL to this computer's first poolgate address, as setup wrote it, and \
             this launch uses {} instead. {over}. Remove --settings from the arguments, or set \
             env.ANTHROPIC_BASE_URL in the settings file the arguments name",
            clash.used
        ),
        Some(_) => format!(
            "{path} sets env.ANTHROPIC_BASE_URL to another address. {over}. Remove --settings from the arguments, \
             or env.ANTHROPIC_BASE_URL from {path}"
        ),
        None => format!(
            "{path} cannot be read with certainty, and an env.ANTHROPIC_BASE_URL in it would count. {over}. Remove \
             --settings from the arguments, or fix {path}"
        ),
    }
}

/// Runs `codex` with `args` unchanged, pointed at the address `route` picks: through its
/// config.toml when setup's block there names that address, else through `-c` overrides
/// placed before `args`. With `pool` (`--pool`, else `POOLGATE_POOL`), the base URL holds
/// `/pool/<pool>` and the launch is served by that pool alone. On this computer's own
/// sign-in, an override puts the built-in provider back when config.toml selects poolgate's.
pub fn codex(pool: Option<OsString>, args: Vec<OsString>) -> ExitCode {
    let (ctx, pool) = match launch_ctx(pool) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let pool = pool.as_deref();
    let addresses = match route::addresses(&ctx) {
        Ok(a) => a,
        Err(code) => return code,
    };
    let program = match program(&ctx, ClientKind::Codex) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let picked = match route::pick(&ctx, addresses, "the Codex CLI starts on this computer's own sign-in", pool) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let view = ctx
        .codex_dir
        .as_ref()
        .and_then(|d| std::fs::read(d.join("config.toml")).ok())
        .and_then(|bytes| tomledit::inspect(&bytes).ok());
    let mut full = Vec::with_capacity(args.len() + 10);
    let env = match &picked {
        route::Route::Server(device) => {
            let base = device.codex_client_base(pool);
            if !view.as_ref().is_some_and(|v| v.in_place(&base)) {
                for o in tomledit::overrides(&base) {
                    full.push(OsString::from("-c"));
                    full.push(OsString::from(o));
                }
            }
            ctx.no_proxy_env(device)
        }
        route::Route::Direct => {
            if view.as_ref().is_some_and(|v| v.provider_selected || v.block_base_url.is_some()) {
                full.push(OsString::from("-c"));
                full.push(OsString::from(format!("model_provider=\"{}\"", tomledit::BUILT_IN_PROVIDER)));
            }
            Vec::new()
        }
    };
    full.extend(args);
    announce(pool);
    launch::run(&program, &full, &env, &[], ctx.powershell().as_deref())
}

/// Runs `command` (program then arguments) with the address `route` picks in
/// `ANTHROPIC_BASE_URL` and `POOLGATE_CODEX_BASE_URL`, or without either variable on this
/// computer's own sign-in. With `pool` (`--pool`, else `POOLGATE_POOL`), both base URLs
/// hold `/pool/<pool>` and the launch is served by that pool alone.
pub fn run(pool: Option<OsString>, command: Vec<OsString>) -> ExitCode {
    let (ctx, pool) = match launch_ctx(pool) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let pool = pool.as_deref();
    let addresses = match route::addresses(&ctx) {
        Ok(a) => a,
        Err(code) => return code,
    };
    let Some((program, args)) = command.split_first() else {
        eprintln!("poolgate run: name the command to run after --");
        return ExitCode::FAILURE;
    };
    let Some(found) = launch::resolve(program, ctx.path.as_deref(), ctx.pathext.as_deref()) else {
        eprintln!("poolgate run: {} was not found", addresses.all[0].scrub(&program.to_string_lossy()));
        return ExitCode::FAILURE;
    };
    let picked = match route::pick(
        &ctx,
        addresses,
        &format!("the command runs without {ANTHROPIC_VAR} and {CODEX_BASE_VAR}, on this computer's own sign-in"),
        pool,
    ) {
        Ok(r) => r,
        Err(code) => return code,
    };
    match &picked {
        route::Route::Server(device) => {
            let mut env = vec![
                (ANTHROPIC_VAR.to_owned(), OsString::from(device.client_base(pool))),
                (CODEX_BASE_VAR.to_owned(), OsString::from(device.codex_client_base(pool))),
            ];
            env.extend(ctx.no_proxy_env(device));
            announce(pool);
            launch::run(&found, args, &env, &[], ctx.powershell().as_deref())
        }
        route::Route::Direct => {
            launch::run(&found, args, &[], &[ANTHROPIC_VAR, CODEX_BASE_VAR], ctx.powershell().as_deref())
        }
    }
}

/// Checks this machine's set-up and reports; changes nothing.
pub fn doctor() -> ExitCode {
    doctor::run(&Ctx::from_env())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pool_option_wins_over_its_variable_and_a_bad_name_is_named_by_its_source() {
        let with_var = |v: Option<&str>| Ctx { pool_var: v.map(str::to_owned), ..Ctx::default() };
        assert_eq!(with_var(None).pool(None), Ok(None));
        assert_eq!(with_var(Some("redteam")).pool(None), Ok(Some("redteam".into())));
        assert_eq!(with_var(Some("Bad!")).pool(Some("red_team-2".into())), Ok(Some("red_team-2".into())));
        assert_eq!(with_var(Some("other")).pool(Some("redteam".into())), Ok(Some("redteam".into())));
        assert_eq!(with_var(None).pool(Some("a".repeat(32).into())), Ok(Some("a".repeat(32))));
        let rule = "must name a pool of 1 to 32 characters: a to z, 0 to 9, - and _";
        for bad in ["", "Red", "red team", "red.team", "é", "0123456789.abcDEF_-xyz"] {
            assert_eq!(with_var(None).pool(Some(bad.into())), Err(format!("--pool {rule}")), "{bad:?}");
            assert_eq!(with_var(Some(bad)).pool(None), Err(format!("POOLGATE_POOL {rule}")), "{bad:?}");
        }
        assert_eq!(with_var(None).pool(Some("a".repeat(33).into())), Err(format!("--pool {rule}")));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            let not_utf8 = OsString::from_vec(vec![b'r', 0xff]);
            assert_eq!(with_var(None).pool(Some(not_utf8)), Err(format!("--pool {rule}")));
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            // An unpaired surrogate.
            let not_utf8 = OsString::from_wide(&[u16::from(b'r'), 0xD800]);
            assert_eq!(with_var(None).pool(Some(not_utf8)), Err(format!("--pool {rule}")));
        }
    }

    #[test]
    fn a_settings_argument_is_refused_with_its_cause() {
        let settings = std::path::Path::new("settings.json");
        let first = "http://192.168.1.10:8080/d/0123456789.abcDEF_-xyz";
        let clash = || Clash { first, used: "the poolgate server at https://gateway.example.org" };
        let set_up = settings_clash(settings, Some(first), clash());
        assert!(set_up.starts_with("settings.json sets env.ANTHROPIC_BASE_URL to this computer's first poolgate address, as setup wrote it, and this launch uses the poolgate server at https://gateway.example.org instead"), "{set_up}");
        assert!(set_up.ends_with("Remove --settings from the arguments, or set env.ANTHROPIC_BASE_URL in the settings file the arguments name"), "{set_up}");
        let other = settings_clash(settings, Some("https://other.example.org"), clash());
        assert!(other.starts_with("settings.json sets env.ANTHROPIC_BASE_URL to another address"), "{other}");
        assert!(other.ends_with("or env.ANTHROPIC_BASE_URL from settings.json"), "{other}");
        let unread = settings_clash(settings, None, clash());
        assert!(unread.starts_with("settings.json cannot be read with certainty"), "{unread}");
        for text in [set_up, other, unread] {
            assert!(!text.contains("abcDEF") && !text.contains("0123456789"), "{text}");
        }
    }
}
