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
#   dirs       the configuration folder (root, 0755), the state folder
#              (the user, 0700: socket, TOTP secret) and on macOS the log
#              folder (root, 0755; dashboard.log the user's). A folder in the
#              state folder that is a symbolic link, or has another owner or
#              mode, is a problem: never followed, never re-owned; a missing
#              one is created by the user (sudo -u USER mkdir)
#   web        a root-owned copy of the built page
#   config     the dashboard's nucleus.toml (root, 0644)
#   totp       `nucleus operator-auth totp-setup` as the dashboard user; prints
#              the otpauth URI for a new authenticator entry (skipped when the
#              secret exists)
#   daemon     the LaunchDaemon (macOS) or system unit (Linux), root-owned,
#              loaded and started
#   caddy      prints the tailnet proxy site (tools/caddy/install.sh writes
#              it when NUCLEUS_LOGINS_PUBLIC_URL is set)
#   allowlist  prints the broker allowlist's [dashboard] section; the broker
#              reads it at start, so restart the broker after adding it
#   uninstall  (only when named) stop and remove what the manifest names:
#              the daemon file, the page copy and the configuration folder;
#              the user and the state folder (the TOTP secret) stay
#
# Ownership (ADR-041 delete rule, review M6): every folder this script
# creates gets a marker file (.deployed-by-nucleus-logins-dashboard), and
# every path it installs is recorded in a root-owned manifest at a fixed
# path (--manifest). The script never deletes, replaces, re-owns or changes
# the mode of an existing folder without that marker, never overwrites a
# daemon file that is not this dashboard's, and `uninstall` removes only the
# paths the manifest names, each still holding its marker; the options'
# paths do not decide what it removes. Every delete and overwrite is listed
# first, with the folder's entries and their count, in the dry run and
# before it runs. An existing --user must be the one this script created
# (its full name is "Nucleus logins dashboard", review L1).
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
#   --log-dir DIR          macOS: the root-owned folder of dashboard.log [/var/log/nucleus-logins-dashboard]
#   --broker-socket PATH   [/var/run/nucleus-broker/broker.sock]
#   --proxy-uids LIST      uids of the tailnet proxy, comma-separated [0]
#   --prefix P             launchd label prefix [$NUCLEUS_LAUNCHD_PREFIX, else dev.nucleus]
#   --platform macos|linux [this machine's]
#   --manifest PATH        the record of what was installed [M /var/db/nucleus-logins-dashboard.deployed,
#                          L /var/lib/nucleus-logins-dashboard.deployed]
#
# The tailnet proxy must be able to open the socket: it is in the state
# folder (owner the dashboard user, 0700) with mode 0600, so only root can
# connect to it as the proxy (--proxy-uids names the uids the dashboard
# accepts; it does not open the folder). Caddy runs as root from its
# LaunchDaemon on macOS. On Linux the distribution's package runs Caddy as
# `caddy`, which cannot connect (review L8): run that proxy as root.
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
log_dir="/var/log/nucleus-logins-dashboard"
broker_socket="/var/run/nucleus-broker/broker.sock"
proxy_uids="0"
prefix="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
manifest=""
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
    --log-dir) need "$@"; log_dir="$2"; shift 2 ;;
    --broker-socket) need "$@"; broker_socket="$2"; shift 2 ;;
    --proxy-uids) need "$@"; proxy_uids="$2"; shift 2 ;;
    --prefix) need "$@"; prefix="$2"; shift 2 ;;
    --platform) need "$@"; platform="$2"; shift 2 ;;
    --manifest) need "$@"; manifest="$2"; shift 2 ;;
    -h|--help) sed -n '2,76p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) die "unknown option: $1" ;;
    *) steps+=("$1"); shift ;;
  esac
done

case "$platform" in
  macos)
    : "${user:=_nucleus-dashboard}" "${clients:=_nucleus-broker-clients}" "${state_dir:=/var/db/nucleus-logins-dashboard}"
    : "${manifest:=/var/db/nucleus-logins-dashboard.deployed}"
    root_group=wheel ;;
  linux)
    : "${user:=nucleus-dashboard}" "${clients:=nucleus-broker-clients}" "${state_dir:=/var/lib/nucleus-logins-dashboard}"
    : "${manifest:=/var/lib/nucleus-logins-dashboard.deployed}"
    root_group=root ;;
  *) die "unsupported platform: $platform (macos or linux)" ;;
esac
group="$user"

