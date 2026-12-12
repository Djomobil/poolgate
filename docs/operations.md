# Running a poolgate server

This page covers the day-to-day care of a poolgate server: the admin token, the master key,
backups, upgrades, the health check, the export of the request ledger, and moving the server
to another machine. It gives the commands for both ways of running poolgate: the Docker image
with the compose files of [deploy/](../deploy/README.md), and the `poolgate` binary.

In the Docker examples, commands run from the folder that holds `docker-compose.yml`, and the
container is named `poolgate`. In the binary examples, the data folder is
`/srv/poolgate/data`; use yours (the default is `./data`, relative to the folder `serve` starts
in).

- [The admin token](#the-admin-token)
- [The master key](#the-master-key)
- [Backing up](#backing-up)
- [Restoring](#restoring)
- [Upgrading](#upgrading)
- [Health check](#health-check)
- [Exporting the request ledger](#exporting-the-request-ledger)
- [Moving a server](#moving-a-server)
- [Stopping the server](#stopping-the-server)

## The admin token

The admin token opens the web UI and the admin API. Whoever holds it controls the server:
keep it in a password manager.

**The first token.** On its first start with an empty data folder, `poolgate serve` creates a
token:

- on a terminal, it prints it once, on the `admin token` line;
- otherwise (a container, a service), it writes it to `admin-token.txt` in the data folder,
  readable by its owner only, and prints where. Copy the token, then delete the file.

**A new token.** This command issues a new token and prints it. The previous token stops working
at once, and a leftover `admin-token.txt` is removed. The server may keep running.

With Docker:

```sh
docker compose exec poolgate /usr/local/bin/poolgate admin-token
```

With the binary, on the server:

```sh
poolgate admin-token --data-dir /srv/poolgate/data
```

Add `--master-key-file <path>` when the server reads its master key from elsewhere. Run the
command as the user that runs the server, so that it can read the data folder.

Use it whenever the token is lost or may have leaked. There is only one admin token at a time.

In the browser, the web UI keeps the token in the tab's `sessionStorage`: closing the tab forgets
it.

## The master key

`master.key` encrypts every sign-in and API key stored in the database. poolgate creates it on
the first start, next to the database, or at the path given with `--master-key-file`
(`POOLGATE_MASTER_KEY_FILE`). It is a file of 64 hexadecimal characters, readable by its owner
only.

Without it, the database cannot be opened: `poolgate serve` stops with
`<dir> holds a database but no master.key: ...`. There is no way to recover the stored sign-ins
without the key that sealed them. Keep a copy of it apart from the server, as you would keep a
password.

To keep it off the data volume, so that a copy of the volume alone opens nothing, give
`--master-key-file` a path on another volume or a container secret. With Docker,
[deploy/README.md](../deploy/README.md#configuration) shows the mount. A read-only key file
must exist before the first start.

poolgate has no command that replaces the master key of an existing database.

## Backing up

`poolgate backup` writes a consistent copy of the database and of the master key into a new
folder `poolgate-backup-<YYYYMMDD>T<HHMMSS>Z` (UTC) inside the folder given with `--to`. It works
while the server runs: there is no need to stop it.

With Docker:

```sh
docker compose exec poolgate /usr/local/bin/poolgate backup --to /data/backups
docker compose cp poolgate:/data/backups ./backups
docker run --rm --volumes-from poolgate busybox rm -rf /data/backups
```

The second command copies the backup out of the container, the third removes it from the data
volume.

With the binary:

```sh
poolgate backup --data-dir /srv/poolgate/data --to /srv/poolgate/backups
```

Run it as the user that runs the server, so that it can read the data folder (for the systemd
example, `sudo -u poolgate poolgate backup ...`, with a `--to` folder that user can write). Add
`--master-key-file <path>` when the server reads its master key from elsewhere: the backup
always holds the key, since a database without it cannot be used.

The command prints `Backup written to <folder>`, then how to restore. The backup holds
`poolgate.db` and `master.key`, readable by their owner only. Together they open every stored
sign-in and API key: store backups encrypted, or keep their `master.key` apart from the database
copies.

A backup holds the sign-ins as they were when it was taken. Subscription sign-ins are refreshed
as they are used, so a sign-in in an old backup may have expired or been replaced; after
restoring an old backup, some accounts may need **Sign in again**. Take backups often enough
that this stays rare, for example every day from `cron` or a scheduled task.

Do not copy a running server's data folder with a plain file copy: the copy may catch the
database in the middle of a write. Use `poolgate backup`, or stop the server first.

## Restoring

1. Stop the server.
2. Put `poolgate.db` and `master.key` from the backup folder into an empty data folder.
3. Start the server on that folder.

With the binary run as the systemd service of
[getting-started.md](getting-started.md#keeping-it-running), whose user is `poolgate`:

```sh
sudo systemctl stop poolgate
sudo mkdir -p /srv/poolgate/data
sudo cp /srv/poolgate/backups/poolgate-backup-<date>/poolgate.db /srv/poolgate/data/
sudo cp /srv/poolgate/backups/poolgate-backup-<date>/master.key /srv/poolgate/data/
sudo chown -R poolgate: /srv/poolgate/data
sudo chmod 600 /srv/poolgate/data/master.key
sudo systemctl start poolgate
```

The data folder must be empty before the copy: move an old `poolgate.db` and its
`poolgate.db-wal` and `poolgate.db-shm` files away first. Whatever runs the server, the files
must belong to the user that runs it.

When the server reads its master key with `--master-key-file`, put `master.key` at that path
instead of in the data folder.

With Docker, [deploy/README.md](../deploy/README.md#backing-up) gives the commands that fill an
empty volume from a backup folder.

The restored server keeps its device keys, so the laptops go on working. The admin token is the
one that was valid when the backup was taken; `poolgate admin-token` issues a new one if needed.

Never run two servers on copies of the same data. Both would use and refresh the same sign-ins,
and each refresh would sign the other server out.

## Upgrading

Take a backup first. A new version may upgrade the database schema, and an older version cannot
open the database afterwards.

With Docker and `POOLGATE_VERSION=latest` in `.env`:

```sh
docker compose pull
docker compose up -d
```

With a pinned version, change `POOLGATE_VERSION` in `.env` first (for example to `0.2.0`), then
run the same two commands. [deploy/README.md](../deploy/README.md#upgrading) covers the recipes
with a proxy.

With the binary, run `poolgate update`:

```sh
poolgate update
```

It asks GitHub for the latest release, downloads the archive for this computer, checks it
against its published SHA-256, checks that the new program runs, and puts it in place of the
program you ran. On any failure the installed program stays as it was.
`poolgate update --check` only tells whether a newer release exists.

The command replaces the copy it is run from. If the server runs a copy kept elsewhere, as in
the systemd example of [getting-started.md](getting-started.md#keeping-it-running), run that
copy, then restart the service:

```sh
sudo /usr/local/bin/poolgate update
sudo systemctl restart poolgate
```

Otherwise, stop `poolgate serve` and start it again: a server that is running keeps the old
version until then.

`poolgate update` installs only the latest release, uses no proxy, and refuses inside a
container and for a program built from source. In those cases, or to install a given release,
run the install script again:

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

To install a given release instead of the latest, set `POOLGATE_INSTALL_VERSION` for the
script: `curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | POOLGATE_INSTALL_VERSION=0.2.0 sh`,
or `$env:POOLGATE_INSTALL_VERSION = "0.2.0"` in PowerShell before the `irm` line.

The script installs into `~/.local/bin` (or `%LOCALAPPDATA%\Programs\poolgate`). If the server runs
a copy kept elsewhere, as in the systemd example of
[getting-started.md](getting-started.md#keeping-it-running), copy the new program there again and
restart the service:

```sh
sudo install -m 755 ~/.local/bin/poolgate /usr/local/bin/poolgate
sudo systemctl restart poolgate
```

Archives for every platform are also on the
[releases page](https://github.com/Djomobil/poolgate/releases), each with its `.sha256`.

When a new version upgrades the schema, it first copies the database as it was to
`poolgate.db.v<N>.bak` in the data folder, `<N>` being the old schema version, and logs
`the database schema was upgraded; the database as it was before is kept in the backup file`.
To go back to the previous version, stop the server, restore your backup (or rename that file to
`poolgate.db` after moving the new one away), and run the previous version. Delete the `.bak` file
once you no longer need it: it holds the same secrets as the database.

A database written by a newer version than the one running stops it at start with
`database schema version N is not one this build knows (latest M)`.

Upgrade the laptops too: each runs the same `poolgate` program for its commands. A laptop and
the server may run different versions; the release notes say when one needs the other.

## Health check

`poolgate healthcheck` asks the admin listener `GET /api/health` and exits 0 with no output when
the server answers 200 within 3 seconds. Otherwise it exits 1 and prints one line, such as
`poolgate healthcheck: could not connect to http://127.0.0.1:8081/api/health`.

```sh
poolgate healthcheck
```

Without `--url`, it asks `http://127.0.0.1:<port>`, the port of `POOLGATE_ADMIN_LISTEN` (8081 when
unset). When `POOLGATE_ADMIN_LISTEN` names one specific address, it asks that address. To check
another server:

```sh
poolgate healthcheck --url http://192.168.1.10:8081
```

The container image runs it every 30 seconds as its Docker health check; `docker compose ps`
shows the result.

`GET /api/health` needs no token and answers `{"ok":true}`. It says the server runs, not that the
accounts are usable: the **Overview** and **Accounts** screens show those.

## Exporting the request ledger

The ledger keeps one row per request, for 90 days by default (**Settings**, **History
retention**; `0` keeps everything). Rows hold no prompt and no answer.

In the web UI, the **Requests** screen has **Export**: choose a time range and CSV or JSON.

With the admin API, for scripts:

```sh
curl -fsS -H "Authorization: Bearer $POOLGATE_ADMIN_TOKEN" \
  "http://192.168.1.10:8081/api/requests/export?format=csv" -o requests.csv
```

- `format` is `csv` or `json`.
- `from` and `to` are times in Unix milliseconds; the export holds the rows with
  `from <= time < to`, oldest first. Without `from`, it starts at the oldest row. Without `to`, it
  ends now, or at the start of the oldest request still running when that is earlier. The answer's
  `x-poolgate-export-to` header gives the `to` used: pass it as the next `from` to export what
  came after, without gaps or doubles.
- The CSV has one header line and these columns: `id`, `ts_ms`, `key_id`, `key_name`, `owner`,
  `account_id`, `account_name`, `pool`, `model`, `session_id`, `path`, `status`, `duration_ms`,
  `attempts`, `input_tokens`, `output_tokens`, `cache_creation_input_tokens`,
  `cache_read_input_tokens`, `error`, `switched`, `provider`, `paid`, `cost_micros`,
  `cost_source`, `cache_state`, `cost_usd`. Lines end with CRLF.
- A CSV cell that starts with `=`, `+`, `-`, `@`, a tab or a carriage return gets a leading `'`,
  so that a spreadsheet does not read it as a formula.
- JSON is one array of the same rows as `GET /api/requests` gives them.

To page through the most recent rows instead, `GET /api/requests?limit=<n>` returns up to `n`
rows (100 by default, 500 at most), newest first, and a `Link` header with `rel="next"` names the
next page.

## Moving a server

To move poolgate to another machine and keep its accounts and keys:

1. On the old server, take a backup ([Backing up](#backing-up)).
2. Stop the old server, and make sure it does not start again (a container's restart policy,
   a service). From now on only one server may run on this data.
3. Copy the backup folder to the new machine through a channel you trust (`scp`, a USB drive):
   it holds every sign-in.
4. Restore it on the new machine ([Restoring](#restoring)) and start the server there.
5. Open the web UI on the new machine. In **Settings**, set **Public URL** to the address
   laptops use to reach the new server, such as `https://gateway.example.org`. The saved public URL
   wins over `--public-url`, so a value copied from the old server would hand out the old address.
6. On each laptop, point the set-up at the new address. The keys are the same, so no new key is
   needed:

   ```sh
   poolgate setup --address https://gateway.example.org
   ```

   This checks that the server there knows the key, then makes the new address the first one in
   place of the old one. The laptop's other addresses, if any, stay; `poolgate setup
   --list-addresses` shows them, and `--remove-address` removes one that pointed at the old
   server.
7. Delete the old data folder and the backup copies you no longer need, since they hold the
   sign-ins.

If the new server keeps the old address (the same IP address, or a host name you move), the
laptops need nothing.

## Stopping the server

Ctrl+C, or SIGTERM on Linux and macOS (`docker compose stop` sends it), stops the server. It prints
`stopping: letting requests in flight finish` and gives running requests 30 seconds to end. The
compose files give the container 40 seconds before Docker kills it.
