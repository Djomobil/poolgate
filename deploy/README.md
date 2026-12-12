# Deploying poolgate

> **Never publish poolgate's ports on the internet in plain HTTP.** poolgate itself speaks
> HTTP without TLS. The device key is part of every device URL, and the admin token travels
> with every admin request. Anyone who can see that traffic can replay them from anywhere and
> use your accounts, read your prompts and answers, and, with the admin token, take full
> control. Outside a trusted network, poolgate must always sit behind a private VPN or a TLS
> proxy, as in the recipes below. None of them publishes port 8080 or 8081 to the internet.

## Which recipe for which situation

| Situation | Recipe | Reachable from the internet |
|---|---|---|
| All your computers are on the server's network (or on a VPN you already run) | [`docker-compose.yml`](docker-compose.yml) | nothing |
| Computers anywhere, all able to run a mesh VPN (Tailscale) | [`tailscale/`](tailscale) | nothing |
| A server you rent (VPS) with a domain name, Caddy in front, web UI through SSH | [`vps/`](vps) | port 443, device paths only |
| The same, with the web UI on its own host name for browsers holding a client certificate | [`vps-admin/`](vps-admin) | port 443, device paths, web UI behind client certificates |
| A VPS with Traefik in front, or a host where Traefik already runs | [`traefik/`](traefik), [`traefik/existing/`](traefik/existing) | port 443, device paths only |
| A server that cannot accept any inbound connection | [`cloudflare/`](cloudflare) | a Cloudflare host name, device paths only; **Cloudflare reads all the traffic** |

The mesh VPN is the safest way to reach a server from outside: nothing listens on the
internet, and the plain HTTP travels inside WireGuard. The Caddy and Traefik recipes make
every device key usable from the whole internet, so a leaked key matters more there. The
Cloudflare recipe hands every prompt, answer and device key to a third party, which decrypts
the traffic on its own servers.

poolgate has two listeners:

- the **device listener** (container port 8080): laptops send their requests there, with their
  device key in the URL (`/d/<key>/...`). Key requests (`/enroll`) arrive there too;
- the **admin listener** (container port 8081): the web UI and the admin API, protected by the
  admin token. Keep it as private as you can: whoever reaches it with the token controls
  everything.

Every compose file here runs the published image `ghcr.io/djomobil/poolgate` (linux/amd64 and
linux/arm64) as an unprivileged user, with a read-only root filesystem, no capabilities and a
memory limit. You need Docker Engine with the Compose plugin (`docker compose`).

Run **one** poolgate per data folder. Never start two instances on the same data, or on two
copies of it: both would use and refresh the same sign-ins, and each would sign the other out.
Stop the old one before moving to a new setup, and move the whole data folder.

## Things every recipe shares

### Configuration

Each folder holds a `docker-compose.yml` and a `.env.example`. Copy `.env.example` to `.env` in
the same folder and edit it. (A release page offers the base files as `docker-compose.yml` and
`env.example`: save the second one as `.env`.) A `.env` file can hold secrets: keep it readable
by you only (`chmod 600 .env`) and never commit it.

The compose files configure poolgate through environment variables, never through options of
`serve`. The image sets `POOLGATE_LISTEN=0.0.0.0:8080`, `POOLGATE_ADMIN_LISTEN=0.0.0.0:8081`,
`POOLGATE_DATA_DIR=/data` and `POOLGATE_IN_CONTAINER=1`, and its health check
(`poolgate healthcheck`, every 30 seconds) asks `GET /api/health` on the port of
`POOLGATE_ADMIN_LISTEN`. It does not see a `serve --admin-listen` option, so move the admin port
with the variable only: with the option, the server runs but `docker ps` shows the container
`unhealthy`, its health log says
`poolgate healthcheck: could not connect to http://127.0.0.1:8081/api/health`, and an
orchestrator that restarts unhealthy containers restarts it.

