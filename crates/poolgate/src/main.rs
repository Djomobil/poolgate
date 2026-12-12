use std::ffi::OsString;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use pg_core::Provider;
use pg_upstream::Endpoints;
use poolgate::cli_login::LoginArgs;
use poolgate::client::{ClientKind, IfDown, SetupArgs};
use poolgate::net::IpRange;
use poolgate::ops::admin_token;
use poolgate::ops::banner::StartInfo;
use poolgate::{Limits, ServerConfig};

/// Accounts the built-in mock upstream starts with.
#[cfg(feature = "mock")]
const MOCK_ACCOUNTS: [&str; 4] = ["alpha", "bravo", "charlie", "redteam"];

#[derive(Parser)]
#[command(name = "poolgate", version, about = env!("CARGO_PKG_DESCRIPTION"))]
struct Cli {
    /// Serves this launch of `claude`, `codex` or `run` with one pool of the device key's
    /// route and no other: `poolgate --pool <NAME> claude`. Goes before the command [env:
    /// POOLGATE_POOL]
    #[arg(long, value_name = "NAME")]
    pool: Option<OsString>,
    #[command(subcommand)]
    command: Command,
}

/// Why `--pool` is refused before any command but the launchers.
const POOL_MISPLACED: &str = "poolgate: --pool goes with claude, codex and run";

/// True when `--pool` is given to a command it does not go with.
fn pool_misplaced(pool: Option<&OsString>, command: &Command) -> bool {
    pool.is_some() && !matches!(command, Command::Claude { .. } | Command::Codex { .. } | Command::Run { .. })
}

/// True when the command line gives `--pool` before a command that is not a launcher, or
/// before no command at all, as in `poolgate --pool x help` or `poolgate --pool x --version`:
/// clap answers those itself, before `pool_misplaced` can see them.
fn pool_before_other_command(args: &[OsString]) -> bool {
    let mut pool = false;
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        match arg.to_str() {
            Some("--pool") => {
                pool = true;
                rest.next();
            }
            Some(option) if option.starts_with('-') => pool |= option.starts_with("--pool="),
            Some(command) => return pool && !matches!(command, "claude" | "codex" | "run"),
            None => break,
        }
    }
    pool
}

