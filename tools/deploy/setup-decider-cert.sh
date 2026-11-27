#!/usr/bin/env bash
# Set up the decider's certificate job (ADR-049) on the machine of the
# operator that already holds the DNS provider's token. Run it as root
# there. It is a DRY RUN unless --apply is given: it prints every command it
# would run and changes nothing. Every step can be run again after a failure
# at any step (markers first for a test prefix; the account and the key pair
# are created only when missing; every other step is idempotent).
#
# What it sets up (<base>/<user> from `nucleus instance names`, as in
# setup-decider.sh; this machine gets the suffix -cert):
#   - the system user <user>-cert (no login);
#   - a separate Caddy process, unit <user>-cert.service, with the Caddy binary
#     already installed here WITH the DNS provider's module (--caddy). Its own
#     configuration /etc/<base>-cert/caddy.json has only the tls app: it obtains
#     and renews the certificate for --name by the DNS-01 challenge, has no
#     admin endpoint and no listener at all, and keeps its data in
#     /var/lib/<base>-cert/caddy. It reads the token from the root-owned
#     environment file this machine already has (--token-file), through
#     EnvironmentFile=: never copied, never printed, never on a command line.
#     This machine's own web server is not touched;
#   - the delivery key pair /var/lib/<base>-cert/ssh/id_ed25519 (the job's user,
#     0600) whose public key goes to the public server (setup-decider.sh
#     --delivery-key), and the public server's pinned host key
#     /etc/<base>-cert/known_hosts (--host-key);
#   - <user>-cert-push.service and .timer: every six hours, when the
#     certificate changed, send it with its key over SSH to the receiving user
#     <user>-certin on the public server (tools/deploy/decider-cert-push.sh), and
#     write /var/lib/<base>-cert/status.json, which this node's reporter reads
#     (one needs-you line within 14 days of the delivered certificate's end).
#
# Usage (as root on that machine, from a checkout of this repository):
#   tools/deploy/setup-decider-cert.sh --name <decider host> --ssh-host <public server> \
#       --host-key <public server's ssh host key .pub> --caddy <caddy with the DNS module> \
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
# NUCLEUS_FAKE_OS, NUCLEUS_FAKE_UID, NUCLEUS_FAKE_SYSROOT and
# NUCLEUS_TEST_STEP_RUNNER are for the tests only.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"
APPLY=0 FORCE_RENEWAL=0 REMOVE=0 STAGING=0
NAME="" SSH_HOST="" SSH_PORT=22 HOST_KEY="" CADDY="" TOKEN_FILE="" EMAIL=""
PROVIDER=cloudflare TOKEN_VAR=CF_API_TOKEN

usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --force-renewal) FORCE_RENEWAL=1 ;;
    --remove) REMOVE=1 ;;
    --staging) STAGING=1 ;;
    --name) NAME="${2:?}"; shift ;;
    --ssh-host) SSH_HOST="${2:?}"; shift ;;
    --ssh-port) SSH_PORT="${2:?}"; shift ;;
    --host-key) HOST_KEY="${2:?}"; shift ;;
    --caddy) CADDY="${2:?}"; shift ;;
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

# shellcheck source=tools/deploy/instance-names.sh
. "$SCRIPT_DIR/instance-names.sh"
instance_names "$ROOT" linux || { echo "refused: the certificate job's names (see above)" >&2; exit 2; }

CERT_USER="$DECIDER_UNIT-cert"
CERT_STATE="$(dirname "$DECIDER_CERT_STATUS")"
CERT_ETC="/etc/$DECIDER_BASE-cert"
CERT_LIB="/usr/local/lib/$DECIDER_BASE-cert"
CERT_UNIT="$DECIDER_UNIT-cert"
IN_USER="$DECIDER_UNIT-certin"
UNIT_DIR=/etc/systemd/system
[ "${#CERT_USER}" -le 32 ] || { echo "refused: the account name $CERT_USER is longer than 32 characters; use a shorter prefix" >&2; exit 2; }

if [ "$APPLY" = 1 ] && [ "$RUN_UID" != 0 ]; then
  echo "--apply needs root (the dry run needs no root)" >&2; exit 1
