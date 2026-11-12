#!/usr/bin/env bash
# Tests for tools/caddy/install.sh and the ADR-047 machine role (ADR-045
# notes, "Logins dashboard deployment"). The script and its templates are
# copied into a scratch workspace, so it reads no real .env and writes only
# there; `tailscale` is a stand-in that prints a test address. Nothing is
# installed or loaded.
#
# The macOS cases set NUCLEUS_FAKE_OS=Darwin. The Linux cases point the
# system Caddy's paths at a temporary conf.d and Caddyfile, with fakes for
# caddy (logs every call and the site file it saw), id (root for --apply),
# chown and systemctl first on PATH; nothing outside the scratch folder is
# read or written.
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
  OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_FAKE_OS=Darwin "$@" bash "$WS/tools/caddy/install.sh" 2>&1)"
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
OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_FAKE_OS=Darwin NUCLEUS_MACHINE_ROLE=node bash "$WS/tools/caddy/install.sh" --dry-run 2>&1)"; RC=$?
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
[ -e "$CADDYFILE" ] || fail "the dry run deleted the Caddyfile"
echo "$OUT" | grep -qF "would delete $CADDYFILE" || fail "the delete was not listed: $OUT"
echo "$OUT" | grep -qF "old.example.test" || fail "the content was not shown: $OUT"

case_ "--dry-run lists the writes and writes nothing"
echo "old.example.test { }" > "$CADDYFILE"
rm -f "$WS/tools/caddy/dev.nucleus.caddy.plist"
OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_FAKE_OS=Darwin NUCLEUS_PUBLIC_URL=https://dash.example.test bash "$WS/tools/caddy/install.sh" --dry-run 2>&1)"; RC=$?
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

# ── Linux: one site file for the system Caddy ──────────────────────────────
SYS="$SCRATCH/etc-caddy"
CONF_D="$SYS/conf.d"
SITE="$CONF_D/nucleus.caddy"
SITE_OUT="$WS/tools/caddy/nucleus.caddy"
LOGD="$SCRATCH/log"
mkdir -p "$CONF_D" "$LOGD"
printf '{\n\tadmin localhost:2019\n}\n\nimport %s/*.caddy\n' "$CONF_D" > "$SYS/Caddyfile"
printf 'CF_API_TOKEN=env-file-token\n' > "$SYS/cloudflare.env"
printf 'other.example.test {\n\trespond 200\n}\n' > "$CONF_D/tailnet.caddy"
cat > "$SCRATCH/bin/caddy" <<'EOF'
#!/usr/bin/env bash
# Fake caddy: logs the call, the token and data folder it got and the site
# file it saw; FAKE_CADDY_VALIDATE / FAKE_CADDY_RELOAD = fail make that fail.
echo "caddy $* token=${CF_API_TOKEN:-} data=${XDG_DATA_HOME:-}" >> "$FAKE_LOG/caddy.log"
cat "$FAKE_SITE" > "$FAKE_LOG/seen-by-$1" 2>/dev/null || echo "(none)" > "$FAKE_LOG/seen-by-$1"
case "$1" in
  validate) [ "${FAKE_CADDY_VALIDATE:-}" = fail ] && { echo "Error: adapting config"; exit 1; } ;;
  reload) [ "${FAKE_CADDY_RELOAD:-}" = fail ] && { echo "Error: sending configuration"; exit 1; } ;;
esac
exit 0
EOF
printf '#!/bin/sh\necho "${FAKE_UID:-0}"\n' > "$SCRATCH/bin/id"
printf '#!/bin/sh\necho "chown $*" >> "$FAKE_LOG/chown.log"\n' > "$SCRATCH/bin/chown"
printf '#!/bin/sh\necho "systemctl $*" >> "$FAKE_LOG/systemctl.log"\n' > "$SCRATCH/bin/systemctl"
chmod 755 "$SCRATCH/bin/caddy" "$SCRATCH/bin/id" "$SCRATCH/bin/chown" "$SCRATCH/bin/systemctl"

