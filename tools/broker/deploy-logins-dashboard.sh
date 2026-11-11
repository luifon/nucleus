#!/usr/bin/env bash
# Deploy the ADR-045 logins dashboard: the dashboard that runs as its own OS
# user, serves only the logins page (live login view, broker lock, optional
# unlock) on a Unix socket that the tailnet proxy connects to, and confirms
# with its own TOTP secret. ADR-045 implementation notes, "Logins dashboard
# deployment".
#
# A DRY RUN BY DEFAULT: without --apply it runs only read-only checks and
# prints every command it would run. --apply runs them and needs root.
# --render DIR only writes the rendered files into DIR.
#
# Steps, in this order (name some to run only those):
#   check      the root-owned binary and the directories above it, the built
#              page, the platform tools (read-only)
#   user       create the dashboard's OS user and group and add the user to
#              the broker clients group (skipped when the user exists)
#   dirs       the configuration folder (root, 0755) and the state folder
#              (the user, 0700: socket, TOTP secret, log)
#   web        a root-owned copy of the built page
#   config     the dashboard's nucleus.toml (root, 0644)
#   totp       `nucleus approvals totp-setup` as the dashboard user; prints
#              the otpauth URI for a new authenticator entry (skipped when the
#              secret exists)
#   daemon     the LaunchDaemon (macOS) or system unit (Linux), root-owned,
#              loaded and started
#   caddy      prints the tailnet proxy site (tools/caddy/install.sh writes
#              it when NUCLEUS_LOGINS_PUBLIC_URL is set)
#   allowlist  prints the broker allowlist's [dashboard] section; the broker
#              reads it at start, so restart the broker after adding it
#   uninstall  (only when named) stop and remove the daemon, the page copy
#              and the configuration folder; the user and the state folder
#              (the TOTP secret) stay
#
# Usage:
#   tools/broker/deploy-logins-dashboard.sh [options] [step ...]           # dry run
#   sudo tools/broker/deploy-logins-dashboard.sh --apply [options] [step ...]
#   tools/broker/deploy-logins-dashboard.sh --render DIR [options]
#
# Options (defaults in brackets; M = macOS, L = Linux):
#   --user NAME            the dashboard's OS user [M _nucleus-dashboard, L nucleus-dashboard]
#   --uid N, --gid N       ids for a new user and group (required by `user`
#                          on macOS when the user does not exist; below 500
#                          hides it from the login window)
#   --clients-group NAME   the broker's clients group [M _nucleus-broker-clients, L nucleus-broker-clients]
#   --binary PATH          the root-owned nucleus copy [/usr/local/libexec/nucleus/nucleus]
#   --web-src DIR          the built page [<repo>/nucleus-dashboard/web/dist]
#   --web-dist DIR         its root-owned copy [/usr/local/share/nucleus/logins-dashboard-web]
#   --config-dir DIR       [/etc/nucleus-logins-dashboard]
#   --state-dir DIR        [M /var/db/nucleus-logins-dashboard, L /var/lib/nucleus-logins-dashboard]
#   --broker-socket PATH   [/var/run/nucleus-broker/broker.sock]
#   --proxy-uids LIST      uids of the tailnet proxy, comma-separated [0]
#   --prefix P             launchd label prefix [$NUCLEUS_LAUNCHD_PREFIX, else dev.nucleus]
#   --platform macos|linux [this machine's]
#
# Nothing here edits the broker's allowlist or the tailnet proxy's
# configuration: both are printed for the operator.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd "$here/../.." && pwd -P)"

die() { echo "deploy-logins-dashboard: $*" >&2; exit 2; }

case "$(uname -s)" in
  Darwin) platform=macos ;;
  Linux) platform=linux ;;
  *) platform=other ;;
esac
host_platform="$platform"
apply=0
render=""
user="" uid="" gid="" clients=""
binary="/usr/local/libexec/nucleus/nucleus"
web_src="$repo/nucleus-dashboard/web/dist"
web_dist="/usr/local/share/nucleus/logins-dashboard-web"
config_dir="/etc/nucleus-logins-dashboard"
state_dir=""
broker_socket="/var/run/nucleus-broker/broker.sock"
proxy_uids="0"
prefix="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
steps=()

