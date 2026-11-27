#!/usr/bin/env bash
# Set up the decider's certificate job (ADR-049) on the machine of the
# operator that already holds the DNS provider's token. Run it as root there,
# from a root-owned copy of this repository (never from a user's checkout:
# root runs this script, its helpers and the binaries it is given; it
# refuses them unless root owns them and nobody else can write them). It is
# a DRY RUN unless --apply is given: it prints every command it would run and
# changes nothing. Every step can be run again after a failure at any step
# (markers first for a test prefix; the accounts and the key pair are created
# only when missing; every other step is idempotent).
#
# What it sets up (<base>/<user> from `nucleus instance names`, as in
# setup-decider.sh; this machine gets the suffixes -cert and -certpush):
#   - two system users without login: the issuer <user>-cert, which holds
#     the token and runs nothing but its Caddy, and the pusher
#     <user>-certpush, which talks to the public server and can read only
#     the finished certificate and key;
#   - the issuer's Caddy, unit <user>-cert.service: the Caddy binary given by
#     --caddy (2.8 or later, WITH the DNS provider's module), copied
#     root-owned into /usr/local/lib/<base>-cert/caddy (optionally checked
#     against --caddy-sha256 first, on every run). Its configuration
#     /etc/<base>-cert/caddy.json has only the tls app: it obtains and renews
#     the certificate for --name by the DNS-01 challenge, has no admin
#     endpoint and no listener at all, and keeps its data in
#     /var/lib/<base>-cert/caddy (the issuer's, 0700). This machine's own web
#     server is not touched;
#   - the token: the one value of --token-var, read from the root-owned
#     environment file --token-file by parsing that one line (the file is
#     never sourced or run, and the value never appears on a command line or
#     in the output), into /etc/<base>-cert/dns-token (root, 0600, only that
#     value). The issuer's unit gets it as a systemd credential
#     (LoadCredential=): it is never in any process's environment;
#   - the delivery key pair /var/lib/<base>-cert/push/id_ed25519 (the pusher's,
#     0600) whose public key goes to the public server (setup-decider.sh
#     --delivery-key), and the public server's pinned host key
#     /etc/<base>-cert/known_hosts (--host-key);
#   - <user>-cert-push.service and .timer: every hour a root step copies the
#     finished certificate and key, read as the issuer, into
#     /var/lib/<base>-cert/out (root, group the pusher, 0640); the pusher
#     compares them with what the decider's front serves on --front-port and
#     delivers them over SSH to the receiving user <user>-certin on the public
#     server when they differ (tools/deploy/decider-cert-push.sh), and writes
#     /var/lib/<base>-cert/status/status.json, which this node's reporter reads.
#
# Usage (as root on that machine, from a root-owned copy of this repository):
#   tools/deploy/setup-decider-cert.sh --name <decider host> --front-port <port> \
#       --ssh-host <public server> --host-key <public server's ssh host key .pub> \
#       --caddy <caddy with the DNS module> [--caddy-sha256 <hex>] \
#       --token-file <root-owned environment file> [--ssh-port 22] [--email <address>] \
#       [--dns-provider cloudflare] [--token-var CF_API_TOKEN] [--staging] [--apply]
#   tools/deploy/setup-decider-cert.sh --force-renewal [--apply]   # the renewal test
#   tools/deploy/setup-decider-cert.sh --remove [--apply]
#
# The provider and variable defaults are the repository's existing Caddy
# pattern (tools/caddy/: `dns cloudflare {env.CF_API_TOKEN}`); the provider's
# JSON field for the token is `api_token`, as that module names it.
# --workspace-root and --nucleus-bin as in setup-decider.sh.
#
# NUCLEUS_FAKE_OS, NUCLEUS_FAKE_UID, NUCLEUS_FAKE_ROOT_UID, NUCLEUS_FAKE_SYSROOT
# and NUCLEUS_TEST_STEP_RUNNER are for the tests only.