fi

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
  for d in "$CERT_LIB" "$CERT_ETC"; do check_dest "$d" dir || exit 2; done
  check_dest "$CERT_STATE" dir "$(id -u "$CERT_USER" 2>/dev/null || echo 0)" || exit 2
  for f in "$UNIT_DIR/$CERT_UNIT.service" "$UNIT_DIR/$CERT_UNIT-push.service" "$UNIT_DIR/$CERT_UNIT-push.timer"; do
    check_dest "$f" file || exit 2
    if [ -f "$(sys_path "$f")" ] && ! installed_for_this_instance "$(sys_path "$f")"; then
      echo "refused: $(sys_path "$f") exists and was not installed for the prefix $INSTANCE_PREFIX" >&2; exit 2
    fi
  done
  if [ -z "$INSTANCE_DEFAULT" ] && account_exists "$CERT_USER" \
    && [ "$(cat "$(sys_path "$CERT_STATE")/$INSTANCE_MARKER" 2>/dev/null)" != "$INSTANCE_PREFIX" ]; then
    echo "refused: the account $CERT_USER exists and was not created for the prefix $INSTANCE_PREFIX" >&2; exit 2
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
  if account_exists "$CERT_USER" || [ "$APPLY" = 0 ]; then step userdel "$CERT_USER"; fi
  echo "Also remove the delivery key's line on the public server (setup-decider.sh --remove removes the receiver)."
  [ "$APPLY" = 1 ] || echo "dry run: nothing changed"
  exit 0
fi

