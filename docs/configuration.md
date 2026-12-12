# Configuration reference

This page lists every command of the `poolgate` program, every option and environment
variable it reads, every setting it stores, and every limit it applies, each with its
default. It is a reference: to set a server up for the first time, read
[getting-started.md](getting-started.md) instead.

- [How values are read](#how-values-are-read)
- [Commands](#commands)
- [poolgate serve](#poolgate-serve)
- [Server maintenance commands](#server-maintenance-commands)
- [poolgate login](#poolgate-login)
- [poolgate update](#poolgate-update)
- [Laptop commands](#laptop-commands)
- [Environment variables](#environment-variables)
- [Settings stored by the server](#settings-stored-by-the-server)
- [Device key settings](#device-key-settings)
- [Account settings](#account-settings)
- [Fixed limits](#fixed-limits)
- [Files and folders](#files-and-folders)
- [HTTP routes](#http-routes)

## How values are read

A server option can be given on the command line or through the environment variable its
help names. When both are given, the command-line option wins.

An environment variable that is empty, or that holds only spaces, counts as unset. Spaces
around a value are removed before it is read.

A value that cannot be used stops the server at start with a message that names the option
or the variable, never the value itself. For example:
`POOLGATE_KEY_IN_FLIGHT must be a whole number from 1 to 1024`.

Some settings live in the server's database instead, and are changed in the web UI
(**Settings**, **Keys**, **Accounts**) or through the admin API. They are listed below under
[Settings stored by the server](#settings-stored-by-the-server).

## Commands

One program, `poolgate`, holds both the server and the commands for the computers that use
it.

| Command | Runs on | What it does |
|---|---|---|
| `poolgate serve` | the server | Runs the gateway: the device listener and the admin listener (web UI and admin API) |
| `poolgate admin-token` | the server | Issues a new admin token; the previous one stops working |
| `poolgate backup --to <DIR>` | the server | Writes a consistent copy of the database and of the master key into a new folder, while the server runs or not |
| `poolgate healthcheck` | the server | Asks the admin listener whether the server is up; exit status 0 and no output when it answers |
| `poolgate login --server <URL>` | any computer with a browser | Signs an account in to a server that runs elsewhere |
| `poolgate setup` | each laptop | Points Claude Code and the Codex CLI at the server; `--undo` puts everything back |
| `poolgate [--pool <NAME>] claude [ARGS...]` | each laptop | Runs Claude Code through poolgate; every argument after `claude` goes to `claude` unchanged |
| `poolgate [--pool <NAME>] codex [ARGS...]` | each laptop | Runs the Codex CLI through poolgate; every argument after `codex` goes to `codex` unchanged |
| `poolgate [--pool <NAME>] run -- <COMMAND> [ARGS...]` | each laptop | Runs any command with the poolgate environment |
| `poolgate doctor` | each laptop | Checks the laptop's set-up and reports; changes nothing |
| `poolgate update` | any computer whose program comes from a release | Upgrades the program to the latest release, after checking the download against its published SHA-256; `--check` only tells whether a newer release exists |
| `poolgate --version` | anywhere | Prints the version |
| `poolgate help <COMMAND>` | anywhere | Prints the help of a command |

`poolgate claude --help` and `poolgate codex --help` print the help of Claude Code and of the
Codex CLI, because every argument after the command goes to them. Use `poolgate help claude` for
poolgate's own.

Development builds made with the `mock` feature also have a fake upstream (`serve --mock`,
`mock-upstream`). Release builds do not; see [CONTRIBUTING.md](../CONTRIBUTING.md).

## poolgate serve

| Option | Variable | Default | Values |
|---|---|---|---|
| `--listen <ADDR>` | `POOLGATE_LISTEN` | `127.0.0.1:8080` | Address and port of the device listener, where laptops connect |
| `--admin-listen <ADDR>` | `POOLGATE_ADMIN_LISTEN` | `127.0.0.1:8081` | Address and port of the admin listener: web UI and admin API. Must differ from `--listen` |
| `--data-dir <DIR>` | `POOLGATE_DATA_DIR` | `./data` | Folder of the database and, unless `--master-key-file` names another place, of the master key. Created if missing |
| `--master-key-file <PATH>` | `POOLGATE_MASTER_KEY_FILE` | `<data dir>/master.key` | The master key file, kept outside the data folder: another volume, or a container secret. Created there on a first start with an empty data folder |
| `--public-url <URL>` | `POOLGATE_PUBLIC_URL` | `http://<listen address>` | Start of the device URL handed to laptops, such as `http://192.168.1.10:8080`. A public URL saved in the web UI wins over it |
| `--admin-url <URL>` | `POOLGATE_ADMIN_URL` | none | Address people open the web UI at, such as `https://admin.gateway.example.org`. Printed at start; nothing else uses it |
| `--trusted-proxy <CIDR>` (repeatable) | `POOLGATE_TRUSTED_PROXIES` (comma-separated) | none | Reverse proxies whose `X-Forwarded-For` header names the client. An address (`172.29.53.2`) or a range (`10.0.0.0/8`, `fd00::/8`) |
| `--max-connections <N>` | `POOLGATE_MAX_CONNECTIONS` | `1024` | 1 to 65536. Connections the device listener holds at once, from all addresses |
| `--connections-per-source <N>` | `POOLGATE_CONNECTIONS_PER_SOURCE` | `256` | 1 to 65536. Connections the device listener holds at once from one address. A trusted proxy is held to the total only |
| `--key-in-flight <N>` | `POOLGATE_KEY_IN_FLIGHT` | `64` | 1 to 1024. Requests of one device key whose answer is not over yet, for a key without a limit of its own; one more gets a 429 |
| `--auth-failures <N>` | `POOLGATE_AUTH_FAILURES` | `10` | 0 to 1000. Failed authentications from one address within a minute that lock it out, on each listener. `0` turns the lockout off |
| `--auth-lockout-secs <SECS>` | `POOLGATE_AUTH_LOCKOUT_SECS` | `60` | 1 to 86400. How long a locked-out address stays refused |

Details:

- **Addresses.** An address is `IP:port`. `0.0.0.0` or `[::]` listens on every address of the
  machine. The default `127.0.0.1` accepts connections from the machine itself only. A
  listener on any other address makes `serve` print a warning at start, because poolgate
  speaks plain HTTP (see [security.md](security.md)).
- **Public URL and admin URL.** Both must start with `http://` or `https://`, name a host, and
  carry no user name, password, query or fragment. A trailing slash is removed. When no public
  URL is set anywhere, devices get `http://<listen address>`: with `--listen 0.0.0.0:8080` that
  is an address no laptop can use, so set the public URL whenever you listen on every address.
- **Trusted proxies.** A bare address counts as `/32` (IPv4) or `/128` (IPv6). For a request
  whose connection comes from a trusted address, poolgate reads every `X-Forwarded-For`
  header from the right, skips the trusted addresses, and takes the first other one as the
  client. The `Forwarded` header is never read. Trust only your proxy's own address: anything
  else inside a trusted range can choose the address poolgate sees. See
  [security.md](security.md#reverse-proxies-and-trusted-proxies).
- **Addresses counted as one.** Every per-address count (connections, lockout, key requests)
  groups an IPv4 address alone, and an IPv6 address by its `/64`.
- **Logging.** The server logs to standard error. The `RUST_LOG` variable sets the level, for
  example `RUST_LOG=debug` or `RUST_LOG=warn`. The default is `info`.

### What `serve` prints at start

```text
poolgate 0.1.0
  devices use         http://192.168.1.10:8080/d/<key>
  web UI and admin    http://192.168.1.10:8081/
  listening on        0.0.0.0:8080 (devices), 0.0.0.0:8081 (web UI and admin)
  data directory      /srv/poolgate/data
```

The following lines are added when they apply:

| Line | When |
|---|---|
| `  master key          <path>` | `--master-key-file` is given |
| `  trusted proxies     <ranges>` | some proxy is trusted |
| `  max connections     N (devices, all sources)` | `--max-connections` differs from its default |
| `  connections/source  N (devices)` | `--connections-per-source` differs from its default |
| `  key in flight       N requests per device key` | `--key-in-flight` differs from its default |
| `  auth lockout        N failures lock a source out for S s` | `--auth-failures` or `--auth-lockout-secs` differs from its default |
| `  auth lockout        off: no source is locked out after failed authentications (they are still logged)` | `--auth-failures 0` |
| `  admin token         <token>` and `    (shown once; ...)` | first start, standard output is a terminal |
| `  admin token         written to <data dir>/admin-token.txt (first start only: copy it, then delete the file)` | first start, standard output is not a terminal (a container, a service) |
| `  admin token         could not be written to <path>: run ...` | first start, the file could not be written; the token is not shown |
| `WARNING: the <device\|admin> listener on <addr> is reachable from other machines ...` | a listener is not on a loopback address |
| `NOTE: no reverse proxy is trusted ...` | the device listener is not on a loopback address and no proxy is trusted |

On a public URL or an admin listener bound to every address, the `devices use` and
`web UI and admin` lines show `<this machine's address>` in place of `0.0.0.0` or `::`.

Ctrl+C, or SIGTERM on Linux and macOS, stops the server. It prints
`stopping: letting requests in flight finish` and gives running requests 30 seconds.

## Server maintenance commands

These commands work on the server's data folder. They do not need the server to be stopped.

| Command and option | Variable | Default | Meaning |
|---|---|---|---|
| `admin-token --data-dir <DIR>` | `POOLGATE_DATA_DIR` | `./data` | The server's data folder |
| `admin-token --master-key-file <PATH>` | `POOLGATE_MASTER_KEY_FILE` | `<data dir>/master.key` | The master key, when the server reads it from elsewhere |
| `backup --data-dir <DIR>` | `POOLGATE_DATA_DIR` | `./data` | The server's data folder |
| `backup --master-key-file <PATH>` | `POOLGATE_MASTER_KEY_FILE` | `<data dir>/master.key` | The master key, when the server reads it from elsewhere |
| `backup --to <DIR>` | none | required | Folder that receives the new folder `poolgate-backup-<UTC date and time>`; created if missing |
| `healthcheck --url <URL>` | `POOLGATE_ADMIN_LISTEN` | `http://127.0.0.1:<port of POOLGATE_ADMIN_LISTEN, else 8081>` | Base URL of the admin listener. When `POOLGATE_ADMIN_LISTEN` names one specific address, that address is used |

`healthcheck` sends `GET <base>/api/health` with a 3-second limit, through no proxy. It
exits 0 with no output on a 200 answer. Otherwise it exits 1 and
prints one line that starts with `poolgate healthcheck: `. See
[operations.md](operations.md#health-check).

## poolgate login

| Option | Default | Meaning |
|---|---|---|
| `--server <URL>` | required | Base URL of the admin listener, such as `http://192.168.1.10:8081` |
| `--token-file <FILE>` | none | File holding the admin token. Without it, the token is read from `POOLGATE_ADMIN_TOKEN` |
| `--provider <PROVIDER>` | `anthropic` | `anthropic` for a Claude subscription, `codex` for a ChatGPT subscription |
| `--pool <POOL>` (repeatable) | the `default` pool | Pools given to the account when the sign-in creates it |
| `--account <ID>` | none | Id of an existing account to sign in again |
| `--no-browser` | off | Prints the sign-in address without opening a browser |
| `--insecure-http` | off | Accepts an `http://` server address on a host that is neither on this machine nor on a private network. Without it such an address is refused, because the admin token would cross the network in clear |

`login` waits up to 10 minutes for the browser. With `--provider codex` it needs port 1455 of
the computer it runs on to be free. See [accounts-and-pools.md](accounts-and-pools.md).

What counts as private, for this option and for `setup --insecure-http`: loopback addresses,
`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, `169.254.0.0/16`, IPv6
`::1`, `fc00::/7` and `fe80::/10`, `localhost`, a name without a dot, and names that end with
`.local`, `.lan`, `.home.arpa` or `.internal`.

## poolgate update

| Option | Meaning |
|---|---|
| `--check` | Only tells whether a newer release exists; downloads nothing and changes nothing |

`update` asks `https://github.com/Djomobil/poolgate/releases/latest` which release is the
latest, downloads the archive for this computer and its `.sha256` from that release, and
refuses the archive unless the two match. It then runs the new program once with `--version`,
and only then puts it in place of the program you ran. On any failure the installed program
stays as it was. It exits 0 when the program is now the latest release, already was, or is
newer; 1 otherwise, with one line that starts with `poolgate update: `.

It contacts GitHub only when you run it, through no proxy, and never installs an older
release. It refuses inside a container (pull a newer image instead) and for a program built
from source. It replaces the copy it is run from: with a copy in `/usr/local/bin`, run
`sudo /usr/local/bin/poolgate update`. A server that is running keeps the old version until it
is restarted. On Windows the program that was running stays as `poolgate.exe.<…>.old` until
the next upgrade removes it. The licence notices are rewritten where the install script put
them. See [operations.md](operations.md#upgrading).

## Laptop commands

### poolgate setup

| Option | Meaning |
|---|---|
| `--url <URL>` | The device URL, `http://<server>:8080/d/<key>`. The web UI shows the whole command when a key is created |
| `--server <ADDRESS>` | The server's device address, such as `http://192.168.1.10:8080` (`http://` when no scheme is given). Asks the server for a key, which the owner approves in the web UI |
| `--name <NAME>` | Name proposed for the key in a key request. Default: the computer's name. 1 to 64 characters, no control characters |
| `--address <ADDRESS>` | A new first address for the key already set up. The server there must know the key |
| `--add-address <ADDRESS>` (repeatable) | Adds another address of the same server for the same key. The server there must know the key, unless `--offline` |
| `--remove-address <ADDRESS>` (repeatable) | Removes one of this computer's addresses. Removing the first one makes the next one the first |
| `--list-addresses` | Lists this computer's addresses, without the key, and writes nothing |
| `--if-down stop\|direct` | What `poolgate claude`, `poolgate codex` and `poolgate run` do when no address answers. Default `stop` |
| `--insecure-http` | Accepts an `http://` address of a host that is neither on this machine nor on a private network |
| `--client claude\|codex` (repeatable) | Configures only this client. Default: every client found on `PATH` |
| `--wrapper-only` | Writes only poolgate's own client file, for use with `poolgate claude` and `poolgate codex` |
| `--offline` | Skips the check that the server knows the key |
| `--yes` | Applies without asking. Required when there is no terminal |
| `--dry-run` | Prints what would change and writes nothing |
| `--undo` | Puts back what earlier runs of `setup` changed |

Where `setup` takes the device URL, in this order: `--url`, `--server` (a key request),
`--address` (the key already set up, at another address), `POOLGATE_URL`, the client file, then
questions on the terminal.

Options that cannot be combined: `--undo` goes only with `--yes` and `--dry-run`;
`--server` and `--name` exclude `--url`, `--offline` and `--undo`; `--address` excludes
`--url` and `--server`; `--list-addresses` excludes every other option.

The server check (`GET <address>/d/<key>/api/hello`) waits at most 5 seconds.

### poolgate claude, poolgate codex, poolgate run

They have one option, `--pool`, which goes before the command. Every argument after `claude` or
`codex`, and after `run --`, goes to the program they start.

| Option | Variable | Meaning |
|---|---|---|
| `--pool <NAME>` or `--pool=<NAME>` | `POOLGATE_POOL` | Serves this launch with one pool of the key's route and no other account: `poolgate --pool redteam claude`. 1 to 32 characters: `a` to `z`, `0` to `9`, `-` and `_`. The server must run poolgate 0.3.0 or later |

`--pool` wins over `POOLGATE_POOL`. Before any other command, `--pool` is refused with exit
status 1. `poolgate claude --pool x` is not this option: `--pool x` goes to Claude Code.

Before starting the program, they ask every address of the client file at once whether it knows
the key, waiting at most 2 seconds for each. With a pool, they then ask the address picked whether
the key's route holds the pool (`GET <address>/d/<key>/pool/<name>/api/hello`), waiting at most 2
seconds, and never fall back to the computer's own sign-in. See [clients.md](clients.md) for the
order, the fallback and [the launch with a pool](clients.md#one-pool-for-one-launch).

### poolgate doctor

No options. It exits 0 when every required check passes, 1 otherwise.

## Environment variables

### Read by the server

| Variable | Read by | Meaning |
|---|---|---|
| `POOLGATE_LISTEN`, `POOLGATE_ADMIN_LISTEN`, `POOLGATE_DATA_DIR`, `POOLGATE_MASTER_KEY_FILE`, `POOLGATE_PUBLIC_URL`, `POOLGATE_ADMIN_URL`, `POOLGATE_TRUSTED_PROXIES`, `POOLGATE_MAX_CONNECTIONS`, `POOLGATE_CONNECTIONS_PER_SOURCE`, `POOLGATE_KEY_IN_FLIGHT`, `POOLGATE_AUTH_FAILURES`, `POOLGATE_AUTH_LOCKOUT_SECS` | `serve` | See [poolgate serve](#poolgate-serve) |
| `POOLGATE_DATA_DIR`, `POOLGATE_MASTER_KEY_FILE` | `admin-token`, `backup` | See [Server maintenance commands](#server-maintenance-commands) |
| `POOLGATE_ADMIN_LISTEN` | `healthcheck` | Port (and address) of the admin listener to ask |
| `RUST_LOG` | `serve` | Log level, default `info` |

The container image sets `POOLGATE_LISTEN=0.0.0.0:8080`, `POOLGATE_ADMIN_LISTEN=0.0.0.0:8081`,
`POOLGATE_DATA_DIR=/data` and `POOLGATE_IN_CONTAINER=1`. The compose files in `deploy/` also
read variables of their own (`POOLGATE_BIND`, `POOLGATE_PORT`, `POOLGATE_VERSION`,
`POOLGATE_IMAGE`, `POOLGATE_DATA`, `POOLGATE_USER`, `EDGE_NET` and others); poolgate itself
never reads them. They are described in
[deploy/README.md](../deploy/README.md#configuration).

### Read by the laptop commands

| Variable | Meaning |
|---|---|
| `POOLGATE_URL` | A device URL. When set, it wins over the client file: the launchers use this address alone, without a check or a fallback |
| `POOLGATE_POOL` | The pool that serves a launch of `poolgate claude`, `poolgate codex` or `poolgate run` when `--pool` is not given. Only an empty value counts as unset; the value is not trimmed, so spaces are refused as a pool name. The other commands do not use it |
| `POOLGATE_CLIENT_DIR` | Folder of poolgate's client files, in place of the default below |
| `APPDATA` (Windows), `XDG_CONFIG_HOME` or `HOME` (elsewhere) | Default client folder: `%APPDATA%\poolgate` on Windows, `$XDG_CONFIG_HOME/poolgate` or `~/.config/poolgate` elsewhere |
| `CLAUDE_CONFIG_DIR` | Claude Code's configuration folder, default `~/.claude` |
| `CODEX_HOME` | The Codex CLI's configuration folder, default `~/.codex` |
| `USERPROFILE` (Windows), `HOME` | The home folder `~` |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` (any letter case), `NO_PROXY` | When a proxy variable is set, poolgate adds the server's host to `NO_PROXY` for the programs it starts, and `setup` adds it to `env.NO_PROXY` in Claude Code's settings |
| `COMPUTERNAME`, `HOSTNAME` | The computer's name, proposed as the key's name in a key request |
| `PATH`, `PATHEXT` | Where `claude`, `codex` and the command of `poolgate run` are looked for |
| `POOLGATE_ADMIN_TOKEN` | The admin token for `poolgate login`, when `--token-file` is not given |

### Set by the laptop commands for the programs they start

| Variable | Set by | Value |
|---|---|---|
| `ANTHROPIC_BASE_URL` | `poolgate claude`, `poolgate run` | The device URL, `<address>/d/<key>`; with a pool, `<address>/d/<key>/pool/<name>` |
| `POOLGATE_CODEX_BASE_URL` | `poolgate run` | `<address>/d/<key>/backend-api/codex`, for scripts that call the Codex endpoints; with a pool, `<address>/d/<key>/pool/<name>/backend-api/codex` |
| `NO_PROXY` | all three | The list it held, plus the server's host, when a proxy variable is set |

When no server answers and `--if-down direct` is set, they remove `ANTHROPIC_BASE_URL` and
`POOLGATE_CODEX_BASE_URL` from the environment instead, except for a launch with a pool, which
stops.

### Read by the install scripts

| Variable | Default | Meaning |
|---|---|---|
| `POOLGATE_INSTALL_VERSION` | the latest release | Release to install, such as `0.2.0` or `v0.2.0` |
| `POOLGATE_INSTALL_DIR` | `~/.local/bin` (Linux, macOS), `%LOCALAPPDATA%\Programs\poolgate` (Windows) | Folder for the program |
| `POOLGATE_INSTALL_BASE_URL` | the GitHub release | Where the release files are fetched from: a URL or a local folder |
| `POOLGATE_INSTALL_NO_MODIFY_PATH` | unset | Windows only: `1` leaves the user `PATH` unchanged |

### Read by poolgate update

| Variable | Meaning |
|---|---|
| `POOLGATE_IN_CONTAINER` | Set by the container images. When it is set, `update` refuses |
| `XDG_DATA_HOME`, `HOME` | Linux and macOS: where the install script put the licence notices |

`update` reads none of the install scripts' variables and no proxy variable.

## Settings stored by the server

These live in the database. Change them on the web UI's **Settings** screen, or with
`PATCH /api/settings`. They apply at once and survive a restart.

| Setting (API name) | Default | Values | Effect |
|---|---|---|---|
| Switch threshold (`switch_threshold`) | `0.95` (95 %) | 0.5 to 1.0 | When an account reaches this share of one of its quota windows, new requests go to another account of the same pool that still has room |
| Session distribution (`distribute_sessions`) | `even` | `off` (Packed), `even`, `round_robin`, `adaptive` | How new sessions are spread over the accounts of a pool. See [accounts-and-pools.md](accounts-and-pools.md#session-distribution) |
| Session affinity duration (`session_ttl_secs`) | `3600` (1 hour) | 60 to 604800 seconds | A conversation stays on its account while it is not idle for longer than this |
| Quota checks (`quota_probe_secs`) | `0` (off) | 0, or 60 to 86400 seconds | Interval of the read-only quota and spend checks of every signed-in account |
| History retention (`ledger_retention_days`) | `90` | 0 to 3650 days; 0 keeps everything | Older rows of the request ledger are deleted at start and then every hour |
| Public URL (`public_url`) | `--public-url`, else `http://<listen address>` | `http://` or `https://`, a host, no trailing slash, no user name, password, query or fragment | Start of the device URL handed to laptops. Once saved, it wins over `--public-url` at every start |
| Key requests from computers (`key_requests`) | `window` ("When I open them") | `off`, `window`, `always` | When a laptop may ask for a key with `poolgate setup --server`. See [accounts-and-pools.md](accounts-and-pools.md#key-requests) |

The key request window is not a stored setting: it lives in memory and every restart closes
it. **Add a computer** on the **Keys** screen opens it for 5, 10, 15, 30 or 60 minutes; the API
(`POST /api/enrollments/window`) takes 1 to 60 minutes, 10 when none is given.

## Device key settings

Set on the **Keys** screen, when a key is created or edited, or when a key request is
approved.

| Setting (API name) | Default | Values | Effect |
|---|---|---|---|
| Device name (`name`) | required | 1 to 64 characters, no control characters | Shown in the web UI and the ledger |
| Owner (`owner`) | none | 1 to 64 characters | A label that groups usage on the **Usage** screen |
| Route (`route`) | `["default"]` | one or more pool names, no duplicates | Pools tried in order: a later pool is used only when no account of the earlier ones is under the switch threshold. A request whose path names one of these pools (`poolgate --pool`) uses that pool alone |
| Enabled (`enabled`) | on | on, off | A disabled key is refused like an unknown one |
| Allow paid accounts (`allow_paid`) | off | on, off | Whether pay-per-token API key accounts may serve this key |
| Key daily cap (`paid_daily_cap_usd`) | none | an amount above 0, up to 6 decimals | Most this key may spend on paid accounts per UTC day |
| Allowed sources (`allowed_sources`) | empty: from anywhere | up to 16 addresses or ranges | From any other address the key is refused (403), and the refusal counts toward the lockout of that address |
| Requests at once (`max_in_flight`) | the server's `--key-in-flight` (64) | 1 to 1024 | Requests of this key whose answer is not over yet; one more gets a 429 |
| Requests per minute (`requests_per_minute`) | none | 1 to 100000 | Model requests accepted within any 60 seconds; one more gets a 429 |
| Tokens per day (`tokens_per_day`) | none | 1 to 1000000000000 | Input, output and cache tokens of the key per UTC day; once reached, model requests get a 429 until 00:00 UTC |

Model requests are `POST /v1/messages`, `POST /backend-api/codex/responses` and
`POST /backend-api/codex/responses/compact`. Token counting and the model list are not
counted against the per-minute and per-day limits. More in
[security.md](security.md#limits-per-device-key).

## Account settings

Set on the **Accounts** and **Pools** screens.

| Setting | Default | Values | Effect |
|---|---|---|---|
| Name | chosen when the account is added | 1 to 64 characters | Shown in the web UI and the ledger |
| Pools | `default` | pool names of 1 to 32 characters: lowercase letters `a` to `z`, digits, `-` and `_` | A pool exists as soon as an account carries its name |
| Priority | `0` | a whole number, lower is preferred | Among the accounts of a pool under the switch threshold, only those with the lowest number take new sessions |
| Enabled | on | on, off | A disabled account serves nothing |

API key accounts have more fields, listed in
[accounts-and-pools.md](accounts-and-pools.md#paid-accounts): provider, base URL, key header,
API key, daily cap (required, above 0 and at most 10,000 USD, up to 6 decimals), models served,
directly routed models, model mapping, fields removed from requests, and prices.

## Fixed limits

These limits have no option. The ones that have an option are in
[poolgate serve](#poolgate-serve).

| Limit | Value |
|---|---|
| Time to send a request head, after the connection opens or after the first byte of a later request | 10 s |
| Idle time after which a kept-alive connection is closed | 120 s |
| Longest pause inside a request body (408 beyond) | 60 s |
| Longest time to send a whole request body (408 beyond) | 10 min |
| Largest request body (413 beyond) | 64 MiB |
| Request bodies held in memory at once, over all requests | 256 MiB |
| Longest wait for room among those bodies (503 beyond) | 10 s |
| Connections on the admin listener: in all, from one address | 128, 16 |
| Window in which failed authentications are counted | 60 s |
| Log lines about failed authentications: per address, per listener | 1 every 10 s; 20 every 10 s |
| Ledger rows booked for requests refused on a key's own limits, per key and minute | 60 |
| Time given to running requests when the server stops | 30 s |
| Subscription accounts tried for one request | 6 |
| Paid accounts tried for one request | 2 |
| Time an account refused by its provider (403 without a refusal code) stays out of rotation | 5 min |
| Time a ChatGPT account whose plan refused a model is not asked for that model | 24 h |
| Lifetime of a key request, approved or not | 10 min |
| Time an approved key request stays collectable after the approval | at least 1 min |
| Time to send the body of a key request | 10 s |
| Largest key request body | 4 KiB |
| Key requests held at once: on the server, from one address | 8, 3 |
| Lifetime of a sign-in started in the web UI | 15 min |
| Time `poolgate login` waits for the browser | 10 min |
| Time `poolgate setup` waits for a key request to be approved | 10 min |
| Time a launcher waits for each address | 2 s |
| Time `setup` waits for the server check | 5 s |
| Rows of `GET /api/requests`: default, most | 100, 500 |

## Files and folders

### On the server

| File | Meaning |
|---|---|
| `<data dir>/poolgate.db` | The database: accounts, keys, settings, request ledger. `poolgate.db-wal` and `poolgate.db-shm` sit next to it while the server runs |
| `<data dir>/master.key`, or `--master-key-file` | The key that encrypts every stored credential: 64 hexadecimal characters and a new line. Without it the database cannot be opened |
| `<data dir>/admin-token.txt` | The first admin token, written on the first start when standard output is not a terminal. Copy it, then delete it. `poolgate admin-token` removes it |
| `<data dir>/poolgate.db.v<N>.bak` | The database as it was before a new version upgraded its schema, `<N>` being the old schema version |
| `<backup dir>/poolgate-backup-<YYYYMMDD>T<HHMMSS>Z/` | A backup: `poolgate.db` and `master.key` |

On Linux and macOS, `master.key`, `admin-token.txt`, backups, a database poolgate creates and
the copy made before a schema upgrade are readable by their owner only. On Windows they get an
access list limited to the current user, SYSTEM and the Administrators group. A database
that exists already keeps the access rights it has.

### On each laptop

| File | Written by | Meaning |
|---|---|---|
| `<client dir>/client.json` | `setup` | The device URL, the other addresses, the `--if-down` choice and the record of what `setup` changed, for `--undo`. On Linux and macOS, readable by its owner only; on Windows it keeps the access rights of its folder |
| `<client dir>/launch-state.json` | the launchers | The address that answered last |
| `<client dir>/claude-settings-<…>.json` | `poolgate claude` | A settings file passed to Claude Code with `--settings`, when Claude Code's own `settings.json` names another base URL; one per server address, and one more per pool chosen at launch at that address, so two launches at once towards different places never share one |
| `<Claude Code folder>/settings.json` | `setup` | `env.ANTHROPIC_BASE_URL`, and `env.NO_PROXY` when a proxy variable is set |
| `<Codex folder>/config.toml` | `setup` | `model_provider = "poolgate"` at the top level and a provider block between `# >>> poolgate >>>` and `# <<< poolgate <<<` |
| `<file>.poolgate-bak` | `setup` | A copy of each client file as it was before `setup` first changed it |

`setup --undo` puts the client files back and deletes poolgate's own files. See
[clients.md](clients.md#undoing-the-set-up).

## HTTP routes

### Device listener (port 8080 by default)

| Method and path | Needs | Meaning |
|---|---|---|
| `POST /d/<key>/v1/messages` | a device key | Claude Code's model requests |
| `POST /d/<key>/v1/messages/count_tokens` | a device key | Claude Code's token counting |
| `POST /d/<key>/backend-api/codex/responses` | a device key | The Codex CLI's model requests |
| `POST /d/<key>/backend-api/codex/responses/compact` | a device key | The Codex CLI's conversation compaction |
| `GET /d/<key>/backend-api/codex/models` | a device key | The Codex CLI's model list |
| `GET /d/<key>/api/hello` | a device key | Answers `{"ok":true,"poolgate":"<version>","key":"<key name>"}`; the laptop commands use it as a check |
| `HEAD /d/<anything>/api/hello` | nothing | Answers 200 |
| `POST /enroll` | nothing, but key requests must be open | A laptop asks for a key |
| `GET /enroll/<id>` | the request's own secret | A laptop waits for the approval |

Each `/d/<key>/...` path above may also name one pool between the key and the rest, as in
`POST /d/<key>/pool/<name>/v1/messages` (poolgate 0.3.0 or later). `<name>` follows the rule of
pool names: 1 to 32 characters of `a` to `z`, `0` to `9`, `-` and `_`.

- A forwarded request with a pool is served by the accounts of that pool alone, and is
  forwarded and booked without the `/pool/<name>` segment.
- `GET /d/<key>/pool/<name>/api/hello` answers
  `{"ok":true,"poolgate":"<version>","key":"<key name>","pool":"<name>"}`.
  `HEAD /d/<anything>/pool/<name>/api/hello` answers 200.
- When the key's route does not hold the pool, that `GET` and every forwarded request answer 403
  `poolgate: this device key's route does not include the pool "<name>"`. That answer is not a
  failed authentication. A forwarded request refused this way is sent nowhere.

Any other path answers 404 `poolgate: no such route`: an unknown path, a pool name outside the
rule, an empty name, or a second `/pool/` segment.

### Admin listener (port 8081 by default)

Every `/api/` route except `/api/health` needs the header `Authorization: Bearer <admin token>`.
Errors are JSON: `{"error":{"code":"...","message":"..."}}`, with `field` and `reason` for a
refused value.

| Method and path | Meaning |
|---|---|
| `GET /` and the UI files | The web UI |
| `GET /api/health` | `{"ok":true}`; with a valid token, also the version |
| `GET /api/overview` | Accounts, sessions and totals for the **Overview** screen |
| `GET /api/accounts`; `PATCH`, `DELETE /api/accounts/<id>` | Accounts |
| `POST /api/accounts/apikey` | Adds an API key account |
| `POST /api/accounts/login/start`, `POST /api/accounts/login/finish`; `GET`, `DELETE /api/accounts/login/<login_id>` | Subscription sign-ins |
| `POST /api/accounts/probe`, `POST /api/accounts/<id>/probe` | Quota checks, for all accounts or one |
| `GET`, `POST /api/keys`; `PATCH`, `DELETE /api/keys/<id>`; `POST /api/keys/<id>/rotate` | Device keys |
| `GET /api/enrollments`; `POST /api/enrollments/<id>/approve`, `POST /api/enrollments/<id>/deny` | Key requests |
| `GET`, `POST`, `DELETE /api/enrollments/window` | The key request window |
| `GET /api/pools` | Pools, their accounts and the keys that use them |
| `GET /api/usage/summary`, `GET /api/usage/series` | Usage figures |
| `GET /api/requests?limit=<n>&before=<cursor>` | The request ledger, newest first, by pages |
| `GET /api/requests/export?format=csv\|json&from=<ms>&to=<ms>` | The ledger as a file. See [operations.md](operations.md#exporting-the-request-ledger) |
| `GET`, `PATCH /api/settings` | Stored settings |

Paths under `/d/` and `/enroll` answer 404 `device requests go to the device listener` on the
admin listener.
