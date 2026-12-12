# Troubleshooting

This page lists the messages poolgate shows, by their exact text, grouped by where you see
them. Each one comes with its cause and what to do. Search the page for the start of the
message you have (Ctrl+F); parts in angle brackets, such as `<pools>`, stand for what changes
from one case to the next.

- [First steps for any problem](#first-steps-for-any-problem)
- [In Claude Code or the Codex CLI (device listener)](#in-claude-code-or-the-codex-cli-device-listener)
- [When a laptop asks for a key](#when-a-laptop-asks-for-a-key)
- [In the laptop commands](#in-the-laptop-commands)
- [In poolgate login](#in-poolgate-login)
- [In the web UI and the admin API](#in-the-web-ui-and-the-admin-api)
- [When the server starts](#when-the-server-starts)
- [In the server maintenance commands](#in-the-server-maintenance-commands)
- [In the server log](#in-the-server-log)

## First steps for any problem

On the laptop, run:

```sh
poolgate doctor
```

It checks the device URL, asks every address of the server whether it knows the key, and
reads the settings of Claude Code and of the Codex CLI. It changes nothing. Each line starts
with `[ok  ]`, `[FAIL]`, `[warn]` or `[info]`, and the last line is
`Every required check passed.` or `Some required checks failed.`

On the server, open the web UI. The **Accounts** screen shows the state of each account
(Available, Near threshold, Quota exhausted, Sign-in required, Disabled, Key refused), and the
**Requests** screen shows every request with the account that served it and the error, if
any. The server log holds one `request` line for each request.

## In Claude Code or the Codex CLI (device listener)

These answers come from the server's device listener. Claude Code shows them as an API error,
the Codex CLI as a failed request. Every message poolgate writes itself starts with
`poolgate: `; an answer without that prefix comes from the provider, relayed unchanged.

### poolgate: unknown or disabled device key

HTTP 400. The key in the device URL is not one the server knows, or it was disabled or deleted
in the web UI, or its secret was rotated.

Fix: on the **Keys** screen, check that the key exists and is enabled. If its secret was
rotated, or the key was deleted, set the laptop up again with the new device URL (the web UI
shows the whole `poolgate setup --url "..."` command) or with `poolgate setup --server`. A wrong
or unknown key also counts toward the lockout of the laptop's address (below); the right secret
of a disabled key does not.

### poolgate: this device key is not accepted from this address

HTTP 403. The key has **Allowed sources** in the web UI, and the laptop's address is not in
them. This also counts toward the lockout.

Fix: add the laptop's address or range to the key's allowed sources, or empty the list. If the
server sits behind a reverse proxy, the address the server sees may be the proxy's: see
[security.md](security.md#reverse-proxies-and-trusted-proxies).

### poolgate: too many failed authentications from this address; try again later

HTTP 429 with a `Retry-After` header. Ten failed authentications (a wrong, malformed or
unknown key, or a key used from outside its allowed sources) arrived from this address within
60 seconds, and the address is refused for 60 seconds. Every request from it is refused until
then, even with a valid key.

Fix: wait, then fix the key on the laptop. When many computers reach the server through one
reverse proxy, they all share the proxy's address: declare the proxy with `--trusted-proxy`.
The thresholds are `--auth-failures` and `--auth-lockout-secs`
([configuration.md](configuration.md#poolgate-serve)).

### poolgate: no such route

HTTP 404. The path after `/d/<key>/` is not one poolgate serves. poolgate serves only what
Claude Code and the Codex CLI use: `/v1/messages`, `/v1/messages/count_tokens`,
`/backend-api/codex/responses`, `/backend-api/codex/responses/compact`,
`/backend-api/codex/models` and `/api/hello`. Between the key and that path, the only other thing
poolgate accepts is one pool, `/pool/<name>/`, whose name has 1 to 32 characters of `a` to `z`,
`0` to `9`, `-` and `_`.

Fix: check the device URL. It ends with the key, with nothing after it, for example
`http://192.168.1.10:8080/d/0123456789.<secret>`. The Codex CLI's base URL is that URL followed
by `/backend-api/codex`. For a launch with a pool, use `poolgate --pool <name>`, which builds the
address. A server older than poolgate 0.3.0 answers this to every path with a pool.

### poolgate: this device key's route does not include the pool "<name>"

HTTP 403. The request names a pool (`/d/<key>/pool/<name>/...`, as `poolgate --pool` writes it),
and that pool is not in the key's route, or the name is misspelled. Nothing was sent to any
account. This does not count toward the lockout.

Fix: on the **Keys** screen, add the pool to the key's route (the edit button of its **Route**
column), or start the client
with a pool of its route. See
[accounts-and-pools.md](accounts-and-pools.md#one-pool-for-one-launch).

### poolgate: too many requests in flight for this key

HTTP 429. The key already has as many requests running as it may: 64 by default, or the
**Requests at once** limit of the key.

Fix: raise **Requests at once** on the key, or `--key-in-flight` for every key without a limit of
its own. Many agents run at once from one computer can reach the default.

### poolgate: this device key is limited to N requests per minute

HTTP 429 with a `Retry-After` header. The key has a **Requests per minute** limit, and it was
reached within the last 60 seconds.

Fix: wait for the time in `Retry-After`, or raise or remove the limit on the key.

### poolgate: this device key has used its N tokens for today; the count starts again at 00:00 UTC

HTTP 429 with a `Retry-After` header. The key has a **Tokens per day** limit. Input, output and
cache tokens of the current UTC day reached it.

Fix: wait for 00:00 UTC, or raise or remove the limit on the key.

### poolgate: too many large requests at once

HTTP 503. The request bodies being received at once already fill 256 MiB of memory, and no
room freed up within 10 seconds.

Fix: send the request again. If it comes back often, fewer very long conversations at the same
time help.

### poolgate: the request body did not arrive in time

HTTP 408. The body paused for more than 60 seconds, or took more than 10 minutes in all. A slow
or broken network on the way is the usual cause.

### poolgate: request body is larger than 64 MiB

HTTP 413. The request is larger than poolgate accepts. Start a new conversation, or compact the
current one.

### poolgate: request body could not be read

HTTP 400. The connection broke while the body was being sent. Try again.

### poolgate: no signed-in Claude account in pools [<pools>]

HTTP 503, with `x-should-retry: false`. No account of the key's route can serve this kind of
request: every Claude account of those pools is signed out or disabled, or there is none.
`ChatGPT` takes the place of `Claude` for a Codex CLI request.

Fix: on the **Accounts** screen, sign the accounts in again (**Sign in again**) or add one. If the
message goes on with `; Claude accounts are signed in in pools [<others>]: add one of them to
this device key's route`, accounts exist but in pools the key does not use: add one of those
pools to the key's **Route**, or give the account one of the route's pools.

For a launch with a pool (`poolgate --pool <name>`), the message names that pool alone and never
goes on with other pools: sign in an account of that pool, or give the pool to a signed-in
account. The launch check does not catch this case, since it looks at the route only.

### poolgate: every account of pools [<pools>] is out of quota; the first one is back at <time>

HTTP 429 with `Retry-After`. Every account of the route hit a usage limit of its subscription,
and the time is when the first one is usable again (UTC). For Claude Code the answer also
carries the `anthropic-ratelimit-unified-*` headers it reads to show when the limit ends. The
shorter form, without a time, means no account said when it is back.

Fix: wait, add an account to the route, or let the key use a paid account
([accounts-and-pools.md](accounts-and-pools.md#paid-accounts)). For a launch with a pool
(`poolgate --pool <name>`), `<pools>` is that pool alone, and no account outside it is tried:
wait, add an account to that pool, or start the client without `--pool`.

### poolgate: daily spend limit reached (account)

HTTP 429 with `Retry-After`. The request could go only to paid accounts, and those reached
their own **Daily cap** for the current UTC day. With `(key)`, the key reached its **Key daily
cap**. Both start again at 00:00 UTC.

Fix: wait, or raise the cap. A cap is checked before each request, so the last requests of a
day can go a little over it.

### poolgate: the upstream refused every account tried in pools [<pools>]

HTTP 502. Each account tried was refused by its provider: its sign-in was refused, its account
is on hold or needs a verification, or a paid account's key was refused or is out of credit.

Fix: the **Accounts** screen shows each account's state and what its provider answered. An
account marked **Sign-in required** needs **Sign in again**; one marked **Key refused** needs a
new API key. An account refused for a reason its owner must settle (a verification, a hold)
stays out of rotation until it is signed in again; read the provider's own message on the
account.

### poolgate: no account could be reached (<reason>)

HTTP 502. poolgate could not get an answer from the provider for any account: the server has no
internet access, a DNS or TLS problem, or the provider is down. The reason says which.

Fix: check the server's internet access, and the provider's status page.

### The '<model>' model is not supported when using Codex with a ChatGPT account.

HTTP 400, from the provider, relayed by poolgate. The plan of every ChatGPT account tried does
not include this model. poolgate does not ask an account for a model its plan refused for the
next 24 hours, and tries the route's other ChatGPT accounts first.

Fix: choose another model in the Codex CLI, or add an account whose plan includes it.

### stream ended before message_stop

Not an answer: this text appears in the error column of the **Requests** screen. The provider's
stream stopped before its end. `stream ended before response.completed` is the same for the
Codex CLI. `upstream stream broke` means the connection to the provider broke during the
answer, and `client disconnected` means the laptop closed the connection first (Ctrl+C, or a
network change). The answer was cut short; send the request again.

## When a laptop asks for a key

`poolgate setup --server <address>` sends a key request. Its messages start with
`poolgate setup: ` and end with `Nothing was written.`

### key requests are closed on this server right now: ask its owner to click "Add a computer" ...

Full text: `key requests are closed on this server right now: ask its owner to click "Add a
computer" on the Keys page of the poolgate web UI, which opens them for a few minutes, then run
this command again.`

The server takes key requests only while its owner holds them open (the default, **When I open
them**). Fix: in the web UI, **Keys**, click **Add a computer**, then run the command again within
the time chosen. The server answered `poolgate: key requests are closed on this server: its
owner opens them for a few minutes in the web UI (Keys, then Add a computer)` with HTTP 403.

### this server has key requests turned off: create a key in the poolgate web UI ...

The setting **Key requests from computers** is **Off** (HTTP 403 `poolgate: key requests are turned
off on this server`). Fix: create the key in the web UI (**Keys**, **Create key**) and run the
`poolgate setup --url "..."` command it shows, or change the setting.

### too many key requests are waiting on this server: approve or refuse them ...

The server holds 8 key requests at most, and 3 from one address (HTTP 429
`poolgate: too many key requests are waiting` or `... waiting from this address`). Fix: approve or
refuse the waiting requests in the web UI, or wait: a request expires after 10 minutes.

### the key request was refused in the poolgate web UI.

Someone clicked **Deny** on this request. Run the command again to send a new one.

### the key request expired before it was approved (a server restart also forgets it) ...

Nobody approved the request within 10 minutes, or the server restarted meanwhile (key
requests live in memory only). Run `poolgate setup` again.

### this server does not know key requests (its poolgate is older than this one) ...

The server runs an older version. Create a key in its web UI and use `--url`, or upgrade the
server ([operations.md](operations.md#upgrading)).

### the server's answer cannot be read; is this the address of a poolgate server's device listener?

The address answered with something that is not poolgate's device listener: often the web
UI's port (8081) given in place of the device port (8080), or another service on that port.

### The code does not match

The web UI shows a code next to each key request, and the laptop prints
`The code shown there must be:  <code>`. If the two differ, another computer sent the request
you are looking at: click **Deny**.

## In the laptop commands

### poolgate: no device URL: run `poolgate setup` first, or set POOLGATE_URL

`poolgate claude`, `poolgate codex` or `poolgate run` found no client file. Run `poolgate setup`
([clients.md](clients.md)).

### POOLGATE_URL is not a valid device URL: <why>

The variable `POOLGATE_URL` is set, and its value is not of the form `http://<server>:8080/d/<key>`.
Fix it or remove it: when set, it wins over the client file.

### poolgate: no poolgate server answered:

Followed by one line per address and its answer, then a hint. No address of the client file
answered; each one was given at most 2 seconds. The usual answers:

- `the server cannot be reached: no answer within 2 s`, or with a connection error: the server
  is down, or the laptop is not on the network that reaches it (home network, VPN).
- `this is the address of the poolgate web UI (the admin listener); devices use the server's
  device listener, port 8080 by default`: the address points at port 8081.
- `the server answered HTTP <n>`: something else answers on that address, such as a reverse
  proxy without a route to poolgate (502).
- `something answers HTTP 200 there, but not as poolgate does: another web server, or a
  network's sign-in page`: the address reaches another web server, or a hotel or café network
  shows its sign-in page for every address. Sign in to that network, or use another address.

Fix: start the server or join its network. `poolgate setup --add-address` adds another address
of the same server, for example its VPN address `http://100.64.0.5:8080`. With
`poolgate setup --if-down direct`, the launchers start the client on the laptop's own sign-in
when no server answers ([clients.md](clients.md#when-no-server-answers)).

For a launch with a pool, the hint ends with `a launch with a pool never falls back to this
computer's own sign-in.`, whatever `--if-down` says. Start the server or join its network, or
start the client without `--pool`.

### poolgate: no poolgate server answered (<addresses>); Claude Code starts on this computer's own sign-in

With `--if-down direct`: no address answered, and Claude Code (or the Codex CLI, or the command
of `poolgate run`) starts without poolgate, on the laptop's own sign-in. That sign-in must exist
on the laptop for the client to work.

### poolgate: <address>: the server does not know this key or it is disabled

An address answered, and the server there does not know the key. The launchers stop at once
and never fall back to another address or to the direct route, since the key is wrong for this
server. Fix: as for `unknown or disabled device key` above.

### poolgate: <address>: the server refuses this key from here (HTTP 403): ...

The server refused the key from this laptop's address (allowed sources, or a lockout). The
launchers try the other addresses first, but never start the client on its own sign-in after
such an answer. Fix: as for `this device key is not accepted from this address` above.

### poolgate: using the poolgate server at <address>

Not an error: the first address did not answer and another one did. The launchers try the
address that answered last first, next time.

### poolgate: --pool goes with claude, codex and run

`--pool` was given before another command, such as `poolgate --pool redteam doctor`. Only the
launchers take it. Remove it from that command.

### poolgate: --pool must name a pool of 1 to 32 characters: a to z, 0 to 9, - and _

The name given with `--pool` breaks the rule of pool names. The message names `POOLGATE_POOL`
in place of `--pool` when the name came from that variable. Nothing was contacted. Fix the name, or
unset `POOLGATE_POOL` (an empty value counts as unset). Pool names are lowercase: `redteam`, not
`RedTeam`.

### poolgate: <address>: this device key's route does not include the pool "<name>"; add the pool to this key's route ...

Full text ends with `add the pool to this key's route on the Keys screen of the poolgate web UI,
with the edit button of the Route column`. The server answered that the key's route does not hold the pool, or the name is
misspelled. The client was not started. Fix: on the **Keys** screen, add the pool to the key's
route with the edit button of its **Route** column, or check the name on the **Pools** screen.

### poolgate: <address>: this poolgate server does not serve a pool chosen at launch: it must be upgraded

The server answered `poolgate: no such route` to the pool check: it runs a version older than
poolgate 0.3.0. Upgrade the server ([operations.md](operations.md#upgrading)), or start the
client without `--pool`.

### poolgate: <address>: asked about the pool "<name>", the server answered without naming it: ...

Full text ends with `nothing says this launch would be served by that pool alone`. The answer to
the pool check was a poolgate hello that does not name the pool: what answered did not read the
pool in the address. The client was not started, because its requests could then be served by
the key's whole route. A reverse proxy that rewrites the path between this computer and the
server is the usual cause: it must pass `/d/<key>/pool/<name>/...` on unchanged.

### poolgate: <address>: asked about the pool "<name>", <answer>

The address picked for the launch gave another answer to the pool check. `<answer>` has the same
wording as in `no poolgate server answered` above: for example `the server answered HTTP 502`, or
`the server refuses this key from here (HTTP 403): ...`. The client was not started. Fix the
cause the answer names, then start again.

### poolgate: this launch uses the pool "<name>" only

Not an error: the launch was given `--pool` or `POOLGATE_POOL`, and every request of the client
goes to the accounts of that pool alone
([accounts-and-pools.md](accounts-and-pools.md#one-pool-for-one-launch)).

### poolgate: `claude` (Claude Code) was not found on PATH

Claude Code is not installed, or not on `PATH`. Install it, then open a new terminal. The same
message names `codex` (Codex CLI) for `poolgate codex`.

### poolgate run: <command> was not found

The command after `--` is not on `PATH`.

### poolgate: <settings.json> sets env.ANTHROPIC_BASE_URL ... and the arguments already hold --settings

Claude Code applies the `env.ANTHROPIC_BASE_URL` of its `settings.json` over the environment.
`poolgate claude` normally overrides it with a `--settings` file of its own, but the arguments
already hold `--settings`. The message says which case it is:

- `... to this computer's first poolgate address, as setup wrote it, and this launch uses <the
  server or the computer's own sign-in> instead`: the first address did not answer. Remove
  `--settings` from the arguments, or set `env.ANTHROPIC_BASE_URL` in the settings file they name.
  With `this launch uses the pool "<name>" of the poolgate server at <address> instead`, the
  launch has a pool (`--pool` or `POOLGATE_POOL`), and its address is not the one setup wrote:
  the same fixes apply, or start the client without a pool.
- `... to another address`: remove `--settings` from the arguments, or `env.ANTHROPIC_BASE_URL`
  from that `settings.json`.
- `... cannot be read with certainty`: the file does not read as JSON. Remove `--settings` from
  the arguments, or fix the file.

### poolgate setup: nothing was written: add --yes to apply without a terminal

`setup` runs in a script or without a terminal, where it cannot ask for confirmation. Add
`--yes`, after a run with `--dry-run` if you want to see the changes first.

### poolgate setup: no device URL: pass --url "http://<server>:8080/d/<key>" ...

`setup` runs without a terminal and was given nothing to work from. Pass `--url` with the
device URL from the web UI, or `--server http://<server>:8080` for a key request, and `--yes`.

### poolgate setup: ... is an http:// address of a host that is not on this machine or a private network ...

Full text: `<what> is an http:// address of a host that is not on this machine or a private
network: the device key, which travels in the URL, would cross the network in clear. Use the https:// address of a TLS
reverse proxy in front of poolgate, or add --insecure-http if the network on the way is yours.
Nothing was written.`

The address is plain `http://` on a public host. The device key would travel unencrypted. Use
the `https://` address of a reverse proxy ([deploy/README.md](../deploy/README.md)). Add
`--insecure-http` only if you control the whole network on the way. The private ranges are
listed in [configuration.md](configuration.md#poolgate-login).

### poolgate setup: <address>: the server cannot be reached: <why>. Nothing was written.

`setup` checks that the server knows the key before writing anything, waiting 5 seconds. Start
the server or join its network, or pass `--offline` to skip the check.

### poolgate setup: the server at <address> does not know this computer's key, or it is disabled there ...

The key in the client file, or given with `--url`, is not known to this server. Ask for a new
one with `poolgate setup --server <address>`. On a terminal, `setup` offers to send the request
itself.

### poolgate setup: --remove-address names <address>, the address this setup uses first.

The same command makes this address the first one (`--address` or `--url`) and removes it.
Choose one.

### poolgate setup: --remove-address names <address>, the only address left ...

Full text ends with `poolgate setup --undo` removes poolgate's set-up instead. A client file
keeps at least one address. Use `poolgate setup --undo` to remove poolgate from this laptop.

### poolgate setup: <address> is not one of this computer's addresses ...

`poolgate setup --list-addresses` lists them.

### Claude Code: not installed, skipped

Not an error: Claude Code is not on `PATH`, so its settings were left alone. The same goes for
`Codex CLI: not installed, skipped`. Install the client, then run `poolgate setup` again.

### <file>: changed since setup; remove only what setup added

From `poolgate setup --undo`: the file was edited after `setup`. `--undo` removes only what
`setup` added and leaves your edits. The copy taken before the first change stays next to it
as `<file>.poolgate-bak`.

### Nothing to undo: there is no client file at <path>.

`setup` never ran on this computer with this client folder, or `--undo` already ran.

### Warnings of poolgate doctor

| Line | Meaning and fix |
|---|---|
| `env.ANTHROPIC_API_KEY is set in <settings.json>; Claude Code may use it instead of poolgate` | Same with `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_USE_BEDROCK` or `CLAUDE_CODE_USE_VERTEX`. Remove it from Claude Code's settings if Claude Code should go through poolgate |
| `<settings.json> does not set env.ANTHROPIC_BASE_URL` | `setup` did not configure Claude Code, or the line was removed. `poolgate claude` still works; plain `claude` does not use poolgate. Run `poolgate setup` |
| `<config.toml> has no poolgate provider block` | Same for the Codex CLI. `poolgate codex` still works |
| `<config.toml> holds a poolgate provider block for <address>, not this device URL` | The block names an older device URL. Run `poolgate setup` again |
| `<config.toml> does not select the poolgate provider at the top level` | Plain `codex` does not use poolgate. Run `poolgate setup` again |
| ``<config.toml> selects the profile `<name>`, whose model_provider `<provider>` Codex uses over the top-level one`` | The Codex CLI's active profile picks another provider. Change the profile, or use `poolgate codex` |
| `a proxy variable is set and NO_PROXY does not cover <host>` | `poolgate claude` and `poolgate codex` add it for the client they start. A client started otherwise sends its requests to the proxy |
| `POOLGATE_URL is set: the launchers use its address alone, without a check or a fallback` | Information. Unset `POOLGATE_URL` to use the client file |

## In poolgate login

Errors are printed as `Error: <message>`.

| Message | Cause and fix |
|---|---|
| `no admin token: pass --token-file or set POOLGATE_ADMIN_TOKEN` | Give the admin token in a file, or in the variable |
| `the server refused the admin token` | The token is wrong, or `poolgate admin-token` replaced it. Issue a new one ([operations.md](operations.md#the-admin-token)) |
| `--server must be an http:// or https:// address, e.g. http://192.168.1.10:8081` | Give the admin listener's base URL |
| `... is an http:// address of a host that is not on this machine or a private network: the admin token would cross the network in clear ...` | As for `setup` above: use `https://`, or `--insecure-http` on a network you control |
| ``port 1455 is in use (a running `codex login` holds it)`` | A ChatGPT sign-in needs port 1455 of this computer. Close `codex login`, or whatever holds the port |
| `no sign-in came back within 10 minutes` | The browser did not complete the sign-in. Run the command again |
| `the sign-in was refused: <reason>` | The provider or the server refused the sign-in; the reason says why |
| `the browser was signed in to account "<name>", not the one to sign in again ...` | With `--account`, sign in to the browser with the same account as before |
| `the server named no callback port: is it an older poolgate?` | The server runs an older version. Upgrade it, or sign in from the web UI |

## In the web UI and the admin API

The admin API answers errors as JSON, `{"error":{"code":"<code>","message":"<message>"}}`. The
web UI shows the message.

| Code and message | Cause and fix |
|---|---|
| 401 `unauthorized` | The admin token is missing or wrong. A wrong token counts toward the lockout of your address. Issue a new token with `poolgate admin-token` if it was lost |
| 429 `rate_limited`: `too many failed authentications from this address; try again later` | Ten wrong admin tokens from your address within 60 seconds. Wait for the time in `Retry-After` |
| 404 `device requests go to the device listener` | A device URL was given the admin port (8081). Laptops use the device port (8080) |
| 404 `no such API route` | The path is not an admin API route ([configuration.md](configuration.md#admin-listener-port-8081-by-default)) |
| 400 `invalid_request`: `<field>: <reason>` | A value is outside what the setting allows. For example `switch_threshold: must be between 0.5 and 1.0`, or `allowed_sources: entry 2 repeats an earlier range` |
| 400 `api_key: the provider refused this key` | When adding an OpenRouter account, OpenRouter answered 401 to the key. Check the key. A key of another provider is not tried before it is saved |
| 409 `key requests are turned off in the settings: choose "window" or "always" there first` | **Add a computer** needs **Key requests from computers** set to **When I open them** or **Always** |
| 500 `<what>; see the server log` | An internal error. The server log holds the detail |

## When the server starts

`poolgate serve` stops at once and prints `Error: <message>`.

| Message | Cause and fix |
|---|---|
| `POOLGATE_KEY_IN_FLIGHT must be a whole number from 1 to 1024` | A value is not a whole number in its range. The message names the option or variable concerned |
| `POOLGATE_LISTEN is not an address such as 127.0.0.1:8080` | Give `IP:port`, for example `0.0.0.0:8080`. Same for `POOLGATE_ADMIN_LISTEN` |
| `the public URL (--public-url, POOLGATE_PUBLIC_URL) <reason>` | The URL must start with `http://` or `https://`, name a host, and carry no user name, password, query or fragment. Same for the admin URL |
| `--trusted-proxy (occurrence N) is not an IPv4 or IPv6 address followed by an optional /prefix, such as 10.0.0.0/8` | Fix the range. `POOLGATE_TRUSTED_PROXIES (entry N)` for the variable |
| `binding the device listener on <addr>` | The port is taken, or the address is not one of this machine's. Same for the admin listener. Each listener needs a port of its own |
| `<dir> holds a database but no master.key: the stored credentials cannot be opened without the key that sealed them ...` | The master key was lost or left behind. Put that `master.key` back, or give `--master-key-file`. Without it the stored sign-ins and API keys cannot be read; start over with an empty data folder |
| `the master key <path> does not match the database in <dir> ...` | The key file belongs to another database. Use the key this database was created with; a backup keeps it next to its `poolgate.db` |
| `<dir> holds a database but its master key file <path> (--master-key-file) does not exist ...` | The key file is missing at that path. Put it back |
| `<in dir> and <path> (--master-key-file) both exist and hold different master keys ...` | Keep the right one at the `--master-key-file` path, move the other away |
| `<path> (--master-key-file) does not exist, but <data dir>/master.key does ...` | Move `master.key` to the given path, or run without `--master-key-file` |
| `database schema version N is not one this build knows (latest M)` | The database was written by a newer poolgate. Run that version, or restore a backup taken with this one |
| `this data directory belongs to the upstream <name>, not <name>: use another --data-dir ...` | A data folder of a development build with the fake upstream; real accounts never share it |

## In the server maintenance commands

| Message | Cause and fix |
|---|---|
| ``no poolgate database in <dir>: start `poolgate serve` with this --data-dir first`` | From `admin-token`: wrong `--data-dir`. In a container, run the command inside it ([operations.md](operations.md#the-admin-token)) |
| `no poolgate database in <dir>: give the server's data folder with --data-dir` | From `backup`: wrong `--data-dir` |
| `<dir> holds a database but no master.key: a backup without the key that sealed the sign-ins could not be used` | `backup` refuses to copy a database without its key. Give `--master-key-file` if the server reads it from elsewhere |
| `<folder> already exists: a backup never writes into an existing folder` | Two backups in the same second. Run it again |
| `poolgate healthcheck: <url> answered <status>` | Something answers that is not the admin listener, or the server is failing |
| `poolgate healthcheck: <url> gave no answer within 3 s` | The server is stuck or overloaded |
| `poolgate healthcheck: could not connect to <url>` | The server is not running, or listens elsewhere. Give `--url` |
| `poolgate healthcheck: --url must be the admin base URL, such as http://127.0.0.1:8081` | Give an `http://` or `https://` address with a host, such as `http://192.168.1.10:8081`; `/api/health` is added to its path |

## In the server log

The server writes its log to standard error (`docker compose logs poolgate` in a container).
The table lists its warnings and a few information lines; none of them stops the server.

| Line | Meaning |
|---|---|
| `authentication failed` | A wrong device key or admin token, with the `listener` and `source` address. Many of them from one address you do not know: someone is guessing |
| `authentication failed; the source is locked out` | The address reached the lockout threshold |
| `request refused: the source is locked out after repeated failed authentications` | A request from a locked-out address |
| `a device key was presented from outside its allowed sources` | A valid key from an address outside its allowed sources. If the address is not yours, the key leaked: rotate it |
| `authentication failures came from more sources than the log takes; lines about them were held back` | Many addresses failed at once; some lines were skipped |
| `connection closed at once: too many open connections` | `--max-connections` or `--connections-per-source` was reached |
| `a request carries X-Forwarded-For from a peer that is not a trusted proxy: ...` | A reverse proxy is in front of poolgate and is not trusted. If the address named is your proxy's, give it to `--trusted-proxy` ([security.md](security.md#reverse-proxies-and-trusted-proxies)) |
| `account out of quota, rotating` | Normal: an account hit a limit and the next one takes over |
| `API-key account out of credit, failing over` | A paid account answered 402. Add credit with its provider |
| `API-key account over a budget, failing over` | A paid account's provider refused it for a budget or limit set there. It is out of rotation until 00:00 UTC |
| `upstream refused a fresh token, failing over` | A refreshed sign-in was refused too. If it repeats, sign the account in again |
| `quota probe refused by the upstream`, `quota probe failed` | A quota check failed; the account still serves requests |
| `a request found no signed-in account of its provider in its key's route, while some are signed in in other pools ...` | See `no signed-in Claude account in pools` above |
| `device request to a path poolgate does not serve` | A valid key asked for a path poolgate does not serve (404), with the method and path, never the key. Usually an older or newer client |
| `a device key keeps asking for paths poolgate does not serve; the next ones within the minute are answered without a log line` | More than 10 such requests from one key within a minute. A client in a loop, or a leaked key: check the key named by `key_id` |