set -euo pipefail
umask 022
[ -n "${NUCLEUS_FAKE_SYSROOT:-}" ] || PATH=/usr/sbin:/usr/bin:/sbin:/bin

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"
APPLY=0 FORCE_RENEWAL=0 REMOVE=0 STAGING=0
NAME="" FRONT_PORT="" SSH_HOST="" SSH_PORT=22 HOST_KEY="" CADDY="" CADDY_SHA="" TOKEN_FILE="" EMAIL=""
PROVIDER=cloudflare TOKEN_VAR=CF_API_TOKEN

usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --force-renewal) FORCE_RENEWAL=1 ;;
    --remove) REMOVE=1 ;;
    --staging) STAGING=1 ;;
    --name) NAME="${2:?}"; shift ;;
    --front-port) FRONT_PORT="${2:?}"; shift ;;
    --ssh-host) SSH_HOST="${2:?}"; shift ;;
    --ssh-port) SSH_PORT="${2:?}"; shift ;;
    --host-key) HOST_KEY="${2:?}"; shift ;;
    --caddy) CADDY="${2:?}"; shift ;;
    --caddy-sha256) CADDY_SHA="${2:?}"; shift ;;
    --token-file) TOKEN_FILE="${2:?}"; shift ;;
    --email) EMAIL="${2:?}"; shift ;;
    --dns-provider) PROVIDER="${2:?}"; shift ;;
    --token-var) TOKEN_VAR="${2:?}"; shift ;;
    --workspace|--workspace-root) ROOT="${2:?}"; shift ;;
    --nucleus-bin) export NUCLEUS_BIN="${2:?}"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done
[ "$OS" = Linux ] || { echo "the certificate job is for Linux (systemd); this is $OS" >&2; exit 2; }
[ -d "$ROOT" ] || { echo "the workspace root $ROOT does not exist" >&2; exit 2; }
ROOT="$(cd "$ROOT" && pwd)"
RUN_UID="${NUCLEUS_FAKE_UID:-$(id -u)}"

if [ "$APPLY" = 1 ] && [ "$RUN_UID" != 0 ]; then
  echo "--apply needs root (the dry run needs no root)" >&2; exit 1
