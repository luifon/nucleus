#!/usr/bin/env bash
# Deliver the decider's certificate to the public server (ADR-049; installed
# by tools/deploy/setup-decider-cert.sh as <lib>/decider-cert-push, root-owned).
#
#   decider-cert-push export --data <caddy storage> --issuer-key <key> --name <host> \
#       --issuer <user> --out <dir> --group <group>
#       Run as root before every push (ExecStartPre=+). Reads the certificate
#       and key that the issuer's Caddy manages for <host> from
#       <data>/certificates/<issuer key>/<host>/ (the folder of the configured
#       CA only: a staging certificate is never taken), AS THE ISSUER
#       (setpriv: root never opens a path that user can change, so a link
#       or FIFO planted there reads only what the issuer could read, and a
#       FIFO ends at the time limit), at most 64 KiB each, and installs
#       them as <out>/cert.pem and key.pem (root, group <group>, 0640) by
#       rename when they differ. The pusher reads only that folder.
#   decider-cert-push push --cert-dir <out> --name <host> --front-port <port> \
#       --target <user>@<host> --port <ssh port> --key <private key> \
#       --known-hosts <file> --status <file> [--force]
#       Run as the pusher. Compares the certificate the decider's front
#       serves (https://<host>:<front port>) with <out>/cert.pem and, when
#       they differ or the served one cannot be read (or with --force), sends
#       the pair on standard input over SSH to the receiving user, whose key
#       runs only the receiver's forced command. The server's host key is
#       pinned (this known-hosts file only, no ssh_config: -F /dev/null).
#
# The status file (JSON, 0644) is written every run: the name, the end of the
# certificate confirmed installed or served (not_after_wall, Unix ms; 0 before
# the first), when it was delivered, when this run checked, and its result
# word. A node's reporter reads it (swarm::notices); every node also reads
# the served certificate itself. Exit 1 when nothing could be delivered that
# should have been.

set -euo pipefail
umask 022
MAX_BYTES=65536

mode="${1:-}"; shift || true
DATA="" ISSUER_KEY="" NAME="" ISSUER="" OUT="" GROUP=""
CERT_DIR="" FRONT_PORT="" TARGET="" PORT=22 KEY="" KNOWN="" STATUS="" FORCE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --data) DATA="${2:?}"; shift ;;
    --issuer-key) ISSUER_KEY="${2:?}"; shift ;;
    --name) NAME="${2:?}"; shift ;;
    --issuer) ISSUER="${2:?}"; shift ;;
    --out) OUT="${2:?}"; shift ;;
    --group) GROUP="${2:?}"; shift ;;
    --cert-dir) CERT_DIR="${2:?}"; shift ;;
    --front-port) FRONT_PORT="${2:?}"; shift ;;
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
case "$NAME" in ""|*[!a-z0-9.-]*) echo "bad --name" >&2; exit 2 ;; esac

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK:?}"' EXIT

# ── export (root) ──────────────────────────────────────────────────────────
if [ "$mode" = export ]; then
  for v in DATA ISSUER_KEY ISSUER OUT GROUP; do
    [ -n "${!v}" ] || { echo "missing --$(echo "$v" | tr 'A-Z_' 'a-z-')" >&2; exit 2; }
  done
  case "$ISSUER_KEY" in *[!a-z0-9.-]*|.*) echo "bad --issuer-key" >&2; exit 2 ;; esac
  src="$DATA/certificates/$ISSUER_KEY/$NAME/$NAME"
  as_issuer() {  # <file> → stdout: read as the issuer, bounded in size and time
    setpriv --reuid="$ISSUER" --regid="$ISSUER" --clear-groups -- \
      timeout 10 head -c $((MAX_BYTES + 1)) -- "$1" </dev/null 2>/dev/null
  }
  if ! as_issuer "$src.crt" > "$WORK/cert.pem" || ! as_issuer "$src.key" > "$WORK/key.pem" \
     || [ ! -s "$WORK/cert.pem" ] || [ ! -s "$WORK/key.pem" ]; then
    echo "no certificate for $NAME yet in the issuer's folder for this CA ($src.crt; the job's Caddy obtains it, see its journal)" >&2
    exit 0
  fi
  for f in cert.pem key.pem; do
    [ "$(wc -c < "$WORK/$f")" -le "$MAX_BYTES" ] || { echo "the issuer's $f is larger than $MAX_BYTES bytes: not exported" >&2; exit 1; }
  done
  for f in key.pem cert.pem; do
    if ! cmp -s "$WORK/$f" "$OUT/$f"; then
      install -o root -g "$GROUP" -m 0640 "$WORK/$f" "$OUT/.$f.new"
      mv -f "$OUT/.$f.new" "$OUT/$f"
    fi
  done
  exit 0
