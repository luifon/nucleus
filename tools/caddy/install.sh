#!/usr/bin/env bash
# Generate the real Caddyfile + LaunchDaemon plist from the templates,
# substituting values from .env and the live tailnet IP. See ADR-011.
#
# Usage:
#   ./tools/caddy/install.sh                 # render (both systems)
#   ./tools/caddy/install.sh --apply         # Linux: also install and (re)start
#                                            # the system unit (sudo)
#   ./tools/caddy/install.sh --dry-run       # list every write and delete,
#                                            # change nothing (ADR-041)
#
# Every file is built as <name>.new and moved into place only when the whole
# run succeeded: a run that fails leaves the old Caddyfile, plist and unit as
# they were.
#
# On Linux (the homelab as the control plane) the output is the Caddyfile
# and nucleus-caddy.service (from caddy.service.example). The token is never
# written into the workspace (review L8): with --apply it is piped straight
# into /etc/nucleus-caddy/caddy.env (root, 0600); without, the printed steps
# do the same.
#
# Requires in .env (or the environment):
#   NUCLEUS_PUBLIC_URL   — e.g. https://nucleus.<yourdomain> (not on a node)
#   CF_API_TOKEN         — Cloudflare token with Zone:DNS:Edit on the zone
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
#     /var/db/nucleus-logins-dashboard/run/proxy.sock)
#
# Output (gitignored):
#   tools/caddy/Caddyfile
#   tools/caddy/<prefix>.caddy.plist   (macOS)
#   tools/caddy/nucleus-caddy.service  (Linux)
# Then load per the instructions this prints (or --apply on Linux).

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
# Mac capability, so a node that is the Mac keeps it.
LOGINS_HOSTNAME="$(url_host NUCLEUS_LOGINS_PUBLIC_URL "${NUCLEUS_LOGINS_PUBLIC_URL:-}")" || exit 2
NUCLEUS_HOSTNAME="$(url_host NUCLEUS_PUBLIC_URL "${NUCLEUS_PUBLIC_URL:-}")" || exit 2

CADDYFILE="$SCRIPT_DIR/Caddyfile"

# A node with nothing to serve: no Caddyfile; an existing one is deleted
# (listed first) and exit 3 tells tools/launchd/install.sh to remove this
# machine's Caddy. --dry-run lists it and deletes nothing.
if [ "$SERVE_DASHBOARD" -eq 0 ] && [ -z "${NUCLEUS_EXTRA_TAILNET_SERVICES:-}" ] && [ -z "$LOGINS_HOSTNAME" ]; then
  if [ -e "$CADDYFILE" ]; then
    if [ "$dry_run" -eq 1 ]; then
      echo "would delete $CADDYFILE (this node serves no site):"
    else
      echo "deleting $CADDYFILE (this node serves no site):"
    fi
    sed 's/^/  /' "$CADDYFILE"
    [ "$dry_run" -eq 1 ] || rm -f "$CADDYFILE"
  fi
  echo "role node with no site to serve: no Caddyfile (exit 3: remove this machine's Caddy)"
  exit 3
fi

# NUCLEUS_TAILNET_IP overrides the lookup (tests; a machine with several
# tailnet addresses).
TAILNET_IP="${NUCLEUS_TAILNET_IP:-$(tailscale ip -4 2>/dev/null | head -1 || true)}"
PREFIX="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"

if [ "$SERVE_DASHBOARD" -eq 1 ]; then
  : "${NUCLEUS_HOSTNAME:?NUCLEUS_PUBLIC_URL not set in .env}"
fi
: "${TAILNET_IP:?could not read tailnet IP — is 'tailscale up' done?}"
: "${CF_API_TOKEN:?CF_API_TOKEN not set (Cloudflare token, Zone:DNS:Edit)}"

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

NEW_CADDYFILE="$CADDYFILE.new"
PLIST="$SCRIPT_DIR/$PREFIX.caddy.plist"
NEW_PLIST="$PLIST.new"
UNIT="$SCRIPT_DIR/nucleus-caddy.service"
NEW_UNIT="$UNIT.new"
cleanup() { rm -f "$NEW_CADDYFILE" "$NEW_PLIST" "$NEW_UNIT"; }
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

