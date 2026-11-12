#!/usr/bin/env bash
# Tests for tools/caddy/install.sh and the ADR-047 machine role (ADR-045
# notes, "Logins dashboard deployment"). The script and its templates are
# copied into a scratch workspace, so it reads no real .env and writes only
# there; `tailscale` is a stand-in that prints a test address. Nothing is
# installed or loaded.
# Usage: ./tools/tests/test-caddy-install.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/caddy-install-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "${SCRATCH:?}"' EXIT
FAILED=0
RUN=0

fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

WS="$SCRATCH/ws"
mkdir -p "$WS/tools/caddy" "$SCRATCH/bin" "$SCRATCH/home"
cp "$REAL_REPO/tools/caddy/install.sh" "$REAL_REPO/tools/caddy/Caddyfile.example" "$REAL_REPO/tools/caddy/caddy.plist.example" "$WS/tools/caddy/"
printf '#!/bin/sh\necho 100.64.0.9\n' > "$SCRATCH/bin/tailscale"
chmod 755 "$SCRATCH/bin/tailscale"
CADDYFILE="$WS/tools/caddy/Caddyfile"

# Run the copied installer with only the given variables (and PATH, HOME).
run() {
  OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token "$@" bash "$WS/tools/caddy/install.sh" 2>&1)"
  RC=$?
}

case_ "control (empty role): the dashboard site and the logins site"
rm -f "$CADDYFILE"
run NUCLEUS_PUBLIC_URL=https://dash.example.test NUCLEUS_LOGINS_PUBLIC_URL=https://logins.example.test
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
grep -q '^dash.example.test {' "$CADDYFILE" || fail "no dashboard site: $(cat "$CADDYFILE")"
grep -q '^logins.example.test {' "$CADDYFILE" || fail "no logins site"
grep -q 'reverse_proxy unix//var/db/nucleus-logins-dashboard/run/proxy.sock' "$CADDYFILE" || fail "logins socket"

case_ "node with the logins URL: only the logins site, no dashboard URL needed"
rm -f "$CADDYFILE"
run NUCLEUS_MACHINE_ROLE=node NUCLEUS_LOGINS_PUBLIC_URL=https://logins.example.test
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
head -1 "$CADDYFILE" | grep -q '^# ' || fail "the Caddyfile does not start with a comment line"
grep -q '^logins.example.test {' "$CADDYFILE" || fail "no logins site: $(cat "$CADDYFILE")"
grep -q 'bind 100.64.0.9' "$CADDYFILE" || fail "not bound to the tailnet address"
if grep -q '__NUCLEUS_HOSTNAME__\|reverse_proxy localhost:' "$CADDYFILE"; then fail "a dashboard site on a node: $(cat "$CADDYFILE")"; fi
[ "$(grep -c ' {$' "$CADDYFILE")" -ge 1 ] || fail "no site"
[ -f "$WS/tools/caddy/dev.nucleus.caddy.plist" ] || fail "no plist"

case_ "node with extra services only: those sites, no dashboard site"
rm -f "$CADDYFILE"
run NUCLEUS_MACHINE_ROLE=node NUCLEUS_EXTRA_TAILNET_SERVICES=svc.example.test=8080
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
grep -q '^svc.example.test {' "$CADDYFILE" || fail "no extra site"
if grep -q 'logins' "$CADDYFILE"; then fail "a logins site without the URL"; fi

case_ "node with nothing to serve: the Caddyfile is listed, deleted, exit 3"
echo "old.example.test { }" > "$CADDYFILE"
run NUCLEUS_MACHINE_ROLE=node NUCLEUS_PUBLIC_URL=https://dash.example.test
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
[ ! -e "$CADDYFILE" ] || fail "the Caddyfile is still there"
echo "$OUT" | grep -qF "deleting $CADDYFILE" || fail "the deletion was not listed: $OUT"
echo "$OUT" | grep -qF "old.example.test" || fail "the deleted content was not shown: $OUT"

