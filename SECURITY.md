# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately, through GitHub's private vulnerability reporting:
open <https://github.com/Djomobil/poolgate/security/advisories/new> (or the **Security** tab of
the repository, then **Report a vulnerability**). Do not open a public issue, pull request or
discussion for a vulnerability.

Include what you can of:

- the version (`poolgate --version`) and how it runs (binary, container image, which recipe of
  `deploy/`);
- what an attacker needs (network position, a device key, the admin token, access to the host);
- steps to reproduce, and what happens compared with what should happen.

Never include real secrets, even your own: replace device keys, tokens, API keys, addresses
and host names with placeholders (see [CONTRIBUTING.md](CONTRIBUTING.md)).

The maintainer aims to answer within a week. poolgate is maintained in spare time, so a fix
can take longer; you will be told what is planned, and credited in the advisory unless you
prefer not to be. Please give a reasonable time for a fix before any public disclosure.

## Supported versions

Only the latest release receives security fixes. Upgrade to it before reporting, and check
whether the problem is still there.

## Scope

In scope:

- the `poolgate` binary: the server (device listener, admin API, web UI) and the laptop
  commands (`setup`, `login`, `doctor`, `claude`, `codex`, `run`, `update`);
- how it stores credentials (the database and `master.key`);
- the container image `ghcr.io/djomobil/poolgate`, the release archives and the install
  scripts;
- the compose files and proxy configurations in `deploy/`, when they do not do what their
  documentation says.

Out of scope:

- the services poolgate connects to (Anthropic, OpenAI, OpenRouter, other API providers): report
  their vulnerabilities to them;
- a deployment that ignores the documentation, for example a listener published on a public
  address in plain HTTP;
- attacks that need control of the server host, its root account or the data folder;
- whether a provider's terms allow a given use of a subscription: that is not a security
  question.

## What poolgate protects, and what it does not

### Its default mode: plain HTTP on a trusted network

poolgate serves plain HTTP. It has two listeners: the device listener (port 8080), which laptops
use with their device key, and the admin listener (port 8081), which serves the web UI and the
admin API behind the admin token. By default both listen on 127.0.0.1 only.

This mode is designed for a network where every machine able to reach the listeners is
trusted: one host, a home network, or a private VPN such as Tailscale or WireGuard, which
encrypts the traffic itself.

In that mode, poolgate is designed to protect against:

- **guessing**: device keys and the admin token are 256-bit random values; only their SHA-256
  hashes are stored, and they are compared in constant time;
- **a stolen database**: account credentials (OAuth tokens, API keys) are encrypted with
  XChaCha20-Poly1305 under `master.key`, so a copy of `poolgate.db` without `master.key` does
  not reveal them;
- **web attacks on the UI**: the admin token travels in a request header, not a cookie, and the
  UI is served with a strict Content Security Policy and is not allowed in frames, so another
  web site cannot act as the admin;
- **leaks through its own logs**: poolgate does not write device key secrets or the admin
  token to its logs. The first admin token is printed once at the first start when a terminal
  shows it; otherwise (a container, a service) it is written to `admin-token.txt` in the data
  folder, readable by its owner only, and only its location is printed.

It does **not** protect against:

- **anyone who can see the network traffic**. Without TLS, the device key (which is part of the
  URL path), the admin token, and every prompt and answer cross the network in clear. A device
  key or the admin token seen once can be replayed from anywhere the listeners are reachable.
  Never publish either listener on a public address in plain HTTP;
- **anyone who holds a device key**: it is a bearer secret. Whoever has it uses your accounts
  until you disable or rotate the key. The same holds for the admin token, which gives full
  control: it can create keys and change where requests are sent;
- **anyone who can read the data folder**: `master.key` sits next to the database, so a copy of
  the whole folder (a backup, a snapshot, a disk image) opens every stored credential;
- **denial of service** by a machine that can reach the listeners;
- **the services poolgate forwards to**, and any proxy, tunnel or CDN that terminates TLS in
  front of it: they see the prompts and answers, and a TLS-terminating service also sees the
  device keys.

### Reaching poolgate from other places

To use poolgate away from its network, put it behind a private VPN, or behind a reverse proxy
that terminates TLS and forwards only the device paths, with the admin listener kept off the
internet. [deploy/README.md](deploy/README.md) describes each option, what it exposes and the
risk that remains.

### If a secret leaks

- A device key: disable or rotate it in the web UI.
- The admin token: run `poolgate admin-token --data-dir <data folder>` (with Docker Compose:
  `docker compose exec poolgate /usr/local/bin/poolgate admin-token`). The old token stops
  working at once.
- `master.key` together with the database: sign every account in again and revoke the old
  sessions or API keys at each provider, because the stored credentials must be treated as
  known.