// Parsed once at start and then taken apart: the size of `Serve` costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// Runs the gateway. Each option can also be given by the variable its help names: the
    /// option wins, and an empty variable counts as unset.
    Serve {
        /// Where devices connect [env: POOLGATE_LISTEN] [default: 127.0.0.1:8080]
        #[arg(long, value_name = "ADDR")]
        listen: Option<SocketAddr>,
        /// Where the admin API and the web UI are served [env: POOLGATE_ADMIN_LISTEN] [default: 127.0.0.1:8081]
        #[arg(long, value_name = "ADDR")]
        admin_listen: Option<SocketAddr>,
        #[cfg_attr(
            feature = "mock",
            arg(
                long,
                value_name = "DIR",
                help = "Database and master key [env: POOLGATE_DATA_DIR]. Defaults to ./data, or ./data-mock with --mock"
            )
        )]
        #[cfg_attr(
            not(feature = "mock"),
            arg(long, value_name = "DIR", help = "Database and master key [env: POOLGATE_DATA_DIR] [default: ./data]")
        )]
        data_dir: Option<PathBuf>,
        /// The master key file, when it is not master.key in the data folder: on another volume, or a
        /// container secret. Created there on a first start with an empty data folder [env:
        /// POOLGATE_MASTER_KEY_FILE]
        #[arg(long, value_name = "PATH")]
        master_key_file: Option<PathBuf>,
        /// Base of the URL handed to devices, e.g. http://192.168.1.10:8080 [env: POOLGATE_PUBLIC_URL]
        #[arg(long, value_name = "URL")]
        public_url: Option<String>,
        /// Address people open the web UI at in a browser, e.g. https://poolgate.example.org; shown at
        /// start, nothing else [env: POOLGATE_ADMIN_URL]
        #[arg(long, value_name = "URL")]
        admin_url: Option<String>,
        /// A reverse proxy in front of poolgate, as an address or a range such as 10.0.0.0/8 or
        /// fd00::/8: a request it passes on comes from the rightmost address of its
        /// X-Forwarded-For that is not a trusted proxy. Repeat for several [env:
        /// POOLGATE_TRUSTED_PROXIES, comma-separated]
        #[arg(long = "trusted-proxy", value_name = "CIDR")]
        trusted_proxies: Vec<String>,
        /// Connections the device listener holds at once, from all sources, 1 to 65536 [env:
        /// POOLGATE_MAX_CONNECTIONS] [default: 1024]
        #[arg(long, value_name = "N")]
        max_connections: Option<String>,
        /// Connections the device listener holds at once from one address, 1 to 65536 [env:
        /// POOLGATE_CONNECTIONS_PER_SOURCE] [default: 256]
        #[arg(long, value_name = "N")]
        connections_per_source: Option<String>,
        /// Requests of one device key whose answer is not over yet, for a key without a limit of
        /// its own, 1 to 1024; one more gets a 429 [env: POOLGATE_KEY_IN_FLIGHT] [default: 64]
        #[arg(long, value_name = "N")]
        key_in_flight: Option<String>,
        /// Failed authentications of one address within a minute that lock it out, 0 to 1000; 0
        /// turns the lockout off [env: POOLGATE_AUTH_FAILURES] [default: 10]
        #[arg(long, value_name = "N")]
        auth_failures: Option<String>,
        /// How long an address stays locked out, in seconds, 1 to 86400 [env:
        /// POOLGATE_AUTH_LOCKOUT_SECS] [default: 60]
        #[arg(long, value_name = "SECS")]
        auth_lockout_secs: Option<String>,
        /// Runs the fake upstream in-process and points poolgate at it.
        #[cfg(feature = "mock")]
        #[arg(long)]
        mock: bool,
        /// Where the fake upstream listens with --mock.
        #[cfg(feature = "mock")]
        #[arg(long, default_value = "127.0.0.1:8099")]
        mock_listen: SocketAddr,
    },
    /// Runs the fake upstream alone.
    #[cfg(feature = "mock")]
    MockUpstream {
        #[arg(long, default_value = "127.0.0.1:8099")]
        listen: SocketAddr,
    },
    /// Issues a new admin token; the previous one stops working.
    AdminToken {
        /// The server's data folder [env: POOLGATE_DATA_DIR] [default: ./data]
        #[arg(long, value_name = "DIR")]
        data_dir: Option<PathBuf>,
        /// The master key file, when the server reads it from outside the data folder [env:
        /// POOLGATE_MASTER_KEY_FILE]
        #[arg(long, value_name = "PATH")]
        master_key_file: Option<PathBuf>,
    },
    /// Asks the admin listener whether the server is up, for a container's health check: exit
    /// status 0 and no output when it answers, 1 and one line on standard error otherwise.
    Healthcheck {
        /// Admin base URL [default: http://127.0.0.1:<port of POOLGATE_ADMIN_LISTEN, else 8081>]
        #[arg(long, value_name = "URL")]
        url: Option<String>,
    },
    /// Writes a consistent copy of the database and of the master key into a new folder, while
    /// the server runs or not.
    Backup {
        /// The server's data folder [env: POOLGATE_DATA_DIR] [default: ./data]
        #[arg(long, value_name = "DIR")]
        data_dir: Option<PathBuf>,
        /// The master key file, when the server reads it from outside the data folder [env:
        /// POOLGATE_MASTER_KEY_FILE]
        #[arg(long, value_name = "PATH")]
        master_key_file: Option<PathBuf>,
        /// Folder that receives the new folder poolgate-backup-<UTC date and time>.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
    },
    /// Adds an account to a poolgate that runs elsewhere (another machine, a container),
    /// signing in with a browser on this machine. The admin token is read from --token-file
    /// or the POOLGATE_ADMIN_TOKEN variable.
    Login {
        /// Base URL of the poolgate admin API, e.g. http://192.168.1.10:8081.
        #[arg(long)]
        server: String,
        /// File holding the admin token.
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Pool given to the account when the sign-in creates it; repeat for several.
        #[arg(long = "pool")]
        pools: Vec<String>,
        /// Id of an existing account to sign in again.
        #[arg(long)]
        account: Option<String>,
        /// Prints the sign-in URL without opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Which subscription to sign in to: anthropic or codex.
        #[arg(long, default_value = "anthropic", value_parser = parse_provider)]
        provider: Provider,
        /// Sends the admin token over plain http:// even to a host that is not on this machine or
        /// a private network. Without it such an address is refused: the token would cross the
        /// network in clear.
        #[arg(long)]
        insecure_http: bool,
    },
    /// Points Claude Code and the Codex CLI on this machine at a poolgate device URL, or
    /// with --undo puts back what an earlier setup changed.
    Setup {
        /// The device URL, http://<server>:8080/d/<key>; the poolgate web UI gives the whole
        /// command when a key is created. Without it: a key request with --server, else
        /// POOLGATE_URL, else the client file, else questions on the terminal.
        #[arg(long, conflicts_with = "undo")]
        url: Option<String>,
        /// The server's device address, e.g. http://192.168.1.10:8080 (http:// when no scheme is
        /// given): asks it for a key for this computer, which the owner approves in the poolgate
        /// web UI after checking the code shown here, even when a device URL is already set up.
        #[arg(long, value_name = "ADDRESS", conflicts_with_all = ["url", "offline", "undo"])]
        server: Option<String>,
        /// The name proposed for this computer's key in a key request (--server, or an empty
        /// answer to the key question). Defaults to the computer's name.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["url", "offline", "undo"])]
        name: Option<String>,
        /// A new first address for the key already set up, e.g. https://gateway.example.org: the
        /// server there must know the key (with a terminal, setup offers a key request when it
        /// does not). Claude Code's and the Codex CLI's own files then hold this address.
        #[arg(long, value_name = "ADDRESS", conflicts_with_all = ["url", "server", "undo"])]
        address: Option<String>,
        /// Adds another address of the same server for the same key, tried by `poolgate claude`
        /// and `poolgate codex` when the ones before do not answer; repeat for several. The
        /// server there must know the key, unless --offline.
        #[arg(long = "add-address", value_name = "ADDRESS", conflicts_with = "undo")]
        add_addresses: Vec<String>,
        /// Removes one of this computer's addresses; repeat for several. Removing the first
        /// one makes the next one the first.
        #[arg(long = "remove-address", value_name = "ADDRESS", conflicts_with = "undo")]
        remove_addresses: Vec<String>,
        /// Lists this computer's addresses, without the key, and writes nothing.
        #[arg(long, conflicts_with_all = [
            "url", "server", "name", "address", "add_addresses", "remove_addresses", "if_down", "undo",
            "wrapper_only", "clients", "dry_run", "yes", "insecure_http", "offline",
        ])]
        list_addresses: bool,
        /// What `poolgate claude`, `poolgate codex` and `poolgate run` do when no address answers:
        /// stop, or direct to start the client on this computer's own sign-in, except for a launch
        /// with a pool (`poolgate --pool`), which stops. Default: stop.
        #[arg(long, value_enum, value_name = "CHOICE", conflicts_with = "undo")]
        if_down: Option<IfDown>,
        /// Accepts an http:// address of a host that is not on this machine or a private
        /// network. Without it such an address is refused: the device key travels in the URL
        /// and would cross the network in clear.
        #[arg(long, conflicts_with = "undo")]
        insecure_http: bool,
        /// Configures only this client; repeat for both. Defaults to every client found.
        #[arg(long = "client", value_enum, conflicts_with = "undo")]
        clients: Vec<ClientKind>,
        /// Writes only poolgate's own client file, for use with `poolgate claude` and `poolgate codex`.
        #[arg(long, conflicts_with = "undo")]
        wrapper_only: bool,
        /// Skips the check that the server knows the key.
        #[arg(long, conflicts_with = "undo")]
        offline: bool,
        /// Applies without asking for confirmation.
        #[arg(long)]
        yes: bool,
        /// Prints what would change and writes nothing.
        #[arg(long)]
        dry_run: bool,
        /// Puts back what an earlier setup changed.
        #[arg(long)]
        undo: bool,
    },
    /// Runs Claude Code through poolgate; every argument goes to `claude` unchanged. `poolgate
    /// --pool <NAME> claude` serves the launch with that pool of the key's route alone.
    #[command(disable_help_flag = true)]
    Claude {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<OsString>,
    },
    /// Runs the Codex CLI through poolgate; every argument goes to `codex` unchanged. `poolgate
    /// --pool <NAME> codex` serves the launch with that pool of the key's route alone.
    #[command(disable_help_flag = true)]
    Codex {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<OsString>,
    },
    /// Runs a command with the poolgate environment: `poolgate run -- <command> [arguments...]`.
    /// `poolgate --pool <NAME> run -- <command>` serves it with that pool of the key's route alone.
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, num_args = 1.., value_name = "COMMAND")]
        command: Vec<OsString>,
    },
    /// Checks this machine's poolgate set-up and reports; changes nothing.
    Doctor,
    /// Upgrades this program to the latest release on GitHub, after checking the download
    /// against its published SHA-256. Contacts GitHub only when run; on any failure the
    /// program stays as it was.
    Update {
        /// Only tells whether a newer release exists; downloads nothing and changes nothing.
        #[arg(long)]
        check: bool,
    },
}

fn parse_provider(value: &str) -> Result<Provider, String> {
    Provider::parse(value).ok_or_else(|| format!("{value:?} is not one of anthropic, codex"))
}

/// Reads an environment variable for an option; one that is empty or holds only white
/// space counts as unset.
type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).and_then(env_value)
}

/// A variable's value with the white space around it removed, `None` when nothing is left.
/// A value that is not UTF-8 is kept whole, for its reader to refuse.
fn env_value(raw: OsString) -> Option<OsString> {
    match raw.to_str() {
        Some(text) => Some(text.trim()).filter(|t| !t.is_empty()).map(OsString::from),
        None => Some(raw),
    }
}

/// The option, else its variable as text.
fn text_option(option: Option<String>, var: &str, env: EnvLookup<'_>) -> anyhow::Result<Option<String>> {
    match (option, env(var)) {
        (Some(v), _) => Ok(Some(v)),
        (None, None) => Ok(None),
        (None, Some(v)) => v.into_string().map(Some).map_err(|_| anyhow::anyhow!("{var} is not valid UTF-8")),
    }
}

/// The option, else its variable, else `default`.
fn addr_option(option: Option<SocketAddr>, var: &str, default: &str, env: EnvLookup<'_>) -> anyhow::Result<SocketAddr> {
    if let Some(addr) = option {
        return Ok(addr);
    }
    match text_option(None, var, env)? {
        Some(text) => text.trim().parse().map_err(|_| anyhow::anyhow!("{var} is not an address such as {default}")),
        None => Ok(default.parse()?),
    }
}

/// The option, else its variable.
fn path_option(option: Option<PathBuf>, var: &str, env: EnvLookup<'_>) -> Option<PathBuf> {
    option.or_else(|| env(var).map(PathBuf::from))
}

/// `--data-dir` of `admin-token` and `backup`: the option, else POOLGATE_DATA_DIR, else ./data.
fn data_dir_option(option: Option<PathBuf>, env: EnvLookup<'_>) -> PathBuf {
    path_option(option, "POOLGATE_DATA_DIR", env).unwrap_or_else(|| PathBuf::from("./data"))
}

