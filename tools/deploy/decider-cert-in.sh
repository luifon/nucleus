#!/usr/bin/env bash
# The decider's certificate on the public server (ADR-049; installed by
# tools/deploy/setup-decider.sh as <decider lib>/decider-cert-in, root-owned).
#
#   decider-cert-in receive --inbox <dir> --result <dir> --name <host> [--wait <s>] [--ca-file <pem>]
#       The forced command of the delivery key (the receiving user's
#       authorized_keys: `restrict,command="…"`). Reads one certificate chain
#       and its private key, PEM, on standard input (at most 64 KiB),
#       validates them, puts them into the inbox by rename and waits up to
#       --wait seconds (default 60) for the root installer's result. Prints
#       one line: `installed <sha256> <not-after epoch>` (exit 0), or
#       `refused <word>` / `not-installed <word>` (exit 1). Any command the
#       client asked for is ignored (SSH_ORIGINAL_COMMAND is never read).
#   decider-cert-in install --inbox <dir> --result <dir> --result-group <group> --tls-dir <dir> --group <group> --name <host> --unit <unit> [--ca-file <pem>]
#       Run as root by the inbox's path unit. Validates the bundle again,
#       writes cert.pem and key.pem into --tls-dir (mode 0640, group
#       --group: readable by the TLS front's user only) by rename, keeps the
#       previous pair as *.prev, reloads only --unit (starts it when it is
#       not running) and puts the previous pair back when that fails. The
#       result file is root-owned, group --result-group (the receiving
#       user's), mode 0640: the receiver reads it, and cannot write it.
#   decider-cert-in check --name <host> [--ca-file <pem>] < bundle
#       Only the validation; prints the not-after time (epoch).
#
# The validation: exactly one private key and at least one certificate; the
# first certificate parses, matches the key, names <host>, is not expired,
# and chains to a root of the system's trust store (or --ca-file). A key
# with a passphrase is refused. Nothing of the key is ever printed.

set -euo pipefail
umask 077

MAX_BYTES=65536
die() { echo "$1 $2"; exit 1; }

mode="${1:-}"; shift || true
INBOX="" RESULT="" NAME="" WAIT=60 CA_FILE="" TLS_DIR="" GROUP="" UNIT="" RGROUP=""
while [ $# -gt 0 ]; do
  case "$1" in
    --inbox) INBOX="${2:?}"; shift ;;
    --result) RESULT="${2:?}"; shift ;;
    --name) NAME="${2:?}"; shift ;;
    --wait) WAIT="${2:?}"; shift ;;
    --ca-file) CA_FILE="${2:?}"; shift ;;
    --tls-dir) TLS_DIR="${2:?}"; shift ;;
    --group) GROUP="${2:?}"; shift ;;
    --result-group) RGROUP="${2:?}"; shift ;;
    --unit) UNIT="${2:?}"; shift ;;
    *) die refused usage ;;
  esac
  shift
done
case "$NAME" in ""|*[!a-z0-9.-]*) die refused usage ;; esac
case "$WAIT" in ""|*[!0-9]*) die refused usage ;; esac
command -v openssl >/dev/null 2>&1 || die refused no-openssl

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK:?}"' EXIT

# <bundle file> → $WORK/chain.pem, $WORK/key.pem; prints the not-after epoch.
validate() {
  local b="$1" keys certs end
  [ "$(wc -c < "$b")" -le "$MAX_BYTES" ] || die refused too-large
  keys="$(grep -c -- '-----BEGIN [A-Z ]*PRIVATE KEY-----' "$b" || true)"
  certs="$(grep -c -- '-----BEGIN CERTIFICATE-----' "$b" || true)"
  [ "$keys" = 1 ] || die refused key-count
  [ "$certs" -ge 1 ] || die refused no-certificate
  grep -q -- '-----BEGIN ENCRYPTED PRIVATE KEY-----' "$b" && die refused key-encrypted
  awk '/-----BEGIN CERTIFICATE-----/{c=1} c{print} /-----END CERTIFICATE-----/{c=0}' "$b" > "$WORK/chain.pem"
  awk '/-----BEGIN [A-Z ]*PRIVATE KEY-----/{k=1} k{print} /-----END [A-Z ]*PRIVATE KEY-----/{k=0}' "$b" > "$WORK/key.pem"
  openssl x509 -in "$WORK/chain.pem" -noout 2>/dev/null || die refused certificate-unreadable
  openssl pkey -in "$WORK/key.pem" -passin pass: -noout 2>/dev/null || die refused key-unreadable
  [ "$(openssl x509 -in "$WORK/chain.pem" -noout -pubkey 2>/dev/null)" = "$(openssl pkey -in "$WORK/key.pem" -passin pass: -pubout 2>/dev/null)" ] \
    || die refused key-mismatch
  openssl x509 -in "$WORK/chain.pem" -noout -checkhost "$NAME" 2>/dev/null | grep -q ' does match certificate' \
    || die refused wrong-name
  openssl x509 -in "$WORK/chain.pem" -noout -checkend 0 >/dev/null 2>&1 || die refused expired
  # The leaf, then the rest of the chain as untrusted intermediates.
  awk 'BEGIN{n=0} /-----BEGIN CERTIFICATE-----/{n++} n==1{print}' "$WORK/chain.pem" > "$WORK/leaf.pem"
  awk 'BEGIN{n=0} /-----BEGIN CERTIFICATE-----/{n++} n>1{print}' "$WORK/chain.pem" > "$WORK/rest.pem"
  local verify=(openssl verify)
  [ -z "$CA_FILE" ] || verify+=(-CAfile "$CA_FILE")
  [ ! -s "$WORK/rest.pem" ] || verify+=(-untrusted "$WORK/rest.pem")
  "${verify[@]}" "$WORK/leaf.pem" >/dev/null 2>&1 || die refused untrusted-chain
  end="$(openssl x509 -in "$WORK/chain.pem" -noout -enddate 2>/dev/null | sed 's/^notAfter=//')"
  date -u -d "$end" +%s 2>/dev/null || die refused certificate-date
}

