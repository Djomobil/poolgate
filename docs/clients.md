# The laptop commands

The `poolgate` program you install on each computer is the same one that runs the server. On a
laptop, its commands point Claude Code and the Codex CLI at your poolgate server, start them
through it, check the set-up, and undo it. This page covers them all:

- [Install the program](#install-the-program)
- [poolgate setup: connect a computer](#poolgate-setup-connect-a-computer)
- [What setup changes](#what-setup-changes)
- [Running the clients](#running-the-clients)
- [One pool for one launch](#one-pool-for-one-launch)
- [Several addresses for one server](#several-addresses-for-one-server)
- [When no server answers](#when-no-server-answers)
- [poolgate doctor](#poolgate-doctor)
- [poolgate login: sign an account in from a computer](#poolgate-login-sign-an-account-in-from-a-computer)
- [Undoing the set-up](#undoing-the-set-up)

Every option is listed in [configuration.md](configuration.md#laptop-commands). In the
examples, the server is at `192.168.1.10` on the home network, with the device listener on port
8080 and the web UI on port 8081.

## Install the program

On Linux and macOS:

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

The script installs `poolgate` for the current user, in `~/.local/bin` or in
`%LOCALAPPDATA%\Programs\poolgate`, after checking the download against its published SHA-256.
Later, `poolgate update` upgrades the program; running the script again does too. Open a new terminal afterwards so that `PATH` is up to date.

Install Claude Code, the Codex CLI or both as their vendors describe. poolgate does not install
them, does not change their program files, and does not need them to be signed in.

## poolgate setup: connect a computer

A computer needs a **device key**: a secret that identifies it to the server and that is part of
its **device URL**, `http://192.168.1.10:8080/d/<key>`. There are two ways to get one.

### Ask the server for a key

This is the easy way when the computer reaches the server's device listener directly: on the
home network, or through a mesh VPN.

1. In the web UI, open **Keys** and click **Add a computer**. Choose how long the server accepts
   key requests: 5 to 60 minutes.
2. On the computer, run:

   ```sh
   poolgate setup --server http://192.168.1.10:8080
   ```

3. The command prints a code such as `K7QD-3MXA` and waits. In the web UI, under **Key
   requests**, the same request appears with its code. Check that the two codes match, then
   click **Approve**. You can change the key's name, route and limits as you approve it.
4. The computer receives its key, and `setup` goes on with the changes described below.

The key is named after the computer unless you pass `--name work-laptop`. Nothing is written if
the request is denied, or if nobody approves it within 10 minutes.

The server sends the key only to the program that made the request: the request carries the hash
of a secret that never leaves the computer, and the key is handed out only against that secret.

### Paste a device URL from the web UI

This way works everywhere, including through a reverse proxy on the internet, where key requests
are never published.

1. In the web UI, open **Keys** and click **Create key**. Give it a name and, if needed, a route
   and limits.
2. The web UI shows a command, once, ready to copy:

   ```sh
   poolgate setup --url "http://192.168.1.10:8080/d/<key>"
   ```

3. Run it on the computer.

Whoever holds that command holds the key. If you send it to another computer, use a channel you
trust, then delete the message.

### What setup asks

On a terminal, `setup` first checks that the server knows the key (waiting at most 5 seconds),
then shows what it will change in each file and asks `Apply these changes?`. Without a terminal,
add `--yes`. It also asks what the launchers do when no server answers (see
[When no server answers](#when-no-server-answers)); the default is to stop.

Useful options:

- `--dry-run` prints what would change and writes nothing.
- `--client claude` or `--client codex` configures only that client.
- `--wrapper-only` leaves the files of Claude Code and of the Codex CLI alone and saves the device
  URL in poolgate's own file only. You then start the clients with `poolgate claude` and
  `poolgate codex`.
- `--offline` skips the check that the server knows the key, for a server you cannot reach right
  now.

Running `setup` again with a new device URL replaces the old one everywhere. The other
addresses saved for the previous key are not sent the new one:

- a new key (another key id) removes them all, and says so with the
  `poolgate setup --add-address <address>` that adds each one again;
- a renewed key (same key id, new secret) keeps those whose server answers that it knows the
  new key, and removes the others; with `--offline` it removes them all.

When the first address does not answer, `setup` leaves it as it is (`Server: ... (the first
address stays as it is)`) and still applies `--add-address`, `--remove-address` and
`--if-down`.

## What setup changes

`setup` writes three things. Before it changes a file of Claude Code or of the Codex CLI for the
first time, it keeps a copy of it next to it, as `<file>.poolgate-bak`.

**poolgate's client file**, `client.json`, in `%APPDATA%\poolgate` on Windows, or in
`$XDG_CONFIG_HOME/poolgate` (`~/.config/poolgate` by default) elsewhere. It holds the device URL,
the other addresses of the server, what to do when no server answers, and a record of what
`setup` changed, so that `--undo` can put it back. `POOLGATE_CLIENT_DIR` names another folder.

**Claude Code's settings**, `settings.json` in `~/.claude` (or in `CLAUDE_CONFIG_DIR`). `setup`
sets `env.ANTHROPIC_BASE_URL` to the device URL. Claude Code reads it and sends its requests to
poolgate. When a proxy variable such as `HTTPS_PROXY` is set, `setup` also adds the server's host
to `env.NO_PROXY`. It warns when the same file sets `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`,
`CLAUDE_CODE_USE_BEDROCK` or `CLAUDE_CODE_USE_VERTEX`, which would make Claude Code bypass
poolgate.

**The Codex CLI's configuration**, `config.toml` in `~/.codex` (or in `CODEX_HOME`). `setup` adds a
model provider named `poolgate`, between two marker lines, and selects it at the top level:

```toml
model_provider = "poolgate"

# >>> poolgate >>>
[model_providers.poolgate]
name = "poolgate"
base_url = "http://192.168.1.10:8080/d/<key>/backend-api/codex"
wire_api = "responses"
supports_websockets = false
# <<< poolgate <<<
```

Settings of the provider that was selected before and that no longer apply are kept in the file,
commented out with `# set aside by poolgate setup: `.

That is all. `setup` does not read or copy the sign-in files of Claude Code or of the Codex CLI,
does not change their programs, and does not touch DNS, certificates or the system's proxy
settings. The clients go to poolgate because their own settings say so, in the same way they would
go to any other base URL.

## Running the clients

After `setup`, run `claude` and `codex` as usual. They read their settings and use the server's
first address.

The launchers add what the plain commands cannot do:

```sh
poolgate claude
poolgate codex
poolgate run -- <command> [arguments]
```

- They ask every address of the server at once whether it knows the key, and start the client
  with the first one that does. See [Several addresses](#several-addresses-for-one-server).
- They apply what was chosen for when no server answers.
- They work even if `setup` did not change the clients' files (`--wrapper-only`): `poolgate claude`
  sets `ANTHROPIC_BASE_URL` for Claude Code, and `poolgate codex` passes the provider to the Codex
  CLI with `-c` options.
- When a proxy variable is set, they add the server's host to `NO_PROXY` for the client.

Every argument after `claude` or `codex` goes to the client unchanged: `poolgate claude --continue`
runs `claude --continue`. For that reason `poolgate claude --help` prints Claude Code's help;
`poolgate help claude` prints poolgate's. The one option of the launchers, `--pool`, goes before
the command (see [One pool for one launch](#one-pool-for-one-launch)).

`poolgate run` starts any command with two variables set: `ANTHROPIC_BASE_URL` (the device URL)
and `POOLGATE_CODEX_BASE_URL` (the device URL followed by `/backend-api/codex`), for scripts that
call the server themselves. For example, `poolgate run -- claude -p "Summarise README.md"`.

When Claude Code's `settings.json` names another base URL, which Claude Code applies over the
environment, `poolgate claude` passes it a settings file of its own with `--settings`, so that the
address it chose wins.

The variable `POOLGATE_URL`, when set to a device URL, wins over the client file: the launchers use
that address alone, without a check or a fallback.

## One pool for one launch

A launch can be served by one pool of the key's route and by no other account: see
[accounts-and-pools.md](accounts-and-pools.md#one-pool-for-one-launch) for what the server then
does. Give the pool with `--pool`, before the command:

```sh
poolgate --pool redteam claude
poolgate --pool redteam codex
poolgate --pool redteam run -- <command> [arguments]
```

`--pool=redteam` works too. When `--pool` is not given, the variable `POOLGATE_POOL` names the
pool; an empty `POOLGATE_POOL` counts as unset. `--pool` wins over the variable. Without either,
the launchers work as described above.

`--pool` after the command is not this option: `poolgate claude --pool x` passes `--pool x` to
Claude Code, like any other argument. Before any other command, `--pool` is refused with
`poolgate: --pool goes with claude, codex and run`, and the other commands do not use
`POOLGATE_POOL`.

A launch with a pool goes like this:

1. The name is checked on the computer first, before anything is contacted. A pool name has 1 to
   32 characters: `a` to `z`, `0` to `9`, `-` and `_`.
2. The launcher picks the server's address as usual (see
   [Several addresses](#several-addresses-for-one-server)).
3. It asks that address whether the key's route holds the pool,
   `GET <address>/d/<key>/pool/<name>/api/hello`, waiting at most 2 seconds. It stops when the
   pool is not in the route, when the answer does not name the pool, or when the server is older
   than poolgate 0.3.0 and does not serve a pool chosen at launch.
4. It prints `poolgate: this launch uses the pool "<name>" only` and starts the client with the
   pool in its base URL, `<address>/d/<key>/pool/<name>`:
   - `poolgate claude` sets `ANTHROPIC_BASE_URL` to it;
   - `poolgate codex` passes `<address>/d/<key>/pool/<name>/backend-api/codex` with `-c`
     options, since `config.toml` names the address without the pool;
   - `poolgate run` sets `ANTHROPIC_BASE_URL` to it, and `POOLGATE_CODEX_BASE_URL` to it followed
     by `/backend-api/codex`.

A launch with a pool never starts the client on the computer's own sign-in: when no server
answers, it stops, even after `poolgate setup --if-down direct`. With `POOLGATE_URL`, the launcher
uses that address without asking it anything, as usual, and still puts the pool in the base URL.

When `setup` has set `env.ANTHROPIC_BASE_URL` in Claude Code's `settings.json`, that address has
no pool, so `poolgate claude` passes its own settings file with `--settings` at each launch with a
pool. A `--settings` among your own arguments is then refused (see
[troubleshooting.md](troubleshooting.md#in-the-laptop-commands)).

## Several addresses for one server

A server can be reachable at several addresses: `http://192.168.1.10:8080` at home,
`http://100.64.0.5:8080` through a mesh VPN, `https://gateway.example.org` through a reverse
proxy. The key is the same at each of them. Save them all:

```sh
poolgate setup --add-address http://100.64.0.5:8080 --add-address https://gateway.example.org
```

Each added address is checked first (the server there must know the key), unless `--offline`.

To see the addresses, without the key:

```sh
poolgate setup --list-addresses
```

To remove one (removing the first address makes the next one the first):

```sh
poolgate setup --remove-address http://100.64.0.5:8080
```

To replace the first address, for example after the server moved:

```sh
poolgate setup --address https://gateway.example.org
```

How the launchers choose:

1. They ask the `https://` addresses first, all at the same time
   (`GET <address>/d/<key>/api/hello`), waiting at most 2 seconds for each.
2. Then the `http://` addresses, one after the other, each only when nothing asked before it
   settled the matter. An `http://` address carries the device key in clear: it is sent to one
   only when no address tried before it answered.
3. Within each kind, the address that answered last time comes first, then the others in their
   order. `poolgate setup --list-addresses` shows the order.
4. Only poolgate's own answer counts. Another web server at that address, or the sign-in page of a
   hotel or café network that answers every address, is passed over.
5. The first address whose server knows the key wins. If it is not the first address of the list,
   they print `poolgate: using the poolgate server at <address>`.
6. If a server answers that it does not know the key, they stop at once: the key is wrong for this
   server, and another address of the same server would say the same.
7. If a server refuses the key from this laptop's address (allowed sources, or a lockout), they try
   the other addresses, which may reach the server from another address.

Plain `claude` and `codex` do not do this: their files hold the first address only.

On a network that is not yours, a private `http://` address such as `http://192.168.1.10:8080`
may belong to someone else's machine, which then sees the device URL. A laptop that travels is
safer with an `https://` address, or a VPN address such as `http://100.64.0.5:8080`, tried before
its home address: the launchers ask an `http://` address only when every `https://` one failed,
and `poolgate setup --remove-address` takes a home address out.

## When no server answers

When no address answers, the launchers do what `--if-down` says:

- `stop`, the default: they stop and list each address with its answer. Nothing reaches the vendor.
- `direct`: they start the client without poolgate, on the computer's own sign-in, and say so:
  `poolgate: no poolgate server answered (<addresses>); Claude Code starts on this computer's own sign-in`.
  The client then talks to its vendor directly. This needs the client to be signed in on the
  computer itself. A launch with a pool never does this: it stops (see
  [One pool for one launch](#one-pool-for-one-launch)).

To start the client on the computer's own sign-in when no server answers:

```sh
poolgate setup --if-down direct
```

To go back to stopping:

```sh
poolgate setup --if-down stop
```

The launchers never start the client on its own sign-in after a server answered that it does not
know the key, or refused it from this address: such an answer is an error to fix, not an outage.

## poolgate doctor

```sh
poolgate doctor
```

It checks, without changing anything:

- where the device URL comes from (the client file or `POOLGATE_URL`);
- each address of the server, in the launchers' order and as far as they would go, and which
  one they would use now; an address they would not reach is shown as `not asked`;
- what the launchers do when no server answers;
- the proxy variables and `NO_PROXY`;
- Claude Code: whether it is installed, whether its `settings.json` points at poolgate, and
  whether a setting there would bypass poolgate;
- the Codex CLI: whether it is installed, and whether its `config.toml` holds and selects the
  poolgate provider for this device URL.

Each line starts with `[ok  ]`, `[FAIL]`, `[warn]` or `[info]`. The command exits 0 when every
required check passed. [troubleshooting.md](troubleshooting.md#warnings-of-poolgate-doctor)
explains the warnings.

## poolgate login: sign an account in from a computer

Accounts are usually added in the web UI, which asks you to paste a code at the end of the
vendor's sign-in. `poolgate login` does the same without copy and paste, from any computer with
poolgate and a browser:

```sh
poolgate login --server http://192.168.1.10:8081 --token-file ~/poolgate-admin-token.txt
```

- `--server` is the address of the **web UI** (the admin listener), not the device listener.
- The admin token is read from the file given with `--token-file`, or from the variable
  `POOLGATE_ADMIN_TOKEN`. The file holds the token alone.
- `--provider codex` signs a ChatGPT account in instead of a Claude account. The browser then
  returns to `http://localhost:1455/...`, so port 1455 must be free on this computer: close any
  running `codex login` first.
- `--pool work` puts a new account in the pool `work` (repeatable). Without it, a new account goes
  to the `default` pool.
- `--account <id>` signs an existing account in again, with the same identity as before.
- `--no-browser` prints the sign-in address instead of opening a browser.

The command opens the vendor's sign-in page, waits up to 10 minutes, then prints
`Signed in: account "<name>" (<id>).`

The admin token travels to the server with the request. A plain `http://` server address is
therefore refused unless its host is on this computer or on a private network (home ranges, mesh
VPN ranges, `.lan`, `.local`, `.internal` names); `--insecure-http` overrides that.

## Undoing the set-up

```sh
poolgate setup --undo
```

It puts back what every earlier `setup` changed:

- a file that `setup` changed and that nobody edited since is put back as it was, from its
  `.poolgate-bak` copy;
- a file edited since loses only what `setup` added, and keeps your edits;
- a file that `setup` created is deleted;
- poolgate's own files (`client.json`, `launch-state.json` and the `claude-settings-<…>.json`
  files of `poolgate claude`) are deleted.

`--dry-run` shows what it would do first. After `--undo`, `claude` and `codex` use their own
sign-ins again, and the computer's key still exists on the server: disable or delete it on the
**Keys** screen if the computer should no longer use it.