# Run the copied installer as on Linux, with the system paths in $SYS and no
# CF_API_TOKEN (the system Caddy has its own).
run_linux() {
  rm -f "${LOGD:?}"/*
  OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" TMPDIR="$SCRATCH" \
    NUCLEUS_FAKE_OS=Linux NUCLEUS_TAILNET_IP=100.64.0.9 \
    NUCLEUS_CADDY_CONF_D="$CONF_D" NUCLEUS_CADDY_CONFIG="$SYS/Caddyfile" \
    NUCLEUS_CADDY_BIN="$SCRATCH/bin/caddy" NUCLEUS_CADDY_ENV_FILE="$SYS/cloudflare.env" \
    FAKE_LOG="$LOGD" FAKE_SITE="$SITE" "$@" bash "$WS/tools/caddy/install.sh" ${ARGS:-} 2>&1)"
  RC=$?
}
logf() { cat "$LOGD/$1.log" 2>/dev/null; }
DASH="NUCLEUS_PUBLIC_URL=https://dash.example.test"
OLD="$(printf 'old.example.test {\n}')"

case_ "linux render: nucleus.caddy in the workspace, tailnet bind, DNS-01, the dashboard port; no token, no unit"
rm -f "$SITE" "$SITE_OUT" "$WS/tools/caddy/dev.nucleus.caddy.plist"
run_linux "$DASH"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ -f "$SITE_OUT" ] || fail "no $SITE_OUT: $OUT"
grep -q '^(nucleus_tailnet) {' "$SITE_OUT" || fail "no snippet of its own: $(cat "$SITE_OUT")"
grep -q '^(tailnet)' "$SITE_OUT" && fail "the snippet name collides with the tailnet group's"
grep -q $'^\tbind 100.64.0.9$' "$SITE_OUT" || fail "not bound to the tailnet address"
grep -qF 'dns cloudflare {env.CF_API_TOKEN}' "$SITE_OUT" || fail "no DNS-01 with the service's token"
grep -q '^dash.example.test {' "$SITE_OUT" || fail "no dashboard site"
grep -q $'^\timport nucleus_tailnet$' "$SITE_OUT" || fail "the site does not import the snippet"
grep -q $'^\treverse_proxy 127.0.0.1:8092$' "$SITE_OUT" || fail "not proxied to the dashboard port"
grep -q '^http://' "$SITE_OUT" && fail "an http:// block would collide with the tailnet group's redirect"
grep -q 'test-token\|env-file-token' "$SITE_OUT" && fail "a token in the site file"
[ -e "$SITE" ] && fail "the render wrote into conf.d"
[ -e "$WS/tools/caddy/nucleus-caddy.service" ] && fail "a separate Caddy unit was rendered"
[ -e "$WS/tools/caddy/dev.nucleus.caddy.plist" ] && fail "a plist on Linux"
[ -z "$(logf caddy)$(logf systemctl)$(logf chown)" ] || fail "the render ran caddy, systemctl or chown"
echo "$OUT" | grep -qF -- "--apply" || fail "the root step was not printed: $OUT"

case_ "linux render: the logins site only when the socket says this machine runs it"
run_linux "$DASH" NUCLEUS_LOGINS_PUBLIC_URL=https://logins.example.test
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
grep -q 'logins.example.test' "$SITE_OUT" && fail "a logins site without the socket: $(cat "$SITE_OUT")"
echo "$OUT" | grep -q "no logins site" || fail "the skip was not said: $OUT"
run_linux "$DASH" NUCLEUS_LOGINS_PUBLIC_URL=https://logins.example.test NUCLEUS_LOGINS_DASHBOARD_SOCKET=/var/lib/nucleus-logins-dashboard/run/proxy.sock
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
grep -q '^logins.example.test {' "$SITE_OUT" || fail "no logins site"
grep -q $'^\treverse_proxy unix//var/lib/nucleus-logins-dashboard/run/proxy.sock$' "$SITE_OUT" || fail "logins socket: $(cat "$SITE_OUT")"

case_ "linux --dry-run lists the workspace write, the replaced system file and the steps; changes nothing"
printf '%s\n' "$OLD" > "$SITE"
echo keep > "$SITE_OUT"
ARGS=--dry-run run_linux "$DASH"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -qF "would replace $SITE_OUT with:" || fail "the workspace write was not listed: $OUT"
echo "$OUT" | grep -qF "would replace $SITE (root:root 0644), which now holds:" || fail "the replaced file was not listed: $OUT"
echo "$OUT" | grep -qF "    old.example.test {" || fail "the replaced content was not shown: $OUT"
echo "$OUT" | grep -qF "  dash.example.test {" || fail "the new content was not shown: $OUT"
echo "$OUT" | grep -qF "validate --config $SYS/Caddyfile --adapter caddyfile" || fail "the validation was not listed"
echo "$OUT" | grep -qF "reload --config $SYS/Caddyfile --adapter caddyfile" || fail "the reload was not listed"
[ "$(cat "$SITE")" = "$OLD" ] || fail "the dry run changed conf.d"
[ "$(cat "$SITE_OUT")" = keep ] || fail "the dry run changed the workspace file"
[ -z "$(logf caddy)$(logf chown)" ] || fail "the dry run ran caddy or chown"
rm -f "$SITE"
ARGS=--dry-run run_linux "$DASH"
echo "$OUT" | grep -qF "would write $SITE (root:root 0644)" || fail "the new system file was not listed: $OUT"

case_ "linux --apply as another user is refused and writes nothing"
rm -f "$SITE"
ARGS=--apply run_linux "$DASH" FAKE_UID=1000
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
[ -e "$SITE" ] && fail "a site file was written"
[ -z "$(logf caddy)" ] || fail "caddy ran"

case_ "linux --apply: installed root 0644, validated with the service's token, then reloaded through the admin API"
rm -f "$SITE"
ARGS=--apply run_linux "$DASH"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
grep -q '^dash.example.test {' "$SITE" || fail "not installed: $OUT"
[ "$(stat -c %a "$SITE" 2>/dev/null || stat -f %Lp "$SITE")" = 644 ] || fail "mode is not 644"
logf chown | grep -qF "chown root:root $CONF_D/.nucleus.caddy.new" || fail "not given to root: $(logf chown)"
[ "$(logf caddy | sed -n 1p | cut -d' ' -f1-6)" = "caddy validate --config $SYS/Caddyfile --adapter caddyfile" ] || fail "no validation first: $(logf caddy)"
[ "$(logf caddy | sed -n 2p | cut -d' ' -f1-6)" = "caddy reload --config $SYS/Caddyfile --adapter caddyfile" ] || fail "no reload after it: $(logf caddy)"
logf caddy | sed -n 1p | grep -qF "token=env-file-token" || fail "the validation did not get the service's token"
logf caddy | sed -n 1p | grep -qF "data=$SCRATCH/" || fail "the validation used the real data folder: $(logf caddy)"
grep -q '^dash.example.test {' "$LOGD/seen-by-validate" || fail "the validation did not see the new file"
[ -z "$(logf systemctl)" ] || fail "a unit was touched: $(logf systemctl)"
ls -A "$CONF_D" | grep -q '\.new$' && fail "a staged file was left in conf.d"
[ "$(ls -A "$CONF_D")" = "$(printf 'nucleus.caddy\ntailnet.caddy')" ] || fail "conf.d holds other files: $(ls -A "$CONF_D")"
echo "$OUT" | grep -q 'env-file-token' && fail "the token was printed"

case_ "linux --apply with the same content writes and reloads nothing"
ARGS=--apply run_linux "$DASH"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ -z "$(logf caddy)$(logf chown)" ] || fail "caddy or chown ran: $(logf caddy)"

case_ "linux --apply, validation fails: the previous file is back, nothing reloaded"
printf '%s\n' "$OLD" > "$SITE"
ARGS=--apply run_linux "$DASH" FAKE_CADDY_VALIDATE=fail
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
[ "$(cat "$SITE")" = "$OLD" ] || fail "the previous file is not back: $(cat "$SITE")"
grep -q '^dash.example.test {' "$LOGD/seen-by-validate" || fail "the validation did not check the new file"
logf caddy | grep -q '^caddy reload' && fail "reloaded after a failed validation"
echo "$OUT" | grep -qF "replacing $SITE, which held:" || fail "the replaced file was not listed first: $OUT"
ls -A "$CONF_D" | grep -q '\.new$' && fail "a staged file was left in conf.d"

case_ "linux --apply, validation fails with no previous file: the new one is removed"
rm -f "$SITE"
ARGS=--apply run_linux "$DASH" FAKE_CADDY_VALIDATE=fail
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
[ -e "$SITE" ] && fail "the invalid file stayed in conf.d"

case_ "linux --apply, reload fails: the previous file is back"
printf '%s\n' "$OLD" > "$SITE"
ARGS=--apply run_linux "$DASH" FAKE_CADDY_RELOAD=fail
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
[ "$(cat "$SITE")" = "$OLD" ] || fail "the previous file is not back"
rm -f "$SITE"

case_ "linux --apply refuses a system Caddyfile that does not import conf.d"
cp "$SYS/Caddyfile" "$SCRATCH/Caddyfile.keep"
printf '{\n}\n' > "$SYS/Caddyfile"
ARGS=--apply run_linux "$DASH"
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
[ -e "$SITE" ] && fail "a site file was written"
cp "$SCRATCH/Caddyfile.keep" "$SYS/Caddyfile"

case_ "linux: another site file naming the dashboard host (a tunnel route) is refused (ADR-011)"
printf 'http://dash.example.test:8480 {\n\tbind 127.0.0.1\n\treverse_proxy 127.0.0.1:8092\n}\n' > "$CONF_D/tunnel.caddy"
rm -f "$SITE_OUT"
run_linux "$DASH"
[ "$RC" -eq 2 ] || fail "exit $RC: $OUT"
[ -e "$SITE_OUT" ] && fail "the site file was rendered"
ARGS=--apply run_linux "$DASH"
[ "$RC" -eq 2 ] || fail "--apply: exit $RC: $OUT"
[ -e "$SITE" ] && fail "a site file was installed"
rm -f "$CONF_D/tunnel.caddy"

case_ "linux node with nothing to serve: exit 3, the installed site file named with its removal"
printf '%s\n' "$OLD" > "$SITE"
run_linux NUCLEUS_MACHINE_ROLE=node "$DASH"
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
[ -e "$SITE" ] || fail "the system file was deleted without root"
echo "$OUT" | grep -qF "sudo rm $SITE" || fail "the removal was not named: $OUT"
rm -f "$SITE"

case_ "no separate Linux Caddy unit in the repository"
[ -e "$REAL_REPO/tools/caddy/caddy.service.example" ] && fail "caddy.service.example is still in the repository"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