/// `--master-key-file` of `serve`, `admin-token` and `backup`: the option, else
/// POOLGATE_MASTER_KEY_FILE.
fn master_key_option(option: Option<PathBuf>, env: EnvLookup<'_>) -> Option<PathBuf> {
    path_option(option, poolgate::ops::master_key::VARIABLE, env)
}

/// `--trusted-proxy` when given, else the comma-separated POOLGATE_TRUSTED_PROXIES. An
/// entry that is not a range is named by its position, never repeated.
fn trusted_proxies_option(option: Vec<String>, env: EnvLookup<'_>) -> anyhow::Result<Vec<IpRange>> {
    if !option.is_empty() {
        return option
            .iter()
            .enumerate()
            .map(|(i, text)| {
                text.parse::<IpRange>().map_err(|e| anyhow::anyhow!("--trusted-proxy (occurrence {}) {e}", i + 1))
            })
            .collect();
    }
    let Some(list) = text_option(None, "POOLGATE_TRUSTED_PROXIES", env)? else {
        return Ok(Vec::new());
    };
    list.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .enumerate()
        .map(|(i, entry)| {
            entry.parse::<IpRange>().map_err(|e| anyhow::anyhow!("POOLGATE_TRUSTED_PROXIES (entry {}) {e}", i + 1))
        })
        .collect()
}

/// A whole number from `min` to `max`: the option, else its variable; `None` when neither is
/// given. A refused value is named by its option or variable, never repeated.
fn count_option(
    option: Option<String>,
    flag: &str,
    var: &str,
    (min, max): (u64, u64),
    env: EnvLookup<'_>,
) -> anyhow::Result<Option<u64>> {
    let (name, text) = match option {
        Some(v) => (flag, Some(v)),
        None => (var, text_option(None, var, env)?),
    };
    let Some(text) = text else { return Ok(None) };
    match text.trim().parse::<u64>() {
        Ok(n) if (min..=max).contains(&n) => Ok(Some(n)),
        _ => anyhow::bail!("{name} must be a whole number from {min} to {max}"),
    }
}

/// The bounds `serve` can set as options, as given; `None` keeps the default.
#[derive(Debug, Default, Clone, PartialEq)]
struct LimitArgs {
    max_connections: Option<String>,
    connections_per_source: Option<String>,
    key_in_flight: Option<String>,
    auth_failures: Option<String>,
    auth_lockout_secs: Option<String>,
}

/// The server's bounds: the defaults, with what the options and variables set.
fn limits_option(args: LimitArgs, env: EnvLookup<'_>) -> anyhow::Result<Limits> {
    let mut limits = Limits::default();
    let as_usize = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    if let Some(n) =
        count_option(args.max_connections, "--max-connections", "POOLGATE_MAX_CONNECTIONS", (1, 65_536), env)?
    {
        limits.max_connections = as_usize(n);
    }
    if let Some(n) = count_option(
        args.connections_per_source,
        "--connections-per-source",
        "POOLGATE_CONNECTIONS_PER_SOURCE",
        (1, 65_536),
        env,
    )? {
        limits.device_connections_per_source = as_usize(n);
    }
    if let Some(n) = count_option(
        args.key_in_flight,
        "--key-in-flight",
        "POOLGATE_KEY_IN_FLIGHT",
        (1, u64::from(pg_core::MAX_KEY_IN_FLIGHT)),
        env,
    )? {
        limits.key_in_flight = as_usize(n);
    }
    if let Some(n) = count_option(args.auth_failures, "--auth-failures", "POOLGATE_AUTH_FAILURES", (0, 1000), env)? {
        limits.auth_failures = as_usize(n);
    }
    if let Some(n) =
        count_option(args.auth_lockout_secs, "--auth-lockout-secs", "POOLGATE_AUTH_LOCKOUT_SECS", (1, 86_400), env)?
    {
        limits.auth_lockout = std::time::Duration::from_secs(n);
    }
    Ok(limits)
}

/// The options of `serve` once their variables are read.
#[derive(Debug)]
struct ServeOptions {
    listen: SocketAddr,
    admin_listen: SocketAddr,
    /// `None`: the default folder, which depends on --mock.
    data_dir: Option<PathBuf>,
    master_key_file: Option<PathBuf>,
    public_url: Option<String>,
    admin_url: Option<String>,
    trusted_proxies: Vec<IpRange>,
    limits: Limits,
}

impl PartialEq for ServeOptions {
    fn eq(&self, other: &Self) -> bool {
        let bounds = |l: &Limits| {
            (l.max_connections, l.device_connections_per_source, l.key_in_flight, l.auth_failures, l.auth_lockout)
        };
        (&self.listen, &self.admin_listen, &self.data_dir, &self.master_key_file)
            == (&other.listen, &other.admin_listen, &other.data_dir, &other.master_key_file)
            && (&self.public_url, &self.admin_url, &self.trusted_proxies)
                == (&other.public_url, &other.admin_url, &other.trusted_proxies)
            && bounds(&self.limits) == bounds(&other.limits)
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_options(
    listen: Option<SocketAddr>,
    admin_listen: Option<SocketAddr>,
    data_dir: Option<PathBuf>,
    master_key_file: Option<PathBuf>,
    public_url: Option<String>,
    admin_url: Option<String>,
    trusted_proxies: Vec<String>,
    limit_args: LimitArgs,
    env: EnvLookup<'_>,
) -> anyhow::Result<ServeOptions> {
    let public_url = text_option(public_url, "POOLGATE_PUBLIC_URL", env)?
        .map(|u| poolgate::ops::base_url("the public URL (--public-url, POOLGATE_PUBLIC_URL)", &u))
        .transpose()?;
    let admin_url = text_option(admin_url, "POOLGATE_ADMIN_URL", env)?
        .map(|u| poolgate::ops::base_url("the admin URL (--admin-url, POOLGATE_ADMIN_URL)", &u))
        .transpose()?;
    Ok(ServeOptions {
        listen: addr_option(listen, "POOLGATE_LISTEN", "127.0.0.1:8080", env)?,
        admin_listen: addr_option(admin_listen, "POOLGATE_ADMIN_LISTEN", "127.0.0.1:8081", env)?,
        data_dir: path_option(data_dir, "POOLGATE_DATA_DIR", env),
        master_key_file: master_key_option(master_key_file, env),
        public_url,
        admin_url,
        trusted_proxies: trusted_proxies_option(trusted_proxies, env)?,
        limits: limits_option(limit_args, env)?,
    })
}

/// The client, the value of a `--pool` before it, and its arguments when the command line is
/// `poolgate [--pool <NAME>] claude ...` or `poolgate [--pool <NAME>] codex ...`: every
/// argument after the subcommand, exactly as given. Parsed by clap, a first `--` would be
/// taken as clap's own separator and not reach the client.
fn wrapper_call(args: &[OsString]) -> Option<(ClientKind, Option<OsString>, Vec<OsString>)> {
    let (pool, at) = match args.get(1)?.to_str() {
        Some("--pool") => (Some(args.get(2)?.clone()), 3),
        Some(given) => match given.strip_prefix("--pool=") {
            Some(value) => (Some(OsString::from(value)), 2),
            None => (None, 1),
        },
        None => return None,
    };
    let kind = match args.get(at)?.to_str()? {
        "claude" => ClientKind::Claude,
        "codex" => ClientKind::Codex,
        _ => return None,
    };
    Some((kind, pool, args[at + 1..].to_vec()))
}

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().collect();
    match wrapper_call(&raw) {
        Some((ClientKind::Claude, pool, args)) => return poolgate::client::claude(pool, args),
        Some((ClientKind::Codex, pool, args)) => return poolgate::client::codex(pool, args),
        None => {}
    }
    let Cli { pool, command } = match Cli::try_parse_from(&raw) {
        Ok(cli) => cli,
        Err(e) => {
            if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion)
                && pool_before_other_command(&raw)
            {
                eprintln!("{POOL_MISPLACED}");
                return ExitCode::FAILURE;
            }
            e.exit()
        }
    };
    if pool_misplaced(pool.as_ref(), &command) {
        eprintln!("{POOL_MISPLACED}");
        return ExitCode::FAILURE;
    }
    // The laptop commands run before any logging is set up: the wrappers print nothing of
    // their own, and nothing may echo the device URL.
    let command = match command {
        Command::Setup {
            url,
            server,
            name,
            address,
            add_addresses,
            remove_addresses,
            list_addresses,
            if_down,
            insecure_http,
            clients,
            wrapper_only,
            offline,
            yes,
            dry_run,
            undo,
        } => {
            return poolgate::client::setup(SetupArgs {
                url,
                server,
                address,
                add_addresses,
                remove_addresses,
                list_addresses,
                if_down,
                insecure_http,
                name,
                clients,
                wrapper_only,
                offline,
                yes,
                dry_run,
                undo,
            });
        }
        Command::Claude { args } => return poolgate::client::claude(pool, args),
        Command::Codex { args } => return poolgate::client::codex(pool, args),
        Command::Run { command } => return poolgate::client::run(pool, command),
        Command::Doctor => return poolgate::client::doctor(),
        Command::Healthcheck { url } => return healthcheck(url, &process_env),
        Command::Update { check } => return update(check, &process_env),
        other => other,
    };
    match server_main(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:?}");
            ExitCode::FAILURE
        }
    }
}

