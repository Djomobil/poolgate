# Frequently asked questions

Short answers, each with a link to the page that says more.

> [!IMPORTANT]
> - poolgate is **not affiliated with, endorsed by or supported by Anthropic or OpenAI**.
> - A subscription is meant for its vendor's own client. The endpoints poolgate forwards to are
>   **not public APIs meant for a third-party gateway**, and nothing guarantees that this use
>   stays accepted. The owner of each account bears that risk.
> - poolgate is built for **one owner's own accounts and own computers**. Sharing a subscription
>   between several people is outside the subscription terms.

- [About the project](#about-the-project)
- [Accounts and quotas](#accounts-and-quotas)
- [Computers and clients](#computers-and-clients)
- [Privacy and security](#privacy-and-security)
- [Running the server](#running-the-server)

## About the project

### What is poolgate?

A self-hosted gateway for Claude Code and the Codex CLI. You run it on a machine of your own, sign
your Claude and ChatGPT subscriptions in to it once, and give each of your computers a key. The
computers send their requests to poolgate, which spreads their sessions over your accounts and
moves on to another account when one runs out of quota. See [README.md](../README.md).

### Is poolgate an official Anthropic or OpenAI product?

No. It is not affiliated with, endorsed by or supported by Anthropic or OpenAI. Their product names
appear in the documentation only to say what poolgate works with.

### Is it allowed to use my subscription through poolgate?

Nobody can promise that it is. A subscription is meant for its vendor's own client. poolgate signs
an account in the way that client does and forwards the client's requests to endpoints that are not
public APIs meant for a third-party gateway. A vendor can change those endpoints or refuse this use
at any time, and what it decides about the account falls on the account's owner. Read the terms of
your own subscriptions and decide for yourself.

### Can I share my subscription with friends, family or a team through poolgate?

No. poolgate is built for one person's own accounts and that person's own computers. Sharing a
subscription between several people is outside the subscription terms. A device key's **Owner**
field is only a label that groups usage on the **Usage** screen.

### How do I use several Claude subscriptions with Claude Code on several computers?

Run poolgate on one machine, add each subscription once on the **Accounts** screen, and connect each
computer with `poolgate setup`. Claude Code on each computer then goes through poolgate, which picks
an account for each session. See [getting-started.md](getting-started.md).

### Does it work with the Codex CLI and ChatGPT subscriptions?

Yes. Add a ChatGPT subscription the same way; `poolgate setup` adds a `poolgate` model provider to the
Codex CLI's `config.toml`. Codex CLI requests go to ChatGPT subscriptions only.

### Can I use it with other tools, or as an OpenAI-compatible API?

No. poolgate serves the requests Claude Code and the Codex CLI send, and translates nothing: it is not
a general API for other tools or other formats. An API gateway such as LiteLLM does that job, for
accounts paid per token.

### How is it different from LiteLLM or another API gateway?

An API gateway puts one API in front of many model providers that you pay per token, translates
between their formats, and manages budgets for teams. poolgate forwards Claude Code and Codex CLI
requests in their own format, to subscriptions of the matching kind, for one person's
computers. Its API-key accounts are only a paid fallback for Claude Code.

### Is it free? What is the licence?

Yes. poolgate is distributed under the MIT licence or the Apache License, Version 2.0, at your
choice. The subscriptions and API keys you add are paid to their vendors as usual.

## Accounts and quotas

### What happens when an account runs out of quota?

New requests go to another account of the key's route. A conversation moves only when its own account
can no longer serve it. When every account of the route is out, the client gets a 429 from poolgate
that names the time the first account is back, when that time is known. See
[accounts-and-pools.md](accounts-and-pools.md#sessions-and-the-switch-threshold). A launch with
`--pool` stays on that pool: its requests get the 429 when that pool's accounts are out (see
[accounts-and-pools.md](accounts-and-pools.md#one-pool-for-one-launch)).

### When does poolgate switch to another account?

When an account reaches the **Switch threshold**, 95 % of one of its quota windows by default, new
sessions go to another account that still has room. Sessions already on it stay until it is out of
quota.

### Does switching accounts lose the prompt cache?

Yes, for the conversation that moves: the vendor's prompt cache belongs to the account it was built
on. That is why poolgate keeps each conversation on its account as long as it can, and moves new
sessions rather than running ones.

### How do I spread sessions over my accounts?

The **Session distribution** setting has four modes: Packed (one account at a time), Even (the
default, fewest active sessions first), Round robin, and Adaptive (where weekly quota would otherwise
go unused). See [accounts-and-pools.md](accounts-and-pools.md#session-distribution).

### How does poolgate know the quotas?

From the vendor's own answers, which carry how much of each window is used and when it resets. You
can also turn on read-only **Quota checks** in **Settings**, or click **Refresh quotas**. See
[accounts-and-pools.md](accounts-and-pools.md#quota-readings).

### Does poolgate keep my sessions or caches warm with requests of its own?

No. It sends no request of its own to keep a cache or a session warm. Its own calls are sign-ins,
token refreshes, the optional quota and spend checks, the cost readings of paid requests and,
only when you run `poolgate update`, the request to GitHub for the latest release and its
download. They identify as `poolgate/<version>`.

### Can I use an API key paid per token?

Yes, as a fallback for Claude Code: OpenRouter, or another provider that speaks Anthropic's Messages
API. Only device keys with **Allow paid accounts** use it, under a daily spend cap per account and an
optional one per key. See [accounts-and-pools.md](accounts-and-pools.md#paid-accounts).

### How do I run one session on a given account?

Put that account alone in a pool of its own, such as `redteam`, add the pool to the route of the
computer's key, and start the client with `poolgate --pool redteam claude` (or `codex`). Every request of
that launch goes to the accounts of that pool and to no other, even when they are out of quota.
The server must run poolgate 0.3.0 or later. See
[accounts-and-pools.md](accounts-and-pools.md#one-pool-for-one-launch).

### Can a ChatGPT subscription serve Claude Code, or a Claude subscription serve Codex?

No. poolgate does not translate between formats.

### Do I have to sign in to Claude Code or Codex on each computer?

No. The accounts are signed in on the server, once. A computer needs only its device key. A
computer's own sign-in is used only if you choose `--if-down direct` and the server is down.

## Computers and clients

### What does `poolgate setup` change on my computer?

It sets `env.ANTHROPIC_BASE_URL` in Claude Code's `settings.json`, adds a `poolgate` model provider to
the Codex CLI's `config.toml`, and saves the device URL in poolgate's own client file. It keeps a copy
of each file it changes. `poolgate setup --undo` puts them back. See
[clients.md](clients.md#what-setup-changes).

### Does poolgate patch Claude Code or the Codex CLI?

No. It changes only their settings files, through options they document. No program is patched, and
no DNS, certificate or interception trick makes a client take the gateway for its vendor's service.

### What happens when the server is down?

Started as `claude` or `codex`, the clients fail to connect until the server is back. Started as
`poolgate claude` or `poolgate codex`, they try every saved address of the server first, then stop
and say which ones they tried; with `poolgate setup --if-down direct`, they start on the computer's
own sign-in instead, except for a launch with a pool (`poolgate --pool`), which stops. See
[clients.md](clients.md#when-no-server-answers).

### Can a laptop use poolgate at home and away from home?

Yes, if the server is reachable from both places: through a mesh VPN, or through a TLS reverse proxy.
Save each address with `poolgate setup --add-address`; `poolgate claude` and `poolgate codex` use the
one that answers. See [clients.md](clients.md#several-addresses-for-one-server).

### How do I remove poolgate from a computer?

Run `poolgate setup --undo`, then delete the `poolgate` program. On the server, disable or delete the
computer's key on the **Keys** screen.

### Which systems does it run on?

The server and the laptop commands run on Linux (x86_64 and arm64), macOS (Apple silicon and Intel)
and Windows (x64). The container image is published for linux/amd64 and linux/arm64, so a Raspberry
Pi with a 64-bit system can run it.

## Privacy and security

### Does poolgate keep my prompts?

No. Requests and answers pass through and are not stored. The ledger keeps one row per request with
the key, the account, the model, the token counts, the status and the duration. The log never holds
a device key, an admin token or a request body. See [security.md](security.md#what-the-logs-and-the-ledger-hold).

### Does my traffic go through a third party?

Not because of poolgate. A request goes from your computer to your own server, and from there to the
vendor of the account that serves it. A third party reads your traffic only if you put one in front
of the server, such as a tunnel or a CDN.

### Does poolgate support HTTPS?

Not by itself: it speaks plain HTTP. Use it on a home network or inside a mesh VPN, or put a TLS
reverse proxy in front of it. [deploy/README.md](../deploy/README.md) has recipes for Caddy, Traefik,
Tailscale and Cloudflare Tunnel.

### Can I put poolgate on the internet?

Never as it is: the device key in each URL and the admin token would travel in clear. A mesh VPN is
the safest way; a TLS reverse proxy that forwards only the device paths is the other. Never publish
the web UI. See [security.md](security.md#publishing-on-the-internet).

### Can poolgate protect itself against a DDoS attack?

No. Its limits stop one misbehaving client or one guesser, not a flood. A small server cannot absorb
a volumetric attack: only keeping it unreachable (a VPN) or a scrubbing service in front of it can,
and such a service reads all the traffic. See [security.md](security.md#denial-of-service).

### What if someone steals a device key?

They can use your accounts through poolgate until you act. On the **Keys** screen, **Rotate secret** or
disable the key; the old secret stops working at once. Limits on each key (allowed addresses,
requests per minute, tokens per day) reduce what a stolen key can do. See
[security.md](security.md#if-a-secret-leaks).

### Where are my account credentials stored?

In the server's database, encrypted with XChaCha20-Poly1305 under the master key, `master.key`. A
copy of the database without that file reveals no credential. See
[security.md](security.md#the-secrets-and-what-they-protect).

## Running the server

### I lost the admin token. What do I do?

Run `poolgate admin-token` on the server (`docker compose exec poolgate /usr/local/bin/poolgate
admin-token` in a container). It prints a new token, and the old one stops working. See
[operations.md](operations.md#the-admin-token).

### I lost `master.key`. Can I recover my accounts?

No. The stored sign-ins cannot be decrypted without it. Restore a backup that holds it, or start again
with an empty data folder and sign the accounts in again. Back up regularly with `poolgate backup`. See
[operations.md](operations.md#the-master-key).

### How do I back up and upgrade?

`poolgate backup --to <folder>` copies the database and the master key while the server runs. Take one
before each upgrade. With the binary, `poolgate update` installs the latest release. See
[operations.md](operations.md#backing-up) and [operations.md](operations.md#upgrading).

### Can I run two poolgate servers on the same accounts?

No. Two servers on copies of the same data would both refresh the same sign-ins, and each would sign
the other out. Run one server; give it several addresses instead.

### What does the server need?

Little: one process, a SQLite database, and an outgoing internet connection to the vendors (and
to GitHub when you run `poolgate update`). The compose files give the container a memory limit
of 512 MB.

### Where are the error messages explained?

In [troubleshooting.md](troubleshooting.md), by their exact text. Errors from poolgate itself start
with `poolgate: `.

### Is there a French version of the documentation?

Yes: [README.fr.md](../README.fr.md) and [docs/fr/guide.md](fr/guide.md).
