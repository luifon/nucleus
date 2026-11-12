#!/usr/bin/env bash
# Render the Caddy perimeter for the Nucleus dashboard (ADR-011): the sites
# bind only this machine's tailnet address and get their certificates through
# the Cloudflare DNS-01 challenge.
#
# Usage:
#   ./tools/caddy/install.sh                 # render (both systems)
#   sudo ./tools/caddy/install.sh --apply    # Linux: install the site file into
#                                            # the system Caddy and reload it
#   ./tools/caddy/install.sh --dry-run       # list every write and delete,
#                                            # change nothing (ADR-041)
#
# macOS: a Caddy of Nucleus's own, as a LaunchDaemon. The output is the
# Caddyfile and <prefix>.caddy.plist (from Caddyfile.example and
# caddy.plist.example); tools/launchd/install.sh loads them.
#
# Linux (the homelab as the control plane, ADR-047): no Caddy of Nucleus's
# own. The machine's system Caddy (caddy.service, admin API on
# localhost:2019) already binds the tailnet address on :80/:443 and serves
# every <conf.d>/*.caddy file its Caddyfile imports. The output is one site
# file, nucleus.caddy, for that directory. Without --apply it is rendered
# into tools/caddy/nucleus.caddy and the root step is printed. --apply (as
# root) writes it into <conf.d> (root:root 0644), validates the whole
# configuration (`caddy validate`, with the service's token file loaded),
# and reloads the running Caddy through its admin API (`caddy reload` with
# the same custom binary that validated it, whatever the unit's ExecReload
# says; `systemctl reload caddy` works too where the unit's ExecReload runs
# that binary). When the
# validation or the reload fails, the previous nucleus.caddy is put back (or
# the new one removed) and nothing else changes; a failed reload leaves the
# running configuration as it was. The token is never handled here: the
# service reads it from its own environment file.
#
# Every file in the workspace is built as <name>.new (or in a temporary
# folder) and moved into place only when the whole run succeeded: a run that
# fails leaves the old files as they were.
#
# Requires in .env (or the environment):
#   NUCLEUS_PUBLIC_URL   — e.g. https://nucleus.<yourdomain> (not on a node)
#   CF_API_TOKEN         — macOS only: Cloudflare token with Zone:DNS:Edit
# Optional:
#   NUCLEUS_MACHINE_ROLE — control (default when empty) or node (ADR-047), from
#     the environment or .env; set in both with different values, the script
#     exits 2. A node serves no dashboard site; its Caddy stays only for the
#     sites it still serves: NUCLEUS_EXTRA_TAILNET_SERVICES and the logins
#     dashboard (NUCLEUS_LOGINS_PUBLIC_URL; browser logins are a Mac
#     capability). A node with neither gets no Caddyfile: an existing one is
#     deleted (--dry-run only lists it) and the script exits 3, which
#     tools/launchd/install.sh reads as "remove this machine's Caddy". Any
#     other role value exits 2. A URL without a host, or a logins host equal
#     to the dashboard host or an extra service's host, exits 2 and changes
#     nothing.
#   NUCLEUS_LAUNCHD_PREFIX (default dev.nucleus)
#   NUCLEUS_EXTRA_TAILNET_SERVICES — extra host=port services to front on the
#     tailnet, same perimeter as nucleus (comma/space/newline separated)
#   NUCLEUS_LOGINS_PUBLIC_URL — the ADR-045 logins dashboard's URL; its site
#     proxies to NUCLEUS_LOGINS_DASHBOARD_SOCKET (default
#     /var/db/nucleus-logins-dashboard/run/proxy.sock). On Linux the site is
#     written only when NUCLEUS_LOGINS_DASHBOARD_SOCKET is set too: that is
#     how this machine says it runs the logins dashboard. Without it the URL
#     only builds links and the site stays with the machine that runs it.
#   Linux paths (tests point them at temporary folders and fakes):
#     NUCLEUS_CADDY_CONF_D     the imported site folder [/etc/caddy/conf.d]
#     NUCLEUS_CADDY_CONFIG     the system Caddyfile [/etc/caddy/Caddyfile]
#     NUCLEUS_CADDY_BIN        the Caddy with caddy-dns/cloudflare [/usr/local/bin/caddy]
#     NUCLEUS_CADDY_ENV_FILE   the service's token file [/etc/caddy/cloudflare.env]
#     NUCLEUS_DASHBOARD_PORT   the dashboard's local port [8092, as Caddyfile.example]
#
# Output (gitignored):
#   tools/caddy/Caddyfile, tools/caddy/<prefix>.caddy.plist   (macOS)
#   tools/caddy/nucleus.caddy                                 (Linux)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