need() { [ $# -ge 2 ] || die "$1 needs a value"; }
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) apply=1; shift ;;
    --render) need "$@"; render="$2"; shift 2 ;;
    --user) need "$@"; user="$2"; shift 2 ;;
    --uid) need "$@"; uid="$2"; shift 2 ;;
    --gid) need "$@"; gid="$2"; shift 2 ;;
    --clients-group) need "$@"; clients="$2"; shift 2 ;;
    --binary) need "$@"; binary="$2"; shift 2 ;;
    --web-src) need "$@"; web_src="$2"; shift 2 ;;
    --web-dist) need "$@"; web_dist="$2"; shift 2 ;;
    --config-dir) need "$@"; config_dir="$2"; shift 2 ;;
    --state-dir) need "$@"; state_dir="$2"; shift 2 ;;
    --broker-socket) need "$@"; broker_socket="$2"; shift 2 ;;
    --proxy-uids) need "$@"; proxy_uids="$2"; shift 2 ;;
    --prefix) need "$@"; prefix="$2"; shift 2 ;;
    --platform) need "$@"; platform="$2"; shift 2 ;;
    -h|--help) sed -n '2,58p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) die "unknown option: $1" ;;
    *) steps+=("$1"); shift ;;
  esac
done

case "$platform" in
  macos)
    : "${user:=_nucleus-dashboard}" "${clients:=_nucleus-broker-clients}" "${state_dir:=/var/db/nucleus-logins-dashboard}"
    root_group=wheel ;;
  linux)
    : "${user:=nucleus-dashboard}" "${clients:=nucleus-broker-clients}" "${state_dir:=/var/lib/nucleus-logins-dashboard}"
    root_group=root ;;
  *) die "unsupported platform: $platform (macos or linux)" ;;
esac
group="$user"