fi
# Review H3: root runs this script's files only when root owns them and
# nobody else can write them (checked before any of them is read as root).
script_files_trusted() {
  local f d o m fake=""
  [ -z "${NUCLEUS_FAKE_SYSROOT:-}" ] || fake="${NUCLEUS_FAKE_ROOT_UID:-}"
  for f in setup-decider-cert.sh instance-names.sh; do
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
  for f in decider-cert-push.sh decider-cert.caddy.json.example decider-cert.service.example \
           decider-cert-push.service.example decider-cert-push.timer.example; do
    trusted_path "$SCRIPT_DIR/$f" "the helper" >/dev/null || exit 2
  done
  # instance_names runs the nucleus binary (as root here).
  nb="${NUCLEUS_BIN:-$ROOT/target/release/nucleus}"
  if [ -x "$nb" ]; then NUCLEUS_BIN="$(trusted_path "$nb" "the nucleus binary")" || exit 2; export NUCLEUS_BIN; fi
fi
instance_names "$ROOT" linux || { echo "refused: the certificate job's names (see above)" >&2; exit 2; }

CERT_USER="$DECIDER_UNIT-cert"
PUSH_USER="$DECIDER_UNIT-certpush"
CERT_STATE="$(dirname "$(dirname "$DECIDER_CERT_STATUS")")"
CERT_ETC="/etc/$DECIDER_BASE-cert"
CERT_LIB="/usr/local/lib/$DECIDER_BASE-cert"
CERT_UNIT="$DECIDER_UNIT-cert"
IN_USER="$DECIDER_UNIT-certin"
UNIT_DIR=/etc/systemd/system
CREDENTIAL="/run/credentials/$CERT_UNIT.service/dns-token"
for u in "$CERT_USER" "$PUSH_USER"; do
  [ "${#u}" -le 32 ] || { echo "refused: the account name $u is longer than 32 characters; use a shorter prefix" >&2; exit 2; }
done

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
# A step run as an unprivileged user: a new session without root's
# terminal (setsid; nothing it starts can type into root's shell), its
# input from /dev/null and its output through a pipe (review L11).
user_step() {  # <user> <command…>
  local u="$1"; shift
  printf '+ %s\n' "setsid --wait setpriv --reuid=$u --regid=$u --clear-groups -- $*"
  if [ "$APPLY" = 1 ]; then
    if [ -n "${NUCLEUS_FAKE_SYSROOT:-}" ] && [ -n "${NUCLEUS_TEST_STEP_RUNNER:-}" ]; then
      "$NUCLEUS_TEST_STEP_RUNNER" setpriv "$u" "$@" </dev/null 2>&1 | cat
    else
      setsid --wait setpriv --reuid="$u" --regid="$u" --clear-groups -- "$@" </dev/null 2>&1 | cat
    fi
  fi
}
account_exists() { getent passwd "$1" >/dev/null 2>&1; }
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

TMPFILES=()
trap 'rm -f "${TMPFILES[@]+"${TMPFILES[@]}"}"' EXIT
tmpfile() { local f; f="$(mktemp)"; TMPFILES+=("$f"); printf '%s' "$f"; }

check_all_dests() {
  local d f
  for d in "$CERT_LIB" "$CERT_ETC" "$CERT_STATE"; do check_dest "$d" dir || exit 2; done
  # Review M8: the state folder is root's; only its sub-folders belong to
  # the two users, so neither can replace one of them while root works.
  if [ -d "$(sys_path "$CERT_STATE")" ] && [ -z "${NUCLEUS_FAKE_SYSROOT:-}" ] && [ "$(owner_of "$CERT_STATE")" != 0 ]; then
    echo "refused: $CERT_STATE is not owned by root (an earlier layout): run --remove --apply first, then this again" >&2; exit 2
  fi
  check_dest "$CERT_STATE/caddy" dir "$(id -u "$CERT_USER" 2>/dev/null || echo 0)" || exit 2
  for d in push status; do check_dest "$CERT_STATE/$d" dir "$(id -u "$PUSH_USER" 2>/dev/null || echo 0)" || exit 2; done
  check_dest "$CERT_STATE/out" dir || exit 2
  for f in "$UNIT_DIR/$CERT_UNIT.service" "$UNIT_DIR/$CERT_UNIT-push.service" "$UNIT_DIR/$CERT_UNIT-push.timer"; do
    check_dest "$f" file || exit 2
    if [ -f "$(sys_path "$f")" ] && ! installed_for_this_instance "$(sys_path "$f")"; then
      echo "refused: $(sys_path "$f") exists and was not installed for the prefix $INSTANCE_PREFIX" >&2; exit 2
    fi
  done
  if [ -z "$INSTANCE_DEFAULT" ]; then
    for u in "$CERT_USER" "$PUSH_USER"; do
      if account_exists "$u" && [ "$(cat "$(sys_path "$CERT_STATE")/$INSTANCE_MARKER" 2>/dev/null)" != "$INSTANCE_PREFIX" ]; then
        echo "refused: the account $u exists and was not created for the prefix $INSTANCE_PREFIX" >&2; exit 2
      fi
    done
  fi
}
check_all_dests
MODE_WORD="$( [ "$APPLY" = 1 ] && echo APPLY || echo 'dry run: nothing is changed' )"

# ── the renewal test ───────────────────────────────────────────────────────
if [ "$FORCE_RENEWAL" = 1 ]; then
  echo "decider certificate: forced renewal — $MODE_WORD"
  STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
  step systemctl stop "$CERT_UNIT.service"
  if [ -d "$(sys_path "$CERT_STATE/caddy/certificates")" ] || [ "$APPLY" = 0 ]; then
    step mv "$CERT_STATE/caddy/certificates" "$CERT_STATE/caddy/certificates.replaced-$STAMP"
  fi
  step systemctl start "$CERT_UNIT.service"
  cat <<EOF

The job's Caddy now obtains a new certificate (journalctl -u $CERT_UNIT.service -f
shows "certificate obtained successfully"). Then deliver it at once:
  systemctl start $CERT_UNIT-push.service
  cat $DECIDER_CERT_STATUS        # result "delivered", the new not_after_wall
and on a node: nucleus instance check   (the Swarm decider row: the new days left)
The previous certificates stay in $CERT_STATE/caddy/certificates.replaced-$STAMP.
EOF
  [ "$APPLY" = 1 ] || echo "dry run: nothing changed"
  exit 0