# ── the inputs ─────────────────────────────────────────────────────────────
fail() { echo "$*" >&2; exit 2; }
case "$NAME" in ""|*[!a-z0-9.-]*|.*|*.|*..*) fail "--name must be the decider's host name, not '$NAME'" ;; esac
case "$NAME" in *.*) ;; *) fail "--name must be a fully qualified host name" ;; esac
case "$SSH_HOST" in ""|*[!A-Za-z0-9.:-]*|-*) fail "--ssh-host must be the public server's address or host name, not '$SSH_HOST'" ;; esac
case "$SSH_PORT" in ""|*[!0-9]*) fail "--ssh-port must be a number" ;; esac
case "$PROVIDER" in ""|*[!a-z0-9_]*) fail "--dns-provider must be a Caddy DNS module name (letters, digits, _)" ;; esac
case "$TOKEN_VAR" in ""|*[!A-Z0-9_]*|[0-9]*) fail "--token-var must be an environment variable name" ;; esac
case "$EMAIL" in *[!A-Za-z0-9.@+_-]*) fail "--email: unexpected characters" ;; esac
[ -n "$CADDY" ] || fail "--caddy <path> is required: the Caddy binary already installed here with the DNS provider's module"
[ -f "$CADDY" ] && [ -x "$CADDY" ] || fail "no executable Caddy binary at $CADDY (this script downloads nothing)"
case "$CADDY" in /*) ;; *) fail "--caddy must be an absolute path" ;; esac
"$CADDY" list-modules 2>/dev/null | grep -qx "dns.providers.$PROVIDER" \
  || fail "$CADDY has no dns.providers.$PROVIDER module: use the build that has the DNS provider's module (the one this machine's web server uses)"
[ -n "$TOKEN_FILE" ] || fail "--token-file <path> is required: the root-owned environment file that already holds $TOKEN_VAR"
case "$TOKEN_FILE" in /*) ;; *) fail "--token-file must be an absolute path" ;; esac
[ -f "$TOKEN_FILE" ] && [ ! -L "$TOKEN_FILE" ] || fail "no regular file at $TOKEN_FILE"
if [ -z "${NUCLEUS_FAKE_SYSROOT:-}" ]; then
  [ "$(owner_of "$TOKEN_FILE")" = 0 ] || fail "$TOKEN_FILE is not owned by root"
fi
[ "$(( 0$(stat -c '%a' "$TOKEN_FILE") & 07 ))" = 0 ] || fail "$TOKEN_FILE is readable or writable by others: fix its mode first (chmod o-rwx)"
if [ "$RUN_UID" = 0 ] || [ -r "$TOKEN_FILE" ]; then
  # Only whether the variable is there; its value is never read here.
  grep -qE "^(export )?$TOKEN_VAR=." "$TOKEN_FILE" || fail "$TOKEN_FILE has no $TOKEN_VAR"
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

echo "decider certificate job setup — $MODE_WORD"
echo "  instance:     $INSTANCE_KIND (prefix $INSTANCE_PREFIX)"
echo "  user:         $CERT_USER; state $CERT_STATE; settings $CERT_ETC; program $CERT_LIB"
echo "  certificate:  $NAME by DNS-01 ($PROVIDER, \$$TOKEN_VAR from $TOKEN_FILE), CA $CA"
echo "  delivery:     $IN_USER@$SSH_HOST port $SSH_PORT; status $DECIDER_CERT_STATUS"
echo

render() {  # <template> → stdout
  sed -e "s|__CERT_USER__|$CERT_USER|g" -e "s|__CERT_STATE__|$CERT_STATE|g" -e "s|__CERT_ETC__|$CERT_ETC|g" \
      -e "s|__CERT_LIB__|$CERT_LIB|g" -e "s|__CERT_UNIT__|$CERT_UNIT|g" -e "s|__IN_USER__|$IN_USER|g" \
      -e "s|__NAME__|$NAME|g" -e "s|__SSH_HOST__|$SSH_HOST|g" -e "s|__SSH_PORT__|$SSH_PORT|g" \
      -e "s|__CADDY__|$CADDY|g" -e "s|__TOKEN_FILE__|$TOKEN_FILE|g" -e "s|__PROVIDER__|$PROVIDER|g" \
      -e "s|__TOKEN_VAR__|$TOKEN_VAR|g" -e "s|__CA__|$CA|g" -e "s|__EMAIL__|$EMAIL|g" "$SCRIPT_DIR/$1"
}
unit_marker() { [ -n "$INSTANCE_DEFAULT" ] || echo "# nucleus-instance: $INSTANCE_PREFIX"; }

# ── the steps ──────────────────────────────────────────────────────────────
prepare_dir "$CERT_STATE"
account_exists "$CERT_USER" || step useradd --system --user-group --no-create-home --home-dir "$CERT_STATE" --shell /usr/sbin/nologin "$CERT_USER"
prepare_dir "$CERT_LIB"
step install -d -o root -g root -m 0755 "$CERT_LIB"
step install -o root -g root -m 0755 "$SCRIPT_DIR/decider-cert-push.sh" "$CERT_LIB/decider-cert-push"
prepare_dir "$CERT_ETC"
step install -d -o root -g "$CERT_USER" -m 0750 "$CERT_ETC"
CONF="$(tmpfile)"
if [ -n "$EMAIL" ]; then render decider-cert.caddy.json.example > "$CONF"; else render decider-cert.caddy.json.example | grep -v '"email": ""' > "$CONF"; fi
step install -o root -g "$CERT_USER" -m 0640 "$CONF" "$CERT_ETC/caddy.json"
KH="$(tmpfile)"
printf '%s\n' "$KEYS" | sed "s|^|$KH_HOST |" > "$KH"
step install -o root -g "$CERT_USER" -m 0640 "$KH" "$CERT_ETC/known_hosts"
# The status file must be readable by the node (0755 folder, 0644 file);
# the ACME data and the delivery key are not (0700 folders).
step install -d -o "$CERT_USER" -g "$CERT_USER" -m 0755 "$CERT_STATE"
step install -d -o "$CERT_USER" -g "$CERT_USER" -m 0700 "$CERT_STATE/caddy"
step install -d -o "$CERT_USER" -g "$CERT_USER" -m 0700 "$CERT_STATE/ssh"
if [ -e "$(sys_path "$CERT_STATE/ssh/id_ed25519")" ] && [ "$APPLY" = 1 ]; then
  echo "delivery key exists: $CERT_STATE/ssh/id_ed25519 (never replaced)"
else
  # Made under a temporary name and renamed: a failed run leaves no half key.
  step runuser -u "$CERT_USER" -- sh -eu -c 'rm -f "$1.tmp" "$1.tmp.pub"; ssh-keygen -q -t ed25519 -N "" -C "$2" -f "$1.tmp"; mv "$1.tmp.pub" "$1.pub"; mv "$1.tmp" "$1"' \
    delivery-key "$CERT_STATE/ssh/id_ed25519" "$CERT_USER-delivery"
fi
# The configuration is checked with the token loaded in a root subshell
# (as tools/caddy/install.sh does) and a throwaway data folder.
step sh -eu -c 'set -a; . "$1"; set +a; d=$(mktemp -d); trap "rm -rf \"\${d:?}\"" EXIT; XDG_DATA_HOME="$d" XDG_CONFIG_HOME="$d" HOME="$d" "$2" validate --config "$3" >/dev/null' \
  validate "$TOKEN_FILE" "$CADDY" "$CERT_ETC/caddy.json"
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

Next:
  1. Copy the delivery key's public half to the public server and give it to
     setup-decider.sh there (--delivery-key <file>):
       $CERT_STATE/ssh/id_ed25519.pub
  2. When journalctl -u $CERT_UNIT.service shows the certificate obtained,
     deliver it at once (the timer does every six hours):
       systemctl start $CERT_UNIT-push.service
       cat $DECIDER_CERT_STATUS        # result "delivered"
EOF
if [ "$APPLY" = 1 ]; then
  echo
  echo "the delivery key's public half:"
  step cat "$CERT_STATE/ssh/id_ed25519.pub"
else
  echo "dry run: nothing changed"
fi
