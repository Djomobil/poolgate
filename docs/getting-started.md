# Getting started

This page takes you from nothing to a first request through poolgate: a server on a machine of
your home network, one subscription signed in, and one computer that runs Claude Code or the
Codex CLI through it. It takes about fifteen minutes.

> [!IMPORTANT]
> Three things to know before you start:
>
> - **It is not an official product.** poolgate is not affiliated with, endorsed by or supported
>   by Anthropic or OpenAI.
> - **Nothing guarantees that this use stays accepted.** A subscription is meant for its vendor's
>   own client. The endpoints poolgate forwards to are not public APIs meant for a third-party
>   gateway. A vendor can change them or refuse this use at any time, and the owner of the
>   account bears that risk.
> - **It is built for one owner.** poolgate serves one person's own accounts to that person's own
>   computers. Sharing a subscription between several people is outside the subscription terms.

- [What you need](#what-you-need)
- [1. Start the server with Docker](#1-start-the-server-with-docker)
- [1 (other way). Start the server from the binary](#1-other-way-start-the-server-from-the-binary)
- [2. Open the web UI](#2-open-the-web-ui)
- [3. Add a first account](#3-add-a-first-account)
- [4. Connect a first computer](#4-connect-a-first-computer)
- [5. Send a first request](#5-send-a-first-request)
- [Next steps](#next-steps)

## What you need

- **A machine that stays on**: a small server, a NAS, a mini PC, or a desktop. It needs Docker
  Engine with the Compose plugin, or it runs the `poolgate` binary directly (Linux, macOS or
  Windows). In this page its address on the home network is `192.168.1.10`.
- **A Claude subscription** (Pro or Max), a **ChatGPT subscription**, or both.
- **A computer** with Claude Code or the Codex CLI installed, on the same network as the server.

poolgate speaks plain HTTP. This page sets it up for a home network where you trust every
machine. To reach it from elsewhere, read [security.md](security.md) and
[deploy/README.md](../deploy/README.md) first.

## 1. Start the server with Docker

On the server, in an empty folder:

```sh
mkdir poolgate && cd poolgate
curl -fsSLO https://github.com/Djomobil/poolgate/releases/latest/download/docker-compose.yml
curl -fsSL -o .env https://github.com/Djomobil/poolgate/releases/latest/download/env.example
```

Open `.env` in an editor and set the two lines that name the server's address:

```sh
POOLGATE_BIND=192.168.1.10
POOLGATE_PUBLIC_URL=http://192.168.1.10:8080
```

`POOLGATE_BIND` is the address both ports are published on. `POOLGATE_PUBLIC_URL` is the start of
the address handed to each computer. Every other line of `.env` is optional and explained in the
file itself.

Start it:

```sh
docker compose up -d
```

This runs the image `ghcr.io/djomobil/poolgate` as an unprivileged user, with a read-only file
system, and keeps the database in a Docker volume. Port 8080 is the **device listener**, for the
computers; port 8081 is the **admin listener**, for the web UI.

Get the admin token, which opens the web UI:

```sh
docker compose exec poolgate /usr/local/bin/poolgate admin-token
```

It prints a token once. Keep it in a password manager. (The first start also wrote a token to
`admin-token.txt` in the data volume, because a container has no terminal to show it on; this
command replaces that token and removes the file.)

Go on with [step 2](#2-open-the-web-ui).

## 1 (other way). Start the server from the binary

Install `poolgate` on the server. On Linux and macOS:

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

The script checks the download against its published SHA-256 and installs the program for the
current user (`~/.local/bin`, or `%LOCALAPPDATA%\Programs\poolgate`). Archives for each system are
also on the [releases page](https://github.com/Djomobil/poolgate/releases).

Start the server, listening on the home network address:

```sh
poolgate serve --listen 192.168.1.10:8080 --admin-listen 192.168.1.10:8081 --data-dir ~/poolgate-data
```

On a terminal, the first start prints the admin token once, on the `admin token` line. Copy it
into a password manager: it is not shown again, and `poolgate admin-token` issues a new one if it
is lost. The start-up text also prints a warning, because the listeners are reachable from other
machines in plain HTTP; that is expected on a home network.

Without options, `poolgate serve` listens on `127.0.0.1` only, which no other machine can reach,
and keeps its data in `./data`.

### Keeping it running

To run it as a service on Linux with systemd, first give it a user and a data folder of its own:

```sh
sudo useradd --system --no-create-home poolgate
sudo mkdir -p /srv/poolgate/data
sudo chown poolgate: /srv/poolgate/data
```

Copy the program where that user can run it, for example
`sudo install -m 755 ~/.local/bin/poolgate /usr/local/bin/poolgate`. Then create
`/etc/systemd/system/poolgate.service`:

```ini
[Unit]
Description=poolgate
After=network-online.target
Wants=network-online.target

[Service]
User=poolgate
ExecStart=/usr/local/bin/poolgate serve --listen 192.168.1.10:8080 --admin-listen 192.168.1.10:8081 --data-dir /srv/poolgate/data
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Then `sudo systemctl enable --now poolgate`. `systemctl stop poolgate` lets running requests
finish first, for up to 30 seconds. As a service, the first start has no terminal: it
writes the admin token to `admin-token.txt` in the data folder. Copy it, then delete the file, or
issue a new token at once with `sudo -u poolgate poolgate admin-token --data-dir /srv/poolgate/data`.

Every option, with its environment variable, is in
[configuration.md](configuration.md#poolgate-serve).

## 2. Open the web UI

In a browser, open `http://192.168.1.10:8081/` and paste the admin token. The web UI keeps it in
this browser tab only. Its screens are **Overview**, **Accounts**, **Keys**, **Usage**,
**Requests**, **Pools** and **Settings**.

Check **Settings**, **Public URL**: it must be an address every computer can reach, here
`http://192.168.1.10:8080`. It is the start of the device URL each computer receives.

## 3. Add a first account

1. Open **Accounts** and click **Add account**.
2. Choose **Claude (subscription)** or **ChatGPT / Codex (subscription)**.
3. Open the authorization page. It opens in a new tab: sign in there with the account to pool.
4. Come back to the web UI and paste what the last page shows:
   - for Claude, the code shown at the end;
   - for ChatGPT, the full address of the `localhost:1455` page where the browser stops. That
     page does not load, which is expected: copy the address from the address bar.

The account appears as **Available**, in the pool `default`. Its quotas show `not measured yet`
until a first request or check reads them. Add your other subscriptions the same way.

[accounts-and-pools.md](accounts-and-pools.md) explains pools, routes and how sessions are
spread over the accounts.

## 4. Connect a first computer

On the computer, install `poolgate` with the same command as above (the `install.sh` or
`install.ps1` line). It is the same program; on a laptop you use its laptop commands.

In the web UI, open **Keys** and click **Add a computer**. The server accepts key requests for a
few minutes. On the computer, run:

```sh
poolgate setup --server http://192.168.1.10:8080
```

It prints a code, such as:

```text
Asking http://192.168.1.10:8080 for a key named "work-laptop" ...
Approve this computer in the poolgate web UI: page "Keys", under "Key requests".
The code shown there must be:  K7QD-3MXA
Waiting for the approval (10 minutes at most, Ctrl+C to give up) ...
```

In the web UI, under **Key requests**, the request shows the same code. Check that the two codes
match, then click **Approve**. The computer receives its key:

```text
Approved: key "work-laptop".
```

`setup` then asks what `poolgate claude` and `poolgate codex` should do when no server answers:
press Enter to keep `stop`. It lists what it will change: `env.ANTHROPIC_BASE_URL` in Claude
Code's `settings.json`, and a `poolgate` model provider in the Codex CLI's `config.toml`. It asks
`Apply these changes? [y/N]` before it writes, and keeps a copy of each file it changes. Answer
`y`.

Check the result:

```sh
poolgate doctor
```

The last line should be `Every required check passed.`

There is a second way to connect a computer, which also works through a reverse proxy: **Keys**,
**Create key** shows a complete `poolgate setup --url "..."` command, once, to run on the
computer. Both ways are described in [clients.md](clients.md).

## 5. Send a first request

Run Claude Code or the Codex CLI as usual:

```sh
claude
```

```sh
codex
```

Ask anything. In the web UI, the **Requests** screen shows the request with the key, the account
that served it, the model, the tokens and the reason the account was chosen. The **Accounts**
screen now shows the account's quota windows.

If something fails, the error starts with `poolgate: ` when it comes from poolgate:
[troubleshooting.md](troubleshooting.md) lists each message with its cause.

To take poolgate out of the computer's configuration again:

```sh
poolgate setup --undo
```

## Next steps

- Connect your other computers: one key per computer, so that you can see what each one uses and
  cut one off without touching the others.
- Use `poolgate claude` and `poolgate codex` to start the clients: they try every address of the
  server and can fall back to the computer's own sign-in when the server is down, except for a
  launch with a pool (`poolgate --pool`), which stops
  ([clients.md](clients.md#when-no-server-answers)).
- Back up the server: [operations.md](operations.md#backing-up).
- Read [security.md](security.md) before you make the server reachable from anywhere else than
  your home network.
- The [FAQ](faq.md) answers common questions. [README.md](../README.md) gives the overview, and
  [docs/fr/guide.md](fr/guide.md) is the guide in French.
