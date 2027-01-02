# Caddy — private TLS for the dashboard at its real hostname (ADR-011)

The setup below is the Mac's (a Caddy of Nucleus's own, as a LaunchDaemon).
On the homelab the dashboard joins the existing system Caddy instead: see
"The homelab" at the end.

Tailscale Serve can only issue certs for the ugly `*.ts.net` name. To reach
the dashboard at `$NUCLEUS_PUBLIC_URL`'s hostname **privately** (listed
devices of the tailnet only, no login), Caddy terminates TLS for that hostname using a Let's Encrypt cert
obtained via the ACME **DNS-01** challenge, and reverse-proxies to
`localhost:8092`.

Why this shape:

- **DNS-01** means the host never needs public `:80`/`:443` inbound to prove
  domain ownership — it proves it by writing a TXT record via the Cloudflare
  API. Required here because the host lives on a CGNAT tailnet IP.
- The public DNS A record for the hostname points at the host's **tailnet IP**
  (`100.x`), which is unroutable off-tailnet. Caddy `bind`s only that IP. So
  on-tailnet devices reach it; everything else times out.
- No cloudflared in the path for this hostname (its route is removed); no
  login gate.
- Tailnet membership alone is not enough: each site answers only the devices
  listed in `NUCLEUS_CADDY_ALLOWED_DEVICES` (next section).

## The device rule

`install.sh` puts the same rule into every site, the dashboard's and those of
`NUCLEUS_EXTRA_TAILNET_SERVICES`, on macOS and on Linux (there in the snippet
that every site imports):

```
@other_device not remote_ip <own address> <listed addresses>
respond @other_device "Access denied: this device is not allowed here." 403
```

`NUCLEUS_CADDY_ALLOWED_DEVICES` in `.env` is the list: IPv4 addresses or
ranges (`a.b.c.d/n`), separated by commas or spaces (with spaces, in quotes).
The machine's own address, the one the sites `bind`, is always in the rule.

- **Required.** With a site configured and the setting missing or empty,
  `install.sh` writes nothing, says so in one line on standard error and ends
  with exit 2, in every mode. A run of `tools/launchd/install.sh` that
  includes Caddy then stops too and changes nothing. With no site configured
  `install.sh` ends with exit 3, whatever the setting is.
- **A wrong value** (an IPv6 address, a number over 255, a range over `/32`,
  `/0`, anything that is not an address) ends the same way, and the line names
  the value. The sites listen on IPv4 only.
- **`any`** as the only value makes no rule: every device that the tailnet
  policy lets through gets an answer.

### Change the list

Change the setting in `.env`, then write the files again **and** load them.
`./tools/caddy/install.sh` without `--apply` only writes files: the running
Caddy keeps its old list until it loads the new file. Run the commands from
the workspace root.

**On a Mac**, the commands depend on who wrote the files. Look for the marker
line of `tools/launchd/install.sh`:

```bash
grep nucleus-instance tools/caddy/Caddyfile
```

- **No line: set up by hand**, as in "Setup" below. Write the file, then load
  it into the running Caddy:

  ```bash
  ./tools/caddy/install.sh
  ~/.local/bin/caddy reload --config tools/caddy/Caddyfile --adapter caddyfile
  ```

  The reload needs no `sudo` and no restart: it sends the file to Caddy's
  admin address, `localhost:2019`, and the plist does not change. The running
  Caddy fills in `{env.CF_API_TOKEN}` from its own environment, so the shell
  needs no token. When Caddy refuses the file, it keeps the old configuration.
  `./tools/launchd/install.sh caddy` is not for this case: it refuses files
  without its marker as unowned and changes nothing.
- **A line `# nucleus-instance: <prefix>`: managed by
  `tools/launchd/install.sh`.** It writes both files with the marker and
  restarts Caddy (it asks for `sudo`):

  ```bash
  ./tools/launchd/install.sh caddy
  ```

  Do not run `./tools/caddy/install.sh` itself here, except with `--dry-run`:
  it writes the `Caddyfile` without the marker, and `tools/launchd/install.sh`
  then refuses it.

**On Linux** one command writes the site file, checks the whole configuration
and reloads the system Caddy:

```bash
sudo ./tools/caddy/install.sh --apply
```

A device that is removed from the tailnet and joins it again can have another
address.

### What the rule does not cover

Caddy itself still gives two answers to other devices, without any content of
a site: the redirect from `http://` to `https://` (on macOS, where this Caddy
makes it), and an empty page for a host name that it does not serve.

## Files

| Committed template            | Generated (gitignored)            |
|-------------------------------|-----------------------------------|
| `Caddyfile.example`           | `Caddyfile`                       |
| `caddy.plist.example`         | `<prefix>.caddy.plist`            |
| (Linux, built by `install.sh`) | `nucleus.caddy` (for `/etc/caddy/conf.d/`) |

