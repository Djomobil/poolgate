# Security

This page says what protects what in poolgate, how to reach it from outside your network, and
what it cannot protect against. To report a vulnerability, follow
[SECURITY.md](../SECURITY.md): in private, never in a public issue.

The short version:

- poolgate speaks **plain HTTP**. Keep both listeners on a machine, a home network or a private
  VPN you trust, or put a TLS reverse proxy in front of the device listener.
- The **device key** in each laptop's URL and the **admin token** are bearer secrets: whoever
  holds one can use it from anywhere the listener is reachable.
- The **admin listener** (web UI and admin API) controls everything. Never publish it on the
  internet.
- A small server **cannot absorb a volumetric attack**. Only a VPN, or a scrubbing service in
  front of it, can; and such a service reads the traffic.

- [The secrets and what they protect](#the-secrets-and-what-they-protect)
- [What a stranger can reach](#what-a-stranger-can-reach)
- [Plain HTTP and where the traffic is readable](#plain-http-and-where-the-traffic-is-readable)
- [Publishing on the internet](#publishing-on-the-internet)
- [Denial of service](#denial-of-service)
- [Reverse proxies and trusted proxies](#reverse-proxies-and-trusted-proxies)
- [Failed authentications and the lockout](#failed-authentications-and-the-lockout)
- [Limits per device key](#limits-per-device-key)
- [Client certificates](#client-certificates)
- [What poolgate changes in a request](#what-poolgate-changes-in-a-request)
- [What the logs and the ledger hold](#what-the-logs-and-the-ledger-hold)
- [Secrets on each laptop](#secrets-on-each-laptop)
- [What poolgate cannot protect against](#what-poolgate-cannot-protect-against)
- [If a secret leaks](#if-a-secret-leaks)

## The secrets and what they protect

| Secret | Where it lives | What it opens | How it is kept |
|---|---|---|---|
| Device key, `<10 hex characters>.<secret>` | In the device URL of one computer: `http://192.168.1.10:8080/d/<key>` | Requests to the accounts of the key's route, within the key's limits | The server stores only a SHA-256 hash of the secret and compares it in constant time. The secret is shown once, when the key is created, rotated or approved |
| Admin token | In your password manager, and in the browser tab of the web UI (`sessionStorage`, cleared when the tab closes) | Everything: accounts, keys, settings, the ledger | The server stores only a SHA-256 hash and compares it in constant time. It travels in the `Authorization` header, never in a cookie |
| Master key, `master.key` | In the data folder, or in the file `--master-key-file` names | The account sign-ins (OAuth tokens) and API keys stored in the database | 32 random bytes. Each stored credential is encrypted with XChaCha20-Poly1305 under it, bound to its own account |
| Account sign-ins and API keys | In the database, encrypted | The accounts themselves, at their vendor | Never shown again once stored, never written to the log |

The device keys and the admin token are 256-bit random values: guessing one is not a practical
attack. The lockout below slows a guesser down further and makes the attempts visible in the
log.

A copy of `poolgate.db` without `master.key` reveals no sign-in and no API key. It still holds the
request ledger, the names of the accounts and keys, and the settings. A copy of the whole data
folder, master key included, opens everything: treat backups and disk snapshots as secrets.

## What a stranger can reach

Someone who can reach the **device listener** but holds no key can:

- learn that a poolgate runs there: `HEAD /d/<anything>/api/hello` answers 200 without a key,
  and every error answer starts with `poolgate: `;
- send wrong keys, each answered with `poolgate: unknown or disabled device key` and counted
  toward the lockout of their address;
- send a key request to `POST /enroll` while key requests are open (by default only during the
  minutes after **Add a computer**). A request gives nothing until you approve it in the web UI,
  after comparing the code the laptop shows with the code the web UI shows;
- open connections, up to the connection limits.

Someone who can reach the **admin listener** but holds no token can load the web UI's static
files and `GET /api/health`, which answers `{"ok":true}` and nothing else. Every other API route
answers 401, and wrong tokens count toward the lockout.

The admin listener's answers carry `X-Content-Type-Options: nosniff`, `Referrer-Policy:
no-referrer`, `Cross-Origin-Opener-Policy: same-origin`, `X-Frame-Options: DENY` and a Content
Security Policy, and the API's answers are not cached. Another web site therefore cannot frame
the web UI, and since the token is not a cookie, a page you visit cannot act as the admin.

## Plain HTTP and where the traffic is readable

poolgate has no TLS of its own. Between a laptop and the server, the device key (in the URL
path), every prompt and every answer travel in clear. Between a browser and the admin listener,
the admin token travels in clear. Anyone who can watch that network can copy the key or the token
and replay it.

That is acceptable on the machine itself, on a home network where you trust every device, and
inside a mesh VPN such as Tailscale or WireGuard, which encrypts the traffic itself. It is not
acceptable on a public network, a shared office network or the internet.

`poolgate serve` warns at start when a listener is reachable from other machines:
`WARNING: the device listener on 0.0.0.0:8080 is reachable from other machines and speaks plain
HTTP: ...`. The laptop commands refuse a plain `http://` address whose host is neither on the
laptop nor on a private network, unless you add `--insecure-http`
([configuration.md](configuration.md#poolgate-login) lists what counts as private).

Between the server and the vendors, poolgate uses HTTPS. The vendor of the account that serves a
request sees that request and its answer, as it would without poolgate.

## Publishing on the internet

Never publish port 8080 or 8081 on a public address. To use poolgate away from home, from
safest to least safe:

1. **A mesh VPN** (the `tailscale/` recipe). Nothing listens on the internet; only devices of your
   own tailnet reach the server.
2. **A TLS reverse proxy** on a server with a domain name (the `vps/`, `vps-admin/` and `traefik/`
   recipes). Port 443 is open to the whole internet, but the proxy forwards only the device
   paths `/d/...`. The web UI stays reachable through SSH only (`vps/`), or on a host name of its
   own for browsers that hold a client certificate (`vps-admin/`). Every device key is then usable
   from anywhere, so a leaked key matters more: give each key **Allowed sources** where the
   laptop's addresses are known, and limits.
3. **A third-party tunnel** (the `cloudflare/` recipe), when the server accepts no inbound
   connection at all. The tunnel provider decrypts all the traffic on its own servers: it sees
   every prompt, every answer and every device key.

[deploy/README.md](../deploy/README.md) has each recipe, ready to copy, with what a stranger can
reach and the risk that remains. None of the internet recipes publishes `/enroll`: create the key
of a far-away computer in the web UI and send it the `poolgate setup --url "..."` command through
a channel you trust.

## Denial of service

poolgate bounds what one client can make it do: connections in all and per address, request
sizes, the time to send a request, the requests in flight of each key, and the lockout after
failed authentications. These limits keep one misbehaving laptop or one guesser from taking the
server down. They do not stop a flood.

A small server cannot absorb a volumetric attack. When enough traffic arrives to fill the
server's network link, or its CPU, no setting of poolgate helps: the packets are dropped before
poolgate sees them, along with your own laptops' requests. Only two things help:

- **Not being reachable.** On a home network or behind a mesh VPN, there is no public address to
  flood.
- **A scrubbing service in front** (a DDoS-protection provider or a CDN). It absorbs the flood on
  its own network and forwards the rest. To do that it terminates TLS, so it reads all the
  traffic: prompts, answers and device keys.

If neither is acceptable, keep poolgate off the internet.

## Reverse proxies and trusted proxies

Behind a reverse proxy, every connection comes from the proxy. poolgate counts several things per
client address: the lockout after failed authentications, the connections per address, and the
pending key requests. If it takes the proxy for the client, a stranger who sends ten wrong keys
locks every one of your laptops out, again and again, and all clients share one set of limits.

Tell poolgate which proxy to believe:

```sh
poolgate serve --trusted-proxy 172.29.53.2
```

or, in a container, `POOLGATE_TRUSTED_PROXIES=172.29.53.2` (several values separated by commas).
For a connection that comes from a trusted address, poolgate reads the `X-Forwarded-For` headers
from the right, skips the trusted addresses, and takes the first other address as the client. It
never reads the `Forwarded` header. A trusted proxy is held to the total connection limit only,
not to the per-address one.

Trust your proxy's own address, never a whole network: anything else inside a trusted range
could send its own `X-Forwarded-For` and choose the address poolgate sees. The proxy must replace
or append to `X-Forwarded-For`, as Caddy and Traefik do, and must see the real client addresses
itself (some Docker set-ups hide them; [deploy/README.md](../deploy/README.md#client-addresses-and-trusted-proxies)
explains how to check).

When poolgate receives `X-Forwarded-For` from an address it does not trust, it logs a warning
naming that address (`a request carries X-Forwarded-For from a peer that is not a trusted
proxy`). If it is your proxy, that is the address to trust. At start, with the device listener
on a non-loopback address and no trusted proxy, poolgate prints a `NOTE` about it.

poolgate counts an IPv4 address alone, and an IPv6 address by its `/64`, since one home or one
host usually holds a whole `/64`.

## Failed authentications and the lockout

A failed authentication is one of:

- a device key that is malformed, unknown (a deleted key included), or whose secret is wrong (an
  old secret after a rotation included); the device listener answers
  `poolgate: unknown or disabled device key`;
- a valid device key used from an address outside its **Allowed sources**;
- a wrong admin token on the admin listener.

The right secret of a disabled key gets the same answer but does not count, so that a laptop
whose key you disabled does not lock its address out. A request with no admin token at all does
not count either, nor does a laptop waiting for its key request to be approved.

When 10 failures arrive from one address within 60 seconds, that address is refused for 60
seconds on that listener, even with a valid key: the answer is HTTP 429
`too many failed authentications from this address; try again later` with a `Retry-After` header.
The two listeners count apart.

Change the thresholds with `--auth-failures` (0 to 1000; `0` turns the lockout off, failures are
still logged) and `--auth-lockout-secs` (1 to 86400). On a server reachable from the internet, a
lower threshold and a longer lockout slow a guesser down; if your own laptops get locked out, look
for the one with an old key before raising the threshold.

## Limits per device key

Each key can carry limits of its own, set on the **Keys** screen. They bound what a leaked key, or
a runaway script on one laptop, can do.

| Limit | Range | When it is reached |
|---|---|---|
| **Allowed sources** | up to 16 addresses or ranges, such as `192.168.1.0/24` or `100.64.0.5` | From any other address, HTTP 403 `poolgate: this device key is not accepted from this address`, counted toward the lockout and logged |
| **Requests at once** | 1 to 1024; default the server's `--key-in-flight`, 64 | HTTP 429 `poolgate: too many requests in flight for this key` |
| **Requests per minute** | 1 to 100000 | HTTP 429 `poolgate: this device key is limited to N requests per minute`, with `Retry-After`. Counts model requests over the last 60 seconds exactly |
| **Tokens per day** | 1 to 1000000000000 | HTTP 429 `poolgate: this device key has used its N tokens for today; ...`. Input, output and cache tokens per UTC day. Requests already running when the limit is reached still finish, so the day can end over it by what they use: up to **Requests at once** times the size of one request. An answer the client leaves before its end counts the usage it said so far, or one token per 4 bytes sent and relayed when that is more; that estimate is not kept across a server restart, which reads the day from the ledger again |
| **Allow paid accounts** and **Key daily cap** | off; an amount in USD | Paid API-key accounts serve the key only when allowed, and at most the cap per UTC day |

The per-minute and per-day limits count model requests only (`/v1/messages`,
`/backend-api/codex/responses` and `/responses/compact`), not token counting or the model list.
To bound what a leaked key can do, set **Tokens per day**, **Requests per minute** and
**Requests at once** together.

Requests refused by these limits appear in the ledger, at most 60 rows per key and minute, so
that a script stuck in a loop does not fill the database.

Allowed sources work only where poolgate sees the laptop's real address: on the home network,
behind a trusted proxy, or on a VPN whose connections reach poolgate with the laptop's address.
The `tailscale/` recipe runs Tailscale in userspace mode, where poolgate sees every tailnet device
as `127.0.0.1`: an allowed source `100.64.0.5` refuses everything there, and `127.0.0.1` lets
every device in. On that recipe, the tailnet's access rules choose the devices. The same goes
for a port published by Docker on a host that hands every connection to the container from the
bridge gateway (some NAS systems, rootless Docker, Docker Desktop): poolgate sees every
computer as `172.x.0.1`. The `WARN` line logged for a refused key names the address poolgate
saw.

Requests of a key to paths poolgate does not serve are answered 404 and logged, at most 10 lines
per key and minute.

## Client certificates

poolgate does not check client certificates itself. A reverse proxy in front of it can: the
`vps-admin/` recipe asks for one before it lets a browser reach the web UI.

For the **device paths**, a client certificate in front of poolgate works only if every client
can present one. What the clients document:

- **Claude Code** documents `CLAUDE_CODE_CLIENT_CERT`, `CLAUDE_CODE_CLIENT_KEY` and
  `CLAUDE_CODE_CLIENT_KEY_PASSPHRASE` for mutual TLS, and `NODE_EXTRA_CA_CERTS` for a private
  certificate authority. Its documentation does not say in so many words that the client
  certificate is presented to the address set in `ANTHROPIC_BASE_URL`; test it before you rely on
  it.
- The **Codex CLI** documents `CODEX_CA_CERTIFICATE` and `SSL_CERT_FILE` for a private certificate
  authority, and no client certificate for model providers.
- poolgate's own laptop commands (`setup`, `doctor`, and the check the launchers make) present no
  client certificate. Behind a proxy that requires one, their check fails: use
  `poolgate setup --url "..." --offline`, and expect `poolgate doctor` and the launchers to report
  the server as unreachable.

A private certificate authority set with `NODE_EXTRA_CA_CERTS` or `CODEX_CA_CERTIFICATE` is for the
gateway's own host name, such as `gateway.example.org`. poolgate never asks a client to trust a
certificate for a vendor's host name, and nothing in it makes a client take the gateway for the
vendor's service.

## What poolgate changes in a request

poolgate forwards a request in the format the client sent it, and translates nothing. It changes
this, and nothing else:

- **The address.** The `/d/<key>` prefix is removed, with the `/pool/<name>` segment after it when
  the path names a pool, and the rest of the path and the query are
  appended to the base address of the account that serves the request (for an API-key account,
  its **Base URL**). The method is not changed.
- **The credentials.** The client's own `Authorization`, `x-api-key`, `Cookie` and
  `Proxy-Authorization` headers are dropped, and the credential of the serving account is set.
- **The account id.** A request names the account it is sent for. For a Claude subscription,
  Claude Code writes an account id inside `metadata.user_id` in the body. When that field holds
  it in its JSON form (`"account_uuid":"<uuid>"`), poolgate writes the serving account's id in
  its place and leaves every other byte of the body as it is; a `metadata.user_id` in any other
  form is sent unchanged. For ChatGPT, poolgate sets the `chatgpt-account-id` header to the
  serving account's.
- **Transport headers.** The headers that describe one connection (`Connection` and every
  header it names, `Host`, `Content-Length`, `Transfer-Encoding` and the like) and those a proxy
  or a CDN in front of poolgate adds (`X-Forwarded-*`, `Forwarded`, `Via`, `X-Real-IP`, `CF-*`,
  `Tailscale-User-*` and the like) are not forwarded. `Accept-Encoding` is set to `identity`,
  because poolgate reads the token counts in the answer as it passes, and a request with no
  `Accept` header gets `Accept: */*` from poolgate's HTTP client.
- **On an API-key account only.** The model name is replaced as the account's **Model mapping**
  says, and the fields listed in **Fields removed from requests** are removed
  ([accounts-and-pools.md](accounts-and-pools.md#adding-one)).

Every other header and the rest of the body reach the vendor as the client sent them. When an
account fails or is out of quota, poolgate sends the same request to the next account of the
route, with that account's credential and account id. The calls poolgate makes for itself
(sign-in, token refresh, quota readings) carry its own `User-Agent`, `poolgate/<version>`.

## What the logs and the ledger hold

The **server log** (standard error, or `docker compose logs`) holds:

- one `request` line per request: the key id, the account id, the pool, the model, the status, the
  number of attempts, the duration and poolgate's error text, if any;
- warnings about failed authentications, with the listener and the client address, at most one
  line per address every 10 seconds and 20 lines in all every 10 seconds;
- warnings about accounts (out of quota, refused, signed out) and quota checks.

It never holds a device key secret, an admin token, a sign-in, an API key, or the body of a
request or an answer. The one exception is the first admin token, which `poolgate serve` prints on
standard output when that output is a terminal; in a container or a service it is written to
`admin-token.txt` instead.

The **ledger** (the **Requests** screen, `GET /api/requests`, the export) holds one row per
request: the time, the key and its owner label, the account, the pool, the model, the session id
the client sent, the path, the status, the duration, the attempts, the token counts, the cost on
a paid account, and poolgate's error text. It holds no prompt and no answer, and no client
address. Rows older than **History retention** (90 days by default) are deleted.

The **Usage** screen and its API are computed from the ledger.

## Secrets on each laptop

`poolgate setup` writes the device URL, key included, into:

- poolgate's client file `client.json` (readable by its owner only on Linux and macOS);
- Claude Code's `settings.json`, as `env.ANTHROPIC_BASE_URL`;
- the Codex CLI's `config.toml`, in the provider block's `base_url`.

On Linux and macOS, the files and folders setup creates are readable by their owner only.

When `poolgate codex` goes through another address than the one in `config.toml`'s block, it
gives it to the Codex CLI as arguments (`-c model_providers.poolgate.base_url=...`), key
included. On a shared Linux or macOS machine, other users can read a process's arguments: use
the first address only there, the one in the file, or a key limited by its **Allowed sources**.

Anyone who can read your user folder can read the key. That is the same exposure as the sign-in
files Claude Code and the Codex CLI keep there themselves. poolgate never reads those sign-in
files; `poolgate doctor` only says whether they exist.

`poolgate setup --list-addresses` and `poolgate doctor` never print the key. The device URLs they
show stop after its first four characters, as in `http://192.168.1.10:8080/d/0123…`.

## Upgrading the program

`poolgate update` runs only when you type it; poolgate never looks for a new version on its
own. It talks to GitHub over HTTPS, checked against the certificates this computer trusts,
follows redirects only to HTTPS addresses, and sends nothing but its `User-Agent`,
`poolgate/<version>`. It downloads the archive of one release and that release's `.sha256`
file, refuses the archive unless the two match, takes only the program and the licence notices
out of it, and runs the new program once with `--version` before it replaces the old one. It
never installs an older release.

This is the trust the install scripts give. The checksum comes from the same release as the
archive: it catches a damaged or swapped download, not a release published by someone who took
over the project's GitHub account or its release workflow, and not a proxy whose certificate
this computer trusts. Each archive and install script also has a build provenance attestation,
which `poolgate update` does not check. To check it yourself, download the archive and its
`.sha256` from the [releases page](https://github.com/Djomobil/poolgate/releases) into a
folder, run `gh attestation verify <archive> --repo Djomobil/poolgate` with the GitHub CLI,
then run the install script with `POOLGATE_INSTALL_BASE_URL` set to that folder.

## What poolgate cannot protect against

- **Someone who can see the traffic** of a plain HTTP listener: they read the device key, the
  admin token, the prompts and the answers.
- **Someone who holds a device key**: they use your accounts, within the key's limits, until you
  disable or rotate it. With the admin token, they control everything, including where requests
  are sent.
- **Someone who controls the server**, its root account or its data folder: they read the master
  key, every sign-in, and every request in memory.
- **The vendors and providers**: they see the requests that reach them, and decide what to do
  with the accounts. poolgate is not affiliated with Anthropic or OpenAI, and nothing it does
  guarantees that a vendor accepts this use.
- **A proxy, tunnel or CDN that terminates TLS in front of poolgate**: it reads everything that
  passes, device keys included.
- **A flood of traffic**, as explained in [Denial of service](#denial-of-service).
- **Malware on a laptop**: it can read the device key from the laptop's files, as it could read the
  clients' own sign-ins.

## If a secret leaks

| What leaked | What to do |
|---|---|
| A device key | On the **Keys** screen, **Rotate secret** (the laptop then needs the new device URL: run `poolgate setup --url "..."` there) or disable the key. The old secret stops working at once |
| The admin token | Run `poolgate admin-token` on the server ([operations.md](operations.md#the-admin-token)). The old token stops working at once |
| `master.key` together with the database or a backup | Treat every stored sign-in and API key as known. Sign every account in again, end the old sessions at each vendor where it offers that, and revoke and replace each API key at its provider |
| `client.json` or a client settings file | It holds a device key: rotate that key |
