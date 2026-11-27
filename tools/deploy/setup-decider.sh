#!/usr/bin/env bash
# Install the swarm's decider (ADR-049 §2.2) on the public server, with its
# own TLS front and the receiver of its certificate. Run it as root there.
# It is a DRY RUN unless --apply is given: it prints every command it would
# run and changes nothing. Every step can be run again after a failure at
# any step: folders of a test prefix get their marker first, accounts and
# keys are created only when missing, and every other step is idempotent.
#
# What it sets up (names from `nucleus instance names`: <base> is
# nucleus-decider for the live instance, <prefix>-decider for a test one;
# <user> is the same with `.` as `-`):
#   the decider   system user <user>; binary /usr/local/lib/<base>/nucleus-decider
#                 (root, 0755); settings /etc/<base>/decider.toml (root, group
#                 <user>, 0640); key and state in /var/lib/<base> (<user>, 0700);
#                 unit <user>.service (hardened, loopback only, restart on
#                 failure). `nucleus-decider check` runs on every apply, `keygen`
#                 when the key is missing and `init` when the state file is.
#   the TLS front its own system user <user>-tls and unit <user>-tls.service: the
#                 web server binary given by --caddy, copied root-owned into
#                 /usr/local/lib/<base>-tls; its configuration
#                 /etc/<base>-tls/Caddyfile listens only on --port for --name,
#                 serves /etc/<base>-tls/tls/{cert,key}.pem (root, group
#                 <user>-tls, 0640) and forwards the decider's routes to its
#                 loopback address. It never uses ports 80 or 443 and never
#                 touches the server's own web server.
#   the receiver  user <user>-certin whose only SSH key (--delivery-key, the
#                 certificate job's public key) runs a forced command that
#                 accepts a certificate and key on standard input; the root
#                 path unit <user>-certin.path validates and installs them and
#                 reloads only the front (tools/deploy/decider-cert-in.sh).
#
# Usage (as root on the public server, from a root-owned copy of this
# repository: root runs this script, its helpers and the binaries it is
# given, and refuses them unless root owns them and nobody else can write
# them, along their whole path):
#   tools/deploy/setup-decider.sh --config <decider.toml> --binary <nucleus-decider> \
#       --caddy <caddy binary> [--caddy-sha256 <hex>] --name <decider host> --port <port> \
#       [--delivery-key <certificate job's .pub>] [--apply] [--apply-firewall]
#   tools/deploy/setup-decider.sh --print-config-template      # a decider.toml for this instance
#   tools/deploy/setup-decider.sh --remove [--apply]           # see tools/deploy/README.md
#
#   --workspace-root <dir>  the checkout whose .env / nucleus.toml give the
#                           instance (default: this checkout); NUCLEUS_LAUNCHD_PREFIX
#                           in the environment names a test prefix
#   --nucleus-bin <file>    the nucleus binary that answers `instance names`
#                           (needed for a test prefix; the live names need none)
#   --max-body <bytes>      the front's request limit (default: the settings'
#                           max_body_bytes, else 8192)
#
# NUCLEUS_FAKE_OS, NUCLEUS_FAKE_UID, NUCLEUS_FAKE_ROOT_UID, NUCLEUS_FAKE_SYSROOT
# and NUCLEUS_TEST_STEP_RUNNER are for the tests only.

set -euo pipefail
umask 022
[ -n "${NUCLEUS_FAKE_SYSROOT:-}" ] || PATH=/usr/sbin:/usr/bin:/sbin:/bin

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"
APPLY=0 APPLY_FIREWALL=0 PRINT_TEMPLATE=0 REMOVE=0
CONFIG="" BINARY="" CADDY="" CADDY_SHA="" NAME="" PORT="" DELIVERY_KEY="" MAX_BODY=""

usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --apply-firewall) APPLY_FIREWALL=1 ;;
    --print-config-template) PRINT_TEMPLATE=1 ;;
    --remove) REMOVE=1 ;;
    --config) CONFIG="${2:?}"; shift ;;
    --binary) BINARY="${2:?}"; shift ;;
    --caddy) CADDY="${2:?}"; shift ;;
    --caddy-sha256) CADDY_SHA="${2:?}"; shift ;;
    --name) NAME="${2:?}"; shift ;;
    --port) PORT="${2:?}"; shift ;;
    --delivery-key) DELIVERY_KEY="${2:?}"; shift ;;
    --max-body) MAX_BODY="${2:?}"; shift ;;
    --workspace|--workspace-root) ROOT="${2:?}"; shift ;;
    --nucleus-bin) export NUCLEUS_BIN="${2:?}"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done
