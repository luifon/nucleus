# Logins dashboard (ADR-045)

The logins dashboard is the Nucleus dashboard run as its own OS user. It
serves only the logins page (the live login view, the broker lock and the
optional unlock), only on a Unix socket that the tailnet proxy connects to,
and confirms with its own TOTP secret. The workspace user's dashboard stays
as it is and is never a broker dashboard. Background and the security
argument: `docs/ADR-045-implementation-notes.md`, Part 7 and "Logins
dashboard deployment".

| File | What |
|---|---|
| `deploy-logins-dashboard.sh` | the deployment, a dry run unless `--apply` (root); `--render DIR` writes the rendered files only |
| `logins-dashboard.plist.example` | the LaunchDaemon (macOS), run as the dashboard user |
| `logins-dashboard.service.example` | the system unit (Linux) |
| `logins-dashboard.toml.example` | its `nucleus.toml`: `[approvals.dashboard]` only |

These templates are not under `tools/launchd/`: that installer loads every
template there as a LaunchAgent of the workspace user, which could then edit
it.

## Order

1. The broker is set up (its OS user, the `_nucleus-broker-clients` group,
   the root-owned binary at `/usr/local/libexec/nucleus/nucleus`).
2. Build the page: `cd nucleus-dashboard/web && npm run build`.
3. Read the plan: `tools/broker/deploy-logins-dashboard.sh --uid <n> --gid <n>`.
4. Run it: `sudo tools/broker/deploy-logins-dashboard.sh --apply --uid <n> --gid <n>`.
   The `totp` step prints an `otpauth://` URI: add it to the authenticator
   as a new entry.
5. Add the printed `[dashboard]` section to `/etc/nucleus-broker/allowlist.toml`
   and restart the broker.
6. Set `NUCLEUS_LOGINS_PUBLIC_URL` (and `NUCLEUS_LOGINS_DASHBOARD_SOCKET` on
   Linux) in the workspace `.env`, run `tools/caddy/install.sh`, and reload
   Caddy.
7. From the phone or another computer on the tailnet, open
   `$NUCLEUS_LOGINS_PUBLIC_URL/logins`. From the machine itself every broker
   route answers `not_through_proxy`.

`sudo tools/broker/deploy-logins-dashboard.sh --apply uninstall` stops it and
removes the daemon, the page copy and the configuration folder; the user and
its state folder (the TOTP secret) stay.

## Paths (defaults)

| | macOS | Linux |
|---|---|---|
| user | `_nucleus-dashboard` | `nucleus-dashboard` |
| configuration (root, 0755; `nucleus.toml` 0644) | `/etc/nucleus-logins-dashboard` | same |
| state (the user, 0700): `run/proxy.sock`, `totp/`; on macOS `dashboard.log` is in `--log-dir` (root, 0755) | `/var/db/nucleus-logins-dashboard` | `/var/lib/nucleus-logins-dashboard` |
| page copy (root) | `/usr/local/share/nucleus/logins-dashboard-web` | same |
| daemon | `/Library/LaunchDaemons/<prefix>.nucleus-logins-dashboard.plist` | `/etc/systemd/system/nucleus-logins-dashboard.service` |

Tests: `tools/tests/test-deploy-logins-dashboard.sh` (render on both
platforms, the dry run, refused values; nothing is installed).
