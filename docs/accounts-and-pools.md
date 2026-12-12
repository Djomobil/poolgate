# Accounts and pools

This page explains how poolgate decides which account serves each request: the kinds of
accounts, the pools they belong to, the route of each device key, how new sessions are spread,
how quotas are read, and how paid API-key accounts and their caps work.

> [!IMPORTANT]
> - poolgate is not affiliated with, endorsed by or supported by Anthropic or OpenAI.
> - A subscription is meant for its vendor's own client. The endpoints poolgate forwards to are
>   not public APIs meant for a third-party gateway, and nothing guarantees that this use stays
>   accepted. The owner of each account bears that risk.
> - poolgate is built for one owner's own accounts and own computers. Sharing a subscription
>   between several people is outside the subscription terms.

- [The three kinds of accounts](#the-three-kinds-of-accounts)
- [Adding an account](#adding-an-account)
- [Pools and routes](#pools-and-routes)
  - [One pool for one launch](#one-pool-for-one-launch)
- [Sessions and the switch threshold](#sessions-and-the-switch-threshold)
- [Session distribution](#session-distribution)
- [Why an account was chosen](#why-an-account-was-chosen)
- [Quota readings](#quota-readings)
- [Account states](#account-states)
- [When an account fails](#when-an-account-fails)
- [Paid accounts](#paid-accounts)
- [Key requests](#key-requests)

## The three kinds of accounts

| Kind | In the web UI | Serves | How poolgate gets in |
|---|---|---|---|
| Claude subscription (Pro, Max) | **Claude (subscription)** | Claude Code | You sign in to the account in a browser, as Claude Code does; poolgate keeps the sign-in and refreshes it |
| ChatGPT subscription | **ChatGPT / Codex (subscription)** | The Codex CLI | You sign in to the account in a browser, as the Codex CLI does |
| API key, paid per token | **API key (OpenRouter, paid)** | Claude Code, for the keys that allow paid accounts | You paste an API key of OpenRouter, or of another provider that speaks Anthropic's Messages API |

poolgate translates nothing. A Claude Code request goes to a Claude subscription or to an
API-key account; a Codex CLI request goes to a ChatGPT subscription, and never to a paid
account. If a key's route holds no account of the right kind, its requests fail with
`poolgate: no signed-in Claude account in pools [...]` (or `ChatGPT`).

Each account's credentials are stored encrypted under the server's master key and never shown
again. poolgate never reads the sign-in files of Claude Code or of the Codex CLI on any computer:
the account is signed in on the server, once.

## Adding an account

### A subscription, from the web UI

1. Open **Accounts** and click **Add account**, then choose **Claude (subscription)** or
   **ChatGPT / Codex (subscription)**.
2. Choose the pools of the new account (by default `default`).
3. Click to open the vendor's sign-in page in a new tab, and sign in with the account to pool.
4. Come back to the web UI and paste what the last page shows:
   - for Claude, a code shown at the end of the sign-in;
   - for ChatGPT, the full address of the `http://localhost:1455/...` page where the browser
     stops. That page does not load, which is expected: copy its address from the address bar.

When the browser runs on the server itself, poolgate receives the answer directly and there is
nothing to paste. A sign-in started in the web UI stays valid for 15 minutes.

### A subscription, from a computer

`poolgate login` does the same from any computer with poolgate and a browser, with nothing to
paste:

For a Claude account:

```sh
poolgate login --server http://192.168.1.10:8081 --token-file ~/poolgate-admin-token.txt
```

For a ChatGPT account:

```sh
poolgate login --server http://192.168.1.10:8081 --token-file ~/poolgate-admin-token.txt --provider codex
```

See [clients.md](clients.md#poolgate-login-sign-an-account-in-from-a-computer).

### Signing in again

When a sign-in expires or is revoked, the account shows **Sign-in required**. Click **Sign in
again** on it, and sign in to the browser with the same account: its new credentials replace
the old ones and it serves again. If the browser is signed in to another account, nothing replaces
the account you chose: switch accounts in the browser and start again.

### An API key

See [Paid accounts](#paid-accounts).

### Name, priority, pools, enabled

Each account has a name (shown in the web UI and the ledger), a **Priority** (a whole number,
`0` by default; lower is preferred), its pools, and a switch to disable it. A disabled account
serves nothing and keeps its sign-in. Deleting an account erases its credentials; its sessions
move to another account, and the ledger keeps its past requests.

## Pools and routes

A **pool** is a named group of accounts. An account belongs to one or more pools. A pool exists
as soon as one account carries its name, and every new account goes to the pool `default` unless
you choose otherwise. Pool names have 1 to 32 characters: lowercase letters `a` to `z`, digits,
`-` and `_`.

A **route** is the ordered list of pools a device key may use; by default `["default"]`. Change it
on the **Keys** screen with the edit button of the key's **Route** column, or with **Route…** next
to the key on the **Pools** screen. The **Pools** screen shows each pool with its accounts
and the keys whose route uses it.

For each request, poolgate goes through the key's route in order (unless the request names a pool:
see [One pool for one launch](#one-pool-for-one-launch)):

1. In the first pool that has an account of the right kind **under the switch threshold**, it
   picks one of those accounts (how is the subject of the next sections).
2. When every account of every pool of the route is past the threshold, it takes one that is
   still usable, least loaded first: **Last resort**.
3. When none is usable, the request fails with a 429 that says when the first account is back.

Some uses of pools and routes:

- **One pool for everything.** Every account in `default`, every key routed to `["default"]`. The
  simplest set-up, and the right one for most people.
- **A reserve.** Put a spare account in a pool `reserve`, and give the keys the route
  `["default", "reserve"]`: the reserve takes requests only when every account of `default` is
  past the threshold.
- **Keep a computer on some accounts.** Put the accounts a computer may use in a pool `work`, and
  route that computer's key to `["work"]` only.
- **Keep one session on one account.** Put a dedicated account alone in a pool `redteam`, add
  `redteam` to the key's route, and start that session with `poolgate --pool redteam claude`.
  See [One pool for one launch](#one-pool-for-one-launch).

**Priority** orders accounts inside one pool: among the accounts of a pool under the threshold,
only those with the lowest priority number take new sessions. Give an account a higher number to
keep it for when the others are past the threshold.

### One pool for one launch

Sometimes one session must run on the accounts of one pool and on no other account: for example a
pool `redteam` that holds one account dedicated to that work. Choose the pool when you start the
client, with `--pool` before the command:

```sh
poolgate --pool redteam claude
poolgate --pool redteam codex
poolgate --pool redteam run -- <command> [arguments]
```

The variable `POOLGATE_POOL` gives the pool when `--pool` is absent. The details of the launch
are in [clients.md](clients.md#one-pool-for-one-launch).

The pool must be in the route of the computer's key. Before the client starts, the launcher asks
the server whether it is (unless `POOLGATE_URL` gives the address): a pool that is not in the
route stops the launch, and so does a misspelled name. Without that check, the server refuses
each request of the launch with a 403 instead. Add the pool to the route on the **Keys** screen,
with the edit button of the key's **Route** column.

The check looks at the route only: a pool of the route with no signed-in account passes it, and
the first request then fails with `poolgate: no signed-in Claude account in pools [redteam]`.

Every request of that launch is then served as if the key's route were that pool alone:

- Only accounts that carry the pool serve it. No other account is ever tried, even when every
  account of the pool is out of quota, signed out or refused by its provider.
- The steps above apply inside the pool: an account under the switch threshold first, then
  **Last resort**, then a 429 that says when the first account of the pool is back.
- The errors name that pool alone, such as
  `poolgate: every account of pools [redteam] is out of quota`.
- Each row of the request ledger names the pool that served it, as for any request.

A session on an account that also carries the chosen pool can stay there, under the usual rules
of [Sessions and the switch threshold](#sessions-and-the-switch-threshold). A session that sat on
an account outside the pool moves to an account of the pool at its first request with `--pool`.
That move counts as an account switch, and the conversation starts a new prompt cache there.

The route still holds the pool, so the key's ordinary sessions can reach its accounts too, as
they reach any pool of the route. To keep an account for such launches:

- put it in its own pool only, not also in a pool the key's ordinary sessions use first;
- put that pool last in the key's route. Ordinary sessions then reach it only when every account
  of the earlier pools is past the switch threshold.

The server must run poolgate 0.3.0 or later. An older server answers the launcher's check with
`poolgate: no such route`, and the launcher says that the server must be upgraded.

## Sessions and the switch threshold

Claude Code and the Codex CLI send a session id with each request. poolgate keeps each session on
the account that served its first request, for as long as that account is usable and the session
is not idle for longer than the **Session affinity duration** (1 hour by default, 1 minute to 7
days). Staying on one account matters: the vendor's prompt cache for a conversation is built on
that account, and a conversation that moves to another account starts a new cache there, which
costs more quota.

The **Switch threshold** (95 % by default, 50 % to 100 %) is the share of a quota window at which
an account stops taking new sessions. A session already on it stays there until the account is
out of quota; then the session moves to another account.

Quota windows, as the vendors report them, are a 5-hour window and a weekly one; some plans also
have a weekly window of their own for one model. Each window is counted apart, and a session can
sit on one account for one window and on another for another (**Joins its other quota**).

## Session distribution

The **Session distribution** setting decides which account of a pool takes a **new** session,
among the accounts under the threshold with the lowest priority number. It does not move
sessions that already have an account, except in Adaptive mode.

| Mode (API value) | What it does | When to choose it |
|---|---|---|
| **Packed** (`off`) | Each new session goes to the pool's current account, until it reaches the threshold; then the next one becomes current | You want to use one account at a time, and keep the others fresh |
| **Even** (`even`, the default) | Each new session goes to the account with the fewest active sessions | Several conversations at once, spread so that no account fills much faster than the others |
| **Round robin** (`round_robin`) | New sessions go to each usable account in turn | A simple, predictable spread |
| **Adaptive** (`adaptive`) | New sessions go where weekly quota would otherwise be lost soonest; sessions may move later | Several accounts whose weekly quotas reset on different days, so that none ends a week with quota unused |

### How Adaptive decides

The web UI's **Settings** screen shows these rules under **How Adaptive decides**.

- **Pressure.** For each account: the weekly quota it has left below the switch threshold, times
  its plan size, divided by the time until its weekly reset (counted between 1 hour and 7 days;
  7 days when unknown). It drops as the 5-hour window fills, down to 0 at the threshold.
- **Placement.** A new session goes among the accounts with at least 80 % of the highest
  pressure: the one with the fewest sessions in the last 5 minutes takes it, then the one with
  the fewest requests in flight.
- **Margin.** An account whose 5-hour window is within 10 points of the threshold is passed over
  while another of the same priority is not.
- **Discovery.** An account whose weekly reset is not known yet, and that had no session in the
  last 2 minutes, takes the next session so that its quota gets read.
- **Moves.** A session can move only after 10 minutes on its account, and only while that
  account is under the threshold. Requests already running stay where they are. Idle for more
  than 5 minutes (its prompt cache is most likely gone), it is placed again when another account
  has more than 1.2 times the pressure. Still in use, it moves when its account's 5-hour window
  comes within 10 points of the threshold and the other's does not, or when another account
  resets its weekly quota at least 6 hours sooner with at least twice the pressure.

## Why an account was chosen

The **Requests** screen gives a reason for each request:

| Reason | Meaning |
|---|---|
| Follows its session | The conversation stays on the account it was already on |
| Current account | The pool's current account still has room (Packed), or every account is past the threshold and the current one is still usable |
| Switched at threshold | The previous account reached the threshold or was set aside |
| Even spread | Placed on the account with the fewest active sessions |
| Round robin | Usable accounts are picked in turn |
| Quota pressure | Placed by Adaptive, or placed again after more than 5 minutes idle |
| Quota discovery | This account's weekly reset was not known yet |
| Joins its other quota | The session had no account for this quota window yet and joins the account of its other one |
| Rebalanced | Adaptive moved a session in use |
| Last resort | Every account is past the threshold; this one is the least loaded still usable |
| Paid fallback | No subscription could serve it, so a paid account took it |
| Routed model | The model is one of a paid account's directly routed models |

## Quota readings

poolgate learns each subscription's quota from the vendor's answers: each answer carries the
share used of each window and when it resets. The **Accounts** and **Overview** screens show
them, with the threshold as a line. A window shows `not measured yet` until a request or a check
has read it.

Two more ways to read them:

- **Quota checks** (Settings): every so often (off by default; 1 minute to 24 hours), poolgate
  asks each provider directly, read-only, for each account's quotas or spend. These checks use no
  quota and identify as poolgate (`poolgate/<version>`); a provider may refuse them, and the
  account then shows when the last check was refused. An account is also checked once when it is
  added.
- **Refresh quotas** on the **Accounts** screen runs one check of every account at once.

poolgate sends no request of its own to keep a session or a cache warm. The only calls it makes
for itself are sign-ins, token refreshes, these quota and spend checks, the cost readings of paid
requests and, only when you run `poolgate update`, the request to GitHub for the latest release
and its download.

## Account states

| State | Meaning | What to do |
|---|---|---|
| Available | Serves requests | Nothing |
| Near threshold | A window is close to the switch threshold | Nothing; new sessions go elsewhere soon |
| Quota exhausted (back …) | The vendor refused for quota; the account is set aside until the time shown | Wait |
| Sign-in required | The sign-in expired or was revoked | **Sign in again** |
| Disabled | You disabled it | Enable it |
| Key refused | The provider refused the API key of a paid account | **Replace key** with a valid one |

## When an account fails

For one request, poolgate tries at most 6 subscription accounts and 2 paid accounts, one after
the other, before it gives up. What happens to an account depends on the vendor's answer:

- **Out of quota (429 naming a spent quota window).** The account is set aside until the time
  the vendor gives, and the request goes to the next account. The session moves too. When only
  a model's own weekly window is spent, the account keeps serving the other models.
- **A short rate limit (any other 429).** The answer goes to the client as it is, and the client
  waits and retries; the account stays in rotation.
- **Sign-in refused (401).** poolgate refreshes the sign-in once and tries again. If the refreshed
  token is refused too, the request moves on. When the vendor refuses the refresh itself, the
  account becomes **Sign-in required**.
- **Account refused (403).** When the vendor says why (the account must be verified, is on hold,
  or is disabled), the account is set aside until it is signed in again, and its page in the web
  UI shows the vendor's message. Without a reason, it is set aside for 5 minutes.
- **Model not in the plan (ChatGPT).** A ChatGPT account whose plan does not serve a model is
  not asked for that model for 24 hours; the account's line lists such models.
- **The vendor cannot be reached.** The request moves to the next account; if none answers, the
  client gets `poolgate: no account could be reached (...)`.

## Paid accounts

An API-key account pays per token. poolgate uses one only for Claude Code requests that ask a
model (`/v1/messages`), only for device keys with **Allow paid accounts** on, and only in two
cases:

- **Paid fallback:** no subscription of the key's route can serve the request (all are out of
  quota, signed out or past their limits);
- **Routed model:** the model is one of the account's **Directly routed models**; such a request
  goes to the paid account before any subscription.

Like any account, a paid account serves only keys whose route includes one of its pools.

### Adding one

**Accounts**, **Add account**, **API key (OpenRouter, paid)**:

| Field | Meaning |
|---|---|
| Provider | **OpenRouter**, or **Other (Anthropic Messages API)** for any provider that speaks Anthropic's Messages API |
| Base URL | Fixed to `https://openrouter.ai/api` for OpenRouter. For another provider, its base: `https://` (or `http://` to the server itself), no trailing slash; poolgate appends `/v1/messages` |
| Key header | `Authorization: Bearer` (OpenRouter's default) or `x-api-key` (the default for another provider) |
| API key | Stored encrypted. An OpenRouter key is read once at OpenRouter before the account is saved: when OpenRouter answers 401, the key is not saved (`api_key: the provider refused this key`); any other failure is shown on the account and the key is kept. A key of another provider is not tried |
| Daily cap | Required: most the account may spend per UTC day, in USD, above 0 and at most 10,000 |
| Models served | Patterns of the models it may serve, one per line, `*` matching any run of characters. Empty: all models |
| Directly routed models | Patterns of models that go to this account before any subscription |
| Model mapping | `requested model = provider model`, one per line, for example `claude-sonnet-5 = anthropic/claude-sonnet-5` |
| Fields removed from requests | Top-level fields of the request removed before it is sent. OpenRouter's default is `metadata`, which keeps the computer's account id from reaching a third party |
| Prices | Used only when the provider reports no cost: a pattern, then USD per million tokens for input, output, cache read and cache write |

### What a paid request costs

poolgate records the cost of each paid request in the ledger, from the first source available:

1. the cost the provider reports in the answer (`reported`);
2. for OpenRouter, the generation record read after the request (`generation`);
3. the account's **Prices** applied to the token counts (`priced`);
4. otherwise the cost stays unknown, and the **Usage** screen counts such requests apart.

For OpenRouter, poolgate also reads the key's own spend counter, and counts the larger of that
reading and its own sum toward the cap.

### Caps

- The account's **Daily cap** and the key's **Key daily cap** are checked before each request. Once
  one is reached, the account (or, for the key cap, every paid account for that key) gets no more
  requests until 00:00 UTC.
- They are soft caps: requests already admitted run to completion, so a day can end a little over
  the cap. An unknown cost counts as 0.
- The only hard cap is the one the provider enforces. Also set a credit or spend limit on the API
  key at the provider.

When only capped paid accounts could serve, the client gets
`poolgate: daily spend limit reached (account)` or `(key)`.

### When a provider refuses

- **402 (out of credit):** the account is set aside until 00:00 UTC and the request moves to
  another account; add credit at the provider.
- **403 for a budget or limit** set at the provider: the same. Any other 403 (the provider refusing
  this particular request) goes to the client as it is.
- **401 (key refused):** the account shows **Key refused** until you give it a new key with **Replace
  key**.
- **429:** the answer goes to the client as it is, and the client waits and retries.

For OpenRouter, poolgate also reads the key's own spend counter after paid requests, at most every
30 seconds.

## Key requests

A device key can be created on the **Keys** screen (**Create key**), or requested by a computer with
`poolgate setup --server`. The setting **Key requests from computers** decides when a computer may
ask:

| Setting | Meaning |
|---|---|
| **When I open them** (`window`, the default) | Only during the minutes after **Add a computer** on the **Keys** screen (5, 10, 15, 30 or 60 minutes). **Close now** ends it early, and every restart closes it |
| **Always** | Any machine that reaches the device listener may ask at any time. Only for a server on a network you trust |
| **Off** | No key requests: you create each key by hand |

No key is ever issued without your approval. Each request appears under **Key requests** on the
**Keys** screen with a code; the computer shows the same code. Approve it only when the two match.
At most 8 requests wait at once, 3 from one address, and a request expires after 10 minutes.