fi

# ── removal ────────────────────────────────────────────────────────────────
if [ "$REMOVE" = 1 ]; then
  echo "decider certificate job removal — $MODE_WORD"
  for u in "$CERT_UNIT-push.timer" "$CERT_UNIT.service"; do
    if [ -f "$(sys_path "$UNIT_DIR/$u")" ] || [ "$APPLY" = 0 ]; then step systemctl disable --now "$u"; fi
  done
  for f in "$UNIT_DIR/$CERT_UNIT-push.timer" "$UNIT_DIR/$CERT_UNIT-push.service" "$UNIT_DIR/$CERT_UNIT.service"; do
    if [ -e "$(sys_path "$f")" ] || [ "$APPLY" = 0 ]; then step rm -f "${f:?}"; fi
  done
  step systemctl daemon-reload
  for d in "$CERT_LIB" "$CERT_ETC" "$CERT_STATE"; do
    if [ -e "$(sys_path "$d")" ] || [ "$APPLY" = 0 ]; then step rm -rf "${d:?}"; fi
  done
  for u in "$PUSH_USER" "$CERT_USER"; do
    if account_exists "$u" || [ "$APPLY" = 0 ]; then step userdel "$u"; fi
  done
  echo "Also remove the delivery key's line on the public server (setup-decider.sh --remove removes the receiver)."
  [ "$APPLY" = 1 ] || echo "dry run: nothing changed"
  exit 0
fi

# ── the inputs ─────────────────────────────────────────────────────────────
fail() { echo "$*" >&2; exit 2; }
case "$NAME" in ""|*[!a-z0-9.-]*|.*|*.|*..*) fail "--name must be the decider's host name, not '$NAME'" ;; esac
case "$NAME" in *.*) ;; *) fail "--name must be a fully qualified host name" ;; esac
case "$FRONT_PORT" in ""|*[!0-9]*) fail "--front-port must be the decider's front port (setup-decider.sh --port), a number" ;; esac
case "$SSH_HOST" in ""|*[!A-Za-z0-9.:-]*|-*) fail "--ssh-host must be the public server's address or host name, not '$SSH_HOST'" ;; esac
case "$SSH_PORT" in ""|*[!0-9]*) fail "--ssh-port must be a number" ;; esac
case "$PROVIDER" in ""|*[!a-z0-9_]*) fail "--dns-provider must be a Caddy DNS module name (letters, digits, _)" ;; esac
case "$TOKEN_VAR" in ""|*[!A-Z0-9_]*|[0-9]*) fail "--token-var must be an environment variable name" ;; esac
case "$EMAIL" in *[!A-Za-z0-9.@+_-]*) fail "--email: unexpected characters" ;; esac
case "$CADDY_SHA" in ""|[0-9a-f]*) ;; *) fail "--caddy-sha256 must be the binary's SHA-256 in hex" ;; esac
[ -z "$CADDY_SHA" ] || [ "${#CADDY_SHA}" = 64 ] || fail "--caddy-sha256 must be 64 hex digits"

# The issuer's Caddy (review M7): root copies it and runs it here, so root
# must own it and its folders; with --caddy-sha256 its hash must match, on
# every run.
[ -n "$CADDY" ] || fail "--caddy <path> is required: the Caddy binary already installed here with the DNS provider's module"
case "$CADDY" in /*) ;; *) fail "--caddy must be an absolute path" ;; esac
[ -f "$CADDY" ] && [ -x "$CADDY" ] || fail "no executable Caddy binary at $CADDY (this script downloads nothing)"
if [ "$ROOT_RUN" = 1 ]; then CADDY="$(trusted_path "$CADDY" "the Caddy binary")" || exit 2; fi
if [ -n "$CADDY_SHA" ] && [ "$(sha256_of "$CADDY")" != "$CADDY_SHA" ]; then
  fail "refused: $CADDY does not have the SHA-256 given by --caddy-sha256 (it has $(sha256_of "$CADDY"))"
fi
CADDY_VERSION="$("$CADDY" version 2>/dev/null </dev/null | head -1 | sed -n 's/^v\([0-9][0-9]*\)\.\([0-9][0-9]*\).*/\1 \2/p')"
[ -n "$CADDY_VERSION" ] || fail "$CADDY does not report a version (caddy version)"
set -- $CADDY_VERSION
{ [ "$1" -gt 2 ] || { [ "$1" = 2 ] && [ "$2" -ge 8 ]; }; } \
  || fail "$CADDY is Caddy $1.$2: the token is read with the {file.…} placeholder, which needs Caddy 2.8 or later"
