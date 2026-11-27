#!/usr/bin/env bash
# The decider's certificate on the public server (ADR-049; installed by
# tools/deploy/setup-decider.sh as <decider lib>/decider-cert-in, root-owned).
#
#   decider-cert-in receive --inbox <dir> --result <dir> --name <host> [--wait <s>] [--min-interval <s>] [--ca-file <pem>]
#       The forced command of the delivery key (the receiving user's
#       authorized_keys: `restrict,command="…"`). Reads one certificate chain
#       and its private key, PEM, on standard input (at most 64 KiB, within
#       30 s), validates them, puts them with a new request number into the
#       inbox as ONE file by rename, and waits up to --wait seconds (default
#       60) for the root installer's result. One delivery at a time (a lock
#       in the inbox), and none within --min-interval seconds (default 10)
#       of the previous one: those answer `not-installed wait` at once, so a
#       flood of deliveries never reaches the installer. Prints one line:
#       `installed <sha256> <not-after epoch>` (exit 0), or
#       `refused <word>` / `not-installed <word>` (exit 1). Any command the
#       client asked for is ignored (SSH_ORIGINAL_COMMAND is never read).
#   decider-cert-in install --inbox <dir> --stage <dir> --from-user <user> --result <dir> \
#       --result-group <group> --tls-dir <dir> --group <group> --name <host> --unit <unit> \
#       --path-unit <unit> [--ca-file <pem>]
#       Run as root by the inbox's path unit (and its timer). Moves the
#       inbox's delivery into --stage (root's, 0700: from there on the
#       receiving user cannot rename or replace it), accepts it only as a
#       regular file of the receiving user with one link and at most 64 KiB
#       (a link, FIFO or device is refused at once, without opening it),
#       reads it through a descriptor whose file it compared with the
#       checked entry, validates it again, writes cert.pem and key.pem into
#       --tls-dir (root, group --group, 0640: readable by the TLS front's user
#       only) by rename, keeps the previous pair as *.prev, reloads only
#       --unit (starts it when it is not running) and puts the previous pair
#       back when that fails. A certificate that ends before the installed
#       one is refused (no rollback with an older certificate). The result
#       file is root-owned, group --result-group (the receiving user's), mode
#       0640: the receiver reads it, and cannot write it. A failed path unit
#       (--path-unit) is reset and started again.
#   decider-cert-in check --name <host> [--ca-file <pem>] < bundle
#       Only the validation; prints the not-after time (epoch).
#
# The validation: exactly one private key and at least one certificate; the
# first certificate parses, matches the key, names <host>, is not expired,
# and chains, for TLS server use, to a root of the system's trust store (or
# --ca-file); a certificate not yet valid does not verify. A key with a
# passphrase is refused. Nothing of the key is ever printed.

set -euo pipefail
umask 077

MAX_BYTES=65536
HEADER_BYTES=64
die() { echo "$1 $2"; exit 1; }

mode="${1:-}"; shift || true
INBOX="" RESULT="" NAME="" WAIT=60 MIN_INTERVAL=10 CA_FILE="" TLS_DIR="" GROUP="" UNIT="" RGROUP="" STAGE="" FROM_USER="" PATH_UNIT=""
while [ $# -gt 0 ]; do
  case "$1" in
    --inbox) INBOX="${2:?}"; shift ;;
    --result) RESULT="${2:?}"; shift ;;
    --name) NAME="${2:?}"; shift ;;
    --wait) WAIT="${2:?}"; shift ;;
    --min-interval) MIN_INTERVAL="${2:?}"; shift ;;
    --ca-file) CA_FILE="${2:?}"; shift ;;
    --tls-dir) TLS_DIR="${2:?}"; shift ;;
    --group) GROUP="${2:?}"; shift ;;
    --unit) UNIT="${2:?}"; shift ;;
    --result-group) RGROUP="${2:?}"; shift ;;
    --stage) STAGE="${2:?}"; shift ;;
    --from-user) FROM_USER="${2:?}"; shift ;;
    --path-unit) PATH_UNIT="${2:?}"; shift ;;
    *) die refused usage ;;
  esac
  shift