/// `poolgate healthcheck`: no output on success, one line on standard error otherwise.
fn healthcheck(url: Option<String>, env: EnvLookup<'_>) -> ExitCode {
    let checked = (|| {
        let base = match url {
            Some(u) => u,
            None => {
                let listen = text_option(None, "POOLGATE_ADMIN_LISTEN", env).map_err(|e| e.to_string())?;
                poolgate::ops::health::default_base(listen.as_deref())?
            }
        };
        let target = poolgate::ops::health::health_url(&base)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("starting the runtime: {e}"))?;
        runtime.block_on(poolgate::ops::health::check(&target))
    })();
    match checked {
        Ok(()) => ExitCode::SUCCESS,
        Err(line) => {
            eprintln!("poolgate healthcheck: {line}");
            ExitCode::FAILURE
        }
    }
}

/// `poolgate update`: the refusals that need no request, then `poolgate::update::run`. Exit
/// status 0 when it ends well, 1 with one line on standard error otherwise.
fn update(check: bool, env: EnvLookup<'_>) -> ExitCode {
    let done = (|| {
        if poolgate::update::in_container(env(poolgate::update::CONTAINER_VARIABLE).is_some(), |p| p.exists()) {
            return Err(poolgate::update::IN_CONTAINER.to_owned());
        }
        let target = poolgate::update::release_target().ok_or_else(|| poolgate::update::FROM_SOURCE.to_owned())?;
        let program = poolgate::update::this_program()?;
        let notices = poolgate::update::notice_dir(&program, env("XDG_DATA_HOME"), env("HOME"));
        poolgate::update::run(&poolgate::update::Request {
            origin: poolgate::update::REPOSITORY,
            target,
            current: env!("CARGO_PKG_VERSION"),
            program: &program,
            notices: notices.as_deref(),
            check,
        })
    })();
    match done {
        Ok(_) => ExitCode::SUCCESS,
        Err(text) => {
            eprintln!("poolgate update: {text}");
            ExitCode::FAILURE
        }
    }
}

fn server_main(command: Command) -> anyhow::Result<()> {
    match command {
        Command::AdminToken { data_dir, master_key_file } => {
            let key_file = master_key_option(master_key_file, &process_env);
            return admin_token(&data_dir_option(data_dir, &process_env), key_file.as_deref());
        }
        Command::Backup { data_dir, master_key_file, to } => {
            let key_file = master_key_option(master_key_file, &process_env);
            return backup(&data_dir_option(data_dir, &process_env), key_file.as_deref(), &to);
        }
        _ => {}
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().context("starting the runtime")?;
    runtime.block_on(run(command))
}

fn admin_token(data_dir: &Path, master_key_file: Option<&Path>) -> anyhow::Result<()> {
    let token = poolgate::issue_admin_token(data_dir, master_key_file)?;
    println!("New admin token (shown once, the previous one no longer works):\n  {token}");
    match admin_token::remove_leftover(data_dir) {
        Ok(Some(path)) => println!("Removed {}: the token it held no longer works.", path.display()),
        Ok(None) => {}
        Err(e) => eprintln!(
            "Could not remove {} ({e}): delete it, the token it holds no longer works.",
            data_dir.join(admin_token::FILE_NAME).display()
        ),
    }
    Ok(())
}

fn backup(data_dir: &Path, master_key_file: Option<&Path>, to: &Path) -> anyhow::Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let folder = poolgate::ops::backup::run(data_dir, master_key_file, to, i64::try_from(now).unwrap_or(i64::MAX))?;
    println!("Backup written to {}", folder.display());
    for line in poolgate::ops::backup::NOTES {
        println!("{line}");
    }
    if let Some(key_file) = master_key_file {
        println!("{}", poolgate::ops::backup::note_for_key_file(key_file));
    }
    Ok(())
}

fn print_exposure_warning(what: &str, addr: SocketAddr) {
    if let Some(warning) = poolgate::ops::banner::exposure_warning(what, addr) {
        println!("{warning}");
    }
}

/// Resolves on Ctrl-C, or on SIGTERM where there is one.
async fn stop_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("listening for SIGTERM")?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.context("waiting for Ctrl-C"),
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.context("waiting for Ctrl-C")
    }
}

#[cfg(feature = "mock")]
async fn start_mock(listen: SocketAddr) -> anyhow::Result<pg_mock::MockUpstream> {
    let mock = pg_mock::start(listen).await.with_context(|| format!("starting the mock upstream on {listen}"))?;
    for name in MOCK_ACCOUNTS {
        mock.control.add_account(name);
    }
    Ok(mock)
}

async fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Serve {
            listen,
            admin_listen,
            data_dir,
            master_key_file,
            public_url,
            admin_url,
            trusted_proxies,
            max_connections,
            connections_per_source,
            key_in_flight,
            auth_failures,
            auth_lockout_secs,
            #[cfg(feature = "mock")]
            mock,
            #[cfg(feature = "mock")]
            mock_listen,
        } => {
            let limit_args =
                LimitArgs { max_connections, connections_per_source, key_in_flight, auth_failures, auth_lockout_secs };
            let options = serve_options(
                listen,
                admin_listen,
                data_dir,
                master_key_file,
                public_url,
                admin_url,
                trusted_proxies,
                limit_args,
                &process_env,
            )?;
            #[cfg(feature = "mock")]
            let mock_server = if mock { Some(start_mock(mock_listen).await?) } else { None };
            #[cfg(feature = "mock")]
            let endpoints = match &mock_server {
                Some(m) => Endpoints::mock(&m.base_url),
                None => Endpoints::anthropic(),
            };
            #[cfg(not(feature = "mock"))]
            let (mock, endpoints) = (false, Endpoints::anthropic());
            let data_dir =
                options.data_dir.unwrap_or_else(|| PathBuf::from(if mock { "./data-mock" } else { "./data" }));
            let running = poolgate::start(ServerConfig {
                listen: options.listen,
                admin_listen: options.admin_listen,
                data_dir: Some(data_dir.clone()),
                master_key_file: options.master_key_file.clone(),
                endpoints,
                mock,
                public_url: options.public_url,
                trusted_proxies: options.trusted_proxies.clone(),
                limits: options.limits,
            })
            .await?;

            let info = StartInfo {
                version: env!("CARGO_PKG_VERSION"),
                public_url: &running.public_url,
                admin_url: options.admin_url.as_deref(),
                addr: running.addr,
                admin_addr: running.admin_addr,
                data_dir: &data_dir,
            };
            for line in poolgate::ops::banner::lines(&info) {
                println!("{line}");
            }
            #[cfg(feature = "mock")]
            if let Some(m) = &mock_server {
                println!("  mock upstream       {} (accounts: {})", m.base_url, MOCK_ACCOUNTS.join(", "));
            }
            if let Some(key_file) = &options.master_key_file {
                println!("  master key          {}", key_file.display());
            }
            if !options.trusted_proxies.is_empty() {
                let ranges: Vec<String> = options.trusted_proxies.iter().map(IpRange::to_string).collect();
                println!("  trusted proxies     {}", ranges.join(", "));
            }
            for line in poolgate::ops::banner::limit_lines(&options.limits) {
                println!("{line}");
            }
            if let Some(token) = &running.new_admin_token {
                let delivery = admin_token::deliver(&data_dir, token, std::io::stdout().is_terminal());
                for line in admin_token::lines(&delivery, token) {
                    println!("{line}");
                }
            }
            print_exposure_warning("device", running.addr);
            print_exposure_warning("admin", running.admin_addr);
            #[cfg(feature = "mock")]
            if let Some(m) = &mock_server {
                print_exposure_warning("mock upstream", m.addr);
            }
            let trusts_a_proxy = !options.trusted_proxies.is_empty();
            if let Some(note) = poolgate::ops::banner::untrusted_proxy_note(running.addr, trusts_a_proxy) {
                println!("{note}");
            }

            stop_signal().await?;
            println!("stopping: letting requests in flight finish");
            running.shutdown().await;
            #[cfg(feature = "mock")]
            drop(mock_server);
            Ok(())
        }
        #[cfg(feature = "mock")]
        Command::MockUpstream { listen } => {
            let mock = start_mock(listen).await?;
            println!("mock upstream on {} (accounts: {})", mock.base_url, MOCK_ACCOUNTS.join(", "));
            print_exposure_warning("mock upstream", mock.addr);
            stop_signal().await?;
            println!("stopping");
            drop(mock);
            Ok(())
        }
        Command::Login { server, token_file, pools, account, no_browser, provider, insecure_http } => {
            poolgate::cli_login::run(LoginArgs {
                server,
                token_file,
                pools,
                account,
                no_browser,
                provider,
                insecure_http,
            })
            .await
        }
        Command::AdminToken { .. }
        | Command::Healthcheck { .. }
        | Command::Backup { .. }
        | Command::Setup { .. }
        | Command::Claude { .. }
        | Command::Codex { .. }
        | Command::Run { .. }
        | Command::Doctor
        | Command::Update { .. } => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, clap::Error> {
        Cli::try_parse_from(args).map(|c| c.command)
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_help_describes_poolgate_as_the_package_does() {
        use clap::CommandFactory as _;
        let about = Cli::command().get_about().map(ToString::to_string);
        assert_eq!(about.as_deref(), Some(env!("CARGO_PKG_DESCRIPTION")));
    }

    #[test]
    fn wrapper_arguments_pass_through_untouched() {
        let Command::Claude { args } =
            parse(&["poolgate", "claude", "-p", "--help", "--model", "x y", "--", "-v"]).unwrap()
        else {
            panic!("not claude");
        };
        assert_eq!(args, os(&["-p", "--help", "--model", "x y", "--", "-v"]));
        let Command::Claude { args } = parse(&["poolgate", "claude"]).unwrap() else { panic!("not claude") };
        assert!(args.is_empty());
        let Command::Claude { args } = parse(&["poolgate", "claude", "--version"]).unwrap() else {
            panic!("not claude")
        };
        assert_eq!(args, os(&["--version"]));
        let Command::Codex { args } = parse(&["poolgate", "codex", "exec", "-c", "a=b", "--help"]).unwrap() else {
            panic!("not codex");
        };
        assert_eq!(args, os(&["exec", "-c", "a=b", "--help"]));
        let Command::Run { command } = parse(&["poolgate", "run", "--", "python", "-m", "tool", "--flag"]).unwrap()
        else {
            panic!("not run");
        };
        assert_eq!(command, os(&["python", "-m", "tool", "--flag"]));
        let Command::Run { command } = parse(&["poolgate", "run", "--", "cmd", "--", "-x"]).unwrap() else {
            panic!("not run")
        };
        assert_eq!(command, os(&["cmd", "--", "-x"]));
        assert!(parse(&["poolgate", "run"]).is_err());
    }

    #[test]
    fn a_leading_double_dash_reaches_the_client() {
        let call = |args: &[&str]| wrapper_call(&os(args));
        assert_eq!(
            call(&["poolgate", "claude", "--", "-p", "hi"]),
            Some((ClientKind::Claude, None, os(&["--", "-p", "hi"])))
        );
        assert_eq!(call(&["poolgate", "codex", "--", "--foo"]), Some((ClientKind::Codex, None, os(&["--", "--foo"]))));
        assert_eq!(call(&["poolgate", "claude"]), Some((ClientKind::Claude, None, Vec::new())));
        assert_eq!(call(&["poolgate", "run", "--", "claude"]), None);
        assert_eq!(call(&["poolgate", "--version"]), None);
        assert_eq!(call(&["poolgate"]), None);
    }

    #[test]
    fn the_command_line_is_well_formed() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();
    }

    #[test]
    fn a_pool_goes_before_the_launchers_and_reaches_them() {
        let call = |args: &[&str]| wrapper_call(&os(args));
        let pool = Some(OsString::from("redteam"));
        assert_eq!(
            call(&["poolgate", "--pool", "redteam", "claude", "--", "-p", "hi"]),
            Some((ClientKind::Claude, pool.clone(), os(&["--", "-p", "hi"])))
        );
        assert_eq!(
            call(&["poolgate", "--pool=redteam", "codex", "exec", "x"]),
            Some((ClientKind::Codex, pool.clone(), os(&["exec", "x"])))
        );
        // The value is the launchers' to check, whatever it holds.
        assert_eq!(
            call(&["poolgate", "--pool", "", "claude"]),
            Some((ClientKind::Claude, Some(OsString::new()), vec![]))
        );
        assert_eq!(
            call(&["poolgate", "--pool=Bad!", "claude"]),
            Some((ClientKind::Claude, Some("Bad!".into()), vec![]))
        );
        // After the subcommand, --pool is the client's own option.
        assert_eq!(
            call(&["poolgate", "claude", "--pool", "x"]),
            Some((ClientKind::Claude, None, os(&["--pool", "x"])))
        );
        assert_eq!(call(&["poolgate", "--pool", "redteam", "run", "--", "tool"]), None);
        assert_eq!(call(&["poolgate", "--pool", "redteam"]), None);
        assert_eq!(call(&["poolgate", "--pool", "x", "--pool", "y", "claude"]), None);

        let cli = |args: &[&str]| Cli::try_parse_from(args);
        let Cli { pool: given, command: Command::Run { command } } =
            cli(&["poolgate", "--pool", "redteam", "run", "--", "tool", "--pool", "y"]).unwrap()
        else {
            panic!("not run");
        };
        assert_eq!((given, command), (pool.clone(), os(&["tool", "--pool", "y"])));
        let Cli { pool: given, command: Command::Claude { args } } =
            cli(&["poolgate", "--pool=redteam", "claude", "--pool", "x"]).unwrap()
        else {
            panic!("not claude");
        };
        assert_eq!((given, args), (pool.clone(), os(&["--pool", "x"])));
        let Cli { pool: given, command: Command::Claude { args } } =
            cli(&["poolgate", "claude", "--pool", "x"]).unwrap()
        else {
            panic!("not claude");
        };
        assert_eq!((given, args), (None, os(&["--pool", "x"])));
        assert!(cli(&["poolgate", "--pool", "x", "--pool", "y", "run", "--", "tool"]).is_err());
        assert!(cli(&["poolgate", "--pool", "x"]).is_err(), "a pool alone is no command");
        // Login keeps its own --pool, which names the pools of a new account.
        let Cli { pool: given, command: Command::Login { pools, .. } } =
            cli(&["poolgate", "login", "--server", "http://h:8081", "--pool", "a", "--pool", "b"]).unwrap()
        else {
            panic!("not login");
        };
        assert_eq!((given, pools), (None, vec!["a".to_owned(), "b".to_owned()]));
    }

    #[test]
    fn a_pool_is_refused_before_any_command_but_the_launchers() {
        let misplaced = |args: &[&str]| {
            let Cli { pool, command } = Cli::try_parse_from(args).unwrap();
            pool_misplaced(pool.as_ref(), &command)
        };
        for args in [
            &["poolgate", "--pool", "x", "setup", "--undo"][..],
            &["poolgate", "--pool", "x", "doctor"],
            &["poolgate", "--pool", "x", "serve"],
            &["poolgate", "--pool", "x", "update", "--check"],
            &["poolgate", "--pool", "x", "healthcheck"],
            &["poolgate", "--pool", "x", "admin-token"],
            &["poolgate", "--pool", "x", "backup", "--to", "b"],
            &["poolgate", "--pool", "x", "login", "--server", "http://h:8081"],
        ] {
            assert!(misplaced(args), "{args:?}");
        }
        for args in [
            &["poolgate", "--pool", "x", "run", "--", "tool"][..],
            &["poolgate", "--pool", "x", "claude"],
            &["poolgate", "--pool", "x", "codex"],
            &["poolgate", "doctor"],
            &["poolgate", "setup", "--undo"],
            &["poolgate", "login", "--server", "http://h:8081", "--pool", "a"],
        ] {
            assert!(!misplaced(args), "{args:?}");
        }
        assert_eq!(POOL_MISPLACED, "poolgate: --pool goes with claude, codex and run");
    }

    #[test]
    fn a_pool_is_refused_before_the_help_and_the_version_too() {
        use clap::error::ErrorKind;
        let answered = |args: &[&str]| {
            Cli::try_parse_from(args)
                .is_err_and(|e| matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion))
        };
        for args in [
            &["poolgate", "--pool", "x", "help"][..],
            &["poolgate", "--pool", "x", "help", "doctor"],
            &["poolgate", "--pool", "x", "help", "claude"],
            &["poolgate", "--pool=x", "--version"],
            &["poolgate", "--pool", "x", "--help"],
            &["poolgate", "--pool", "x", "doctor", "--help"],
            &["poolgate", "-V", "--pool", "x"],
        ] {
            assert!(answered(args), "{args:?}");
            assert!(pool_before_other_command(&os(args)), "{args:?}");
        }
        for args in [
            &["poolgate", "--pool", "x", "run", "--help"][..],
            &["poolgate", "help", "claude"],
            &["poolgate", "--version"],
            &["poolgate", "login", "--pool", "a", "--help"],
        ] {
            assert!(answered(args), "{args:?}");
            assert!(!pool_before_other_command(&os(args)), "{args:?}");
        }
    }

    #[test]
    fn setup_flags() {
        let Command::Setup { url, server, name, clients, wrapper_only, offline, yes, dry_run, undo, .. } = parse(&[
            "poolgate",
            "setup",
            "--url",
            "http://h:8080/d/k.s",
            "--client",
            "claude",
            "--client",
            "codex",
            "--offline",
            "--yes",
            "--dry-run",
            "--wrapper-only",
        ])
        .unwrap() else {
            panic!("not setup");
        };
        assert_eq!(url.as_deref(), Some("http://h:8080/d/k.s"));
        assert_eq!(clients, vec![ClientKind::Claude, ClientKind::Codex]);
        assert!(wrapper_only && offline && yes && dry_run && !undo);
        assert_eq!((server, name), (None, None));
        let Command::Setup { undo, yes, dry_run, .. } =
            parse(&["poolgate", "setup", "--undo", "--yes", "--dry-run"]).unwrap()
        else {
            panic!("not setup");
        };
        assert!(undo && yes && dry_run);
        assert!(parse(&["poolgate", "setup", "--undo", "--url", "http://h/d/k.s"]).is_err());

        let Command::Setup { url, server, name, yes, dry_run, .. } =
            parse(&["poolgate", "setup", "--server", "homeserver:8080", "--name", "laptop 7", "--yes", "--dry-run"])
                .unwrap()
        else {
            panic!("not setup");
        };
        assert_eq!((url, server.as_deref(), name.as_deref()), (None, Some("homeserver:8080"), Some("laptop 7")));
        assert!(yes && dry_run);
        assert!(matches!(parse(&["poolgate", "setup", "--name", "x"]).unwrap(), Command::Setup { name: Some(_), .. }));
        // A key request needs the server, and --url or --undo has nothing to ask it.
        for (a, b) in [
            ("--server", "--url"),
            ("--server", "--offline"),
            ("--server", "--undo"),
            ("--name", "--url"),
            ("--name", "--offline"),
            ("--name", "--undo"),
        ] {
            let mut args = vec!["poolgate", "setup", a, "x"];
            args.push(b);
            if b == "--url" {
                args.push("http://h/d/k.s");
            }
            let e = parse(&args).err().unwrap_or_else(|| panic!("{a} with {b}"));
            assert_eq!(e.kind(), clap::error::ErrorKind::ArgumentConflict, "{a} with {b}");
        }
        assert!(parse(&["poolgate", "setup", "--client", "cursor"]).is_err());
        assert!(matches!(parse(&["poolgate", "doctor"]).unwrap(), Command::Doctor));

        let Command::Setup { address, add_addresses, remove_addresses, list_addresses, if_down, insecure_http, .. } =
            parse(&[
                "poolgate",
                "setup",
                "--address",
                "https://gateway.example.org",
                "--add-address",
                "100.64.0.5:8080",
                "--add-address",
                "http://203.0.113.7",
                "--remove-address",
                "192.168.1.10:8080",
                "--if-down",
                "direct",
                "--insecure-http",
            ])
            .unwrap()
        else {
            panic!("not setup");
        };
        assert_eq!(address.as_deref(), Some("https://gateway.example.org"));
        assert_eq!(add_addresses, ["100.64.0.5:8080", "http://203.0.113.7"]);
        assert_eq!(remove_addresses, ["192.168.1.10:8080"]);
        assert_eq!(if_down, Some(IfDown::Direct));
        assert!(insecure_http && !list_addresses);
        assert!(matches!(
            parse(&["poolgate", "setup", "--list-addresses"]).unwrap(),
            Command::Setup { list_addresses: true, if_down: None, .. }
        ));
        assert!(parse(&["poolgate", "setup", "--if-down", "maybe"]).is_err());
        for (a, b) in [
            ("--address", "--url"),
            ("--address", "--server"),
            ("--address", "--undo"),
            ("--add-address", "--undo"),
            ("--remove-address", "--undo"),
            ("--if-down", "--undo"),
            ("--list-addresses", "--yes"),
            ("--list-addresses", "--add-address"),
            ("--list-addresses", "--if-down"),
        ] {
            let mut args = vec!["poolgate", "setup", a];
            match a {
                "--list-addresses" => {}
                "--if-down" => args.push("stop"),
                _ => args.push("homeserver:8080"),
            }
            args.push(b);
            match b {
                "--url" => args.push("http://h/d/k.s"),
                "--server" | "--add-address" => args.push("homeserver:8080"),
                "--if-down" => args.push("stop"),
                _ => {}
            }
            let e = parse(&args).err().unwrap_or_else(|| panic!("{a} with {b}"));
            assert_eq!(e.kind(), clap::error::ErrorKind::ArgumentConflict, "{a} with {b}");
        }
    }

    #[test]
    fn update_parses_with_and_without_check() {
        assert!(matches!(parse(&["poolgate", "update"]).unwrap(), Command::Update { check: false }));
        assert!(matches!(parse(&["poolgate", "update", "--check"]).unwrap(), Command::Update { check: true }));
        assert!(parse(&["poolgate", "update", "--force"]).is_err());
        assert!(parse(&["poolgate", "update", "0.2.0"]).is_err());
    }

    fn ranges(list: &[&str]) -> Vec<IpRange> {
        list.iter().map(|r| r.parse().unwrap()).collect()
    }

    /// An environment holding `vars`, read as `process_env` reads the real one.
    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |name| vars.iter().find(|(k, _)| k == name).and_then(|(_, v)| env_value(OsString::from(v)))
    }

    fn resolve(args: &[&str], vars: &[(&str, &str)]) -> anyhow::Result<ServeOptions> {
        let mut full = vec!["poolgate", "serve"];
        full.extend_from_slice(args);
        let Command::Serve {
            listen,
            admin_listen,
            data_dir,
            master_key_file,
            public_url,
            admin_url,
            trusted_proxies,
            max_connections,
            connections_per_source,
            key_in_flight,
            auth_failures,
            auth_lockout_secs,
            ..
        } = parse(&full).unwrap()
        else {
            panic!("not serve")
        };
        let limit_args =
            LimitArgs { max_connections, connections_per_source, key_in_flight, auth_failures, auth_lockout_secs };
        serve_options(
            listen,
            admin_listen,
            data_dir,
            master_key_file,
            public_url,
            admin_url,
            trusted_proxies,
            limit_args,
            &env_of(vars),
        )
    }

    #[test]
    fn serve_options_come_from_the_command_line_then_the_environment() {
        let defaults = resolve(&[], &[]).unwrap();
        assert_eq!(
            defaults,
            ServeOptions {
                listen: "127.0.0.1:8080".parse().unwrap(),
                admin_listen: "127.0.0.1:8081".parse().unwrap(),
                data_dir: None,
                master_key_file: None,
                public_url: None,
                admin_url: None,
                trusted_proxies: Vec::new(),
                limits: Limits::default(),
            }
        );

        let vars = [
            ("POOLGATE_LISTEN", "0.0.0.0:18180"),
            ("POOLGATE_ADMIN_LISTEN", " 0.0.0.0:18181 "),
            ("POOLGATE_DATA_DIR", "/srv/poolgate"),
            ("POOLGATE_MASTER_KEY_FILE", "/run/secrets/poolgate_master_key"),
            ("POOLGATE_PUBLIC_URL", "https://gate.example.org/"),
            ("POOLGATE_ADMIN_URL", "https://admin.example.org"),
            ("POOLGATE_TRUSTED_PROXIES", " 10.0.0.0/8, ,fd00::/8 "),
            ("POOLGATE_MAX_CONNECTIONS", " 4096 "),
            ("POOLGATE_CONNECTIONS_PER_SOURCE", "512"),
            ("POOLGATE_KEY_IN_FLIGHT", "128"),
            ("POOLGATE_AUTH_FAILURES", "0"),
            ("POOLGATE_AUTH_LOCKOUT_SECS", "300"),
        ];
        let from_env = resolve(&[], &vars).unwrap();
        assert_eq!(
            from_env,
            ServeOptions {
                listen: "0.0.0.0:18180".parse().unwrap(),
                admin_listen: "0.0.0.0:18181".parse().unwrap(),
                data_dir: Some(PathBuf::from("/srv/poolgate")),
                master_key_file: Some(PathBuf::from("/run/secrets/poolgate_master_key")),
                public_url: Some("https://gate.example.org".into()),
                admin_url: Some("https://admin.example.org".into()),
                trusted_proxies: ranges(&["10.0.0.0/8", "fd00::/8"]),
                limits: Limits {
                    max_connections: 4096,
                    device_connections_per_source: 512,
                    key_in_flight: 128,
                    auth_failures: 0,
                    auth_lockout: std::time::Duration::from_secs(300),
                    ..Limits::default()
                },
            }
        );

        let options = resolve(
            &[
                "--listen",
                "127.0.0.2:1",
                "--admin-listen",
                "127.0.0.2:2",
                "--data-dir",
                "here",
                "--master-key-file",
                "key-here",
                "--public-url",
                "http://a:1",
                "--admin-url",
                "http://b:2",
                "--trusted-proxy",
                "192.168.1.10",
                "--trusted-proxy",
                "2001:db8::/32",
                "--max-connections",
                "1",
                "--connections-per-source",
                "65536",
                "--key-in-flight",
                "1024",
                "--auth-failures",
                "1000",
                "--auth-lockout-secs",
                "86400",
            ],
            &vars,
        )
        .unwrap();
        assert_eq!(
            options,
            ServeOptions {
                listen: "127.0.0.2:1".parse().unwrap(),
                admin_listen: "127.0.0.2:2".parse().unwrap(),
                data_dir: Some(PathBuf::from("here")),
                master_key_file: Some(PathBuf::from("key-here")),
                public_url: Some("http://a:1".into()),
                admin_url: Some("http://b:2".into()),
                trusted_proxies: ranges(&["192.168.1.10/32", "2001:db8::/32"]),
                limits: Limits {
                    max_connections: 1,
                    device_connections_per_source: 65_536,
                    key_in_flight: 1024,
                    auth_failures: 1000,
                    auth_lockout: std::time::Duration::from_secs(86_400),
                    ..Limits::default()
                },
            },
            "the option wins over its variable"
        );

        let empty: Vec<(&str, &str)> = vars.iter().map(|(k, _)| (*k, "")).collect();
        assert_eq!(resolve(&[], &empty).unwrap(), defaults, "an empty variable counts as unset");
        let blank: Vec<(&str, &str)> = vars.iter().map(|(k, _)| (*k, " \t")).collect();
        assert_eq!(resolve(&[], &blank).unwrap(), defaults, "so does one holding only white space");
        let padded = resolve(&[], &[("POOLGATE_DATA_DIR", " /srv/poolgate ")]).unwrap();
        assert_eq!(padded.data_dir, Some(PathBuf::from("/srv/poolgate")), "white space around a value is dropped");
    }

    #[test]
    fn bad_serve_variables_are_named_without_their_value() {
        for (var, value) in [
            ("POOLGATE_LISTEN", "nowhere-value"),
            ("POOLGATE_ADMIN_LISTEN", "nowhere-value"),
            ("POOLGATE_PUBLIC_URL", "nowhere-value"),
            ("POOLGATE_ADMIN_URL", "ftp://nowhere-value"),
            ("POOLGATE_TRUSTED_PROXIES", "10.0.0.0/8,nowhere-value"),
            ("POOLGATE_MAX_CONNECTIONS", "nowhere-value"),
            ("POOLGATE_CONNECTIONS_PER_SOURCE", "nowhere-value"),
            ("POOLGATE_KEY_IN_FLIGHT", "nowhere-value"),
            ("POOLGATE_AUTH_FAILURES", "nowhere-value"),
            ("POOLGATE_AUTH_LOCKOUT_SECS", "nowhere-value"),
        ] {
            let e = resolve(&[], &[(var, value)]).unwrap_err().to_string();
            assert!(e.contains(var), "{e}");
            assert!(!e.contains("nowhere-value"), "{e}");
        }
        assert!(resolve(&["--admin-url", "admin.example.org"], &[]).is_err());
        let e = resolve(&["--trusted-proxy", "10.0.0.0/8", "--trusted-proxy", "10.0.0.0/99"], &[]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "--trusted-proxy (occurrence 2) has a prefix longer than its address (at most /32 for IPv4, /128 for IPv6)"
        );
        let e = resolve(&[], &[("POOLGATE_TRUSTED_PROXIES", "10.0.0.0/8, nowhere-value")]).unwrap_err();
        assert!(e.to_string().starts_with("POOLGATE_TRUSTED_PROXIES (entry 2) is not an IPv4"), "{e}");
    }

    #[test]
    fn serve_bounds_outside_their_range_are_refused_with_the_range() {
        for (args, message) in [
            (["--max-connections", "0"], "--max-connections must be a whole number from 1 to 65536"),
            (["--max-connections", "65537"], "--max-connections must be a whole number from 1 to 65536"),
            (["--connections-per-source", "0"], "--connections-per-source must be a whole number from 1 to 65536"),
            (["--key-in-flight", "1025"], "--key-in-flight must be a whole number from 1 to 1024"),
            (["--auth-failures", "1001"], "--auth-failures must be a whole number from 0 to 1000"),
            (["--auth-lockout-secs", "0"], "--auth-lockout-secs must be a whole number from 1 to 86400"),
            (["--auth-lockout-secs", "1.5"], "--auth-lockout-secs must be a whole number from 1 to 86400"),
        ] {
            assert_eq!(resolve(&args, &[]).unwrap_err().to_string(), message);
        }
        let e = resolve(&[], &[("POOLGATE_KEY_IN_FLIGHT", "0")]).unwrap_err();
        assert_eq!(e.to_string(), "POOLGATE_KEY_IN_FLIGHT must be a whole number from 1 to 1024");
        let set = resolve(&["--key-in-flight", " 8 "], &[("POOLGATE_KEY_IN_FLIGHT", "0")]).unwrap();
        assert_eq!(set.limits.key_in_flight, 8, "the option wins, and its variable is not read");
    }

    #[test]
    fn the_defaults_leave_room_for_one_busy_laptop() {
        let d = Limits::default();
        assert_eq!((d.key_in_flight, d.device_connections_per_source), (64, 256));
        assert!(d.device_connections_per_source > d.key_in_flight, "a key is held back by a 429 before its source");
    }

    #[test]
    fn server_commands_read_the_data_folder_from_the_environment() {
        let env = env_of(&[("POOLGATE_DATA_DIR", "/data"), ("POOLGATE_MASTER_KEY_FILE", "/secrets/key")]);
        let Command::AdminToken { data_dir, master_key_file } = parse(&["poolgate", "admin-token"]).unwrap() else {
            panic!()
        };
        assert_eq!(data_dir_option(data_dir, &env), PathBuf::from("/data"));
        assert_eq!(master_key_option(master_key_file, &env), Some(PathBuf::from("/secrets/key")));
        assert_eq!(data_dir_option(None, &env_of(&[("POOLGATE_DATA_DIR", "")])), PathBuf::from("./data"));
        assert_eq!(master_key_option(None, &env_of(&[("POOLGATE_MASTER_KEY_FILE", "")])), None);
        let Command::Backup { data_dir, master_key_file, to } =
            parse(&["poolgate", "backup", "--data-dir", "mine", "--master-key-file", "my.key", "--to", "/backups"])
                .unwrap()
        else {
            panic!("not backup")
        };
        assert_eq!((data_dir_option(data_dir, &env), to), (PathBuf::from("mine"), PathBuf::from("/backups")));
        assert_eq!(master_key_option(master_key_file, &env), Some(PathBuf::from("my.key")), "the option wins");
        assert!(parse(&["poolgate", "backup"]).is_err(), "--to is required");
        let Command::Healthcheck { url } = parse(&["poolgate", "healthcheck"]).unwrap() else { panic!() };
        assert_eq!(url, None);
        let Command::Healthcheck { url } = parse(&["poolgate", "healthcheck", "--url", "http://h:1"]).unwrap() else {
            panic!()
        };
        assert_eq!(url.as_deref(), Some("http://h:1"));
    }

    /// The workspace's package metadata, inherited by every crate, none of them published.
    #[test]
    fn package_metadata() {
        assert_eq!(env!("CARGO_PKG_LICENSE"), "MIT OR Apache-2.0");
        assert_eq!(env!("CARGO_PKG_AUTHORS"), "The poolgate authors");
        assert_eq!(env!("CARGO_PKG_REPOSITORY"), "https://github.com/Djomobil/poolgate");
        // Cargo warns that a homepage equal to the repository is redundant.
        assert_eq!(env!("CARGO_PKG_HOMEPAGE"), "");
        assert_eq!(env!("CARGO_PKG_RUST_VERSION"), "1.99.1");
        let toolchain = include_str!("../../../rust-toolchain.toml");
        assert!(toolchain.lines().any(|l| l == "channel = \"1.99.1\""), "the toolchain is the rust-version");
        assert!(!env!("CARGO_PKG_DESCRIPTION").is_empty() && !env!("CARGO_PKG_DESCRIPTION").contains('\n'));

        let root = include_str!("../../../Cargo.toml");
        let package = root.split("[workspace.package]").nth(1).unwrap().split("\n[").next().unwrap();
        for line in [
            "license = \"MIT OR Apache-2.0\"",
            "authors = [\"The poolgate authors\"]",
            "repository = \"https://github.com/Djomobil/poolgate\"",
            "rust-version = \"1.99.1\"",
            "publish = false",
        ] {
            assert!(package.lines().any(|l| l == line), "{line} in [workspace.package]");
        }
        assert!(!package.lines().any(|l| l.starts_with("homepage")), "no homepage in [workspace.package]");
        assert!(package.lines().any(|l| l.starts_with("keywords = [")));
        assert!(package.lines().any(|l| l.starts_with("categories = [")));
        for manifest in [
            include_str!("../Cargo.toml"),
            include_str!("../../pg-core/Cargo.toml"),
            include_str!("../../pg-store/Cargo.toml"),
            include_str!("../../pg-upstream/Cargo.toml"),
            include_str!("../../pg-mock/Cargo.toml"),
        ] {
            let name = manifest.lines().find(|l| l.starts_with("name = ")).unwrap();
            for line in [
                "version.workspace = true",
                "license.workspace = true",
                "authors.workspace = true",
                "repository.workspace = true",
                "rust-version.workspace = true",
                "publish.workspace = true",
            ] {
                assert!(manifest.lines().any(|l| l == line), "{line} in {name}");
            }
            assert!(!manifest.lines().any(|l| l.starts_with("homepage")), "no homepage in {name}");
            assert!(manifest.lines().any(|l| l.starts_with("description")), "a description in {name}");
        }
    }

    #[test]
    fn login_provider() {
        let provider = |args: &[&str]| match parse(args).unwrap() {
            Command::Login { provider, .. } => provider,
            _ => panic!("not login"),
        };
        assert_eq!(provider(&["poolgate", "login", "--server", "http://h:8081"]), Provider::Anthropic);
        assert_eq!(
            provider(&["poolgate", "login", "--server", "http://h:8081", "--provider", "codex"]),
            Provider::Codex
        );
        assert!(parse(&["poolgate", "login", "--server", "http://h:8081", "--provider", "openai"]).is_err());
        let insecure = |args: &[&str]| match parse(args).unwrap() {
            Command::Login { insecure_http, .. } => insecure_http,
            _ => panic!("not login"),
        };
        assert!(!insecure(&["poolgate", "login", "--server", "http://h:8081"]));
        assert!(insecure(&["poolgate", "login", "--server", "http://h:8081", "--insecure-http"]));
    }
}
