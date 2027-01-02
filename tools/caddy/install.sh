#!/usr/bin/env bash
# Render the Caddy perimeter for the Nucleus dashboard (ADR-011): the sites
# bind only this machine's tailnet address and get their certificates through
# the Cloudflare DNS-01 challenge. Each site answers only the devices listed
# in NUCLEUS_CADDY_ALLOWED_DEVICES and this machine itself; every other device
# that reaches the port gets 403.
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
# Site settings in .env (or the environment):
#   NUCLEUS_PUBLIC_URL   — e.g. https://nucleus.<yourdomain>
#   CF_API_TOKEN         — macOS only: Cloudflare token with Zone:DNS:Edit
#   NUCLEUS_CADDY_ALLOWED_DEVICES — required as soon as one site is
#     configured: the IPv4 addresses or ranges (a.b.c.d/n) that get an answer,
#     separated by spaces or commas. This machine's own address is always
#     allowed. `any` as the only value: no device rule. Missing, empty or
#     wrong: nothing is written, exit 2.
# Optional:
#   Each configured site is served on this node, including a worker.
#   NUCLEUS_EXTRA_TAILNET_SERVICES — additional host=port sites
#   NUCLEUS_TAILNET_IP — this machine's address (else tailscale ip -4)
#   NUCLEUS_CADDY_CONF_D / _CONFIG / _BIN / _ENV_FILE — Linux system paths
#
# Output (gitignored):
#   tools/caddy/Caddyfile, tools/caddy/<prefix>.caddy.plist   (macOS)
#   tools/caddy/nucleus.caddy                                 (Linux)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

apply=0 dry_run=0 render_dir=""
case "${1:-}" in
  "") ;;
  --apply) apply=1 ;;
  --dry-run) dry_run=1 ;;
  --render-macos) [ "$#" = 2 ] && [ -d "$2" ] || exit 2; render_dir="$2" ;;
  *) echo "usage: $0 [--apply|--dry-run]" >&2; exit 2 ;;
esac

if [ -f "$WORKSPACE_ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$WORKSPACE_ROOT/.env"
  set +a
fi
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"
[ -z "$render_dir" ] || OS=Darwin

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

# A configured dashboard is served on every node, including a worker.
SERVE_DASHBOARD=0
[ -z "${NUCLEUS_PUBLIC_URL:-}" ] || SERVE_DASHBOARD=1

NUCLEUS_HOSTNAME="$(url_host NUCLEUS_PUBLIC_URL "${NUCLEUS_PUBLIC_URL:-}")" || exit 2

if [ "$OS" = Linux ]; then
  OUT_FILE="$SCRIPT_DIR/nucleus.caddy"
else
  OUT_FILE="${render_dir:-$SCRIPT_DIR}/Caddyfile"
fi
CONF_D="${NUCLEUS_CADDY_CONF_D:-/etc/caddy/conf.d}"
SITE_FILE="$CONF_D/nucleus.caddy"

# Missing settings are not authorization to delete a working perimeter.
# An explicit uninstall remains the operator's way to remove it.
if [ "$SERVE_DASHBOARD" -eq 0 ] && [ -z "${NUCLEUS_EXTRA_TAILNET_SERVICES:-}" ]; then
  echo "no configured site: existing Caddy configuration and service kept (exit 3)"
  exit 3
fi

refuse_devices() { echo "NUCLEUS_CADDY_ALLOWED_DEVICES $*; nothing written" >&2; }

# Check NUCLEUS_CADDY_ALLOWED_DEVICES and print it as one line: the values
# separated by spaces (a /32 as its address), or `any`. Every value is
# checked here, so no Caddy syntax can come from the setting. Call it in
# $(...): the shell options and LC_ALL stay in that subshell.
allowed_devices() {
  local raw="${NUCLEUS_CADDY_ALLOWED_DEVICES:-}" value octet bits list="" any=0
  local ipv4='^([0-9]+)[.]([0-9]+)[.]([0-9]+)[.]([0-9]+)(/([0-9]+))?$'
  LC_ALL=C   # [0-9] is the ten ASCII digits
  set -f     # a `*` is a wrong value, not file names
  for value in ${raw//,/ }; do
    if [ "$value" = any ]; then any=1; list="$list any"; continue; fi
    if ! [[ "$value" =~ $ipv4 ]]; then
      case "${value%%[/%]*}" in
        *[!0-9A-Fa-f:.]*) ;;
        *:*:*) refuse_devices "holds the IPv6 value '$value': the sites listen on IPv4 only"; return 1 ;;
      esac
      refuse_devices "holds '$value', which is not an IPv4 address or range (a.b.c.d or a.b.c.d/n)"
      return 1
    fi
    bits="${BASH_REMATCH[6]:-}"
    for octet in "${BASH_REMATCH[@]:1:4}" ${bits:+"$bits"}; do
      case "$octet" in
        0?*) refuse_devices "holds '$value': a number with a leading zero is not accepted"; return 1 ;;
      esac
    done
    for octet in "${BASH_REMATCH[@]:1:4}"; do
      if [ "${#octet}" -gt 3 ] || [ "$octet" -gt 255 ]; then
        refuse_devices "holds '$value': $octet is over 255"
        return 1
      fi
    done
    if [ -n "$bits" ]; then
      if [ "${#bits}" -gt 2 ] || [ "$bits" -gt 32 ]; then
        refuse_devices "holds '$value': a range ends at /32"
        return 1
      fi
      if [ "$bits" -eq 0 ]; then
        refuse_devices "holds '$value', which is every address: for no device rule write any as the only value"
        return 1
      fi
    fi
    list="$list ${value%/32}"
  done
  if [ -z "$list" ]; then
    refuse_devices "is not set: list in .env the IPv4 addresses of the devices that these sites answer, or write any for no device rule"
    return 1
  fi
  if [ "$any" -eq 1 ] && [ "$list" != " any" ]; then
    refuse_devices "holds 'any' together with other values: 'any' must be the only value"
    return 1
  fi
  printf '%s' "${list# }"
}
ALLOWED_DEVICES="$(allowed_devices)" || exit 2