"$CADDY" list-modules 2>/dev/null </dev/null | grep -qx "dns.providers.$PROVIDER" \
  || fail "$CADDY has no dns.providers.$PROVIDER module: use the build that has the DNS provider's module (the one this machine's web server uses)"

# The token file (review M3): root reads one line of it, so it must be
# root's, unreadable by others and writable by nobody else; it is parsed,
# never sourced or run.
[ -n "$TOKEN_FILE" ] || fail "--token-file <path> is required: the root-owned environment file that already holds $TOKEN_VAR"
case "$TOKEN_FILE" in /*) ;; *) fail "--token-file must be an absolute path" ;; esac
[ -f "$TOKEN_FILE" ] && [ ! -L "$TOKEN_FILE" ] || fail "no regular file at $TOKEN_FILE"
if [ "$ROOT_RUN" = 1 ]; then trusted_path "$TOKEN_FILE" "the token file" >/dev/null || exit 2; fi
[ "$(( 0$(stat -c '%a' "$TOKEN_FILE") & 07 ))" = 0 ] || fail "$TOKEN_FILE is readable or writable by others: fix its mode first (chmod o-rwx)"
[ "$(( 0$(stat -c '%a' "$TOKEN_FILE") & 020 ))" = 0 ] || fail "$TOKEN_FILE is writable by its group: fix its mode first (chmod g-w)"
# The one line `VAR=value` (or `VAR="value"`, `VAR='value'`), the last one
# when repeated, as systemd reads it. Only its presence and shape are
# checked here; the value is written only by the step below.
TOKEN_PARSE='
  f=$1 var=$2
  line=$(grep -E "^[[:space:]]*(export[[:space:]]+)?$var=" "$f" | tail -1)
  [ -n "$line" ] || exit 3
  v=${line#*"$var="}
  v=$(printf "%s" "$v" | sed -e "s/[[:space:]]*\$//")
  case $v in \"*\") v=${v#\"}; v=${v%\"} ;; '"\\'"'*'"\\'"') v=${v#'"\\'"'}; v=${v%'"\\'"'} ;; esac
  case $v in ""|*[!A-Za-z0-9._~+/=-]*) exit 4 ;; esac'
if [ "$ROOT_RUN" = 1 ] || [ -r "$TOKEN_FILE" ]; then
  rc=0; sh -eu -c "$TOKEN_PARSE" token-check "$TOKEN_FILE" "$TOKEN_VAR" || rc=$?
  case "$rc" in
    0) ;;
    3) fail "$TOKEN_FILE has no $TOKEN_VAR" ;;
    *) fail "$TOKEN_FILE: the value of $TOKEN_VAR is not one plain token (letters, digits and ._~+/=- only, optionally quoted); it is not used" ;;
  esac
else
  echo "note: $TOKEN_FILE is not readable as this user; --apply (as root) checks that it holds $TOKEN_VAR"
fi
[ -n "$HOST_KEY" ] || fail "--host-key <file> is required: the public server's SSH host key (setup-decider.sh prints how to get it)"
[ -f "$HOST_KEY" ] || fail "no file at $HOST_KEY"
KEYS="$(grep -E '^(ssh-ed25519|ecdsa-sha2-nistp256|ecdsa-sha2-nistp384|ecdsa-sha2-nistp521|ssh-rsa) [A-Za-z0-9+/=]+( |$)' "$HOST_KEY" | awk '{print $1, $2}' || true)"
[ -n "$KEYS" ] || fail "$HOST_KEY holds no SSH host public key (a line like 'ssh-ed25519 AAAA…')"
if [ "$SSH_PORT" = 22 ]; then KH_HOST="$SSH_HOST"; else KH_HOST="[$SSH_HOST]:$SSH_PORT"; fi
CA=https://acme-v02.api.letsencrypt.org/directory
[ "$STAGING" = 0 ] || CA=https://acme-staging-v02.api.letsencrypt.org/directory
# The folder Caddy (certmagic) keeps this CA's certificates in: the CA's
# host and path, '/' as '-' (certificates/<issuer key>/<name>/).
ISSUER_KEY="$(printf '%s' "$CA" | sed -e 's|^https://||' -e 's|/*$||' -e 's|/|-|g' | tr 'A-Z' 'a-z')"

echo "decider certificate job setup — $MODE_WORD"
echo "  instance:     $INSTANCE_KIND (prefix $INSTANCE_PREFIX)"
echo "  users:        issuer $CERT_USER (holds the token), pusher $PUSH_USER (talks to the public server)"
echo "  folders:      state $CERT_STATE (root), settings $CERT_ETC, program $CERT_LIB"
echo "  certificate:  $NAME by DNS-01 ($PROVIDER, \$$TOKEN_VAR from $TOKEN_FILE, given as a credential), CA $CA"
echo "  delivery:     $IN_USER@$SSH_HOST port $SSH_PORT; served check https://$NAME:$FRONT_PORT; status $DECIDER_CERT_STATUS"
echo

render() {  # <template> → stdout
  sed -e "s|__CERT_USER__|$CERT_USER|g" -e "s|__PUSH_USER__|$PUSH_USER|g" -e "s|__CERT_STATE__|$CERT_STATE|g" \
      -e "s|__CERT_ETC__|$CERT_ETC|g" -e "s|__CERT_LIB__|$CERT_LIB|g" -e "s|__CERT_UNIT__|$CERT_UNIT|g" \
      -e "s|__IN_USER__|$IN_USER|g" -e "s|__NAME__|$NAME|g" -e "s|__SSH_HOST__|$SSH_HOST|g" -e "s|__SSH_PORT__|$SSH_PORT|g" \
      -e "s|__FRONT_PORT__|$FRONT_PORT|g" -e "s|__ISSUER_KEY__|$ISSUER_KEY|g" -e "s|__CREDENTIAL__|$CREDENTIAL|g" \
      -e "s|__PROVIDER__|$PROVIDER|g" -e "s|__CA__|$CA|g" -e "s|__EMAIL__|$EMAIL|g" "$SCRIPT_DIR/$1"
}
unit_marker() { [ -n "$INSTANCE_DEFAULT" ] || echo "# nucleus-instance: $INSTANCE_PREFIX"; }

# ── the steps ──────────────────────────────────────────────────────────────
prepare_dir "$CERT_STATE"
account_exists "$CERT_USER" || step useradd --system --user-group --no-create-home --home-dir "$CERT_STATE/caddy" --shell /usr/sbin/nologin "$CERT_USER"
account_exists "$PUSH_USER" || step useradd --system --user-group --no-create-home --home-dir "$CERT_STATE/push" --shell /usr/sbin/nologin "$PUSH_USER"
prepare_dir "$CERT_LIB"
step install -d -o root -g root -m 0755 "$CERT_LIB"
step install -o root -g root -m 0755 "$SCRIPT_DIR/decider-cert-push.sh" "$CERT_LIB/decider-cert-push"
step install -o root -g root -m 0755 "$CADDY" "$CERT_LIB/caddy"
prepare_dir "$CERT_ETC"
step install -d -o root -g root -m 0755 "$CERT_ETC"
CONF="$(tmpfile)"
if [ -n "$EMAIL" ]; then render decider-cert.caddy.json.example > "$CONF"; else render decider-cert.caddy.json.example | grep -v '"email": ""' > "$CONF"; fi
step install -o root -g "$CERT_USER" -m 0640 "$CONF" "$CERT_ETC/caddy.json"
KH="$(tmpfile)"
printf '%s\n' "$KEYS" | sed "s|^|$KH_HOST |" > "$KH"
step install -o root -g root -m 0644 "$KH" "$CERT_ETC/known_hosts"
# The token: the one value, parsed (never sourced) into a root-only file by
# rename; it is never printed and never on a command line (printf is the
# shell's own).
step sh -eu -c "umask 077
$TOKEN_PARSE
"'  out=$3
  tmp=$(mktemp "${out%/*}/.dns-token.XXXXXXXX")
  trap "rm -f \"\${tmp:?}\"" EXIT
  printf "%s" "$v" > "$tmp"
  chmod 0600 "$tmp"
  mv -f "$tmp" "$out"
  trap - EXIT' extract-dns-token "$TOKEN_FILE" "$TOKEN_VAR" "$CERT_ETC/dns-token"
# Review M8: the state folder is root's; each user owns only its sub-folder.
step install -d -o root -g root -m 0755 "$CERT_STATE"
step install -d -o "$CERT_USER" -g "$CERT_USER" -m 0700 "$CERT_STATE/caddy"
step install -d -o "$PUSH_USER" -g "$PUSH_USER" -m 0700 "$CERT_STATE/push"
step install -d -o root -g "$PUSH_USER" -m 0750 "$CERT_STATE/out"
# The status file must be readable by the node (0755 folder, 0644 file).
step install -d -o "$PUSH_USER" -g "$PUSH_USER" -m 0755 "$CERT_STATE/status"
if [ -e "$(sys_path "$CERT_STATE/push/id_ed25519")" ] && [ "$APPLY" = 1 ]; then
  echo "delivery key exists: $CERT_STATE/push/id_ed25519 (never replaced)"
else
  # Made under a temporary name and renamed: a failed run leaves no half key.
  user_step "$PUSH_USER" sh -eu -c 'rm -f "$1.tmp" "$1.tmp.pub"; ssh-keygen -q -t ed25519 -N "" -C "$2" -f "$1.tmp"; mv "$1.tmp.pub" "$1.pub"; mv "$1.tmp" "$1"' \
    delivery-key "$CERT_STATE/push/id_ed25519" "$PUSH_USER-delivery"
fi
# The configuration is checked with a placeholder token in a throwaway
# folder (review M3: the token file is not needed for the check); the
# copy root just installed runs it.
step sh -eu -c 'umask 077; d=$(mktemp -d); trap "rm -rf \"\${d:?}\"" EXIT
  printf "%s" 0123456789abcdefghijklmnopqrstuvwxyzABCD > "$d/token"
  sed "s|{file\.$3}|{file.$d/token}|" "$2" > "$d/caddy.json"
  env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME="$d" XDG_DATA_HOME="$d" XDG_CONFIG_HOME="$d" "$1" validate --config "$d/caddy.json" >/dev/null' \
  validate "$CERT_LIB/caddy" "$CERT_ETC/caddy.json" "$CREDENTIAL"
for pair in "decider-cert.service.example:$CERT_UNIT.service" "decider-cert-push.service.example:$CERT_UNIT-push.service" \
            "decider-cert-push.timer.example:$CERT_UNIT-push.timer"; do
  f="$(tmpfile)"
  { render "${pair%%:*}"; unit_marker; } > "$f"
  step install -o root -g root -m 0644 "$f" "$UNIT_DIR/${pair#*:}"
done
step systemctl daemon-reload
step systemctl enable "$CERT_UNIT.service" "$CERT_UNIT-push.timer"
step systemctl restart "$CERT_UNIT.service"
step systemctl start "$CERT_UNIT-push.timer"

cat <<EOF

The token can now be read by root and by the issuer's Caddy only (its
credential $CREDENTIAL); it is in no process's environment.

Next:
  1. Copy the delivery key's public half to the public server and give it to
     setup-decider.sh there (--delivery-key <file>):
       $CERT_STATE/push/id_ed25519.pub
  2. When journalctl -u $CERT_UNIT.service shows the certificate obtained,
     deliver it at once (the timer does every hour):
       systemctl start $CERT_UNIT-push.service
       cat $DECIDER_CERT_STATUS        # result "delivered"
EOF
if [ "$APPLY" = 1 ]; then
  echo
  echo "the delivery key's public half:"
  step cat "$CERT_STATE/push/id_ed25519.pub"
else
  echo "dry run: nothing changed"
fi