# The service file. Linux: the systemd unit (no secret; the token goes to
# /etc/nucleus-caddy/caddy.env). macOS: the LaunchDaemon plist (carries the
# token in its EnvironmentVariables; lands in a gitignored file +
# /Library/LaunchDaemons, never the repo).
if [ "$OS" = Linux ]; then
  cp "$SCRIPT_DIR/caddy.service.example" "$NEW_UNIT"
else
  # Rendered with shell builtins only (review N-L9): the token never appears
  # in a command line (`ps`), and the file is created 0600 (umask), never
  # readable by others even for a moment.
  (
    umask 077
    : > "$NEW_PLIST"
    while IFS= read -r line || [ -n "$line" ]; do
      line="${line//__LAUNCHD_PREFIX__/$PREFIX}"
      line="${line//__USER_HOME__/$HOME}"
      line="${line//__CF_API_TOKEN__/$CF_API_TOKEN}"
      printf '%s\n' "$line"
    done < "$SCRIPT_DIR/caddy.plist.example" > "$NEW_PLIST"
  )
  chmod 600 "$NEW_PLIST"
fi

if [ "$dry_run" -eq 1 ]; then
  if [ -e "$CADDYFILE" ]; then echo "would replace $CADDYFILE with:"; else echo "would write $CADDYFILE:"; fi
  sed 's/^/  /' "$NEW_CADDYFILE"
  if [ "$OS" = Linux ]; then
    if [ -e "$UNIT" ]; then verb=replace; else verb=write; fi
    echo "would $verb $UNIT (no secret in it)"
    [ -f "$SCRIPT_DIR/caddy.env" ] && echo "would delete $SCRIPT_DIR/caddy.env (an old copy of the CF token)"
  else
    if [ -e "$PLIST" ]; then verb=replace; else verb=write; fi
    echo "would $verb $PLIST (chmod 600; it holds the CF token, so its content is not shown)"
  fi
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

if [ "$OS" = Linux ]; then
  mv -f "$NEW_UNIT" "$UNIT"
  # A token file left by an earlier version of this script.
  if [ -f "$SCRIPT_DIR/caddy.env" ]; then
    echo "deleting $SCRIPT_DIR/caddy.env (an old copy of the CF token in the workspace)"
    rm -f "$SCRIPT_DIR/caddy.env"
  fi
  echo "wrote $UNIT (no secret in it)"
  envstep="install -o root -g root -m 0600 /dev/stdin /etc/nucleus-caddy/caddy.env"
  pre=(
    "install -d -o root -g root -m 0755 /etc/nucleus-caddy"
    "install -o root -g root -m 0644 $CADDYFILE /etc/nucleus-caddy/Caddyfile"
  )
  post=(
    "install -o root -g root -m 0644 $UNIT /etc/systemd/system/nucleus-caddy.service"
    "systemctl daemon-reload"
    "systemctl enable nucleus-caddy.service"
    "systemctl restart nucleus-caddy.service"
  )
  if [ "$apply" -eq 1 ]; then
    [ -x /usr/local/bin/caddy ] || { echo "/usr/local/bin/caddy is missing (the build with caddy-dns/cloudflare)" >&2; exit 1; }
    for s in "${pre[@]}"; do
      echo "+ sudo $s"
      # shellcheck disable=SC2086
      sudo $s
    done
    # The token goes from this shell's memory through a pipe (printf is a
    # builtin: it is in no process's argv) straight into the root-only file.
    echo "+ sudo $envstep   (CF_API_TOKEN from .env on stdin)"
    # shellcheck disable=SC2086
    printf 'CF_API_TOKEN=%s\n' "$CF_API_TOKEN" | sudo $envstep
    for s in "${post[@]}"; do
      echo "+ sudo $s"
      # shellcheck disable=SC2086
      sudo $s
    done
    site="${NUCLEUS_HOSTNAME:-${LOGINS_HOSTNAME:-}}"
    if [ -n "$site" ]; then
      echo "installed nucleus-caddy; check: curl -sI --resolve $site:443:$TAILNET_IP https://$site/"
    else
      echo "installed nucleus-caddy"
    fi
  else
    echo
    echo "next (needs sudo — Caddy binds :443), or run this script with --apply:"
    for s in "${pre[@]}"; do echo "  sudo $s"; done
    echo "  set -a; . $WORKSPACE_ROOT/.env; set +a; printf 'CF_API_TOKEN=%s\\n' \"\$CF_API_TOKEN\" | sudo $envstep"
    for s in "${post[@]}"; do echo "  sudo $s"; done
  fi
  exit 0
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