fi
[ "$mode" = push ] || { echo "usage: decider-cert-push export|push …" >&2; exit 2; }

# ── push (the pusher) ──────────────────────────────────────────────────────
for v in CERT_DIR FRONT_PORT TARGET KEY KNOWN STATUS; do
  [ -n "${!v}" ] || { echo "missing --$(echo "$v" | tr 'A-Z_' 'a-z-')" >&2; exit 2; }
done
case "$FRONT_PORT$PORT" in *[!0-9]*) echo "bad port" >&2; exit 2 ;; esac

now_ms() { echo $(( $(date +%s) * 1000 )); }
field() {  # <name>: a field of the previous status, or empty
  [ -f "$STATUS" ] && [ ! -L "$STATUS" ] || return 0
  head -c 4096 "$STATUS" | sed -n "s/.*\"$1\":\"\{0,1\}\([^\",}]*\)\"\{0,1\}.*/\1/p" | head -1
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
end_of() { date -u -d "$(openssl x509 -in "$1" -noout -enddate 2>/dev/null | sed 's/^notAfter=//')" +%s 2>/dev/null; }

if [ ! -s "$CERT_DIR/cert.pem" ] || [ ! -s "$CERT_DIR/key.pem" ]; then
  write_status no-certificate
  echo "no certificate for $NAME exported yet (the job's Caddy obtains it; see its journal)" >&2
  exit 1
fi
cat "$CERT_DIR/cert.pem" "$CERT_DIR/key.pem" > "$WORK/bundle.pem"
SUM="$(sha256sum "$WORK/bundle.pem" | cut -d' ' -f1)"
LOCAL_END="$(end_of "$CERT_DIR/cert.pem" || true)"
case "$LOCAL_END" in ""|*[!0-9]*) LOCAL_END=0 ;; esac

# What the front really serves (review M5): after a rebuild of the public
# server, or a machine back after a long absence, the pair is delivered
# again although this machine's certificate did not change.
leaf_sha() { openssl x509 -outform DER 2>/dev/null | sha256sum | cut -d' ' -f1; }
SERVED="$(timeout 20 openssl s_client -connect "$NAME:$FRONT_PORT" -servername "$NAME" </dev/null 2>/dev/null | leaf_sha || true)"
LOCAL="$(leaf_sha < "$CERT_DIR/cert.pem" || true)"
EMPTY_SHA="$(: | sha256sum | cut -d' ' -f1)"
if [ "$FORCE" = 0 ] && [ -n "$SERVED" ] && [ "$SERVED" != "$EMPTY_SHA" ] && [ "$SERVED" = "$LOCAL" ]; then
  NOT_AFTER=$((LOCAL_END * 1000))
  if [ "$SUM" != "$DELIVERED" ]; then DELIVERED="$SUM" DELIVERED_AT="$(now_ms)"; fi
  write_status unchanged
  echo "the front serves the current certificate (ends $(date -u -d "@$LOCAL_END" +%Y-%m-%dT%H:%M:%SZ))"
  exit 0
fi

set +e
OUT_LINE="$(ssh -F /dev/null -T -p "$PORT" -i "$KEY" -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes \
  -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$KNOWN" -o GlobalKnownHostsFile=/dev/null \
  -o ConnectTimeout=20 -o ServerAliveInterval=10 -o ForwardAgent=no -o ClearAllForwardings=yes \
  "$TARGET" < "$WORK/bundle.pem" 2>"$WORK/ssh.err")"
RC=$?
set -e
case "$RC:$OUT_LINE" in
  "0:installed $SUM "*)
    END="${OUT_LINE##* }"
    case "$END" in ""|*[!0-9]*) END=0 ;; esac
    NOT_AFTER=$((END * 1000)) DELIVERED="$SUM" DELIVERED_AT="$(now_ms)"
    write_status delivered
    echo "delivered: the public server installed the certificate (ends $(date -u -d "@$END" +%Y-%m-%dT%H:%M:%SZ))"
    exit 0
    ;;
  *":not-installed wait")
    # The receiver takes one delivery at a time and at most one every few
    # seconds (review M2); the next run delivers.
    write_status wait
    echo "the receiver asked to wait (another delivery is pending); the next run delivers" >&2
    exit 0
    ;;
esac
write_status delivery-failed
echo "delivery failed (ssh exit $RC): ${OUT_LINE:-no answer} $(head -c 300 "$WORK/ssh.err" | tr '\n' ' ')" >&2
exit 1