done
case "$NAME" in ""|*[!a-z0-9.-]*) die refused usage ;; esac
case "$WAIT$MIN_INTERVAL" in *[!0-9]*) die refused usage ;; esac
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
  local verify=(openssl verify -purpose sslserver)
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
    # One delivery at a time; a second one while it is pending waits (M2).
    exec 9>"$INBOX/.lock"
    flock -n 9 || die not-installed wait
    if [ -e "$INBOX/.last" ] && [ $(( $(date +%s) - $(stat -c %Y -- "$INBOX/.last") )) -lt "$MIN_INTERVAL" ]; then
      die not-installed wait
    fi
    # The client has 30 s to send the pair (L1).
    timeout 30 head -c $((MAX_BYTES + 1)) > "$WORK/bundle.pem" || die refused input-timeout
    validate "$WORK/bundle.pem" > /dev/null
    sum="$(sha256sum "$WORK/bundle.pem" | cut -d' ' -f1)"
    # A new request number for each delivery: a result of an earlier
    # attempt with the same bundle is never taken for this one's. Number
    # and bundle are one file, put in place by one rename.
    nonce="$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
    { printf 'nucleus-delivery %s\n' "$nonce"; cat "$WORK/bundle.pem"; } > "$INBOX/.bundle.pem.new"
    : > "$INBOX/.last"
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
    [ -n "$INBOX" ] && [ -n "$STAGE" ] && [ -n "$FROM_USER" ] && [ -n "$RESULT" ] && [ -n "$RGROUP" ] \
      && [ -n "$TLS_DIR" ] && [ -n "$GROUP" ] && [ -n "$UNIT" ] && [ -n "$PATH_UNIT" ] || die refused usage
    from_uid="$(id -u -- "$FROM_USER")" || die refused no-such-user
    # M2: the path unit recovers by itself (this runs from its timer too).
    rearm() {
      if systemctl is-failed --quiet "$PATH_UNIT"; then
        systemctl reset-failed "$PATH_UNIT" || true
        systemctl start "$PATH_UNIT" || true
      fi
    }
    sum=none nonce=none
    result() {  # <word> <detail>: "<word> <sha256> <request> <detail>"
      # Root creates it, so its owner and group are set explicitly: the
      # receiving user reads it through the group (review H1).
      printf '%s %s %s %s\n' "$1" "$sum" "$nonce" "$2" > "$WORK/result"
      install -o root -g "$RGROUP" -m 0640 "$WORK/result" "$RESULT/.result.new"
      mv -f "$RESULT/.result.new" "$RESULT/result"
    }
    reload() {
      if systemctl is-active --quiet "$UNIT"; then systemctl reload "$UNIT"; else systemctl start "$UNIT"; fi
    }
    put() {  # <source> <name>
      install -o root -g "$GROUP" -m 0640 "$1" "$TLS_DIR/.$2.new"
      mv -f "$TLS_DIR/.$2.new" "$TLS_DIR/$2"
    }
    # One delivery from the stage: 0 handled (or refused), 1 nothing there.
    take() {
      local entry="$STAGE/bundle.pem" kind meta first end installed_end had_prev
      rm -f -- "${STAGE:?}/bundle.pem"
      # M1: the entry moves into root's folder first (a rename never follows
      # a link); there nobody else can rename or replace it.
      mv -fT -- "$INBOX/bundle.pem" "$entry" 2>/dev/null || return 1
      meta="$(stat -c '%F|%u|%h|%s' -- "$entry")"
      kind="${meta%%|*}"
      case "$kind" in
        "regular file"|"regular empty file") ;;
        *) rm -f -- "$entry"; echo "refused an inbox entry that is not a regular file ($kind)" >&2; return 0 ;;
      esac
      IFS='|' read -r _ owner links size <<< "$meta"
      if [ "$owner" != "$from_uid" ] || [ "$links" != 1 ] || [ "$size" -gt $((MAX_BYTES + HEADER_BYTES)) ]; then
        rm -f -- "$entry"; echo "refused an inbox entry (owner $owner, links $links, $size bytes)" >&2; return 0
      fi
      # Read through a descriptor that is the checked file.
      exec 3< "$entry"
      [ "$(stat -L -c '%d:%i' /proc/self/fd/3)" = "$(stat -c '%d:%i' -- "$entry")" ] \
        || { exec 3<&-; rm -f -- "$entry"; echo "refused an inbox entry that changed" >&2; return 0; }
      head -c $((MAX_BYTES + HEADER_BYTES + 1)) <&3 > "$WORK/delivery" || { exec 3<&-; rm -f -- "$entry"; return 0; }
      exec 3<&-
      rm -f -- "$entry"
      IFS= read -r first < "$WORK/delivery" || first=""
      case "$first" in
        "nucleus-delivery "*) nonce="${first#nucleus-delivery }" ;;
        *) nonce="" ;;
      esac
      case "$nonce" in ""|*[!0-9a-f]*) nonce=none ;; esac
      tail -n +2 "$WORK/delivery" > "$WORK/bundle.pem"
      sum="$(sha256sum "$WORK/bundle.pem" | cut -d' ' -f1)"
      if ! end="$(validate "$WORK/bundle.pem")"; then
        result refused "${end##* }"
        return 0
      fi
      if cmp -s "$WORK/chain.pem" "$TLS_DIR/cert.pem" && cmp -s "$WORK/key.pem" "$TLS_DIR/key.pem"; then
        result installed "$end"
        return 0
      fi
      # L2: no rollback to a certificate that ends before the installed one.
      if [ -f "$TLS_DIR/cert.pem" ]; then
        installed_end="$(date -u -d "$(openssl x509 -in "$TLS_DIR/cert.pem" -noout -enddate 2>/dev/null | sed 's/^notAfter=//')" +%s 2>/dev/null || echo 0)"
        if [ "$end" -lt "$installed_end" ]; then
          result refused older-than-installed
          return 0
        fi
      fi
      had_prev=0
      if [ -f "$TLS_DIR/cert.pem" ] && [ -f "$TLS_DIR/key.pem" ]; then
        # A second name for the installed files (same owner, group and mode).
        ln -f "$TLS_DIR/cert.pem" "$TLS_DIR/cert.pem.prev" && ln -f "$TLS_DIR/key.pem" "$TLS_DIR/key.pem.prev" \
          || { result not-installed keep-previous-failed; return 0; }
        had_prev=1
      fi
      # (set -e does not apply inside a function called with ||: every
      # write is checked here.)
      if ! { put "$WORK/key.pem" key.pem && put "$WORK/chain.pem" cert.pem; }; then
        [ "$had_prev" = 0 ] || { put "$TLS_DIR/key.pem.prev" key.pem; put "$TLS_DIR/cert.pem.prev" cert.pem; } || true
        result not-installed write-failed
        return 0
      fi
      if reload; then
        result installed "$end"
        echo "installed the decider's certificate (ends $(date -u -d "@$end" +%Y-%m-%dT%H:%M:%SZ)); reloaded $UNIT"
        return 0
      fi
      if [ "$had_prev" = 1 ]; then
        put "$TLS_DIR/key.pem.prev" key.pem
        put "$TLS_DIR/cert.pem.prev" cert.pem
        reload || true
        echo "the reload of $UNIT failed: the previous certificate is back" >&2
      fi
      result not-installed reload-failed
      return 0
    }
    # A delivery that arrived while one was handled is taken in the same
    # run (the path unit does not start a running service twice).
    for _ in 1 2 3 4 5; do
      take || break
      sum=none nonce=none
    done
    rearm
    exit 0
    ;;
  *) die refused usage ;;
esac