# Values that reach commands and generated files: plain names, absolute
# paths without spaces, quotes or `..`, numbers.
valid_name() { printf '%s' "$1" | grep -Eq '^[A-Za-z_][A-Za-z0-9_.-]{0,31}$'; }
valid_path() { case "$1" in /*) ;; *) return 1 ;; esac; ! printf '%s' "$1" | grep -Eq '[[:space:]"'"'"'`$\\|&;<>]|(^|/)\.\.(/|$)'; }
for n in user clients; do valid_name "${!n}" || die "--${n/clients/clients-group}: ${!n} is not a valid user or group name"; done
for p in binary web_src web_dist config_dir state_dir log_dir broker_socket manifest; do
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
# The marker in every folder this script created, and the full name of the
# user it creates (review M6, L1).
MARK=".deployed-by-nucleus-logins-dashboard"
REAL_NAME="Nucleus logins dashboard"

# Render a template into stdout.
render_file() {
  sed -e "s|__LAUNCHD_PREFIX__|$prefix|g" \
      -e "s|__DASHBOARD_USER__|$user|g" \
      -e "s|__DASHBOARD_GROUP__|$group|g" \
      -e "s|__BROKER_CLIENTS_GROUP__|$clients|g" \
      -e "s|__BINARY__|$binary|g" \
      -e "s|__CONFIG_DIR__|$config_dir|g" \
      -e "s|__STATE_DIR__|$state_dir|g" \
      -e "s|__LOG_DIR__|$log_dir|g" \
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
# The existing user is the one this script created (review L1): a shared
# system user (nobody, _www) would give every process of that user the TOTP
# secret and the socket.
user_is_ours() {
  if [ "$platform" = macos ]; then
    dscl . -read "/Users/$user" RealName 2>/dev/null | sed '1s/^RealName:[[:space:]]*//' | grep -qxF "$REAL_NAME"
  else
    [ "$(getent passwd "$user" | cut -d: -f5)" = "$REAL_NAME" ]
  fi
}
# A folder this script created: it holds the marker file.
owned_dir() { [ -d "$1" ] && [ ! -L "$1" ] && [ -f "$1/$MARK" ]; }
# List what a delete or an overwrite removes: the path, its entry count and
# its first entries (ADR-041: the exact list before a delete).
show_removal() {
  local p="$1" n
  if [ -d "$p" ] && [ ! -L "$p" ]; then
    n="$(find "$p" -mindepth 1 2>/dev/null | wc -l | tr -d ' ')"
    echo "  removes: $p ($n entries)"
    find "$p" -mindepth 1 -maxdepth 2 2>/dev/null | sort | head -20 | sed 's/^/    /'
    [ "$n" -le 20 ] || echo "    … and $((n - 20)) more"
  elif [ -e "$p" ] || [ -L "$p" ]; then
    echo "  removes: $p (a file)"
  fi
}
# Remove a folder this script created; refuse any other.
remove_owned() {
  local p="$1"
  [ -e "$p" ] || [ -L "$p" ] || return 0
  owned_dir "$p" || { problem "$p exists and was not created by this script (no $MARK); not removed"; return 1; }
  show_removal "$p"
  run rm -rf "$p"
}
# A folder below the state folder, which the dashboard user owns (review
# round 2 N2). lstat only (stat without -L): a symbolic link is refused, not
# followed. Missing is fine (created by the user).
check_user_dir() {
  local d="$1"
  if [ -L "$d" ]; then problem "$d is a symbolic link; not followed and not changed (remove it, then run the step again)"; return 1; fi
  [ -e "$d" ] || return 0
  [ -d "$d" ] || { problem "$d exists and is not a folder; not changed"; return 1; }
  if user_exists; then
    [ "$(owner_of "$d")" = "$(id -u "$user")" ] || { problem "$d is not owned by $user; not re-owned"; return 1; }
  fi
  [ "$(mode_of "$d")" = 700 ] || { problem "$d does not have mode 0700; not changed"; return 1; }
}
# The launchd log (macOS): in a root-owned folder, so the user cannot put a
# link where launchd opens it. The folder is the script's (marker); the log
# file is the user's, created empty by root inside that folder.
check_log_dir() {
  if [ -e "$log_dir" ] || [ -L "$log_dir" ]; then
    owned_dir "$log_dir" || { problem "$log_dir exists and was not created by this script (no $MARK)"; return 1; }
    [ "$(owner_of "$log_dir")" = 0 ] || { problem "$log_dir is not owned by root"; return 1; }
    [ $(( 8#$(mode_of "$log_dir") & 8#022 )) -eq 0 ] || { problem "$log_dir is writable by group or others"; return 1; }
  fi
  if [ -L "$log_dir/dashboard.log" ] || { [ -e "$log_dir/dashboard.log" ] && [ ! -f "$log_dir/dashboard.log" ]; }; then
    problem "$log_dir/dashboard.log is not a plain file; not changed"; return 1
  fi
}
make_log_dir() {
  if [ ! -e "$log_dir" ]; then
    run install -d -o root -g "$root_group" -m 0755 "$log_dir"
    mark_dir "$log_dir"
  fi
  record "$log_dir"
  [ -e "$log_dir/dashboard.log" ] || run install -o "$user" -g "$group" -m 0600 /dev/null "$log_dir/dashboard.log"
}
# Mark a folder this script just created.
mark_dir() { printf '%s\n' "$label" | install_text "$1/$MARK" 0644; }
# Record an installed path in the manifest (root, 0600).
record() {
  if [ "$apply" -eq 1 ]; then
    if [ ! -f "$manifest" ] || ! grep -qxF "$1" "$manifest"; then
      ( umask 077; printf '%s\n' "$1" >> "$manifest" )
      echo "  recorded in $manifest: $1"
    fi
  else
    echo "  would record in $manifest: $1"
  fi
}
dash_uid() { if user_exists; then id -u "$user"; else printf '%s' "${uid:-<uid>}"; fi; }

step_check() {
  echo "check (platform $platform, user $user)"
  if [ -x "$binary" ]; then protected "$binary" && echo "  ok: $binary is root-owned and every directory above it is protected"; else problem "$binary is missing; install the root-owned copy first (ADR-045 implementation notes, OS user setup)"; fi
  if [ -f "$web_src/index.html" ]; then echo "  ok: built page at $web_src"; else problem "$web_src/index.html is missing; build it (cd nucleus-dashboard/web && npm run build)"; fi
  local parent; parent="$(dirname "$web_dist")"
  while [ ! -e "$parent" ] && [ "$parent" != / ]; do parent="$(dirname "$parent")"; done
  protected "$parent" && echo "  ok: $parent (above the page copy) is protected"
  # Every folder above the state folder and the log folder is root's and
  # not writable by others: the user cannot move them (review round 2 N2).
  for d in "$state_dir" "$log_dir"; do
    parent="$(dirname "$d")"
    while [ ! -e "$parent" ] && [ ! -L "$parent" ] && [ "$parent" != / ]; do parent="$(dirname "$parent")"; done
    protected "$parent" && echo "  ok: $parent (above $d) is protected"
  done
  if user_exists; then
    local u; u="$(id -u "$user")"
    [ "$u" != 0 ] || problem "$user is root"
    [ "$u" != "${SUDO_UID:-$(id -u)}" ] || problem "$user is the user running this script; the dashboard needs its own OS user"
    user_is_ours || problem "$user exists but was not created by this script (full name is not \"$REAL_NAME\"); use a new user name"
    echo "  ok: user $user exists (uid $u)"
  else
    echo "  user $user does not exist yet (step user creates it)"
  fi
  local d
  for d in "$config_dir" "$state_dir" "$web_dist" "$web_dist.new" "$web_dist.old"; do
    if [ -e "$d" ] || [ -L "$d" ]; then
      owned_dir "$d" || problem "$d exists and was not created by this script (no $MARK); choose another path"
    fi
  done
  if [ -e "$daemon_file" ] && ! grep -qF "nucleus-logins-dashboard" "$daemon_file"; then
    problem "$daemon_file exists and is not this dashboard's"
  fi
  if [ "$platform" = macos ]; then
    dscl . -read "/Groups/$clients" PrimaryGroupID >/dev/null 2>&1 || problem "the broker clients group $clients does not exist; set up the broker first"
  else
    getent group "$clients" >/dev/null 2>&1 || problem "the broker clients group $clients does not exist; set up the broker first"
  fi
}

step_user() {
  echo "user"
  if user_exists; then
    user_is_ours || { problem "$user exists but was not created by this script (full name is not \"$REAL_NAME\")"; return; }
    echo "  $user exists (uid $(id -u "$user")); not changed"
    return
  fi
  if [ "$platform" = macos ]; then
    [ -n "$uid" ] && [ -n "$gid" ] || { problem "a new user on macOS needs --uid and --gid (free ids below 500)"; return; }
    if dscl . -search /Users UniqueID "$uid" 2>/dev/null | grep -q .; then problem "uid $uid is taken"; return; fi
    if dscl . -search /Groups PrimaryGroupID "$gid" 2>/dev/null | grep -q .; then problem "gid $gid is taken"; return; fi
    run dscl . -create "/Groups/$group" PrimaryGroupID "$gid"
    run dscl . -create "/Users/$user" UniqueID "$uid"
    run dscl . -create "/Users/$user" PrimaryGroupID "$gid"
    run dscl . -create "/Users/$user" UserShell /usr/bin/false
    run dscl . -create "/Users/$user" NFSHomeDirectory "$state_dir"
    run dscl . -create "/Users/$user" RealName "$REAL_NAME"
    run dscl . -create "/Users/$user" IsHidden 1
    run dseditgroup -o edit -a "$user" -t user "$clients"
  else
    local ids=()
    [ -z "$gid" ] || ids=(--gid "$gid")
    run groupadd --system ${ids[@]+"${ids[@]}"} "$group"
    ids=()
    [ -z "$uid" ] || ids=(--uid "$uid")
    run useradd --system ${ids[@]+"${ids[@]}"} --gid "$group" --groups "$clients" --comment "$REAL_NAME" --home-dir "$state_dir" --no-create-home --shell /usr/sbin/nologin "$user"
  fi
}

step_dirs() {
  echo "dirs"
  local before="$problems" d
  # An existing folder is changed only when this script created it, and
  # only when it still has the owner and mode it was given (review M6).
  if [ -e "$config_dir" ] || [ -L "$config_dir" ]; then
    owned_dir "$config_dir" || problem "$config_dir exists and was not created by this script (no $MARK)"
    [ "$(owner_of "$config_dir")" = 0 ] || problem "$config_dir is not owned by root"
  fi
  if [ -e "$state_dir" ] || [ -L "$state_dir" ]; then
    owned_dir "$state_dir" || problem "$state_dir exists and was not created by this script (no $MARK)"
    if user_exists; then [ "$(owner_of "$state_dir")" = "$(id -u "$user")" ] || problem "$state_dir is not owned by $user"; fi
    [ "$(mode_of "$state_dir")" = 700 ] || problem "$state_dir does not have mode 0700"
  fi
  # The folders inside the state folder belong to the dashboard user, who
  # can replace any of them with a symbolic link. They are never followed
  # and never re-owned (review round 2 N2): a symbolic link, a non-folder, a
  # folder of another owner or with another mode is a problem; a missing
  # one is created by the user itself, so the kernel allows only what that
  # user may do.
  for d in "$state_dir/run" "$state_dir/totp" "$state_dir/tier2"; do
    check_user_dir "$d" || true
  done
  if [ "$platform" = macos ]; then check_log_dir || true; fi
  [ "$problems" -eq "$before" ] || return 0
  if [ ! -e "$config_dir" ]; then
    run install -d -o root -g "$root_group" -m 0755 "$config_dir"
    mark_dir "$config_dir"
  fi
  record "$config_dir"
  if [ ! -e "$state_dir" ]; then
    # Root's until the marker is written: the user cannot put a link where
    # root writes it. Then given to the user (-h: never through a link).
    run install -d -o root -g "$root_group" -m 0700 "$state_dir"
    mark_dir "$state_dir"
    run chown -h "$user:$group" "$state_dir"
  fi
  for d in "$state_dir/run" "$state_dir/totp" "$state_dir/tier2"; do
    if [ -e "$d" ]; then
      echo "  ok: $d (the user's, 0700); not changed"
    else
      run sudo -u "$user" mkdir -m 0700 "$d"
    fi
  done
  if [ "$platform" = macos ]; then make_log_dir; fi
  echo "  kept by uninstall: $state_dir (the TOTP secret)"
}

step_web() {
  echo "web"
  [ -f "$web_src/index.html" ] || { problem "$web_src/index.html is missing"; return; }
  local before="$problems" d
  for d in "$web_dist" "$web_dist.new" "$web_dist.old"; do
    if [ -e "$d" ] || [ -L "$d" ]; then
      owned_dir "$d" || problem "$d exists and was not created by this script (no $MARK); not replaced"
    fi
  done
  [ "$problems" -eq "$before" ] || return 0
  [ -d "$(dirname "$web_dist")" ] || run install -d -o root -g "$root_group" -m 0755 "$(dirname "$web_dist")"
  remove_owned "$web_dist.new" || return 0
  run cp -R "$web_src" "$web_dist.new"
  if [ "$apply" -eq 1 ]; then printf '%s\n' "$label" > "$web_dist.new/$MARK"; else echo "  would write: $web_dist.new/$MARK"; fi
  run chown -R "root:$root_group" "$web_dist.new"
  run chmod -R u+rwX,go+rX,go-w "$web_dist.new"
  remove_owned "$web_dist.old" || return 0
  if [ -e "$web_dist" ]; then
    echo "  replaces the previous copy:"
    show_removal "$web_dist"
    run mv "$web_dist" "$web_dist.old"
  fi
  run mv "$web_dist.new" "$web_dist"
  if [ "$apply" -eq 1 ]; then
    remove_owned "$web_dist.old" || return 0
  elif [ -e "$web_dist" ]; then
    echo "  would run: rm -rf $web_dist.old (the previous copy listed above)"
  fi
  record "$web_dist"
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
  if [ -e "$config_dir" ] && ! owned_dir "$config_dir"; then
    problem "$config_dir exists and was not created by this script (no $MARK); not written"
    return
  fi
  [ ! -e "$config_dir/nucleus.toml" ] || echo "  overwrites: $config_dir/nucleus.toml"
  render_file logins-dashboard.toml.example | install_text "$config_dir/nucleus.toml" 0644
}

step_totp() {
  echo "totp"
  if [ -e "$totp_file" ]; then echo "  $totp_file exists; not replaced (run totp-setup --force as $user to replace it)"; return; fi
  echo "  the URI it prints goes into a new authenticator entry (not the workspace dashboard's)"
  run sudo -u "$user" env -i HOME="$state_dir" PATH=/usr/bin:/bin NUCLEUS_WORKSPACE_ROOT="$config_dir" \
    NUCLEUS_USER_NAME=logins-dashboard NUCLEUS_TIER2_DIR="$state_dir/tier2" \
    sh -c 'cd "$1" && exec "$2" operator-auth totp-setup' sh "$config_dir" "$binary"
}

step_daemon() {
  echo "daemon"
  if [ -e "$daemon_file" ]; then
    grep -qF "nucleus-logins-dashboard" "$daemon_file" || { problem "$daemon_file exists and is not this dashboard's; not replaced"; return; }
    echo "  overwrites: $daemon_file"
  fi
  record "$daemon_file"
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
  if [ "$platform" = macos ]; then
    echo "  check: the log at $log_dir/dashboard.log names the proxy socket $state_dir/run/proxy.sock"
  else
    echo "  check: journalctl -u nucleus-logins-dashboard names the proxy socket $state_dir/run/proxy.sock"
  fi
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
  echo "uninstall (what $manifest names)"
  if [ ! -f "$manifest" ]; then
    problem "no manifest at $manifest: nothing here was installed by this script; nothing removed"
    return
  fi
  local p before="$problems" files=() dirs=()
  while IFS= read -r p; do
    [ -n "$p" ] || continue
    valid_path "$p" || { problem "the manifest names an invalid path: $p"; continue; }
    if [ -d "$p" ] && [ ! -L "$p" ]; then
      owned_dir "$p" || { problem "$p is in the manifest but has no $MARK; not removed"; continue; }
      dirs+=("$p")
    elif [ -e "$p" ] || [ -L "$p" ]; then
      grep -qF "nucleus-logins-dashboard" "$p" 2>/dev/null || { problem "$p is in the manifest but is not this dashboard's file; not removed"; continue; }
      files+=("$p")
    fi
  done < "$manifest"
  [ "$problems" -eq "$before" ] || return 0
  if [ "$platform" = macos ]; then
    if [ "$apply" -eq 1 ]; then launchctl bootout "system/$label" 2>/dev/null || true; else echo "  would run: launchctl bootout system/$label (when loaded)"; fi
  else
    run systemctl disable --now nucleus-logins-dashboard.service
  fi
  for p in ${files[@]+"${files[@]}"}; do show_removal "$p"; run rm -f "$p"; done
  for p in ${dirs[@]+"${dirs[@]}"}; do show_removal "$p"; run rm -rf "$p"; done
  show_removal "$manifest"
  run rm -f "$manifest"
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