apply=0 dry_run=0
case "${1:-}" in
  "") ;;
  --apply) apply=1 ;;
  --dry-run) dry_run=1 ;;
  *) echo "usage: $0 [--apply|--dry-run]" >&2; exit 2 ;;
esac

# The role may come from the environment or from .env (review round 2 N6:
# .env was sourced last, so an empty value there replaced `node` from the
# environment). A value set in both must agree.
env_role="${NUCLEUS_MACHINE_ROLE:-}"
if [ -f "$WORKSPACE_ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$WORKSPACE_ROOT/.env"
  set +a
fi
file_role="${NUCLEUS_MACHINE_ROLE:-}"
if [ -n "$env_role" ] && [ -n "$file_role" ] && [ "$env_role" != "$file_role" ]; then
  echo "NUCLEUS_MACHINE_ROLE is '$env_role' in the environment and '$file_role' in .env; set one" >&2
  exit 2
fi
ROLE="${env_role:-$file_role}"
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"

host_from_url() { echo "${1:-}" | sed -E 's#^[a-z]+://##; s#/.*$##'; }
# A URL that is set must have a host: `https://` alone is refused, never
# read as "no site" (review round 2 N6).
url_host() {
  local name="$1" value="$2" host
  [ -n "$value" ] || return 0
  host="$(host_from_url "$value")"
  if [ -z "$host" ]; then
    echo "$name is set but has no host: '$value'" >&2
    return 1
  fi
  printf '%s' "$host"
}

# ADR-047: the machine's role. A node serves no dashboard site.
case "$ROLE" in
  ""|control) SERVE_DASHBOARD=1 ;;
  node) SERVE_DASHBOARD=0 ;;
  *) echo "NUCLEUS_MACHINE_ROLE must be control or node, not '$ROLE'" >&2; exit 2 ;;
esac

# The logins dashboard (ADR-045) is a site of its own: browser logins are a
# Mac capability, so a node that is the Mac keeps it. On Linux the site
# needs the socket named explicitly (see the header).
LOGINS_HOSTNAME="$(url_host NUCLEUS_LOGINS_PUBLIC_URL "${NUCLEUS_LOGINS_PUBLIC_URL:-}")" || exit 2
NUCLEUS_HOSTNAME="$(url_host NUCLEUS_PUBLIC_URL "${NUCLEUS_PUBLIC_URL:-}")" || exit 2
if [ "$OS" = Linux ] && [ -n "$LOGINS_HOSTNAME" ] && [ -z "${NUCLEUS_LOGINS_DASHBOARD_SOCKET:-}" ]; then
  echo "note: NUCLEUS_LOGINS_PUBLIC_URL is set but NUCLEUS_LOGINS_DASHBOARD_SOCKET is not: the logins dashboard does not run here, so no logins site"
  LOGINS_HOSTNAME=""
fi

if [ "$OS" = Linux ]; then
  OUT_FILE="$SCRIPT_DIR/nucleus.caddy"
else
  OUT_FILE="$SCRIPT_DIR/Caddyfile"
fi
CONF_D="${NUCLEUS_CADDY_CONF_D:-/etc/caddy/conf.d}"
SITE_FILE="$CONF_D/nucleus.caddy"

# A node with nothing to serve: no Caddyfile; an existing one is deleted
# (listed first) and exit 3 tells tools/launchd/install.sh to remove this
# machine's Caddy. --dry-run lists it and deletes nothing. On Linux the
# installed site file is listed with the root steps that remove it.
if [ "$SERVE_DASHBOARD" -eq 0 ] && [ -z "${NUCLEUS_EXTRA_TAILNET_SERVICES:-}" ] && [ -z "$LOGINS_HOSTNAME" ]; then
  if [ -e "$OUT_FILE" ]; then
    if [ "$dry_run" -eq 1 ]; then
      echo "would delete $OUT_FILE (this node serves no site):"
    else
      echo "deleting $OUT_FILE (this node serves no site):"
    fi
    sed 's/^/  /' "$OUT_FILE"
    [ "$dry_run" -eq 1 ] || rm -f "$OUT_FILE"
  fi
  if [ "$OS" = Linux ] && [ -e "$SITE_FILE" ]; then
    echo "the system Caddy still serves $SITE_FILE; remove it as root:"
    echo "  sudo rm $SITE_FILE && sudo ${NUCLEUS_CADDY_BIN:-/usr/local/bin/caddy} reload --config ${NUCLEUS_CADDY_CONFIG:-/etc/caddy/Caddyfile} --adapter caddyfile"
  fi
  echo "role node with no site to serve: no $(basename "$OUT_FILE") (exit 3: remove this machine's Caddy)"
  exit 3
