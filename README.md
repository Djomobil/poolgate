# poolgate

poolgate is a self-hosted gateway for Claude Code and the Codex CLI: it pools your Claude and
ChatGPT subscriptions, with one key and usage counts per computer. It is a single Rust binary,
also published as a Docker image, that you run on a machine of your own: your computers send
their requests to it, and it spreads their sessions over several accounts.

En français : [README.fr.md](README.fr.md).

## Who it is for, and who it is not for

poolgate is for one person who has several computers and one or more subscriptions, and who
wants to:

- add each account once, on the server, instead of signing every computer in to every account;
- keep working when one account runs out of quota, because another one takes over;
- see what each computer used, and cut one computer off without touching the others.

It is not for a group of people who want to share a subscription: see the third point below.
It is not for a team that pays per token and wants many model providers behind one API
either: an API gateway does that job.

> [!IMPORTANT]
> Three things to know before you rely on it:
>
> - **It is not an official product.** poolgate is not affiliated with, endorsed by or
>   supported by Anthropic or OpenAI. Their product names appear on this page only to say what
>   the gateway works with.
> - **Nothing guarantees that this use stays accepted.** A subscription is meant for its
>   vendor's own client. The endpoints poolgate forwards to are not public APIs meant for a
>   third-party gateway. A vendor can change them or refuse this use at any time, and the
>   owner of the account bears that risk.
> - **It is built for one owner.** poolgate serves one person's own accounts to that person's
>   own computers. Sharing a subscription between several people is outside the subscription
>   terms.

## What it does