| Variable in `.env` | Meaning |
|---|---|
| `POOLGATE_VERSION` | Image version: `latest` (default) or a release such as `0.1.0` |
| `POOLGATE_IMAGE` | Whole image reference; when set, it wins over `POOLGATE_VERSION` |
| `POOLGATE_PUBLIC_URL` | Base of the device URLs handed to laptops (`POOLGATE_PUBLIC_URL` in the container) |
| `POOLGATE_ADMIN_URL` | Address of the web UI as you open it, printed at start; nothing else uses it |
| `POOLGATE_DATA` | The named volume `poolgate-data` (default) or a host folder, holding the database and `master.key`. Another volume name works only once it is declared under `volumes:` in the compose file |
| `POOLGATE_USER` | `uid:gid` that can write `POOLGATE_DATA` (default `65532:65532`, the image's own user) |
| `POOLGATE_MASTER_KEY_FILE` | Path, inside the container, of the master key when it is kept outside the data folder (below) |
| `POOLGATE_BIND`, `POOLGATE_PORT` | Address both ports are published on (default `127.0.0.1`), and the device port (base file only) |
| `POOLGATE_ADMIN_BIND`, `POOLGATE_ADMIN_PORT` | Address and port the admin port is published on; in the base file the address follows `POOLGATE_BIND` unless set, elsewhere it is `127.0.0.1` |
| `EDGE_NET` | First three numbers of the `/24` subnet between the proxy and poolgate (recipes with a proxy) |
| `POOLGATE_MAX_CONNECTIONS`, `POOLGATE_CONNECTIONS_PER_SOURCE`, `POOLGATE_KEY_IN_FLIGHT`, `POOLGATE_AUTH_FAILURES`, `POOLGATE_AUTH_LOCKOUT_SECS` | poolgate's limits, commented out in `.env.example` with their defaults and when to change them |

A variable that `.env` does not set is not passed to the container at all, so poolgate uses
its default. An empty value counts as unset too.

For a host folder, create it first and give it to that user, for example
`sudo mkdir -p /srv/poolgate/data && sudo chown 65532:65532 /srv/poolgate/data`.

**Master key elsewhere.** `master.key` opens every stored credential. To keep it off the data
volume (so that a copy of the volume alone opens nothing), set
`POOLGATE_MASTER_KEY_FILE=/key/master.key` in `.env` and uncomment the `/key` volume line in
`docker-compose.yml`, pointing at a folder of the host that `POOLGATE_USER` can write: poolgate
creates the key there on the first start. A read-only mount (a Docker secret, for example)
works too, but then the key file must exist before the first start.

### The admin token

On the first start, poolgate writes the admin token to `admin-token.txt` in the data folder
(`/data/admin-token.txt` in the container) instead of printing it, because a container has no
terminal. The image has no shell, so `cat` cannot run inside it. The simplest way is to issue
a fresh token at once:

```sh
docker compose exec poolgate /usr/local/bin/poolgate admin-token
```

It prints a new token, the previous one stops working, and the leftover `admin-token.txt` is
removed. Run the same command whenever you lose the token.

To read the first token instead, use a throwaway container that mounts the same data, then
delete the file:

```sh
docker run --rm --volumes-from poolgate:ro busybox cat /data/admin-token.txt
docker run --rm --volumes-from poolgate busybox rm /data/admin-token.txt
```

(With a host folder as `POOLGATE_DATA`, read and delete the file there instead.)

### The public address

The address saved in the web UI settings (the public address) wins over `POOLGATE_PUBLIC_URL`
at every start. After changing setups, set it in the web UI too.

### Adding a computer

There are two ways to give a computer its key:

- **The owner creates the key** in the web UI (**Keys > Create key**), which shows a command
  `poolgate setup --url "https://gateway.example.org/d/<key>"` to run on that computer. This
  works with every recipe.
- **The computer asks for a key** with `poolgate setup --server http://192.168.1.10:8080`, and
  the owner approves the request in the web UI. Key requests are closed by default: the owner
  opens them for a few minutes with **Add a computer** on the **Keys** screen, and they close
  again by themselves (and at every restart). This works only where the computer reaches the
  device listener directly: the home network and the tailnet.

The internet-facing recipes (Caddy, Traefik, Cloudflare) never publish `/enroll`, whatever the
setting: a computer far away cannot ask for a key. Create its key in the web UI, and send it
the `poolgate setup --url "..."` command through a channel you trust (an end-to-end encrypted
messenger, or in person), then delete the message. Whoever holds that command holds the key.

### Client addresses and trusted proxies

poolgate counts several things per client address (an IPv4 address, or an IPv6 `/64`): ten
wrong device keys or admin tokens within a minute lock that address out for a minute, and it
caps the connections and the pending key requests of one address. Behind a reverse proxy,
every connection comes from the proxy. Unless the proxy is named in
**`POOLGATE_TRUSTED_PROXIES`**, poolgate takes the proxy for the client of every request:
then ten wrong keys sent by one stranger lock every one of your computers out for a minute,
again and again, and the limits per address are shared by everybody.

`POOLGATE_TRUSTED_PROXIES` takes addresses or ranges, separated by commas (`172.29.53.2`,
`10.0.0.0/8`, `fd00::/8`). For a request whose connection comes from one of them, poolgate reads
the `X-Forwarded-For` header from the right and takes the first address that is not trusted as
the client. The `Forwarded` header is never read. The start-up text lists the trusted ranges
on a `trusted proxies` line. When poolgate sees `X-Forwarded-For` on a connection from an
address it was not told to trust, it logs a `WARN` naming that peer once ("a request carries
X-Forwarded-For from a peer that is not a trusted proxy"): that is the address to trust, if it
is your proxy.

The recipes with a proxy give the compose network a fixed subnet (`EDGE_NET` in `.env`), the
proxy a fixed address in it (`.2`) and poolgate another (`.3`), and trust the proxy's single
address, never the whole subnet: anything else on that network could otherwise choose the
address poolgate sees. If `docker compose up` reports that the pool overlaps with another
network, choose another `EDGE_NET`.

The proxy must see the real client addresses in the first place. On some Docker hosts (some
NAS systems, rootless Docker, Docker's userland proxy, Docker Desktop) a published port hands
every connection to the container from the bridge gateway (`172.x.0.1`). Check after a few
requests from outside: if the proxy's log, or the key requests in the web UI, show only such
an address, every limit by address is shared by all clients. See the Traefik recipe for the
way out.

### poolgate's own limits

These apply in every recipe, with or without a proxy in front:

- ten failed authentications (wrong device key, wrong admin token) from one address within a
  minute lock that address out for a minute (answer 429), on each listener;
- a device key has at most 64 requests whose answer is not over (429 beyond), unless the key
  has a limit of its own;
- 1024 connections in all on the device listener, 256 per address (behind a trusted proxy, the
  proxy is held to the total only); 128 and 16 on the admin listener;
- a request head must arrive within 10 seconds; a kept-alive connection closes after 120
  idle seconds;
- a request body is at most 64 MiB, may pause at most 60 seconds and must be complete within
  10 minutes; all bodies held at once share 256 MiB (503 when there is no room after 10
  seconds);
- one address has at most 3 key requests pending, and key requests are closed unless the owner
  opens them.

`.env.example` lists the variables that change the first ones.

### Logs

Each container keeps at most a few log files of 10 MB. poolgate never writes device key
secrets or admin tokens to its log: a failed authentication is logged with the listener and
the client address only, at most one line per address every 10 seconds. The Caddy and Traefik
recipes keep no request path in any log.

### Upgrading

Back up first (below): a newer version may change the database, and an older version may not
open it afterwards.

```sh
docker compose pull
docker compose up -d
```

The recipes with a proxy give their network a fixed subnet. If `docker compose up -d` refuses
to go on because an existing network differs from the file (one created without that subnet),
run `docker compose down` once (without `-v`: the volumes, your data among them,
stay), then `docker compose up -d`.

With `POOLGATE_VERSION=latest` this moves to the newest release. With a pinned version, change
`POOLGATE_VERSION` in `.env` first. Read the release notes for breaking changes before a jump
of a minor version (0.1 to 0.2) or a major one. The proxy and VPN images are pinned in `.env`
too (`CADDY_IMAGE`, `TRAEFIK_IMAGE`, `TAILSCALE_IMAGE`, `CLOUDFLARED_IMAGE`): raise them now and
then to get their security fixes.

`poolgate update` refuses to run inside the container: the image is what you upgrade.

### Backing up

`poolgate backup` writes a consistent copy of the database and of the master key into a new
folder `poolgate-backup-<UTC date and time>`, while the server runs. From the folder that holds
`docker-compose.yml`:

```sh
docker compose exec poolgate /usr/local/bin/poolgate backup --to /data/backups
docker compose cp poolgate:/data/backups ./backups
docker run --rm --volumes-from poolgate busybox rm -rf /data/backups
```

The copy holds `poolgate.db` and `master.key`, which together open every stored credential:
store it encrypted, or keep `master.key` apart from the database copies. With
`POOLGATE_MASTER_KEY_FILE`, the key is read from that path, and a restore puts it back there.

To restore, on the same or a new host, with the backup folder in the current folder:

```sh
docker compose create          # creates the containers and an empty volume without starting them
docker run --rm --volumes-from poolgate -v "$PWD/backups/poolgate-backup-<date>":/restore:ro busybox \
  sh -c 'cp /restore/poolgate.db /restore/master.key /data/ && chown -R 65532:65532 /data && chmod 600 /data/master.key'
docker compose up -d
```

Use your `POOLGATE_USER` in place of `65532:65532` if you changed it. A backup holds the
sign-ins as they were when it was taken: after restoring an old one, some accounts may need to
be signed in again.

## Home network only: docker-compose.yml

For a server whose computers are all on the same network, or already joined to it by a VPN you
run (WireGuard on the router, for example).

**What is exposed.** Both ports on `POOLGATE_BIND` (default `127.0.0.1`); the admin port moves to
`POOLGATE_ADMIN_BIND` when that one is set. Nothing else.

**Steps.**

1. Copy `docker-compose.yml` and `.env.example` to a folder on the server; copy `.env.example`
   to `.env`.
2. Set `POOLGATE_BIND` to the server's LAN or VPN address (for example `192.168.1.10`) and
   `POOLGATE_PUBLIC_URL` to `http://192.168.1.10:8080`. The web UI is then open to that network
   too. To keep it on the server only, set `POOLGATE_ADMIN_BIND=127.0.0.1` and reach it with
   `ssh -N -L 8081:127.0.0.1:8081 admin@192.168.1.10`, then open `http://127.0.0.1:8081`.
3. `docker compose up -d`, then get the admin token (above) and open the web UI.
4. Add accounts. For each computer, click **Add a computer** on the **Keys** screen and run
   `poolgate setup --server http://192.168.1.10:8080` on it, or create a key and run the
   `poolgate setup --url "..."` command the web UI shows. Then `poolgate doctor`.

**Remaining risk.** Every machine on that network can reach the listeners and see the traffic
in clear, device keys included. Use it only on a network where you trust every machine, and
never set either address to a public one. A port published by Docker is not filtered by `ufw`
or `firewalld` rules on the same host.

On some Docker hosts (some NAS systems, rootless Docker, Docker's userland proxy, Docker
Desktop) a published port hands every connection to the container from the bridge gateway
(`172.x.0.1`), so poolgate sees one address for all your computers. The lockout after ten wrong
keys and the caps per address are then shared by all of them, and a key's **Allowed sources**
cannot tell them apart. The `WARN` line poolgate logs for a wrong key names the address it saw.

## Mesh VPN: tailscale/

For a server at home that you want to reach from computers anywhere, with nothing published on
the internet. It uses [Tailscale](https://tailscale.com); the same idea works with another
mesh VPN (Headscale, NetBird, plain WireGuard) if you adapt the files.

**What is exposed.** Nothing on the internet and no port on the host. A `tailscale` container
joins your tailnet as the machine `poolgate`; poolgate shares its network and listens on its
loopback only (`POOLGATE_LISTEN=127.0.0.1:8080`, `POOLGATE_ADMIN_LISTEN=127.0.0.1:8081`), so the
two listeners are reachable only through the tailnet. The tailnet policy lets your devices
reach the device port 8080 and only admins' devices reach the admin port 8081. WireGuard
encrypts the traffic between each computer and the server.

**Steps.**

1. In the Tailscale admin console, open **Access controls** and merge
   [`tailscale/policy.hujson`](tailscale/policy.hujson) into your policy. If the policy still
   allows every device to reach every port (the default), remove that rule, or the grants
   restrict nothing.
2. Under **Settings > Keys**, generate an auth key: not reusable, not ephemeral, with the tag
   `tag:poolgate`.
3. On the server, copy the `tailscale` folder and create `.env` from `.env.example`: set
   `TS_AUTHKEY`, and `POOLGATE_PUBLIC_URL` to `http://poolgate.<tailnet>.ts.net:8080`, where
   `<tailnet>` is your tailnet's DNS name (shown on the **DNS** page of the admin console).
   Then `chmod 600 .env`.
4. `docker compose up -d`. Check `docker compose logs tailscale` and the **Machines** page: the
   server appears as `poolgate`, with the tag. If the name was taken, Tailscale adds a suffix;
   fix `POOLGATE_PUBLIC_URL` to match.
5. Get the admin token (above). From one of your admin devices on the tailnet, open
   `http://poolgate.<tailnet>.ts.net:8081` and paste it.
6. In the web UI settings, check that the public address is
   `http://poolgate.<tailnet>.ts.net:8080`.
7. Add accounts by pasting the code the web UI asks for, or from a computer with
   `poolgate login --server http://poolgate.<tailnet>.ts.net:8081 --token-file admin-token.txt`.
8. On each computer, install Tailscale and sign in to the same tailnet. Then click **Add a
   computer** and run `poolgate setup --server http://poolgate.<tailnet>.ts.net:8080`, or run
   the `poolgate setup --url "..."` command of a key you created. Then `poolgate doctor`.
9. Recommended: turn on [Tailnet Lock](https://tailscale.com/kb/1226/tailnet-lock), so that
   no new machine can join your tailnet without a signature from one of your own devices.

If Tailscale already runs on the server host itself (as a system package), you can skip the
`tailscale` container: use the base `docker-compose.yml` with `POOLGATE_BIND` set to the host's
Tailscale address (for example `100.64.0.5`), which publishes both ports there, and
`POOLGATE_PUBLIC_URL=http://<machine>.<tailnet>.ts.net:8080`. Docker can only publish on that
address once Tailscale is up, so check the container after a reboot.

**Remaining risk.**

- Every device the policy allows can use the device listener, and every admin device can reach
  the admin listener. A stolen laptop that is still signed in holds both a tailnet identity and
  a device key: remove the machine from the tailnet and rotate its key.
- Tailscale's coordination service sees which machines talk to each other, but not the traffic.
  Without Tailnet Lock it could add a machine to your tailnet.
- In userspace mode, Tailscale hands each tailnet connection to poolgate from `127.0.0.1` and
  adds no `X-Forwarded-For`, so there is no proxy to trust and poolgate sees every device as
  `127.0.0.1`. All your devices share one address: one of them sending an old key ten times
  locks all of them out for a minute, and they share the 256 connections per address.
  `POOLGATE_TRUSTED_PROXIES` stays unset on purpose (trusting `127.0.0.1` would let any tailnet
  device choose the address poolgate sees). Raise `POOLGATE_AUTH_FAILURES` or
  `POOLGATE_CONNECTIONS_PER_SOURCE` in `.env` if that gets in the way.
- For the same reason, a key's **Allowed sources** cannot tell the devices apart here: a tailnet
  address such as `100.64.0.5` refuses every request, and `127.0.0.1` accepts all of them. The
  tailnet policy is what chooses the devices.

**Upgrade.** As described above. If poolgate is unreachable after the `tailscale` container was
recreated, run `docker compose restart poolgate`: it must rejoin the new container's network.

**Backup.** As described above. The `tailscale-state` volume holds the machine's identity; if it
is lost, generate a new auth key and the server joins again as a new machine.

## Public server with Caddy, web UI through SSH: vps/

For computers that cannot run a VPN, with a server you rent (a VPS) and a domain name. Caddy
obtains a certificate from Let's Encrypt (TLS-ALPN challenge, port 443 only) and serves HTTPS.

**What a stranger can reach.** Port 443 (TCP, and UDP for HTTP/3) of `gateway.example.org`:
requests under `/d/...` reach the device listener, where nothing works without a valid device
key, and ten wrong keys lock the stranger's address out for a minute. Every other path answers
404 from Caddy, including key requests (`/enroll`) and `/api/health`.

**What a stranger cannot reach.** Port 80 is closed, so a laptop set to `http://` by mistake
cannot send its key in clear: the connection simply fails. The admin listener is published on
the server's `127.0.0.1:8081` only and never proxied; you reach it through an SSH tunnel.

**What Caddy does.** It waits as long as needed for poolgate's first answer bytes, streams
answers as they come, accepts request bodies up to 64 MiB within 10 minutes, keeps no access
log and removes the device key from its other log lines. It replaces any `X-Forwarded-For` a
client sends with the client's real address, and poolgate trusts Caddy's fixed address
(`EDGE_NET.2`) to read it.

**No rate limiting in Caddy.** The stock Caddy image has no rate limiting: that needs a plugin,
hence a custom build, which this recipe avoids. Only poolgate's own limits (above) apply: the
lockout after ten failed authentications, 64 requests in flight per key, 256 connections per
address and 1024 in all, the body limits. A stranger with no key can still send requests that
are refused one by one. If you want a rate limit per address in front of poolgate, use the
Traefik recipe.

**Steps.**

1. Point the DNS records of `gateway.example.org` (A, and AAAA if the server has IPv6) at the
   server.
2. On the server's firewall, allow only 22/tcp (SSH), 443/tcp and 443/udp. Ports published by
   Docker are not filtered by `ufw` or `firewalld`, which is why this recipe publishes 443 only
   and the admin port on loopback only.
3. Copy the `vps` folder to the server. Create `.env` from `.env.example` and set
   `POOLGATE_DOMAIN` and `ACME_EMAIL`.
4. Check the Caddy configuration:
   `docker compose run --rm caddy caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile`.
5. `docker compose up -d`. `docker compose logs caddy` should report that a certificate was
   obtained. `docker compose logs poolgate` shows the `trusted proxies` line.
6. Open the tunnel from your computer: `ssh -N -L 8081:127.0.0.1:8081 admin@gateway.example.org`,
   and keep it open. Get the admin token (above, run on the server), open
   `http://127.0.0.1:8081` and paste it.
7. In the web UI settings, set the public address to `https://gateway.example.org`.
8. Add accounts by pasting the code the web UI asks for, or, with the tunnel open, from your
   computer: `poolgate login --server http://127.0.0.1:8081 --token-file admin-token.txt`.
9. Create one key per computer and send each its `poolgate setup --url "..."` command (see
   "Adding a computer"). On each computer, run it, then `poolgate doctor`.
10. Check from outside the server:
    - `curl -s -o /dev/null -w '%{http_code}\n' -X POST https://gateway.example.org/enroll` prints
      `404`;
    - `curl -m 5 http://gateway.example.org/` and `curl -m 5 http://gateway.example.org:8081/`
      both fail to connect;
    - a long answer in Claude Code or Codex streams in, word by word;
    - after some traffic, `docker compose logs caddy | grep -cE '/d/[0-9a-f]{10}\.'` prints `0`
      (no device key in Caddy's log).
11. If you move from a home setup, rotate every device key that was ever used over plain HTTP
    outside your home network.

**Remaining risk.**

- Each device key now works from the whole internet. A key that leaks (a laptop, a config
  file, a shell history, a screenshot) can be used from anywhere until you rotate it. Watch the
  usage pages and rotate a key at the first doubt.
- Anyone on the internet can send requests to the device paths. They cannot guess a key, but
  they can load the server.
- The VPS provider can read the server's disk and memory, so it has access to every stored
  credential, unless the master key is kept elsewhere it cannot read.
- Requests to the providers now come from a datacenter address, which may draw their attention.
- The admin channel is plain HTTP inside SSH: check the server's SSH host key the first time
  you connect.

**Upgrade.** As described above. Caddy renews its certificate by itself.

**Backup.** As described above. The `caddy-data` volume holds only the certificate and the ACME
account, which Caddy recreates if they are lost.

## Public server with Caddy, web UI behind client certificates: vps-admin/

The Caddy recipe, plus the web UI on its own host name, for when the SSH tunnel is really not
practical. The web UI is the most valuable target: from it, someone with the admin token can
create device keys and send your prompts to a server of their choice. Only a browser holding a
certificate signed by your own private CA can open a TLS connection to it.

HTTP basic authentication in the proxy is not an option: the web UI already uses the
`Authorization` header for the admin token.

**What a stranger can reach.** The same as in `vps/` on `gateway.example.org`. On
`admin.gateway.example.org`, the TLS handshake fails for any client without a valid
certificate, before any HTTP request is read. A request that names the device host in TLS
cannot reach the admin host.

**What a stranger cannot reach.** Port 80, the admin host without a certificate, and the device
paths or key requests on the admin host. The admin port also stays on the server's
`127.0.0.1:8081` for an SSH tunnel. poolgate trusts Caddy's fixed address on both listeners, so
a lockout after wrong admin tokens hits the browser's own address only.

**Steps.**

1. Do steps 1 and 2 of `vps/`, and add a DNS record for `admin.gateway.example.org`.
2. On a computer you trust (not the server), create a private CA and one client certificate
   per browser that may open the web UI:

   ```sh
   openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
     -subj '/CN=poolgate admin CA' \
     -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' \
     -keyout admin-ca.key -out admin-ca.crt
   openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
     -subj '/CN=laptop-1' -keyout laptop-1.key -out laptop-1.csr
   printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\n' > client.ext
   openssl x509 -req -in laptop-1.csr -CA admin-ca.crt -CAkey admin-ca.key -CAcreateserial \
     -days 365 -extfile client.ext -out laptop-1.crt
   openssl pkcs12 -export -inkey laptop-1.key -in laptop-1.crt -out laptop-1.p12
   ```

   Import `laptop-1.p12` into the browser or the system keychain (if macOS refuses it, add
   `-legacy` to the last command). Keep `admin-ca.key` offline; delete `laptop-1.key` and
   `laptop-1.csr` once imported.
3. Copy the `vps-admin` folder to the server, put `admin-ca.crt` (the certificate only) next to
   `docker-compose.yml`, create `.env` from `.env.example` and set `POOLGATE_DOMAIN`,
   `POOLGATE_ADMIN_DOMAIN` and `ACME_EMAIL`. The certificate must be there before
   the first `docker compose up`: without it, Docker creates an empty folder named
   `admin-ca.crt` and Caddy cannot start. If that happened, run `docker compose down`, remove
   the folder, put the certificate in its place and start again.
4. Check the configuration as in `vps/`, then `docker compose up -d` and read
   `docker compose logs caddy`: a certificate must be obtained for both host names.
5. Open `https://admin.gateway.example.org`. The browser asks for the certificate; without it
   the connection fails. Get the admin token (above) and paste it.
6. In the web UI settings, set the public address to `https://gateway.example.org`.
7. Add accounts by pasting the code. `poolgate login` cannot present a client certificate: use
   it only through an SSH tunnel to `127.0.0.1:8081`, as in `vps/`.
8. Set up the computers and run the checks of `vps/`, plus
   `curl -m 5 https://admin.gateway.example.org/`, which must fail during the TLS handshake.

To revoke a certificate, Caddy here does not read revocation lists: create a new CA, new
client certificates, replace `admin-ca.crt` and run `docker compose restart caddy`. Keep the
client certificates short-lived.

If no certificate is issued for the admin host name, the certificate authority probably could
not complete its check on port 443 there. Look at `docker compose logs caddy`; as a way out,
publish port 80 as well (`"80:80"` in the `caddy` ports) and remove the
`disable_http_challenge` line from the Caddyfile, so the check can use port 80. Redirects stay
disabled, so port 80 then answers only the certificate authority's checks.

**Client certificates on the device host?** This recipe asks for a client certificate on the
web UI only, for browsers. Asking for one on the device host as well is not offered, because
not every client can present one. Claude Code documents `CLAUDE_CODE_CLIENT_CERT`,
`CLAUDE_CODE_CLIENT_KEY` and `CLAUDE_CODE_CLIENT_KEY_PASSPHRASE` for mutual TLS, but its
documentation does not say in so many words that they apply to a gateway set with
`ANTHROPIC_BASE_URL`. The Codex CLI documents no client certificate for model providers at all
(only `CODEX_CA_CERTIFICATE`, a CA bundle to trust). poolgate's own laptop commands (`setup`,
`doctor`) present none either. A device host that requires a client certificate would
therefore shut out Codex and poolgate's own checks.

**Remaining risk.**

- The client certificate is the outer door. A stolen `.p12` file or browser profile opens it,
  and the admin token kept in the browser tab is then the last barrier.
- Caddy sees the admin token in clear, and a mistake in the Caddyfile (removing `client_auth`)
  would put the admin API on the internet. Validate the file after every change, and repeat the
  `curl` check.
- All the risks of `vps/` remain.

**Upgrade and backup.** As in `vps/`. Also keep `admin-ca.key` safe and offline: whoever has
it can sign certificates that open the web UI.

## Traefik: traefik/ and traefik/existing/

Two forms: a self-contained recipe with Traefik v3 and poolgate (`traefik/`), and the pieces
to add poolgate to a Traefik you already run (`traefik/existing/`). Both route only the device
paths, limit the request rate and the requests in flight per client address, stream bodies
and answers, and keep device keys out of every log. They were checked with Traefik 3.8.

**What a stranger can reach.** Port 443 of `gateway.example.org`: requests under `/d/...`
reach the device listener (nothing works without a valid key; ten wrong keys lock the
address out for a minute). More than 10 requests a second on average from one address (bursts
of up to 100 are allowed), or more than 256 unfinished requests at once from one address, get
429 from Traefik before poolgate sees them. IPv6 addresses count by their `/64`.

**What a stranger cannot reach.** Every other host or path matches no router and gets
Traefik's own 404: key requests (`/enroll`), `/api/health`, `/`. Port 80 is not open. The
admin listener is never routed; it is published on the server's `127.0.0.1:8081` for an SSH
tunnel. Traefik's dashboard and API are not enabled, and the Docker socket is not mounted:
Traefik reads its routes from a file.

### Self-contained: traefik/

`docker-compose.yml` runs Traefik and poolgate. Traefik's static configuration is on its
command line, so that Compose fills it in from `.env`; its routes are in `dynamic.yml`, which
reads the host name from `POOLGATE_DOMAIN`.

- **Certificate:** Let's Encrypt through the TLS-ALPN challenge, on port 443 only, stored in the
  `traefik-acme` volume. `ACME_CA_SERVER` in `.env` switches to Let's Encrypt's staging service
  for a first try.
- **Time-outs:** `readTimeout` bounds the whole request, body included, and defaults to 60
  seconds in Traefik, which would cut an upload that takes longer; it is 11 minutes here, above
  poolgate's own 10. It does not bound the answer: a streamed answer longer than it goes
  through. `writeTimeout` is 0, so an answer streams as long as it lasts, and no time limit
  applies to poolgate's first answer bytes. No buffering middleware is used.
- **Client address:** the entry point keeps Traefik's default for forwarded headers: an
  `X-Forwarded-For` sent by a client is replaced with the connection's address. poolgate
  trusts Traefik's fixed address (`EDGE_NET.2`) to read it.
- **Access log:** JSON, in Traefik's output (`docker compose logs traefik`), with only the time,
  duration, client address, method, protocol, router, status and size of each request. Every
  other field, the request path included, is dropped, and so are headers and query parameters.
- **Not covered by Traefik:** it has no time limit on the request head separate from
  `readTimeout`, and no cap on connections per address; poolgate's own limits apply behind it.
- At start Traefik logs a `WARN` that it "can reject some encoded characters in the request
  path". It is expected: poolgate matches the raw path and decodes nothing, so an encoded path
  under `/d/` only ever reaches the device listener, where it is an unknown route.

**Steps.**

1. Do steps 1 and 2 of `vps/` (DNS records, firewall with 22/tcp and 443/tcp only).
2. Copy the `traefik` folder to the server (`docker-compose.yml`, `dynamic.yml`,
   `.env.example`). Create `.env` from `.env.example` and set `POOLGATE_DOMAIN` and
   `ACME_EMAIL`.
3. `docker compose up -d`. `docker compose logs traefik` shows warnings, errors and the access
   log only; no error about the certificate means it was obtained. `docker compose logs poolgate` shows the
   `trusted proxies` line.
4. Continue with steps 6 to 9 of `vps/` (SSH tunnel, admin token, public address, accounts,
   keys).
5. Check from outside the server:
   - `curl -s -o /dev/null -w '%{http_code}\n' -X POST https://gateway.example.org/enroll` and
     `curl -s -o /dev/null -w '%{http_code}\n' https://gateway.example.org/` print `404`;
   - `curl -m 5 http://gateway.example.org/` and `curl -m 5 http://gateway.example.org:8081/`
     both fail to connect;
   - a long answer in Claude Code or Codex streams in, word by word;
   - after some traffic, `docker compose logs traefik | grep -cE '/d/[0-9a-f]{10}\.'` prints `0`, and the
     `ClientHost` of the access log lines shows your computers' public addresses, not a
     `172.x.0.1` address (see the trap below).

### Behind a Traefik you already run: traefik/existing/

`poolgate.yml` is a dynamic configuration for Traefik's file provider: the router, the service,
the two middlewares and a servers transport. Its router has `observability.accessLogs: false`
and `observability.tracing: false`, so its requests never reach the access log or a trace,
whatever your Traefik's settings (this needs Traefik 3.3 or later; 3.2 refuses the file).

Two more routers take any path with the shape of a device key (`/d/`, ten hexadecimal
characters, a dot) that reaches the entry point another way: through the server's IP address,
another host name of your Traefik, or plain HTTP sent to port 443. Without them such a
request goes to whichever router of yours matches it, or to none, and Traefik writes its path,
device key included, to your access log. With them it gets `418` from Traefik itself, reaches
no poolgate and writes no log line. Their priority, 100000, puts them before your own routers,
catch-all routers included, unless one of yours sets a higher priority still. They take
nothing else from your other hosts: a path under `/d/` of another shape stays with your
routers. A third router, commented out in the file, does the same on a plain HTTP entry point
(port 80) if your Traefik has one.
`docker-compose.yml` runs poolgate alone on a Docker network it shares with Traefik.

**Steps.**

1. Create a network for the two, with a subnet and a range for addresses given out
   automatically that leaves the low addresses free:

   ```sh
   docker network create --subnet 172.29.57.0/24 --ip-range 172.29.57.128/25 poolgate-edge
   ```

2. Attach Traefik to it with a fixed address, in Traefik's own compose file:

   ```yaml
   services:
     traefik:
       networks:
         poolgate-edge:
           ipv4_address: 172.29.57.2
         # ...the networks Traefik is already on
   networks:
     poolgate-edge:
       external: true
   ```

3. Check Traefik's static configuration for the HTTPS entry point poolgate will use:
   `transport.respondingTimeouts.readTimeout` must be at least `11m` (the default, 60 seconds,
   cuts any upload that takes longer), `writeTimeout` must stay `0s` (the default), and no
   buffering middleware may be attached to the entry point.
4. Copy `poolgate.yml` where Traefik's file provider reads (enable the file provider if Traefik
   only uses Docker labels, for example `--providers.file.directory=/etc/traefik/dynamic` and a
   mounted folder). Edit the host name (it appears in two rules), the entry point name
   (`websecure`) and the certificate resolver name (`letsencrypt`) to yours.
5. Copy `docker-compose.yml` and `.env.example` of `traefik/existing` to a folder on the
   server, create `.env` and set `POOLGATE_PUBLIC_URL`, `TRAEFIK_NETWORK` and
   `POOLGATE_TRUSTED_PROXIES` (Traefik's fixed address, `172.29.57.2` above). These are the
   few lines a poolgate compose file needs to sit behind an existing Traefik:

   ```yaml
   services:
     poolgate:
       networks:
         - edge
       environment:
         POOLGATE_TRUSTED_PROXIES: 172.29.57.2
   networks:
     edge:
       external: true
       name: poolgate-edge
   ```

6. `docker compose up -d`, then steps 4 and 5 of the self-contained form. For step 5, read
   your own Traefik's access log, and also send a device path another way, for example
   `curl -sk -o /dev/null -w '%{http_code}\n' https://<server IP>/d/0000000000.x/api/hello`:
   it prints `418`, and the access log holds no line for it.

**Trap: an entry point that trusts forwarded headers from anyone.** With
`forwardedHeaders.insecure: true` (or `trustedIPs` that include addresses strangers can send
from), Traefik keeps the `X-Forwarded-For` a client wrote and appends the connection's address
to it. poolgate still finds the real client, since it reads the header from the right, as
long as `forwardedHeaders.notAppendXForwardedFor` stays false. But anything in Traefik that
reads the header counts whatever the client wrote: a `rateLimit` or `inFlightReq` with
`ipStrategy.depth` or `excludedIPs`, and the `ClientHost` of the access log. Keep the
`ipStrategy` of `poolgate.yml` without `depth`: it counts the connection's address, never the
header.

**Trap: Docker hosts where Traefik sees the bridge gateway.** On some hosts (some NAS systems,
rootless Docker, Docker's userland proxy, Docker Desktop), a published port hands every
connection to the container from the bridge gateway (`172.x.0.1`) instead of the client's
address. Traefik's limits per address are then shared by all clients, and poolgate sees one
client. Traefik must sit where it sees real addresses:

- on a `macvlan` network, with an address of its own on your LAN (the router forwards 443 to
  it), and also on `poolgate-edge` with its fixed address, which poolgate trusts. This is the
  clean shape: nothing but Traefik arrives from that address;
- or on the host network (`network_mode: host`). It then reaches poolgate through a port
  poolgate publishes on the host's loopback (`127.0.0.1:8080:8080`, service URL
  `http://127.0.0.1:8080`), and poolgate sees Traefik's connections coming from the bridge
  gateway. Trust that address (the `WARN` about an untrusted `X-Forwarded-For` names it) only
  if no other program on the host that you do not control can connect to poolgate's published
  ports, because each one could then choose the address poolgate sees.

**Remaining risk.** All the risks of `vps/` remain, apart from the rate limit, which Traefik
provides here. A household or an office behind one public address shares the per-address
limits of Traefik and poolgate.

**Upgrade.** As described above; raise `TRAEFIK_IMAGE` now and then. Traefik renews its
certificate by itself.

**Backup.** As described above. The `traefik-acme` volume holds only the certificate and the
ACME account, which Traefik recreates if they are lost.

## A third-party tunnel: cloudflare/

For a server that cannot accept any inbound connection (behind carrier-grade NAT, for example)
and computers that cannot use a VPN. `cloudflared` opens an outbound connection to Cloudflare,
and Cloudflare publishes `https://gateway.example.org` on its network.

> **Who can read the traffic.** Cloudflare terminates TLS on its own servers. It therefore sees
> **every request in clear: each device key (it is in the URL path), every prompt, every file
> sent as context and every answer**, for Claude and for Codex. Its dashboards and security
> logs record request paths, so device keys can end up there, and anyone who gets into your
> Cloudflare account sees the same. Use this recipe only if you accept that, and prefer the
> mesh VPN whenever the computers can run Tailscale.

**What a stranger can reach.** The host name `gateway.example.org` on Cloudflare, with a route
that forwards only paths matching `^/d/` to poolgate's device listener; every other path gets a
404 from `cloudflared`, key requests (`/enroll`) included. Nothing works under `/d/` without a
valid key, and ten wrong keys lock the stranger's address out for a minute.

**What a stranger cannot reach.** No port on the server or the router. The admin port is
published on the host only (`POOLGATE_ADMIN_BIND`, default `127.0.0.1`) and must never be routed
through the tunnel.

**Client addresses.** Cloudflare puts the address of whoever connected to it at the end of
`X-Forwarded-For`, and `cloudflared` passes the header on; poolgate trusts `cloudflared`'s fixed
address (`EDGE_NET.2`) to read it. If you turn on Cloudflare's option that removes visitor IP
headers, poolgate sees every laptop as `cloudflared` again, with the shared lockout described
under "Client addresses and trusted proxies".

**Steps.**

1. Add your domain to Cloudflare.
2. In the Cloudflare dashboard, go to **Networking > Tunnels**, select **Create a tunnel**, give
   it a name and copy its token (the long value after `--token` in the install command shown).
3. Open the tunnel, then **Routes > Add route > Published application**: subdomain `gateway`,
   domain `example.org`, path `^/d/`, service URL `http://poolgate:8080`. Add no other route.
4. On the server, copy the `cloudflare` folder, create `.env` from `.env.example`, set
   `CLOUDFLARE_TUNNEL_TOKEN` and `POOLGATE_DOMAIN`, then `chmod 600 .env`.
5. `docker compose up -d`. The tunnel shows as healthy in the dashboard.
6. Get the admin token (above). Open the web UI on the server at `http://127.0.0.1:8081`, from
   another computer through `ssh -N -L 8081:127.0.0.1:8081 admin@192.168.1.10`, or on the home
   network after setting `POOLGATE_ADMIN_BIND` to the server's LAN address.
7. In the web UI settings, set the public address to `https://gateway.example.org`.
8. Create one key per computer and send each its `poolgate setup --url "..."` command (see
   "Adding a computer"); then `poolgate doctor` on it.
9. Check: `curl -s -o /dev/null -w '%{http_code}\n' -X POST https://gateway.example.org/enroll` and
   `curl -s -o /dev/null -w '%{http_code}\n' https://gateway.example.org/` both print `404`. If
   they do not, fix the tunnel's routes before going further.

**Remaining risk.**

- Cloudflare reads all traffic, as stated above.
- Cloudflare adds headers of its own to each request (`cf-connecting-ip`, `cf-ipcountry` and
  others). poolgate removes them, and `X-Forwarded-For`, before forwarding a request to a
  provider, so the providers do not see the laptops' addresses through them.
- Cloudflare waits about 100 seconds for the first bytes of an answer, then answers with error
  524. poolgate can take longer when an upstream is slow or when it moves a request to another
  account, so some requests fail where they would succeed with the other recipes.
- Each device key works from the whole internet, and all the risks of `vps/` remain.

Tailscale Funnel is another way to publish a server without opening ports. Its TLS ends on your
own machine, so Tailscale relays the traffic without reading it. It is not covered here: check
that answers stream correctly before relying on it, and serve only the device paths.

**Upgrade.** As described above. Raise `CLOUDFLARED_IMAGE` regularly: Cloudflare supports each
`cloudflared` release for a limited time only.

**Backup.** As described above. The tunnel itself lives in your Cloudflare account; if the
token leaks, rotate it in the dashboard and update `.env`.