# Review round 2 N6.
case_ "--dry-run lists the delete and deletes nothing"
echo "old.example.test { }" > "$CADDYFILE"
OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_MACHINE_ROLE=node bash "$WS/tools/caddy/install.sh" --dry-run 2>&1)"; RC=$?
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
[ -e "$CADDYFILE" ] || fail "the dry run deleted the Caddyfile"
echo "$OUT" | grep -qF "would delete $CADDYFILE" || fail "the delete was not listed: $OUT"
echo "$OUT" | grep -qF "old.example.test" || fail "the content was not shown: $OUT"

case_ "--dry-run lists the writes and writes nothing"
echo "old.example.test { }" > "$CADDYFILE"
rm -f "$WS/tools/caddy/dev.nucleus.caddy.plist"
OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_PUBLIC_URL=https://dash.example.test bash "$WS/tools/caddy/install.sh" --dry-run 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(cat "$CADDYFILE")" = "old.example.test { }" ] || fail "the dry run changed the Caddyfile"
[ ! -e "$WS/tools/caddy/dev.nucleus.caddy.plist" ] || fail "the dry run wrote the plist"
echo "$OUT" | grep -qF "would replace $CADDYFILE with:" || fail "the write was not listed: $OUT"
echo "$OUT" | grep -qF "  dash.example.test {" || fail "the new content was not shown: $OUT"
echo "$OUT" | grep -qF "would write $WS/tools/caddy/dev.nucleus.caddy.plist" || fail "the plist write was not listed: $OUT"
if echo "$OUT" | grep -q "test-token"; then fail "the dry run printed the token"; fi
ls "$WS/tools/caddy/" | grep -q '\.new$' && fail "a .new file was left"

case_ "a failed run leaves the old Caddyfile"
printf 'dash.example.test {\n}\nlogins.example.test {\n}\n' > "$CADDYFILE"
run NUCLEUS_PUBLIC_URL=https://dash.example.test NUCLEUS_LOGINS_PUBLIC_URL=https://logins.example.test NUCLEUS_LOGINS_DASHBOARD_SOCKET=rel.sock
[ "$RC" -ne 0 ] || fail "a relative socket was accepted: $OUT"
grep -q '^logins.example.test {' "$CADDYFILE" || fail "the old Caddyfile lost the logins site: $(cat "$CADDYFILE")"
ls "$WS/tools/caddy/" | grep -q '\.new$' && fail "a .new file was left"

case_ "a URL without a host is refused, not read as no site"
echo "old.example.test { }" > "$CADDYFILE"
run NUCLEUS_MACHINE_ROLE=node NUCLEUS_LOGINS_PUBLIC_URL=https://
[ "$RC" -eq 2 ] || fail "exit $RC: $OUT"
[ -e "$CADDYFILE" ] || fail "the Caddyfile was deleted"

case_ "the logins host equal to the dashboard host is refused"
echo "old.example.test { }" > "$CADDYFILE"
run NUCLEUS_PUBLIC_URL=https://same.example.test NUCLEUS_LOGINS_PUBLIC_URL=https://same.example.test
[ "$RC" -eq 2 ] || fail "exit $RC: $OUT"
[ "$(cat "$CADDYFILE")" = "old.example.test { }" ] || fail "the Caddyfile changed"

case_ "an empty role in .env does not replace the environment's role"
printf 'NUCLEUS_MACHINE_ROLE=\nNUCLEUS_PUBLIC_URL=https://dash.example.test\n' > "$WS/.env"
rm -f "$CADDYFILE"
run NUCLEUS_MACHINE_ROLE=node NUCLEUS_EXTRA_TAILNET_SERVICES=svc.example.test=8080
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
if grep -q '^dash.example.test {' "$CADDYFILE"; then fail "the dashboard site was written on a node: $(cat "$CADDYFILE")"; fi
printf 'NUCLEUS_MACHINE_ROLE=control\n' > "$WS/.env"
run NUCLEUS_MACHINE_ROLE=node NUCLEUS_PUBLIC_URL=https://dash.example.test
[ "$RC" -eq 2 ] || fail "different roles were accepted ($RC): $OUT"
rm -f "$WS/.env"

case_ "another role value is refused"
run NUCLEUS_MACHINE_ROLE=worker NUCLEUS_PUBLIC_URL=https://dash.example.test
[ "$RC" -eq 2 ] || fail "exit $RC: $OUT"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