[ "$OS" = Linux ] || { echo "the decider's installation is for Linux (systemd); this is $OS" >&2; exit 2; }
[ -d "$ROOT" ] || { echo "the workspace root $ROOT does not exist" >&2; exit 2; }
ROOT="$(cd "$ROOT" && pwd)"
RUN_UID="${NUCLEUS_FAKE_UID:-$(id -u)}"

if [ "$APPLY" = 1 ] && [ "$RUN_UID" != 0 ]; then
  echo "--apply needs root (run it as root on the public server; the dry run needs no root)" >&2; exit 1
fi
# Review H3: root runs this script's files only when root owns them and
# nobody else can write them (checked before any of them is read as root).
script_files_trusted() {
  local f d o m fake=""
  [ -z "${NUCLEUS_FAKE_SYSROOT:-}" ] || fake="${NUCLEUS_FAKE_ROOT_UID:-}"
  for f in setup-decider.sh instance-names.sh; do
    d="$SCRIPT_DIR/$f"
    while :; do
      o="$(stat -c %u -- "$d")" m="$(stat -c %a -- "$d")"
      if { [ "$o" != 0 ] && [ "$o" != "$fake" ]; } || { [ $((8#$m & 022)) != 0 ] && ! { [ -d "$d" ] && [ $((8#$m & 01000)) != 0 ]; }; }; then
        echo "refused: $d (uid $o, mode $m) is not owned by root or is writable by others; run this from a root-owned copy of the repository (tools/deploy/README.md, The decider)" >&2
        exit 2
      fi
      [ "$d" != / ] || break
      d="$(dirname "$d")"
    done
  done
}
ROOT_RUN=0
if [ "$APPLY" = 1 ] || [ "$RUN_UID" = 0 ]; then ROOT_RUN=1; script_files_trusted; fi

# shellcheck source=tools/deploy/instance-names.sh
. "$SCRIPT_DIR/instance-names.sh"
if [ "$ROOT_RUN" = 1 ]; then
  for f in decider-cert-in.sh decider.service.example decider-tls.service.example decider-tls.Caddyfile.example \
           decider-certin.path.example decider-certin.service.example decider-certin.timer.example; do
    trusted_path "$SCRIPT_DIR/$f" "the helper" >/dev/null || exit 2
  done
  # instance_names runs the nucleus binary (as root here).
  nb="${NUCLEUS_BIN:-$ROOT/target/release/nucleus}"
  if [ -x "$nb" ]; then NUCLEUS_BIN="$(trusted_path "$nb" "the nucleus binary")" || exit 2; export NUCLEUS_BIN; fi
fi
instance_names "$ROOT" linux || { echo "refused: the decider's names (see above)" >&2; exit 2; }

DEC_USER="$DECIDER_UNIT"
DEC_LIB="/usr/local/lib/$DECIDER_BASE"
DEC_ETC="/etc/$DECIDER_BASE"
DEC_STATE="/var/lib/$DECIDER_BASE"
DEC_UNIT="$DECIDER_UNIT.service"
TLS_USER="$DECIDER_UNIT-tls"
TLS_LIB="/usr/local/lib/$DECIDER_BASE-tls"
TLS_ETC="/etc/$DECIDER_BASE-tls"
TLS_STATE="/var/lib/$DECIDER_BASE-tls"
TLS_RUN_NAME="$DECIDER_BASE-tls"
TLS_UNIT="$DECIDER_UNIT-tls.service"
IN_USER="$DECIDER_UNIT-certin"
IN_HOME="/var/lib/$DECIDER_BASE-certin"
IN_UNIT="$DECIDER_UNIT-certin"
UNIT_DIR=/etc/systemd/system
for u in "$DEC_USER" "$TLS_USER" "$IN_USER"; do
  [ "${#u}" -le 32 ] || { echo "refused: the account name $u is longer than 32 characters; use a shorter prefix" >&2; exit 2; }
done
KIND_WORD=live
[ "$INSTANCE_KIND" = test ] && KIND_WORD=test

# ── the settings template ──────────────────────────────────────────────────
render_config_template() {
  sed -e "s|__DEC_STATE__|$DEC_STATE|g" -e "s|^instance = \"[a-z]*\"|instance = \"$KIND_WORD\"|" "$ROOT/tools/decider/decider.toml.example"
}
if [ "$PRINT_TEMPLATE" = 1 ]; then render_config_template; exit 0; fi

step() {
  printf '+ %s\n' "$*"
  if [ "$APPLY" = 1 ]; then
    if [ -n "${NUCLEUS_FAKE_SYSROOT:-}" ] && [ -n "${NUCLEUS_TEST_STEP_RUNNER:-}" ]; then
      "$NUCLEUS_TEST_STEP_RUNNER" "$@"
    else
      "$@"
    fi
  fi
}
# A step whose own output is not shown (the line is).
quiet_step() {
  printf '+ %s\n' "$*"
  if [ "$APPLY" = 1 ]; then
    if [ -n "${NUCLEUS_FAKE_SYSROOT:-}" ] && [ -n "${NUCLEUS_TEST_STEP_RUNNER:-}" ]; then
      "$NUCLEUS_TEST_STEP_RUNNER" "$@" >/dev/null
    else
      "$@" >/dev/null
    fi
  fi
}
# A step run as an unprivileged user: a new session without root's
# terminal (setsid; nothing it starts can type into root's shell), its
# input from /dev/null and its output through a pipe (review L11).
user_step() {  # [--quiet] <user> <command…>  (--quiet: its output is not shown)
  local out=/dev/stdout
  [ "$1" != --quiet ] || { out=/dev/null; shift; }
  local u="$1"; shift
  printf '+ %s\n' "setsid --wait setpriv --reuid=$u --regid=$u --clear-groups -- $*"
  if [ "$APPLY" = 1 ]; then
    if [ -n "${NUCLEUS_FAKE_SYSROOT:-}" ] && [ -n "${NUCLEUS_TEST_STEP_RUNNER:-}" ]; then
      "$NUCLEUS_TEST_STEP_RUNNER" setpriv "$u" "$@" </dev/null 2>&1 | cat > "$out"
    else
      setsid --wait setpriv --reuid="$u" --regid="$u" --clear-groups -- "$@" </dev/null 2>&1 | cat > "$out"
    fi
  fi
}
account_exists() { getent passwd "$1" >/dev/null 2>&1; }

# A folder of a test prefix: created with its marker first, by rename, so a
# failed run leaves it absent or complete (the signer's review finding).
prepare_dir() {
  [ -z "$INSTANCE_DEFAULT" ] || return 0
  [ ! -d "$(sys_path "$1")" ] || return 0
  step sh -eu -c '
    dest=$1
    marker=$2
    prefix=$3
    parent=${dest%/*}
    mkdir -p "$parent"
    stage=$(mktemp -d "$parent/.nucleus-decider.XXXXXXXX")
    cleanup() { rm -rf "${stage:?}"; }; trap cleanup EXIT
    printf "%s\n" "$prefix" > "$stage/$marker"
    chmod 0644 "$stage/$marker"
    chmod 0755 "$stage"
    [ ! -e "$dest" ]
    mv "$stage" "$dest"
  ' prepare-decider-dir "$1" "$INSTANCE_MARKER" "$INSTANCE_PREFIX"
}

# A unit as installed: the template with this instance's names and, for a
# test prefix, the install marker line.
render() {  # <template> [extra sed args…]
  local tmpl="$1"; shift
  sed -e "s|__DEC_USER__|$DEC_USER|g" -e "s|__DEC_LIB__|$DEC_LIB|g" -e "s|__DEC_ETC__|$DEC_ETC|g" \
      -e "s|__DEC_STATE__|$DEC_STATE|g" -e "s|__TLS_USER__|$TLS_USER|g" -e "s|__TLS_LIB__|$TLS_LIB|g" \
      -e "s|__TLS_ETC__|$TLS_ETC|g" -e "s|__TLS_STATE_NAME__|$DECIDER_BASE-tls|g" \
      -e "s|__TLS_RUN_NAME__|$TLS_RUN_NAME|g" -e "s|__TLS_UNIT__|$TLS_UNIT|g" \
      -e "s|__IN_USER__|$IN_USER|g" -e "s|__IN_HOME__|$IN_HOME|g" -e "s|__IN_UNIT__|$IN_UNIT|g" \
      "$@" "$SCRIPT_DIR/$tmpl"
  [ -n "$INSTANCE_DEFAULT" ] || echo "# nucleus-instance: $INSTANCE_PREFIX"
}

TMPFILES=()
trap 'rm -f "${TMPFILES[@]+"${TMPFILES[@]}"}"' EXIT
tmpfile() { local f; f="$(mktemp)"; TMPFILES+=("$f"); printf '%s' "$f"; }

# Every destination before any step: no symbolic link on the way, nothing of
# another owner adopted, and (test prefix) an existing folder must carry
# this prefix's marker.
check_all_dests() {
  local d f
  for d in "$DEC_LIB" "$DEC_ETC" "$TLS_LIB" "$TLS_ETC" "$IN_HOME"; do
    check_dest "$d" dir || exit 2
  done
  check_dest "$DEC_STATE" dir "$(id -u "$DEC_USER" 2>/dev/null || echo 0)" || exit 2
  check_dest "$TLS_STATE" dir "$(id -u "$TLS_USER" 2>/dev/null || echo 0)" || exit 2
  for f in "$UNIT_DIR/$DEC_UNIT" "$UNIT_DIR/$TLS_UNIT" "$UNIT_DIR/$IN_UNIT.path" "$UNIT_DIR/$IN_UNIT.service" "$UNIT_DIR/$IN_UNIT.timer"; do
    check_dest "$f" file || exit 2
    if [ -f "$(sys_path "$f")" ] && ! installed_for_this_instance "$(sys_path "$f")"; then
      echo "refused: $(sys_path "$f") exists and was not installed for the prefix $INSTANCE_PREFIX" >&2; exit 2
    fi
  done
  # A test prefix's account must be this install's: its state folder (made
  # in the same run, marker first) carries the marker.
  if [ -z "$INSTANCE_DEFAULT" ]; then
    for u in "$DEC_USER:$DEC_STATE" "$TLS_USER:$TLS_ETC" "$IN_USER:$IN_HOME"; do
      if account_exists "${u%%:*}" && [ "$(cat "$(sys_path "${u#*:}")/$INSTANCE_MARKER" 2>/dev/null)" != "$INSTANCE_PREFIX" ]; then
        echo "refused: the account ${u%%:*} exists and was not created for the prefix $INSTANCE_PREFIX" >&2; exit 2
      fi
    done
  fi
}

# ── removal ────────────────────────────────────────────────────────────────
if [ "$REMOVE" = 1 ]; then
  check_all_dests
  echo "decider removal — $( [ "$APPLY" = 1 ] && echo APPLY || echo 'dry run: nothing is changed' )"
  echo "  kept: $DEC_ETC (settings), $DEC_STATE (the decider's key and state), the account $DEC_USER"
  for u in "$IN_UNIT.timer" "$IN_UNIT.path" "$TLS_UNIT" "$DEC_UNIT"; do
    if [ -f "$(sys_path "$UNIT_DIR/$u")" ] || [ "$APPLY" = 0 ]; then step systemctl disable --now "$u"; fi
  done
  for f in "$UNIT_DIR/$IN_UNIT.timer" "$UNIT_DIR/$IN_UNIT.path" "$UNIT_DIR/$IN_UNIT.service" "$UNIT_DIR/$TLS_UNIT" "$UNIT_DIR/$DEC_UNIT"; do
    if [ -e "$(sys_path "$f")" ] || [ "$APPLY" = 0 ]; then step rm -f "${f:?}"; fi
  done
  step systemctl daemon-reload
  for d in "$IN_HOME" "$TLS_ETC" "$TLS_LIB" "$TLS_STATE" "$DEC_LIB"; do
    if [ -e "$(sys_path "$d")" ] || [ "$APPLY" = 0 ]; then step rm -rf "${d:?}"; fi
  done
  # A delivery still running keeps the receiving user busy (review L10):
  # the removal goes on and says so; a later run removes the account.
  LEFT=0
  for u in "$IN_USER" "$TLS_USER"; do
    if account_exists "$u" || [ "$APPLY" = 0 ]; then
      step userdel "$u" || { echo "the account $u is still in use (a delivery or a login running): run this removal again" >&2; LEFT=1; }
    fi
  done
  cat <<EOF

Left for the operator (after a copy of the key and state is kept, if the
decider may come back): rm -rf $DEC_STATE $DEC_ETC; userdel $DEC_USER; the
firewall rule for the front's port; an AllowUsers/AllowGroups entry for
$IN_USER in sshd_config, if one was added; the binary of the earlier
installer, /usr/local/bin/nucleus-decider, if it is still there; and on the
certificate job's machine tools/deploy/setup-decider-cert.sh --remove.
EOF
  [ "$APPLY" = 1 ] || echo "dry run: nothing changed"
  exit "$LEFT"
fi

# ── the inputs ─────────────────────────────────────────────────────────────
fail() { echo "$*" >&2; exit 2; }
[ -n "$CONFIG" ] || fail "--config <decider.toml> is required (--print-config-template prints one for this instance)"
[ -f "$CONFIG" ] || fail "no settings file at $CONFIG"
[ -n "$BINARY" ] || fail "--binary <nucleus-decider> is required"
[ -f "$BINARY" ] && [ -x "$BINARY" ] || fail "no executable decider binary at $BINARY (build it with cargo build --release -p nucleus-decider and copy it here)"
[ -n "$CADDY" ] || fail "--caddy <path> is required: the web server binary of the front"
if [ ! -f "$CADDY" ] || [ ! -x "$CADDY" ]; then
  fail "no executable web server binary at $CADDY. This script downloads nothing: copy a Caddy binary to this server (the distribution's package, or a release from the Caddy project, checked against its published checksum) and give its path with --caddy. It needs no DNS module."
fi
case "$NAME" in ""|*[!a-z0-9.-]*|.*|*.|*..*) fail "--name must be the decider's host name (lower-case letters, digits, '.', '-'), not '$NAME'" ;; esac
case "$NAME" in *.*) ;; *) fail "--name must be a fully qualified host name, not '$NAME'" ;; esac
case "$PORT" in ""|*[!0-9]*) fail "--port must be a number, not '$PORT'" ;; esac
[ "$PORT" -ge 1024 ] && [ "$PORT" -le 65535 ] || fail "--port $PORT: give a port from 1024 to 65535 (80 and 443 belong to the server's own web server)"
case "$CADDY_SHA" in ""|[0-9a-f]*) ;; *) fail "--caddy-sha256 must be the binary's SHA-256 in hex" ;; esac
[ -z "$CADDY_SHA" ] || [ "${#CADDY_SHA}" = 64 ] || fail "--caddy-sha256 must be 64 hex digits"
# Review H3: what root runs or installs is root's and writable by nobody else.
if [ "$ROOT_RUN" = 1 ]; then
  BINARY="$(trusted_path "$BINARY" "the decider binary")" || exit 2
  CADDY="$(trusted_path "$CADDY" "the web server binary")" || exit 2
  CONFIG="$(trusted_path "$CONFIG" "the settings file")" || exit 2
  if [ -n "$DELIVERY_KEY" ]; then DELIVERY_KEY="$(trusted_path "$DELIVERY_KEY" "the delivery key")" || exit 2; fi
fi
if [ -n "$CADDY_SHA" ] && [ "$(sha256_of "$CADDY")" != "$CADDY_SHA" ]; then
  fail "refused: $CADDY does not have the SHA-256 given by --caddy-sha256 (it has $(sha256_of "$CADDY"))"
fi

toml_value() {  # <key>: a top-level string or number value of the settings
  sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*\"\{0,1\}\([^\"#]*\)\"\{0,1\}[[:space:]]*\(#.*\)\{0,1\}$/\1/p" "$CONFIG" | head -1 | sed 's/[[:space:]]*$//'
}
LISTEN="$(toml_value listen)"; LISTEN="${LISTEN:-127.0.0.1:7390}"
STATE_FILE="$(toml_value state_file)"
KEY_FILE="$(toml_value key_file)"
CFG_KIND="$(toml_value instance)"
BODY="$(toml_value max_body_bytes)"; MAX_BODY="${MAX_BODY:-${BODY:-8192}}"
case "$MAX_BODY" in ""|*[!0-9]*) fail "max_body_bytes must be a number" ;; esac
case "$LISTEN" in
  127.*:*|"[::1]":*) ;;
  *) fail "listen = $LISTEN: the decider listens on a loopback address, behind its TLS front" ;;
esac
LISTEN_PORT="${LISTEN##*:}"
[ "$LISTEN_PORT" != "$PORT" ] || fail "--port $PORT is the decider's own loopback port; give the front another one"
[ "$CFG_KIND" = "$KIND_WORD" ] || fail "instance = \"$CFG_KIND\" in $CONFIG: this is the $KIND_WORD instance (prefix $INSTANCE_PREFIX)"
# Review L8: a test instance beside the live one shares none of its ports.
if [ -z "$INSTANCE_DEFAULT" ]; then
  LIVE_CFG="$(sys_path /etc/nucleus-decider/decider.toml)" LIVE_CF="$(sys_path /etc/nucleus-decider-tls/Caddyfile)"
  LIVE_LISTEN="$(sed -n 's/^[[:space:]]*listen[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$LIVE_CFG" 2>/dev/null | head -1 || true)"
  LIVE_PORT="$(sed -n 's/^https:\/\/[^:]*:\([0-9]*\) {$/\1/p' "$LIVE_CF" 2>/dev/null | head -1 || true)"
  for p in "${LIVE_LISTEN##*:}" "$LIVE_PORT"; do
    [ -n "$p" ] || continue
    [ "$p" != "$PORT" ] && [ "$p" != "${LISTEN##*:}" ] || fail "port $p is the live decider's (its listen ${LIVE_LISTEN:-none}, its front ${LIVE_PORT:-none}): give the test instance other ports"
  done
fi
for v in "$STATE_FILE" "$KEY_FILE"; do
  case "$v" in
    "$DEC_STATE"/*) ;;
    *) fail "state_file and key_file must be in $DEC_STATE (the only folder the decider may write), not '$v'" ;;
  esac
  case "$v" in *[!A-Za-z0-9._/-]*|*/../*|*/./*) fail "unexpected characters in '$v'" ;; esac
done
if ! out="$("$BINARY" check --config "$CONFIG" 2>&1)"; then
  fail "the decider refuses $CONFIG: $out"
fi
if [ -n "$DELIVERY_KEY" ]; then
  [ -f "$DELIVERY_KEY" ] || fail "no public key at $DELIVERY_KEY"
  KEYLINE="$(grep -v '^[[:space:]]*\(#\|$\)' "$DELIVERY_KEY" || true)"
  [ "$(printf '%s\n' "$KEYLINE" | grep -c .)" = 1 ] || fail "$DELIVERY_KEY must hold exactly one public key"
  case "$KEYLINE" in
    "ssh-ed25519 "*) ;;
    *) fail "$DELIVERY_KEY: the delivery key is an ssh-ed25519 public key (setup-decider-cert.sh prints it), with no options" ;;
  esac
  KEYLINE="$(printf '%s' "$KEYLINE" | awk '{print $1, $2}')"
  case "$KEYLINE" in *[!A-Za-z0-9+/=\ -]*) fail "$DELIVERY_KEY: unexpected characters" ;; esac
fi

check_all_dests

echo "decider setup — $( [ "$APPLY" = 1 ] && echo APPLY || echo 'dry run: nothing is changed' )"
echo "  instance:        $INSTANCE_KIND (prefix $INSTANCE_PREFIX)"
echo "  decider:         user $DEC_USER, $DEC_LIB/nucleus-decider, $DEC_ETC/decider.toml, state $DEC_STATE, unit $DEC_UNIT, listens on $LISTEN"
echo "  TLS front:       user $TLS_USER, unit $TLS_UNIT, https://$NAME:$PORT -> $LISTEN (certificate in $TLS_ETC/tls)"
echo "  receiver:        user $IN_USER (forced command only), $IN_HOME, units $IN_UNIT.path / .service"
echo

# ── the steps ──────────────────────────────────────────────────────────────
prepare_dir "$DEC_STATE"
prepare_dir "$TLS_ETC"
prepare_dir "$IN_HOME"
account_exists "$DEC_USER" || step useradd --system --user-group --no-create-home --home-dir "$DEC_STATE" --shell /usr/sbin/nologin "$DEC_USER"
account_exists "$TLS_USER" || step useradd --system --user-group --no-create-home --home-dir "$TLS_STATE" --shell /usr/sbin/nologin "$TLS_USER"
# The receiving account's shell runs the forced command, so it is /bin/sh;
# its only key is forced to that command and it has no password ('*': no
# password login, and not "locked", which sshd without PAM would refuse).
account_exists "$IN_USER" || step useradd --system --user-group --no-create-home --home-dir "$IN_HOME" --shell /bin/sh "$IN_USER"
step usermod -p '*' "$IN_USER"

prepare_dir "$DEC_LIB"
step install -d -o root -g root -m 0755 "$DEC_LIB"
step install -o root -g root -m 0755 "$BINARY" "$DEC_LIB/nucleus-decider"
step install -o root -g root -m 0755 "$SCRIPT_DIR/decider-cert-in.sh" "$DEC_LIB/decider-cert-in"
prepare_dir "$DEC_ETC"
step install -d -o root -g "$DEC_USER" -m 0750 "$DEC_ETC"
step install -o root -g "$DEC_USER" -m 0640 "$CONFIG" "$DEC_ETC/decider.toml"
step install -d -o "$DEC_USER" -g "$DEC_USER" -m 0700 "$DEC_STATE"
user_step "$DEC_USER" "$DEC_LIB/nucleus-decider" check --config "$DEC_ETC/decider.toml"
if [ -e "$(sys_path "$KEY_FILE")" ] && [ "$APPLY" = 1 ]; then
  echo "key exists: $KEY_FILE (never replaced)"
else
  user_step --quiet "$DEC_USER" "$DEC_LIB/nucleus-decider" keygen --config "$DEC_ETC/decider.toml"
fi
if [ -e "$(sys_path "$STATE_FILE")" ] && [ "$APPLY" = 1 ]; then
  echo "state file exists: $STATE_FILE (never replaced)"
else
  user_step "$DEC_USER" "$DEC_LIB/nucleus-decider" init --config "$DEC_ETC/decider.toml"
fi

prepare_dir "$TLS_LIB"
step install -d -o root -g root -m 0755 "$TLS_LIB"
step install -o root -g root -m 0755 "$CADDY" "$TLS_LIB/caddy"
step install -d -o root -g "$TLS_USER" -m 0750 "$TLS_ETC"
step install -d -o root -g "$TLS_USER" -m 0750 "$TLS_ETC/tls"
CADDYFILE="$(tmpfile)"
render decider-tls.Caddyfile.example -e "s|__NAME__|$NAME|g" -e "s|__PORT__|$PORT|g" \
  -e "s|__CERT__|$TLS_ETC/tls/cert.pem|g" -e "s|__KEY__|$TLS_ETC/tls/key.pem|g" \
  -e "s|__UPSTREAM__|$LISTEN|g" -e "s|__MAX_BODY__|$MAX_BODY|g" \
  -e "s|__ADMIN__|/run/$TLS_RUN_NAME/admin.sock|g" > "$CADDYFILE"
# Checked before it is installed (review L7): a configuration the web
# server refuses never replaces the working one.
quiet_step "$TLS_LIB/caddy" adapt --config "$CADDYFILE" --adapter caddyfile
step install -o root -g "$TLS_USER" -m 0640 "$CADDYFILE" "$TLS_ETC/Caddyfile"
prepare_dir "$TLS_STATE"
step install -d -o "$TLS_USER" -g "$TLS_USER" -m 0700 "$TLS_STATE"

step install -d -o root -g root -m 0755 "$IN_HOME"
step install -d -o root -g root -m 0755 "$IN_HOME/.ssh"
step install -d -o "$IN_USER" -g "$IN_USER" -m 0700 "$IN_HOME/inbox"
# Root's own folder: the installer moves a delivery here before it reads it
# (review M1).
step install -d -o root -g root -m 0700 "$IN_HOME/stage"
step install -d -o root -g "$IN_USER" -m 0750 "$IN_HOME/result"
if [ -n "$DELIVERY_KEY" ]; then
  AUTH="$(tmpfile)"
  printf 'restrict,command="%s receive --inbox %s --result %s --name %s" %s %s\n' \
    "$DEC_LIB/decider-cert-in" "$IN_HOME/inbox" "$IN_HOME/result" "$NAME" "$KEYLINE" "$IN_USER-delivery" > "$AUTH"
  step install -o root -g root -m 0644 "$AUTH" "$IN_HOME/.ssh/authorized_keys"
else
  echo "note: no --delivery-key yet: run this again with the key setup-decider-cert.sh prints"
fi

for pair in "decider.service.example:$DEC_UNIT" "decider-tls.service.example:$TLS_UNIT" \
            "decider-certin.path.example:$IN_UNIT.path" "decider-certin.service.example:$IN_UNIT.service" \
            "decider-certin.timer.example:$IN_UNIT.timer"; do
  f="$(tmpfile)"
  render "${pair%%:*}" -e "s|__NAME__|$NAME|g" > "$f"
  step install -o root -g root -m 0644 "$f" "$UNIT_DIR/${pair#*:}"
done
step systemctl daemon-reload
step systemctl enable "$DEC_UNIT" "$TLS_UNIT" "$IN_UNIT.path" "$IN_UNIT.timer"
# A new binary or settings take effect now; after every start the decider
# waits the stored validity plus the grace before it names another node.
step systemctl restart "$DEC_UNIT"
step systemctl reset-failed "$IN_UNIT.path"
step systemctl start "$IN_UNIT.path" "$IN_UNIT.timer"
if [ -f "$(sys_path "$TLS_ETC/tls/cert.pem")" ] && [ -f "$(sys_path "$TLS_ETC/tls/key.pem")" ]; then
  step systemctl reload-or-restart "$TLS_UNIT"
else
  echo "note: no certificate yet: the front starts when the first delivery is installed"
fi

# The firewall (review M6): only the one rule, added in the way that leaves
# every other rule and every open connection alone; never a reload.
FW_TOOL=""
if command -v ufw >/dev/null 2>&1; then FW_TOOL=ufw
elif command -v firewall-cmd >/dev/null 2>&1; then FW_TOOL=firewalld
fi
case "$FW_TOOL" in
  ufw) FW_TEXT="ufw allow $PORT/tcp   (ufw adds the rule to the running firewall and to its saved rules)" ;;
  firewalld) FW_TEXT="firewall-cmd --add-port=$PORT/tcp && firewall-cmd --permanent --add-port=$PORT/tcp   (the running rules and the saved ones, without reloading the firewall)" ;;
  *) FW_TEXT="no ufw or firewall-cmd here: add one rule accepting TCP $PORT in the firewall in front of this server (plain nftables or iptables, a cloud security group …), without reloading it" ;;
esac
FW_STATE="not applied"
if [ "$APPLY_FIREWALL" = 1 ]; then
  case "$FW_TOOL" in
    ufw) step ufw allow "$PORT/tcp"; FW_STATE="applied above: one rule added with ufw" ;;
    firewalld) step firewall-cmd "--add-port=$PORT/tcp"; step firewall-cmd --permanent "--add-port=$PORT/tcp"; FW_STATE="applied above: one port added with firewall-cmd, running and saved, no reload" ;;
    *) echo "--apply-firewall: no ufw or firewall-cmd here; open TCP $PORT in this server's firewall by hand" >&2 ;;
  esac
fi
cat <<EOF

The firewall: open TCP $PORT for the nodes ($FW_STATE):
  $FW_TEXT
A firewall outside this server (a cloud security group) needs the same rule.

For the nodes ([swarm] settings and .env of every node):
  NUCLEUS_DECIDER_URL=https://$NAME:$PORT
  decider_key = the public key printed by:
    setpriv --reuid=$DEC_USER --regid=$DEC_USER --clear-groups -- $DEC_LIB/nucleus-decider pubkey --config $DEC_ETC/decider.toml </dev/null

For the certificate job (tools/deploy/setup-decider-cert.sh on the machine
with the DNS token): the receiving user is $IN_USER; give it this server's
SSH host key (--host-key), from:
  cat /etc/ssh/ssh_host_ed25519_key.pub
If sshd_config limits AllowUsers or AllowGroups, add $IN_USER there.
An earlier installer's /usr/local/bin/nucleus-decider is not used: remove it.
EOF
if [ "$APPLY" = 1 ]; then
  echo
  echo "the decider's public key:"
  user_step "$DEC_USER" "$DEC_LIB/nucleus-decider" pubkey --config "$DEC_ETC/decider.toml"
else
  echo "dry run: nothing changed"
fi