The Caddy binary is a custom build that includes the `caddy-dns/cloudflare`
module (the stock/brew build does not). Fetch it from
`https://caddyserver.com/download` with that plugin selected, or
`xcaddy build --with github.com/caddy-dns/cloudflare`, and place it at
`~/.local/bin/caddy`.

## Setup

```bash
# 1. Mint a Cloudflare API token: dashboard → My Profile → API Tokens →
#    "Edit zone DNS" template, scoped to your zone. Put it in .env:
#      CF_API_TOKEN=...
#
# 2. List the devices that may open the sites in .env ("The device rule"):
#      NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.11,100.64.0.12
#
# 3. Generate the real Caddyfile + plist from the templates.
./tools/caddy/install.sh

# 4. Load the LaunchDaemon (needs sudo — Caddy binds :443; runs as root).
#    install.sh prints the exact sudo lines.

# 5. Point the hostname's public DNS at the tailnet IP, DNS-only (grey
#    cloud). Done via the Cloudflare API with the same token, or by hand.
```

Certs live in `tools/caddy/data/` (gitignored); Caddy auto-renews them.
Logs: `memory/caddy.log`.

## The homelab (ADR-047 final state)

In the final layout the homelab serves the dashboard and the Mac does not.
The homelab runs **no Caddy of Nucleus's own**: its system Caddy
(`caddy.service`, the custom build with `caddy-dns/cloudflare` at
`/usr/local/bin/caddy`, admin API on `localhost:2019`, the token in its own
`EnvironmentFile`) already binds the tailnet address on `:80`/`:443` and
serves every `/etc/caddy/conf.d/*.caddy` file that `/etc/caddy/Caddyfile`
imports. A second Caddy would fight it for `:443`, so `install.sh` on Linux
renders one more site file for that directory instead, `nucleus.caddy`:

- its own snippet, `(nucleus_tailnet)`: `bind <tailnet address>`, the device
  rule and `tls { dns cloudflare {env.CF_API_TOKEN} resolvers 1.1.1.1 }`
  (`bind` and `tls` have the same shape as in the existing tailnet group; a
  snippet name is global across the imported files, so it cannot reuse that
  group's name);
- the dashboard site, `reverse_proxy 127.0.0.1:8092` (the same upstream as
  `Caddyfile.example`; `NUCLEUS_DASHBOARD_PORT` overrides it);
- the `NUCLEUS_EXTRA_TAILNET_SERVICES` sites;
- no `http://` block: plain HTTP on the tailnet address belongs to the
  existing tailnet group's redirect, and a second one would collide.

```bash
# On the homelab, as the worker user: render into tools/caddy/nucleus.caddy.
./tools/caddy/install.sh
./tools/caddy/install.sh --dry-run        # the file it would write or replace (conf.d is world-readable)
sudo ./tools/caddy/install.sh --apply     # install, validate, reload
curl -sI --resolve <host>:443:<homelab tailnet IP> https://<host>/   # before the DNS moves

# Move the record (dry run first; prints the rollback):
./tools/caddy/dns-point.sh --to <homelab tailnet IP>
./tools/caddy/dns-point.sh --to <homelab tailnet IP> --apply
```

`--apply` (root only) writes `/etc/caddy/conf.d/nucleus.caddy` root:root
0644 (staged as a hidden `.nucleus.caddy.new`, which the `*.caddy` import
never reads, then renamed), runs `caddy validate --config
/etc/caddy/Caddyfile --adapter caddyfile` on the whole configuration (with
the service's token file loaded and a throwaway data folder), and reloads
through the admin API (`caddy reload` with the custom binary). A failed
validation or reload puts the previous `nucleus.caddy` back, or removes the
new one, and changes nothing else; a failed reload leaves the running
configuration as it was. The same content again writes and reloads
nothing. It refuses when the Caddyfile does not import `conf.d/*.caddy`,
and (render and apply alike) when another site file in `conf.d` names the
dashboard's host. The token never passes through the script on Linux.

The reload goes through the admin API with the same custom binary that ran
the validation, so it does not depend on the unit's `ExecReload`.
`systemctl reload caddy` also works on a machine whose unit (or a drop-in
override of it) points `ExecReload` at the custom binary; no change to the
unit is needed for this installer.

**The dashboard stays tailnet-only (ADR-011).** No cloudflared route is
added for it. The homelab's tunnel delivers its public hostnames to the same
system Caddy on `127.0.0.1:8480` (plain HTTP, TLS ends at Cloudflare); that
listener must never get a dashboard site, and the installer refuses while
any other `conf.d` file names the dashboard's host.

Rollback: `sudo rm /etc/caddy/conf.d/nucleus.caddy && sudo
/usr/local/bin/caddy reload --config /etc/caddy/Caddyfile --adapter
caddyfile`, and `dns-point.sh` back to the Mac's address.

Every node with `NUCLEUS_PUBLIC_URL` serves its own dashboard, including
workers. Without that URL it serves only independently configured sites;
with no site configured it exits 3 and keeps the existing configuration and service; explicit uninstall is required to remove them.