fi

# NUCLEUS_TAILNET_IP overrides the lookup (tests; a machine with several
# tailnet addresses).
TAILNET_IP="${NUCLEUS_TAILNET_IP:-$(tailscale ip -4 2>/dev/null | head -1 || true)}"
PREFIX="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"

if [ "$SERVE_DASHBOARD" -eq 1 ]; then
  : "${NUCLEUS_HOSTNAME:?NUCLEUS_PUBLIC_URL not set in .env}"
fi
: "${TAILNET_IP:?could not read tailnet IP — is 'tailscale up' done?}"
if [ "$OS" != Linux ]; then
  : "${CF_API_TOKEN:?CF_API_TOKEN not set (Cloudflare token, Zone:DNS:Edit)}"
fi

# Every check before any file is built: a failed run changes nothing.
LOGINS_SOCKET="${NUCLEUS_LOGINS_DASHBOARD_SOCKET:-/var/db/nucleus-logins-dashboard/run/proxy.sock}"
if [ -n "$LOGINS_HOSTNAME" ]; then
  case "$LOGINS_SOCKET" in
    /*) ;;
    *) echo "NUCLEUS_LOGINS_DASHBOARD_SOCKET must be an absolute path" >&2; exit 1 ;;
  esac
  if [ "$SERVE_DASHBOARD" -eq 1 ] && [ "$LOGINS_HOSTNAME" = "$NUCLEUS_HOSTNAME" ]; then
    echo "NUCLEUS_LOGINS_PUBLIC_URL and NUCLEUS_PUBLIC_URL name the same host ($LOGINS_HOSTNAME); Caddy refuses two sites for one host" >&2
    exit 2
  fi
fi
extra="${NUCLEUS_EXTRA_TAILNET_SERVICES:-}"
for entry in ${extra//,/ }; do
  host="${entry%%=*}"
  [ -n "$host" ] || continue
  if [ "$host" = "$LOGINS_HOSTNAME" ] || { [ "$SERVE_DASHBOARD" -eq 1 ] && [ "$host" = "$NUCLEUS_HOSTNAME" ]; }; then
    echo "NUCLEUS_EXTRA_TAILNET_SERVICES names $host, which another site already uses" >&2
    exit 2
  fi
done

# ── Linux: one site file for the system Caddy ─────────────────────────────
if [ "$OS" = Linux ]; then
  CADDY_CONFIG="${NUCLEUS_CADDY_CONFIG:-/etc/caddy/Caddyfile}"
  CADDY_BIN="${NUCLEUS_CADDY_BIN:-/usr/local/bin/caddy}"
  CADDY_ENV_FILE="${NUCLEUS_CADDY_ENV_FILE:-/etc/caddy/cloudflare.env}"
  DASHBOARD_PORT="${NUCLEUS_DASHBOARD_PORT:-8092}"
  case "$DASHBOARD_PORT" in
    ''|*[!0-9]*) echo "NUCLEUS_DASHBOARD_PORT must be a port number, not '$DASHBOARD_PORT'" >&2; exit 2 ;;
  esac

  # ADR-011: the dashboard is tailnet-only. Another site file that names
  # its host (a tunnel group on the loopback, for one) would serve it
  # somewhere else too, without any conflict Caddy could see.
  if [ "$SERVE_DASHBOARD" -eq 1 ] && [ -d "$CONF_D" ]; then
    for f in "$CONF_D"/*.caddy; do
      [ -f "$f" ] && [ "$f" != "$SITE_FILE" ] || continue
      if grep -v '^[[:space:]]*#' "$f" | grep -qF "$NUCLEUS_HOSTNAME"; then
        echo "$f names $NUCLEUS_HOSTNAME: the dashboard must have no site but nucleus.caddy (ADR-011, tailnet only); remove it there first" >&2
        exit 2
      fi
    done
  fi

  WORK="$(mktemp -d "${TMPDIR:-/tmp}/nucleus-caddy.XXXXXX")"
  STAGED="$CONF_D/.nucleus.caddy.new"   # hidden and not *.caddy: never imported
  staged_by_us=0
  cleanup_linux() {
    rm -rf "$WORK"
    if [ "$staged_by_us" -eq 1 ]; then rm -f "$STAGED"; fi
    rm -f "$OUT_FILE.new"
  }
  trap cleanup_linux EXIT
  NEW="$WORK/nucleus.caddy"

  site() {  # host upstream
    printf '\n%s {\n\timport nucleus_tailnet\n\treverse_proxy %s\n}\n' "$1" "$2"
  }
  {
    cat <<HEAD
# Nucleus sites on the tailnet (ADR-011, ADR-047). Generated by
# tools/caddy/install.sh: do not edit, run the script again.
# Every site binds only the tailnet address; certificates come through the
# Cloudflare DNS-01 challenge with the service's CF_API_TOKEN. No public
# route (no tunnel site) ever names these hosts, and no http:// block is
# here: plain HTTP on the tailnet address is the existing tailnet group's.
(nucleus_tailnet) {
	bind $TAILNET_IP
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}
}
HEAD
    if [ "$SERVE_DASHBOARD" -eq 1 ]; then
      site "$NUCLEUS_HOSTNAME" "127.0.0.1:$DASHBOARD_PORT"
    fi
    for entry in ${extra//,/ }; do
      host="${entry%%=*}" port="${entry##*=}"
      if [ -z "$host" ] || [ -z "$port" ] || [ "$host" = "$entry" ]; then
        echo "skipping malformed NUCLEUS_EXTRA_TAILNET_SERVICES entry '$entry' (want host=port)" >&2
        continue
      fi
      site "$host" "127.0.0.1:$port"
      echo "  + extra tailnet service $host -> 127.0.0.1:$port" >&2
    done
    # The ADR-045 logins dashboard: no trusted_proxies, so Caddy writes
    # X-Forwarded-For itself. The caddy user must be allowed on the socket
    # (deploy-logins-dashboard.sh --proxy-uids).
    if [ -n "$LOGINS_HOSTNAME" ]; then
      site "$LOGINS_HOSTNAME" "unix/$LOGINS_SOCKET"
      echo "  + logins dashboard $LOGINS_HOSTNAME -> unix/$LOGINS_SOCKET" >&2
    fi
  } > "$NEW"

  reload_cmd="$CADDY_BIN reload --config $CADDY_CONFIG --adapter caddyfile"
  validate_cmd="$CADDY_BIN validate --config $CADDY_CONFIG --adapter caddyfile"

  if [ "$dry_run" -eq 1 ]; then
    if [ -e "$OUT_FILE" ]; then echo "would replace $OUT_FILE with:"; else echo "would write $OUT_FILE:"; fi
    sed 's/^/  /' "$NEW"
    echo "with --apply (as root), instead of the workspace copy:"
    if [ -e "$SITE_FILE" ]; then
      if cmp -s "$NEW" "$SITE_FILE"; then
        echo "  $SITE_FILE is already this content: nothing to write or reload"
      else
        echo "  would replace $SITE_FILE (root:root 0644), which now holds:"
        sed 's/^/    /' "$SITE_FILE"
      fi
    else
      echo "  would write $SITE_FILE (root:root 0644)"
    fi
    echo "  then: $validate_cmd   (on failure the previous file is put back)"
    echo "  then: $reload_cmd   (the admin API)"
    echo "dry run: nothing was written or deleted"
    exit 0
  fi

  if [ "$apply" -eq 0 ]; then
    cp "$NEW" "$OUT_FILE.new"
    mv -f "$OUT_FILE.new" "$OUT_FILE"
    if [ "$SERVE_DASHBOARD" -eq 1 ]; then
      echo "wrote $OUT_FILE (host=$NUCLEUS_HOSTNAME, bind=$TAILNET_IP, for $SITE_FILE)"
    else
      echo "wrote $OUT_FILE (role node: no dashboard site, bind=$TAILNET_IP, for $SITE_FILE)"
    fi
    echo
    echo "next, as root (installs it, validates the whole configuration, reloads the system Caddy):"
    echo "  $0 --dry-run         # shows the file it would write or replace (no root needed)"
    echo "  sudo $0 --apply"
    exit 0
  fi

  # --apply: root, the system Caddy's files.
  if [ "$(id -u)" != 0 ]; then
    echo "--apply writes $SITE_FILE: run it as root (sudo $0 --apply)" >&2
    exit 1
  fi
  [ -x "$CADDY_BIN" ] || { echo "$CADDY_BIN is missing (the build with caddy-dns/cloudflare)" >&2; exit 1; }
  [ -d "$CONF_D" ] || { echo "$CONF_D is missing: is the system Caddy set up?" >&2; exit 1; }
  [ -f "$CADDY_CONFIG" ] || { echo "$CADDY_CONFIG is missing: is the system Caddy set up?" >&2; exit 1; }
  if ! grep -qE "^[[:space:]]*import[[:space:]]+$CONF_D/\*\.caddy[[:space:]]*$" "$CADDY_CONFIG"; then
    echo "$CADDY_CONFIG does not import $CONF_D/*.caddy: nucleus.caddy would never be served" >&2
    exit 1
  fi

  had_prev=0
  if [ -e "$SITE_FILE" ]; then
    if cmp -s "$NEW" "$SITE_FILE"; then
      echo "$SITE_FILE is already this content: nothing written, nothing reloaded"
      exit 0
    fi
    cp -p "$SITE_FILE" "$WORK/previous.caddy"
    had_prev=1
    echo "replacing $SITE_FILE, which held:"
    sed 's/^/  /' "$SITE_FILE"
  fi

  put_in_place() {  # source file → $SITE_FILE, atomically, root:root 0644
    staged_by_us=1
    cp "$1" "$STAGED"
    chmod 644 "$STAGED"
    chown root:root "$STAGED"
    mv -f "$STAGED" "$SITE_FILE"
    staged_by_us=0
  }
  restore() {
    if [ "$had_prev" -eq 1 ]; then
      staged_by_us=1
      cp -p "$WORK/previous.caddy" "$STAGED"
      mv -f "$STAGED" "$SITE_FILE"
      staged_by_us=0
      echo "put the previous $SITE_FILE back" >&2
    else
      rm -f "$SITE_FILE"
      echo "removed the new $SITE_FILE" >&2
    fi
  }
  # The validation provisions the DNS module, which needs the token: load
  # the service's own token file in a subshell, and give Caddy a temporary
  # data folder so the check leaves no state behind.
  validate() {
    (
      if [ -f "$CADDY_ENV_FILE" ]; then
        set -a
        # shellcheck disable=SC1090
        . "$CADDY_ENV_FILE"
        set +a
      fi
      export XDG_DATA_HOME="$WORK/data" XDG_CONFIG_HOME="$WORK/config"
      exec "$CADDY_BIN" validate --config "$CADDY_CONFIG" --adapter caddyfile
    )
  }

  put_in_place "$NEW"
  echo "wrote $SITE_FILE (root:root 0644)"
  echo "+ $validate_cmd"
  if ! validate; then
    echo "the configuration with the new nucleus.caddy is not valid; nothing reloaded" >&2
    restore
    exit 1
  fi
  echo "+ $reload_cmd"
  if ! "$CADDY_BIN" reload --config "$CADDY_CONFIG" --adapter caddyfile; then
    echo "the reload failed; the running configuration is unchanged" >&2
    restore
    exit 1
  fi
  site="${NUCLEUS_HOSTNAME:-${LOGINS_HOSTNAME:-}}"
  if [ "$SERVE_DASHBOARD" -eq 1 ] || [ -n "$site" ]; then
    echo "reloaded the system Caddy; check: curl -sI --resolve $site:443:$TAILNET_IP https://$site/"
  else
    echo "reloaded the system Caddy"
  fi
  exit 0
fi

# ── macOS: a Caddyfile and LaunchDaemon of Nucleus's own ──────────────────
CADDYFILE="$OUT_FILE"
NEW_CADDYFILE="$CADDYFILE.new"
PLIST="$SCRIPT_DIR/$PREFIX.caddy.plist"
NEW_PLIST="$PLIST.new"
cleanup() { rm -f "$NEW_CADDYFILE" "$NEW_PLIST"; }
trap cleanup EXIT

# Caddyfile (no secrets — the token stays in the service's environment).
if [ "$SERVE_DASHBOARD" -eq 1 ]; then
  sed \
    -e "s|__NUCLEUS_HOSTNAME__|$NUCLEUS_HOSTNAME|g" \
    -e "s|__TAILNET_IP__|$TAILNET_IP|g" \
    "$SCRIPT_DIR/Caddyfile.example" > "$NEW_CADDYFILE"
else
  echo "# Caddy on an ADR-047 node: no dashboard site, only the sites below (generated by tools/caddy/install.sh)." > "$NEW_CADDYFILE"
fi

# Optional extra tailnet-fronted services, listed in .env as host=port pairs
# (comma/space/newline separated). Each gets its own reverse-proxy block with
# the same tailnet-only perimeter as nucleus. The specific service — its
# hostname and port — stays in the gitignored .env, never in this committed
# template.
for entry in ${extra//,/ }; do
  host="${entry%%=*}"
  port="${entry##*=}"
  if [ -z "$host" ] || [ -z "$port" ] || [ "$host" = "$entry" ]; then
    echo "skipping malformed NUCLEUS_EXTRA_TAILNET_SERVICES entry '$entry' (want host=port)" >&2
    continue
  fi
  cat >> "$NEW_CADDYFILE" <<BLOCK

$host {
	bind $TAILNET_IP
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}
	reverse_proxy localhost:$port
}
BLOCK
  echo "  + extra tailnet service $host -> localhost:$port"
done

# Optional ADR-045 logins dashboard (the dashboard of its own OS user,
# tools/broker/deploy-logins-dashboard.sh): its own hostname, proxied to its
# Unix socket. No trusted_proxies, so Caddy writes X-Forwarded-For itself;
# the dashboard reads the client from it and accepts only another device.
if [ -n "$LOGINS_HOSTNAME" ]; then
  cat >> "$NEW_CADDYFILE" <<BLOCK

$LOGINS_HOSTNAME {
	bind $TAILNET_IP
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}
	reverse_proxy unix/$LOGINS_SOCKET
}
BLOCK
  echo "  + logins dashboard $LOGINS_HOSTNAME -> unix/$LOGINS_SOCKET"
fi

# The LaunchDaemon plist (carries the token in its EnvironmentVariables;
# lands in a gitignored file + /Library/LaunchDaemons, never the repo).
# Rendered with shell builtins only (review N-L9): the token never appears
# in a command line (`ps`), and the file is created 0600 (umask), never
# readable by others even for a moment.
(
  umask 077
  : > "$NEW_PLIST"
  while IFS= read -r line || [ -n "$line" ]; do
    line="${line//__LAUNCHD_PREFIX__/$PREFIX}"
    line="${line//__WORKSPACE_ROOT__/$WORKSPACE_ROOT}"
    line="${line//__USER_HOME__/$HOME}"
    line="${line//__CF_API_TOKEN__/$CF_API_TOKEN}"
    printf '%s\n' "$line"
  done < "$SCRIPT_DIR/caddy.plist.example" > "$NEW_PLIST"
)
chmod 600 "$NEW_PLIST"

if [ "$dry_run" -eq 1 ]; then
  if [ -e "$CADDYFILE" ]; then echo "would replace $CADDYFILE with:"; else echo "would write $CADDYFILE:"; fi
  sed 's/^/  /' "$NEW_CADDYFILE"
  if [ -e "$PLIST" ]; then verb=replace; else verb=write; fi
  echo "would $verb $PLIST (chmod 600; it holds the CF token, so its content is not shown)"
  echo "dry run: nothing was written or deleted"
  exit 0
fi

# Every part is built: move them into place.
mv -f "$NEW_CADDYFILE" "$CADDYFILE"
if [ "$SERVE_DASHBOARD" -eq 1 ]; then
  echo "wrote $CADDYFILE (host=$NUCLEUS_HOSTNAME, bind=$TAILNET_IP)"
else
  echo "wrote $CADDYFILE (role node: no dashboard site, bind=$TAILNET_IP)"
fi

mv -f "$NEW_PLIST" "$PLIST"
echo "wrote $PLIST (chmod 600 — contains the CF token)"

cat <<EOF

next (needs sudo — Caddy binds :443):
  sudo cp $PLIST /Library/LaunchDaemons/$PREFIX.caddy.plist
  sudo chown root:wheel /Library/LaunchDaemons/$PREFIX.caddy.plist
  sudo launchctl bootstrap system /Library/LaunchDaemons/$PREFIX.caddy.plist
  # tail: tail -f $WORKSPACE_ROOT/memory/caddy.log
EOF