# The device rule of every site, on both systems; nothing with `any`. Each
# address is in it once, this machine's own first. Caddy runs `respond`
# before `reverse_proxy`, whatever their order in the file. `remote_ip` is
# the address of the connection: no proxy is in front of these sites, so
# there is no forwarded address to trust (`client_ip`).
device_rule() {
  local value list=" $TAILNET_IP "
  [ "$ALLOWED_DEVICES" != any ] || return 0
  for value in $ALLOWED_DEVICES; do
    case "$list" in *" $value "*) ;; *) list="$list$value " ;; esac
  done
  list="${list% }"
  printf '\t@other_device not remote_ip%s\n' "$list"
  printf '\trespond @other_device "Access denied: this device is not allowed here." 403\n'
}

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
extra="${NUCLEUS_EXTRA_TAILNET_SERVICES:-}"
for entry in ${extra//,/ }; do
  host="${entry%%=*}"
  [ -n "$host" ] || continue
  if [ "$SERVE_DASHBOARD" -eq 1 ] && [ "$host" = "$NUCLEUS_HOSTNAME" ]; then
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
HEAD
    device_rule
    cat <<'HEAD'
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
      echo "wrote $OUT_FILE (no dashboard URL configured, bind=$TAILNET_IP, for $SITE_FILE)"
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
  if [ "$SERVE_DASHBOARD" -eq 1 ]; then
    echo "reloaded the system Caddy; check: curl -sI --resolve $NUCLEUS_HOSTNAME:443:$TAILNET_IP https://$NUCLEUS_HOSTNAME/"
  else
    echo "reloaded the system Caddy"
  fi
  exit 0
fi

# ── macOS: a Caddyfile and LaunchDaemon of Nucleus's own ──────────────────
CADDYFILE="$OUT_FILE"
NEW_CADDYFILE="$CADDYFILE.new"
PLIST="${render_dir:-$SCRIPT_DIR}/$PREFIX.caddy.plist"
NEW_PLIST="$PLIST.new"
cleanup() { rm -f "$NEW_CADDYFILE" "$NEW_PLIST"; }
trap cleanup EXIT

# Caddyfile (no secrets — the token stays in the service's environment).
if [ "$SERVE_DASHBOARD" -eq 1 ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    if [ "$line" = __DEVICE_RULE__ ]; then device_rule; continue; fi
    line="${line//__NUCLEUS_HOSTNAME__/$NUCLEUS_HOSTNAME}"
    line="${line//__TAILNET_IP__/$TAILNET_IP}"
    printf '%s\n' "$line"
  done < "$SCRIPT_DIR/Caddyfile.example" > "$NEW_CADDYFILE"
else
  echo "# Caddy on an ADR-047 node: no dashboard site, only the sites below (generated by tools/caddy/install.sh)." > "$NEW_CADDYFILE"
fi

# Optional extra tailnet-fronted services, listed in .env as host=port pairs
# (comma/space/newline separated). Each gets its own reverse-proxy block with
# the same tailnet address and device rule as nucleus. The specific service — its
# hostname and port — stays in the gitignored .env, never in this committed
# template.
for entry in ${extra//,/ }; do
  host="${entry%%=*}"
  port="${entry##*=}"
  if [ -z "$host" ] || [ -z "$port" ] || [ "$host" = "$entry" ]; then
    echo "skipping malformed NUCLEUS_EXTRA_TAILNET_SERVICES entry '$entry' (want host=port)" >&2
    continue
  fi
  {
    printf '\n%s {\n\tbind %s\n' "$host" "$TAILNET_IP"
    device_rule
    cat <<BLOCK
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}
	reverse_proxy localhost:$port
}
BLOCK
  } >> "$NEW_CADDYFILE"
  echo "  + extra tailnet service $host -> localhost:$port"
done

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
  echo "wrote $CADDYFILE (no dashboard URL configured, bind=$TAILNET_IP)"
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