# Values that reach commands and generated files: plain names, absolute
# paths without spaces, quotes or `..`, numbers.
valid_name() { printf '%s' "$1" | grep -Eq '^[A-Za-z_][A-Za-z0-9_.-]{0,31}$'; }
valid_path() { case "$1" in /*) ;; *) return 1 ;; esac; ! printf '%s' "$1" | grep -Eq '[[:space:]"'"'"'`$\\|&;<>]|(^|/)\.\.(/|$)'; }
for n in user clients; do valid_name "${!n}" || die "--${n/clients/clients-group}: ${!n} is not a valid user or group name"; done
for p in binary web_src web_dist config_dir state_dir broker_socket; do
  valid_path "${!p}" || die "${p//_/-}: ${!p} must be an absolute path without spaces, quotes or .."
done
for n in uid gid; do
  [ -z "${!n}" ] || printf '%s' "${!n}" | grep -Eq '^[1-9][0-9]{0,9}$' || die "--$n: ${!n} is not a number"
done
printf '%s' "$proxy_uids" | grep -Eq '^[0-9]+(,[0-9]+)*$' || die "--proxy-uids: $proxy_uids is not a list of uids"
printf '%s' "$prefix" | grep -Eq '^[A-Za-z0-9][A-Za-z0-9.-]*$' || die "--prefix: $prefix is not a launchd label prefix"
case "$web_dist/" in "$web_src/"*) die "--web-dist must not be inside --web-src" ;; esac

label="$prefix.nucleus-logins-dashboard"
if [ "$platform" = macos ]; then
  daemon_file="/Library/LaunchDaemons/$label.plist"
else
  daemon_file="/etc/systemd/system/nucleus-logins-dashboard.service"
fi
totp_file="$state_dir/totp/operator-totp"

# Render a template into stdout.
render_file() {
  sed -e "s|__LAUNCHD_PREFIX__|$prefix|g" \
      -e "s|__DASHBOARD_USER__|$user|g" \
      -e "s|__DASHBOARD_GROUP__|$group|g" \
      -e "s|__BROKER_CLIENTS_GROUP__|$clients|g" \
      -e "s|__BINARY__|$binary|g" \
      -e "s|__CONFIG_DIR__|$config_dir|g" \
      -e "s|__STATE_DIR__|$state_dir|g" \
      -e "s|__WEB_DIST__|$web_dist|g" \
      -e "s|__BROKER_SOCKET__|$broker_socket|g" \
      -e "s|__PROXY_UIDS__|$proxy_uids|g" \
      "$here/$1"
}
caddy_site() {
  cat <<EOF
# The logins dashboard on the tailnet (ADR-045): its own hostname, the
# proxy socket, and no trusted_proxies, so Caddy writes X-Forwarded-For
# itself. tools/caddy/install.sh adds this block when NUCLEUS_LOGINS_PUBLIC_URL
# is set (NUCLEUS_LOGINS_DASHBOARD_SOCKET=$state_dir/run/proxy.sock).
<logins hostname> {
	bind <tailnet IP>
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}
	reverse_proxy unix/$state_dir/run/proxy.sock
}
EOF
}

if [ -n "$render" ]; then
  valid_path "$render" || die "--render: $render must be an absolute path"
  mkdir -p "$render"
  if [ "$platform" = macos ]; then
    render_file logins-dashboard.plist.example > "$render/$label.plist"
  else
    render_file logins-dashboard.service.example > "$render/nucleus-logins-dashboard.service"
  fi
  render_file logins-dashboard.toml.example > "$render/nucleus.toml"
  caddy_site > "$render/caddy-site.txt"
  echo "rendered into $render"
  exit 0
fi

if [ "$apply" -eq 1 ] && [ "$(id -u)" -ne 0 ]; then
  die "--apply needs root (sudo); without --apply this is a dry run"
fi
if [ "$apply" -eq 1 ] && [ "$platform" != "$host_platform" ]; then
  die "--apply runs only on the platform it deploys to"
fi

all=(check user dirs web config totp daemon caddy allowlist)
[ "${#steps[@]}" -gt 0 ] || steps=("${all[@]}")
for s in "${steps[@]}"; do
  case " ${all[*]} uninstall " in *" $s "*) ;; *) die "unknown step: $s" ;; esac
done

problems=0
problem() { echo "  problem: $*"; problems=$((problems + 1)); }
# A command that changes the machine: printed in a dry run, run with --apply.
run() {
  local shown; shown="$(printf ' %q' "$@")"
  if [ "$apply" -eq 1 ]; then
    echo "  run:$shown"
    "$@"
  else
    echo "  would run:$shown"
  fi
}
# GNU stat first: BSD stat refuses -c, while GNU `stat -f` reads the file
# system instead of the file.
owner_of() { stat -c '%u' "$1" 2>/dev/null || stat -f '%u' "$1"; }
mode_of() { stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"; }
# The rule the broker and the dashboard apply: the path and every directory
# above it belong to root and are not writable by group or others.
protected() {
  local p="$1" m
  while :; do
    [ -e "$p" ] || { problem "$p does not exist"; return 1; }
    [ "$(owner_of "$p")" = 0 ] || { problem "$p is not owned by root"; return 1; }
    m="$(mode_of "$p")"
    [ $(( 8#$m & 8#022 )) -eq 0 ] || { problem "$p is writable by group or others (mode $m)"; return 1; }
    [ "$p" = / ] && return 0
    p="$(dirname "$p")"
  done
}
user_exists() { id -u "$user" >/dev/null 2>&1; }
dash_uid() { if user_exists; then id -u "$user"; else printf '%s' "${uid:-<uid>}"; fi; }

step_check() {
  echo "check (platform $platform, user $user)"
  if [ -x "$binary" ]; then protected "$binary" && echo "  ok: $binary is root-owned and every directory above it is protected"; else problem "$binary is missing; install the root-owned copy first (ADR-045 implementation notes, OS user setup)"; fi
  if [ -f "$web_src/index.html" ]; then echo "  ok: built page at $web_src"; else problem "$web_src/index.html is missing; build it (cd nucleus-dashboard/web && npm run build)"; fi
  local parent; parent="$(dirname "$web_dist")"
  while [ ! -e "$parent" ] && [ "$parent" != / ]; do parent="$(dirname "$parent")"; done
  protected "$parent" && echo "  ok: $parent (above the page copy) is protected"
  if user_exists; then
    local u; u="$(id -u "$user")"
    [ "$u" != 0 ] || problem "$user is root"
    [ "$u" != "${SUDO_UID:-$(id -u)}" ] || problem "$user is the user running this script; the dashboard needs its own OS user"
    echo "  ok: user $user exists (uid $u)"
  else
    echo "  user $user does not exist yet (step user creates it)"
  fi
  if [ "$platform" = macos ]; then
    dscl . -read "/Groups/$clients" PrimaryGroupID >/dev/null 2>&1 || problem "the broker clients group $clients does not exist; set up the broker first"
  else
    getent group "$clients" >/dev/null 2>&1 || problem "the broker clients group $clients does not exist; set up the broker first"
  fi
}

step_user() {
  echo "user"
  if user_exists; then echo "  $user exists (uid $(id -u "$user")); not changed"; return; fi
  if [ "$platform" = macos ]; then
    [ -n "$uid" ] && [ -n "$gid" ] || { problem "a new user on macOS needs --uid and --gid (free ids below 500)"; return; }
    if dscl . -search /Users UniqueID "$uid" 2>/dev/null | grep -q .; then problem "uid $uid is taken"; return; fi
    if dscl . -search /Groups PrimaryGroupID "$gid" 2>/dev/null | grep -q .; then problem "gid $gid is taken"; return; fi
    run dscl . -create "/Groups/$group" PrimaryGroupID "$gid"
    run dscl . -create "/Users/$user" UniqueID "$uid"
    run dscl . -create "/Users/$user" PrimaryGroupID "$gid"
    run dscl . -create "/Users/$user" UserShell /usr/bin/false
    run dscl . -create "/Users/$user" NFSHomeDirectory "$state_dir"
    run dscl . -create "/Users/$user" RealName "Nucleus logins dashboard"
    run dscl . -create "/Users/$user" IsHidden 1
    run dseditgroup -o edit -a "$user" -t user "$clients"
  else
    local ids=()
    [ -z "$gid" ] || ids=(--gid "$gid")
    run groupadd --system ${ids[@]+"${ids[@]}"} "$group"
    ids=()
    [ -z "$uid" ] || ids=(--uid "$uid")
    run useradd --system ${ids[@]+"${ids[@]}"} --gid "$group" --groups "$clients" --home-dir "$state_dir" --no-create-home --shell /usr/sbin/nologin "$user"
  fi
}

step_dirs() {
  echo "dirs"
  run install -d -o root -g "$root_group" -m 0755 "$config_dir"
  local d
  for d in "$state_dir" "$state_dir/run" "$state_dir/totp" "$state_dir/tier2"; do
    run install -d -o "$user" -g "$group" -m 0700 "$d"
  done
}

step_web() {
  echo "web"
  [ -f "$web_src/index.html" ] || { problem "$web_src/index.html is missing"; return; }
  run install -d -o root -g "$root_group" -m 0755 "$(dirname "$web_dist")"
  run rm -rf "$web_dist.new"
  run cp -R "$web_src" "$web_dist.new"
  run chown -R "root:$root_group" "$web_dist.new"
  run chmod -R u+rwX,go+rX,go-w "$web_dist.new"
  run rm -rf "$web_dist.old"
  if [ -e "$web_dist" ]; then run mv "$web_dist" "$web_dist.old"; fi
  run mv "$web_dist.new" "$web_dist"
  run rm -rf "$web_dist.old"
}

# Write stdin to a root-owned file through a temporary file.
install_text() {
  local dest="$1" mode="$2" tmp
  tmp="$(mktemp "${TMPDIR:-/tmp}/logins-dashboard.XXXXXX")"
  cat > "$tmp"
  if [ "$apply" -eq 1 ]; then
    run install -o root -g "$root_group" -m "$mode" "$tmp" "$dest"
  else
    echo "  would run: install -o root -g $root_group -m $mode <rendered file> $dest"
  fi
  rm -f "$tmp"
}

step_config() {
  echo "config"
  render_file logins-dashboard.toml.example | install_text "$config_dir/nucleus.toml" 0644
}

step_totp() {
  echo "totp"
  if [ -e "$totp_file" ]; then echo "  $totp_file exists; not replaced (run totp-setup --force as $user to replace it)"; return; fi
  echo "  the URI it prints goes into a new authenticator entry (not the workspace dashboard's)"
  run sudo -u "$user" env -i HOME="$state_dir" PATH=/usr/bin:/bin NUCLEUS_WORKSPACE_ROOT="$config_dir" \
    NUCLEUS_USER_NAME=logins-dashboard NUCLEUS_TIER2_DIR="$state_dir/tier2" \
    sh -c 'cd "$1" && exec "$2" approvals totp-setup' sh "$config_dir" "$binary"
}

step_daemon() {
  echo "daemon"
  if [ "$platform" = macos ]; then
    render_file logins-dashboard.plist.example | install_text "$daemon_file" 0644
    run plutil -lint "$daemon_file"
    if [ "$apply" -eq 1 ]; then launchctl bootout "system/$label" 2>/dev/null || true; else echo "  would run: launchctl bootout system/$label (when loaded)"; fi
    run launchctl bootstrap system "$daemon_file"
  else
    render_file logins-dashboard.service.example | install_text "$daemon_file" 0644
    run systemctl daemon-reload
    run systemctl enable --now nucleus-logins-dashboard.service
  fi
  echo "  check: the log at $state_dir/dashboard.log names the proxy socket $state_dir/run/proxy.sock"
}

step_caddy() {
  echo "caddy (printed, not changed)"
  caddy_site | sed 's/^/  /'
}

step_allowlist() {
  echo "allowlist (printed, not changed)"
  cat <<EOF
  Add to the broker's allowlist (/etc/nucleus-broker/allowlist.toml), then
  restart the broker (it reads the allowlist at start):

    [dashboard]
    uid = $(dash_uid)
    executable = "$binary"
    # unlock = true    # opt in: unlock from this dashboard too

  Point session links at it: NUCLEUS_LOGINS_PUBLIC_URL=https://<logins hostname>
  in the workspace's .env (\`nucleus broker login\` prints that link).
EOF
  if [ -r /etc/nucleus-broker/allowlist.toml ] && grep -q '^\[dashboard\]' /etc/nucleus-broker/allowlist.toml; then
    echo "  note: /etc/nucleus-broker/allowlist.toml already has a [dashboard] section; check its uid and executable"
  fi
}

step_uninstall() {
  echo "uninstall"
  if [ "$platform" = macos ]; then
    if [ "$apply" -eq 1 ]; then launchctl bootout "system/$label" 2>/dev/null || true; else echo "  would run: launchctl bootout system/$label (when loaded)"; fi
  else
    run systemctl disable --now nucleus-logins-dashboard.service
  fi
  run rm -f "$daemon_file"
  run rm -rf "$web_dist" "$config_dir"
  echo "  kept: the user $user and $state_dir (the TOTP secret); remove [dashboard] from the broker's allowlist and restart the broker"
}

[ "$apply" -eq 1 ] || echo "DRY RUN: nothing is changed; --apply (as root) runs the commands below"
# With --apply the checks run first and any problem stops before a change.
if [ "$apply" -eq 1 ] && [ " ${steps[*]} " != " uninstall " ]; then
  step_check
  [ "$problems" -eq 0 ] || { echo "$problems problem(s); nothing changed"; exit 1; }
  steps=("${steps[@]/check/}")
fi
for s in "${steps[@]}"; do
  [ -n "$s" ] || continue
  "step_$s"
  if [ "$apply" -eq 1 ] && [ "$problems" -gt 0 ]; then
    echo "$problems problem(s); stopped after step $s"
    exit 1
  fi
done
if [ "$problems" -gt 0 ]; then
  echo "$problems problem(s)"
  exit 1
fi
