#!/usr/bin/env bash
# Deliver the decider's certificate to the public server (ADR-049; installed
# by tools/deploy/setup-decider-cert.sh as <lib>/decider-cert-push, run by
# its timer as the certificate job's user).
#
#   decider-cert-push --data <caddy storage> --name <host> --target <user>@<host> \
#       --port <ssh port> --key <private key> --known-hosts <file> --status <file> [--force]
#
# Finds the certificate and key that the job's Caddy manages for <host>,
# and when they differ from the pair last confirmed installed (or with
# --force) sends both on standard input over SSH to the receiving user,
# whose key runs only the receiver's forced command. The server's host key
# is pinned (StrictHostKeyChecking=yes, this known-hosts file only).
#
# Writes <status> (JSON, 0644) every run: the name, the end of the
# certificate last confirmed installed (not_after_wall, Unix ms; 0 before
# the first delivery), when that was, when this run checked, and its result
# word. A node's reporter reads it: 14 days or less before that end it is
# one needs-you line (swarm::notices). Exit 1 when nothing could be
# delivered that should have been.

set -euo pipefail
umask 022

DATA="" NAME="" TARGET="" PORT=22 KEY="" KNOWN="" STATUS="" FORCE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --data) DATA="${2:?}"; shift ;;
    --name) NAME="${2:?}"; shift ;;
    --target) TARGET="${2:?}"; shift ;;
    --port) PORT="${2:?}"; shift ;;
    --key) KEY="${2:?}"; shift ;;
    --known-hosts) KNOWN="${2:?}"; shift ;;
    --status) STATUS="${2:?}"; shift ;;
    --force) FORCE=1 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done
for v in DATA NAME TARGET KEY KNOWN STATUS; do
  [ -n "${!v}" ] || { echo "missing --$(echo "$v" | tr 'A-Z_' 'a-z-')" >&2; exit 2; }
done
case "$NAME" in *[!a-z0-9.-]*) echo "bad --name" >&2; exit 2 ;; esac

now_ms() { echo $(( $(date +%s) * 1000 )); }
field() {  # <name>: a field of the previous status, or empty
  [ -f "$STATUS" ] || return 0
  sed -n "s/.*\"$1\":\"\{0,1\}\([^\",}]*\)\"\{0,1\}.*/\1/p" "$STATUS" | head -1
}
DELIVERED="$(field delivered_sha256)"
NOT_AFTER="$(field not_after_wall)"; NOT_AFTER="${NOT_AFTER:-0}"
DELIVERED_AT="$(field delivered_wall)"; DELIVERED_AT="${DELIVERED_AT:-0}"
case "$NOT_AFTER$DELIVERED_AT" in *[!0-9]*) NOT_AFTER=0 DELIVERED_AT=0 ;; esac
case "$DELIVERED" in *[!0-9a-f]*) DELIVERED="" ;; esac

write_status() {  # <result word>
  local tmp="$STATUS.new"
  printf '{"format":1,"name":"%s","not_after_wall":%s,"delivered_sha256":"%s","delivered_wall":%s,"checked_wall":%s,"result":"%s"}\n' \
    "$NAME" "$NOT_AFTER" "$DELIVERED" "$DELIVERED_AT" "$(now_ms)" "$1" > "$tmp"
  chmod 0644 "$tmp"
  mv -f "$tmp" "$STATUS"
}

CRT="$(ls -t "$DATA"/certificates/*/"$NAME"/"$NAME".crt 2>/dev/null | head -1 || true)"
KEYF="${CRT%.crt}.key"
if [ -z "$CRT" ] || [ ! -f "$KEYF" ]; then
  write_status no-certificate
  echo "no certificate for $NAME in $DATA yet (the job's Caddy obtains it; see its journal)" >&2
  exit 1
fi
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK:?}"' EXIT
cat "$CRT" "$KEYF" > "$WORK/bundle.pem"
SUM="$(sha256sum "$WORK/bundle.pem" | cut -d' ' -f1)"
if [ "$SUM" = "$DELIVERED" ] && [ "$FORCE" = 0 ]; then
  write_status unchanged
  echo "the installed certificate is current (ends $(date -u -d "@$((NOT_AFTER / 1000))" +%Y-%m-%dT%H:%M:%SZ))"
  exit 0
fi
set +e
OUT="$(ssh -T -p "$PORT" -i "$KEY" -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes \
  -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$KNOWN" -o GlobalKnownHostsFile=/dev/null \
  -o ConnectTimeout=20 -o ServerAliveInterval=10 -o ForwardAgent=no -o ClearAllForwardings=yes \
  "$TARGET" < "$WORK/bundle.pem" 2>"$WORK/ssh.err")"
RC=$?
set -e
case "$RC:$OUT" in
  "0:installed $SUM "*)
    END="${OUT##* }"
    case "$END" in ""|*[!0-9]*) END=0 ;; esac
    NOT_AFTER=$((END * 1000)) DELIVERED="$SUM" DELIVERED_AT="$(now_ms)"
    write_status delivered
    echo "delivered: the public server installed the certificate (ends $(date -u -d "@$END" +%Y-%m-%dT%H:%M:%SZ))"
    exit 0
    ;;
esac
write_status delivery-failed
echo "delivery failed (ssh exit $RC): ${OUT:-no answer} $(head -c 300 "$WORK/ssh.err" | tr '\n' ' ')" >&2
exit 1