- **It pools accounts of three kinds.** Claude subscriptions serve Claude Code. ChatGPT
  subscriptions serve the Codex CLI. API keys paid per token (OpenRouter, or another provider
  that speaks Anthropic's Messages API) can serve Claude Code as well, only for the computers
  you allow and under a daily spend cap.
- **It gives each computer its own key.** The key is part of the address the computer uses,
  `http://192.168.1.10:8080/d/<key>`. You disable or rotate one computer's key without
  touching the others. A key can have limits of its own: the addresses it is accepted from,
  its requests at once, its requests per minute and its tokens per day.
- **It chooses an account for each session.** Accounts are grouped in pools, and each key has
  a route: the pools it may use, in order. Four distribution modes (Packed, Even, Round robin,
  Adaptive) decide where a new session goes. A conversation then stays on its account while
  that account has room, so that the prompt cache built there keeps being used. One launch can
  also be kept on a single pool of the route, `poolgate --pool <name> claude`.
- **It moves on when a quota runs out.** When an account reaches the switch threshold (95% of
  one of its quota windows by default), new requests go to another account of the pool that
  still has room. When every account of a route is out of quota, the client gets a 429 that
  names the time the first one is back, when that time is known.
- **It shows quotas and usage.** The web UI shows the quota windows of each subscription, and
  the requests, tokens and paid spend per computer, account, model and pool.
- **It keeps a ledger of requests.** One row per request: time, key, account, model, token
  counts, status and duration, plus the cost on a paid account. No prompt and no answer is
  stored. Rows are kept 90 days by default and can be exported as CSV or JSON.
- **It has a web UI and an admin API.** The web UI, in English and French, is embedded in the
  binary. It and the JSON admin API are behind one admin token.
- **It sets up the computers.** The same binary holds the laptop commands. `poolgate setup`
  points Claude Code and the Codex CLI at the gateway, and `poolgate setup --undo` puts their
  files back as they were. `poolgate doctor` checks a computer's set-up. `poolgate claude`,
  `poolgate codex` and `poolgate run` start a program through the gateway and try each address
  saved for the server.
- **It bounds what a stranger can do.** Device keys and the admin token are stored as hashes,
  and the accounts' sign-ins are encrypted on disk under a master key. Ten wrong keys or
  tokens from one address lock that address out for a minute. Connections, request sizes and
  the requests in flight of each key are capped.
- **It comes with what running a server needs.** `poolgate backup` copies the database and
  the master key while the server runs, `poolgate healthcheck` is the container's health
  check, and `poolgate admin-token` issues a new admin token.

What it does not do:

- **It has no TLS.** poolgate speaks plain HTTP. Outside a network you trust, it needs a VPN or
  a TLS reverse proxy in front of it: see [Publishing it safely](#publishing-it-safely).
- **It does not translate between formats.** A Claude Code request goes to a Claude
  subscription or to an API-key account, and a Codex CLI request goes to a ChatGPT
  subscription. poolgate is not an OpenAI-compatible endpoint for other tools.
- **It has no user accounts and no roles.** There is one admin token, and whoever holds it
  controls everything.
- **It plays no trick on the clients.** Claude Code and the Codex CLI are pointed at the
  gateway through their own settings (`ANTHROPIC_BASE_URL`, and a model provider in
  `config.toml`). No client is patched, and no DNS, certificate or interception trick makes a
  client take the gateway for its vendor's service. The calls poolgate makes for itself, such
  as token refreshes and quota readings, carry its own User-Agent, `poolgate/<version>`.

## How it works

```text
  your computers                          your server                 your accounts

  laptop                              +------------------+
    Claude Code --- /d/<key A>/... -->|                  |--> Claude subscription 1
    Codex CLI   --- /d/<key A>/... -->|     poolgate     |--> Claude subscription 2
                                      |                  |--> ChatGPT subscription
  desktop                             |  8080 computers  |--> API key (optional, paid)
    Claude Code --- /d/<key B>/... -->|  8081 web UI     |
                                      +------------------+
                                               ^
  your browser --- admin token ----------------+
```

For each request, poolgate recognises the key and reads its route, picks an account (the one
the conversation is already on, while it has room), replaces the request's credentials with
that account's, forwards the request to the account's vendor, streams the answer back and
writes one row in the ledger. With the credentials goes the account id the request names: the
one inside `metadata.user_id` (in its JSON form) for a Claude subscription, the
`chatgpt-account-id` header for ChatGPT. The full list is in
[What poolgate changes in a request](docs/security.md#what-poolgate-changes-in-a-request).

The server has two listeners. Port 8080 is for the computers, which carry their key in the
URL path. Port 8081 is for you: the web UI and the admin API, behind the admin token. By
default both listen on `127.0.0.1` only.

## Quick start with Docker

You need a machine that stays on (a small server, a NAS, a mini PC) with Docker Engine and the
Compose plugin. In this page its address on your home network is `192.168.1.10`.

### 1. Start the server

```sh
mkdir poolgate && cd poolgate
curl -fsSLO https://github.com/Djomobil/poolgate/releases/latest/download/docker-compose.yml
curl -fsSL -o .env https://github.com/Djomobil/poolgate/releases/latest/download/env.example
```

These two files are [`deploy/docker-compose.yml`](deploy/docker-compose.yml) and
[`deploy/.env.example`](deploy/.env.example) of this repository. Open `.env` and change the
two lines that name the server's address:

```sh
POOLGATE_BIND=192.168.1.10
POOLGATE_PUBLIC_URL=http://192.168.1.10:8080
```

Then start it:

```sh
docker compose up -d
```

This runs the image `ghcr.io/djomobil/poolgate` (linux/amd64 and linux/arm64) as an
unprivileged user, and keeps the data in a Docker volume. Both ports are published on
`POOLGATE_BIND` only.

This set-up is for a network where you trust every machine: the traffic is plain HTTP, and
every machine of that network can reach the web UI too.
[deploy/README.md](deploy/README.md) shows how to keep the web UI on the server.

### 2. Get the admin token

```sh
docker compose exec poolgate /usr/local/bin/poolgate admin-token
```

This prints a new admin token, once. (The first start wrote a first token to
`admin-token.txt` in the data volume, because a container has no terminal to show it on. The
command above replaces that token and removes the file.)

Open `http://192.168.1.10:8081/` in a browser and paste the token. It stays in that browser
tab only.

### 3. Add a first account

In the web UI, open **Accounts** and click **Add account**. Choose "Claude (subscription)" or
"ChatGPT / Codex (subscription)". The vendor's sign-in page opens in a new tab: sign in with
the account to pool, then come back to the web UI, which asks you to paste what the last page
shows. For Claude it is a code. For ChatGPT it is the full address of a `localhost:1455` page
that does not load, which is expected.

### 4. Add a first computer

Install the `poolgate` command on the computer (next section). In the web UI, open **Keys**
and click **Add a computer**: the server then accepts key requests for 10 minutes by default
(you can choose 5 to 60). On the computer, run:

```sh
poolgate setup --server http://192.168.1.10:8080
```

The command shows a short code. The same code appears in the web UI under **Key requests**:
check that the two match, then click **Approve**. The computer receives its key, and `setup`
lists what it will change in the files of Claude Code and of the Codex CLI, then asks before
it changes them. Check the result:

```sh
poolgate doctor
```

Now run `claude` or `codex` as usual. `poolgate setup --undo` puts the files back as they
were.

There is a second way, which also works for a computer that reaches the server only through
a reverse proxy: **Keys**, then **Create key**, shows a complete `poolgate setup --url "..."`
command, once. Whoever holds that command holds the key.

[docs/getting-started.md](docs/getting-started.md) goes through the same steps in detail.

## Install the binary

One program, `poolgate`, is both the server and the laptop commands. On Linux and macOS:

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

Each script downloads the archive for the machine from the
[releases page](https://github.com/Djomobil/poolgate/releases), checks it against its
published SHA-256, and installs it for the current user without administrator rights (in
`~/.local/bin`, or in `%LOCALAPPDATA%\Programs\poolgate` on Windows). Later, `poolgate update`
upgrades the program in place; running the script again does too. The scripts are [scripts/install.sh](scripts/install.sh) and
[scripts/install.ps1](scripts/install.ps1) of this repository: read them first if you prefer.

Each release has these archives, each with a `.sha256` file next to it:

| System | Archive |
|---|---|
| Linux, x86_64 | `poolgate-x86_64-unknown-linux-musl.tar.gz` (statically linked) |
| Linux, arm64 | `poolgate-aarch64-unknown-linux-musl.tar.gz` (statically linked) |
| macOS 11 or later, Apple silicon | `poolgate-aarch64-apple-darwin.tar.gz` |
| macOS 10.15 or later, Intel | `poolgate-x86_64-apple-darwin.tar.gz` |
| Windows, x64 (Windows 11 on Arm runs it through emulation) | `poolgate-x86_64-pc-windows-msvc.zip` |

To run the server from the binary instead of Docker:

```sh
poolgate serve --listen 192.168.1.10:8080 --admin-listen 192.168.1.10:8081
```

Without options, `poolgate serve` listens on `127.0.0.1` only. It keeps its database and its
master key in `./data`. On a terminal, the first start prints the admin token once; when its
output is not a terminal, it writes the token to `admin-token.txt` in the data folder. The
rest is as above: open `http://192.168.1.10:8081/`, paste the token, add an account, add a
computer.

## Publishing it safely

- poolgate speaks plain HTTP, and the device key is part of every URL: whoever can see the
  traffic can reuse the key. Never publish ports 8080 and 8081 on the internet as they are.
- To use it away from home, the safest way is a mesh VPN, where nothing listens on the
  internet. The other way is a TLS reverse proxy that forwards only the `/d/` paths, keeps the
  admin port private, and is named in `POOLGATE_TRUSTED_PROXIES` so that poolgate counts
  wrong keys per real client address.
- [deploy/README.md](deploy/README.md) has a recipe for each case (home network, Tailscale,
  Caddy, Traefik, Cloudflare Tunnel) and says what a stranger can reach and what risk remains.
  [docs/security.md](docs/security.md) says what protects what, and what nothing protects
  against.

## Questions and answers

### How do I use several Claude subscriptions with Claude Code on several computers?

Run poolgate on one machine, add each subscription once under **Accounts**, and give each
computer a key with `poolgate setup`. Claude Code on every computer then sends its requests
to poolgate, which picks an account for each session and uses another one when a quota runs
out. The same works for ChatGPT subscriptions with the Codex CLI. Read the next answer before
you do it.

### Is this allowed?

Nobody can promise you that it is. poolgate is not affiliated with Anthropic or OpenAI. It
signs an account in the way the vendor's own client does, and forwards that client's requests
to endpoints that are not public APIs meant for a third-party gateway. A vendor can refuse
this use or change its service at any time, and what it then decides about the account falls
on the account's owner. Read the terms of your own subscriptions and decide for yourself;
sharing a subscription between several people is outside those terms.

### How is it different from an API gateway such as LiteLLM?

An API gateway such as LiteLLM puts one API in front of many model providers that you pay per
token, translates between their formats, and manages keys and budgets for teams. poolgate
translates nothing and is not a general API: it forwards the requests of Claude Code and of
the Codex CLI in their own format, to accounts of the matching kind, for one person's
computers. Its API-key accounts are only a paid fallback for Claude Code. If you pay per token
and want many providers behind one API, an API gateway is the right tool.

### Does my traffic go through a third party?

Not because of poolgate. A request goes from your computer to your own poolgate server, and
from there straight to the vendor of the account that serves it: Anthropic, OpenAI, or the
API-key provider you added. The project runs no service of its own, and the program contacts
nothing else, except GitHub when you run `poolgate update`. A third party reads your traffic
only if you put one in front of your server, as the Cloudflare Tunnel recipe does, and that
recipe says so.

### Does poolgate keep my prompts?

No. Requests and answers pass through and are not stored. The ledger keeps one row per
request with the key, the account, the model, the token counts, the status and the duration.
The log never holds a device key secret, an admin token or a request body.

### What happens when the server is down?

Started as plain `claude` or `codex`, the clients fail to connect until the server is back,
because their own files hold the gateway's address. Started as `poolgate claude` or
`poolgate codex`, they first try every address saved for the server, then stop and say which
ones they tried. After `poolgate setup --if-down direct`, they start the client on the
computer's own sign-in instead, which talks to its vendor directly, except for a launch with a
pool (`poolgate --pool`), which stops. `poolgate setup --undo` takes the gateway out of a
computer's configuration altogether.

### What happens when an account runs out of quota?

New requests go to another account of the pools in the key's route, and a conversation that
has to change account starts a new prompt cache there. When every account of the route is
out, the client gets a 429 from poolgate that names the time the first one is back, when
that time is known. An API-key account takes over only for the keys you allowed to use paid
accounts. A launch with `--pool` stays on that pool: its requests get the 429 when that pool's
accounts are out (see
[accounts-and-pools.md](docs/accounts-and-pools.md#one-pool-for-one-launch)).

## Documentation

| Page | What it covers |
|---|---|
| [docs/getting-started.md](docs/getting-started.md) | From nothing to a first request: the server (Docker first, then a binary), the first account, the first computer |
| [docs/clients.md](docs/clients.md) | The laptop commands: `setup`, `claude`, `codex`, `run`, `doctor`, `login`; several addresses and the fallback; undoing a set-up |
| [docs/accounts-and-pools.md](docs/accounts-and-pools.md) | The three kinds of accounts, pools and routes, session distribution, quota readings, paid accounts and their caps |
| [docs/configuration.md](docs/configuration.md) | Reference: every command, option, environment variable, stored setting and limit, with its default |
| [docs/security.md](docs/security.md) | What protects what, publishing on the internet, reverse proxies and trusted proxies, limits per key, logs, what it cannot protect against |
| [docs/operations.md](docs/operations.md) | Admin token, master key, backup and restore, upgrade, health check, ledger export, moving a server |
| [docs/troubleshooting.md](docs/troubleshooting.md) | Every message you can meet, found by its text, with the cause and the fix |
| [docs/faq.md](docs/faq.md) | Short answers to common questions |
| [deploy/README.md](deploy/README.md) | The Docker Compose recipes: home network, Tailscale, Caddy, Traefik, Cloudflare Tunnel |
| [docs/fr/guide.md](docs/fr/guide.md) | The guide in French |

## Building from source

You need [rustup](https://rustup.rs), which installs the Rust version that
`rust-toolchain.toml` names on the first build, and a C compiler.

```sh
git clone https://github.com/Djomobil/poolgate.git
cd poolgate
cargo build --release -p poolgate
```

The program is `target/release/poolgate` (`poolgate.exe` on Windows), with the web UI embedded
in it. To build the container image from source instead, run `docker build -t poolgate:local .`
and set `POOLGATE_IMAGE=poolgate:local` in `.env`.

## Contributing and security

[CONTRIBUTING.md](CONTRIBUTING.md) explains how to build, test and propose a change. Never
post a device key, an admin token or a copy of the data folder in an issue.

A vulnerability is reported in private, not in an issue: [SECURITY.md](SECURITY.md) says how,
and what poolgate does and does not protect against.

## Licence

poolgate is distributed under the terms of the MIT licence or the Apache License, Version
2.0, at your choice: [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE).