case "$mode" in
  check)
    head -c $((MAX_BYTES + 1)) > "$WORK/bundle.pem"
    validate "$WORK/bundle.pem"
    ;;
  receive)
    [ -n "$INBOX" ] && [ -n "$RESULT" ] || die refused usage
    head -c $((MAX_BYTES + 1)) > "$WORK/bundle.pem"
    validate "$WORK/bundle.pem" > /dev/null
    sum="$(sha256sum "$WORK/bundle.pem" | cut -d' ' -f1)"
    # A new request number for each delivery: a result of an earlier
    # attempt with the same bundle is never taken for this one's.
    nonce="$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
    printf '%s\n' "$nonce" > "$INBOX/.request.new"
    mv -f "$INBOX/.request.new" "$INBOX/request"
    cp "$WORK/bundle.pem" "$INBOX/.bundle.pem.new"
    mv -f "$INBOX/.bundle.pem.new" "$INBOX/bundle.pem"
    i=0
    while :; do
      line="$(cat "$RESULT/result" 2>/dev/null || true)"
      case "$line" in
        "installed $sum $nonce "*) echo "installed $sum ${line##* }"; exit 0 ;;
        "refused $sum $nonce "*|"not-installed $sum $nonce "*) echo "${line%% *} ${line##* }"; exit 1 ;;
      esac
      [ "$i" -lt "$WAIT" ] || die not-installed no-result-yet
      sleep 1
      i=$((i + 1))
    done
    ;;
  install)
    [ -n "$INBOX" ] && [ -n "$RESULT" ] && [ -n "$RGROUP" ] && [ -n "$TLS_DIR" ] && [ -n "$GROUP" ] && [ -n "$UNIT" ] || die refused usage
    src="$INBOX/bundle.pem"
    # The inbox belongs to the receiving user: a link or a special file is
    # never read.
    [ -f "$src" ] && [ ! -L "$src" ] || exit 0
    head -c $((MAX_BYTES + 1)) < "$src" > "$WORK/bundle.pem"
    sum="$(sha256sum "$WORK/bundle.pem" | cut -d' ' -f1)"
    nonce=none
    if [ -f "$INBOX/request" ] && [ ! -L "$INBOX/request" ]; then
      nonce="$(head -c 64 "$INBOX/request" | tr -cd '0-9a-f')"
      [ -n "$nonce" ] || nonce=none
    fi
    result() {  # <word> <detail>: "<word> <sha256> <request> <detail>"
      # Root creates it, so its owner and group are set explicitly: the
      # receiving user reads it through the group (review H1).
      printf '%s %s %s %s\n' "$1" "$sum" "$nonce" "$2" > "$WORK/result"
      install -o root -g "$RGROUP" -m 0640 "$WORK/result" "$RESULT/.result.new"
      mv -f "$RESULT/.result.new" "$RESULT/result"
    }
    if ! end="$(validate "$WORK/bundle.pem")"; then
      result refused "${end##* }"
      exit 1
    fi
    if cmp -s "$WORK/chain.pem" "$TLS_DIR/cert.pem" && cmp -s "$WORK/key.pem" "$TLS_DIR/key.pem"; then
      result installed "$end"
      exit 0
    fi
    had_prev=0
    if [ -f "$TLS_DIR/cert.pem" ] && [ -f "$TLS_DIR/key.pem" ]; then
      # A second name for the installed files (same owner, group and mode).
      ln -f "$TLS_DIR/cert.pem" "$TLS_DIR/cert.pem.prev"
      ln -f "$TLS_DIR/key.pem" "$TLS_DIR/key.pem.prev"
      had_prev=1
    fi
    put() {  # <source> <name>
      install -o root -g "$GROUP" -m 0640 "$1" "$TLS_DIR/.$2.new"
      mv -f "$TLS_DIR/.$2.new" "$TLS_DIR/$2"
    }
    put "$WORK/key.pem" key.pem
    put "$WORK/chain.pem" cert.pem
    reload() {
      if systemctl is-active --quiet "$UNIT"; then systemctl reload "$UNIT"; else systemctl start "$UNIT"; fi
    }
    if reload; then
      result installed "$end"
      echo "installed the decider's certificate (ends $(date -u -d "@$end" +%Y-%m-%dT%H:%M:%SZ)); reloaded $UNIT"
      exit 0
    fi
    if [ "$had_prev" = 1 ]; then
      put "$TLS_DIR/key.pem.prev" key.pem
      put "$TLS_DIR/cert.pem.prev" cert.pem
      reload || true
      echo "the reload of $UNIT failed: the previous certificate is back" >&2
    fi
    result not-installed reload-failed
    exit 1
    ;;
  *) die refused usage ;;
esac
