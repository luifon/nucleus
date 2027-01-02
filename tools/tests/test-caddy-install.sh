#!/usr/bin/env bash
# Tests for tools/caddy/install.sh and per-node configured sites. The
# script and its templates are copied into a scratch workspace, so it reads no real .env and writes only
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

# The device setting of every run that does not test the setting itself; a
# later NUCLEUS_CADDY_ALLOWED_DEVICES among the variables replaces it, and
# `DEVICES_ENV= run ...` leaves it out.
DEVICES_ENV=NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.21

# Run the copied installer with only the given variables (and PATH, HOME).
# ARGS: the installer's arguments. OUT: both streams; ERR: standard error alone.
run() {
  # shellcheck disable=SC2086  # ARGS is a list of words
  OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_FAKE_OS=Darwin \
    ${DEVICES_ENV:+"$DEVICES_ENV"} "$@" bash "$WS/tools/caddy/install.sh" ${ARGS:-} 2>"$SCRATCH/stderr")"
  RC=$?
  ERR="$(cat "$SCRATCH/stderr")"
  OUT="$OUT
$ERR"
}

case_ "configured dashboard: the dashboard site"
rm -f "$CADDYFILE"
run NUCLEUS_PUBLIC_URL=https://dash.example.test
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
head -1 "$CADDYFILE" | grep -q '^# ' || fail "the Caddyfile does not start with a comment line"
grep -q '^dash.example.test {' "$CADDYFILE" || fail "no dashboard site: $(cat "$CADDYFILE")"
grep -q 'bind 100.64.0.9' "$CADDYFILE" || fail "not bound to the tailnet address"
[ -f "$WS/tools/caddy/dev.nucleus.caddy.plist" ] || fail "no plist"

case_ "node configured with extra services only: those sites, no dashboard site"
rm -f "$CADDYFILE"
run NUCLEUS_EXTRA_TAILNET_SERVICES=svc.example.test=8080
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
grep -q '^svc.example.test {' "$CADDYFILE" || fail "no extra site"
if grep -q 'reverse_proxy localhost:8092\|__NUCLEUS_HOSTNAME__' "$CADDYFILE"; then fail "a dashboard site without the URL: $(cat "$CADDYFILE")"; fi

case_ "missing site settings keep the existing Caddyfile, exit 3 (F19)"
echo "old.example.test { }" > "$CADDYFILE"
run
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
[ "$(cat "$CADDYFILE")" = "old.example.test { }" ] || fail "the old Caddyfile changed"
echo "$OUT" | grep -qF "service kept" || fail "the retained service was not explained: $OUT"

# Review round 2 N6.
case_ "--dry-run keeps the existing configuration when settings are missing"
echo "old.example.test { }" > "$CADDYFILE"
OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_FAKE_OS=Darwin bash "$WS/tools/caddy/install.sh" --dry-run 2>&1)"; RC=$?
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
[ -e "$CADDYFILE" ] || fail "the dry run deleted the Caddyfile"
[ "$(cat "$CADDYFILE")" = "old.example.test { }" ] || fail "the old Caddyfile changed"
echo "$OUT" | grep -qF "service kept" || fail "the retained service was not explained: $OUT"

case_ "--dry-run lists the writes and writes nothing"
echo "old.example.test { }" > "$CADDYFILE"
rm -f "$WS/tools/caddy/dev.nucleus.caddy.plist"
OUT="$(env -i PATH="$SCRATCH/bin:/usr/bin:/bin" HOME="$SCRATCH/home" CF_API_TOKEN=test-token NUCLEUS_FAKE_OS=Darwin "$DEVICES_ENV" NUCLEUS_PUBLIC_URL=https://dash.example.test bash "$WS/tools/caddy/install.sh" --dry-run 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(cat "$CADDYFILE")" = "old.example.test { }" ] || fail "the dry run changed the Caddyfile"
[ ! -e "$WS/tools/caddy/dev.nucleus.caddy.plist" ] || fail "the dry run wrote the plist"
echo "$OUT" | grep -qF "would replace $CADDYFILE with:" || fail "the write was not listed: $OUT"
echo "$OUT" | grep -qF "  dash.example.test {" || fail "the new content was not shown: $OUT"
echo "$OUT" | grep -qF "would write $WS/tools/caddy/dev.nucleus.caddy.plist" || fail "the plist write was not listed: $OUT"
if echo "$OUT" | grep -q "test-token"; then fail "the dry run printed the token"; fi
ls "$WS/tools/caddy/" | grep -q '\.new$' && fail "a .new file was left"

case_ "a failed run leaves the old Caddyfile"
printf 'dash.example.test {\n}\nsvc.example.test {\n}\n' > "$CADDYFILE"
run NUCLEUS_PUBLIC_URL=https://dash.example.test NUCLEUS_EXTRA_TAILNET_SERVICES=dash.example.test=8080
[ "$RC" -ne 0 ] || fail "an extra service on the dashboard host was accepted: $OUT"
grep -q '^svc.example.test {' "$CADDYFILE" || fail "the old Caddyfile lost a site: $(cat "$CADDYFILE")"
ls "$WS/tools/caddy/" | grep -q '\.new$' && fail "a .new file was left"

case_ "a URL without a host is refused, not read as no site"
echo "old.example.test { }" > "$CADDYFILE"
run NUCLEUS_PUBLIC_URL=https://
[ "$RC" -eq 2 ] || fail "exit $RC: $OUT"
[ -e "$CADDYFILE" ] || fail "the Caddyfile was deleted"

case_ "an extra service on the dashboard host is refused"
echo "old.example.test { }" > "$CADDYFILE"
run NUCLEUS_PUBLIC_URL=https://same.example.test NUCLEUS_EXTRA_TAILNET_SERVICES=same.example.test=9000
[ "$RC" -eq 2 ] || fail "exit $RC: $OUT"
[ "$(cat "$CADDYFILE")" = "old.example.test { }" ] || fail "the Caddyfile changed"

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
    FAKE_LOG="$LOGD" FAKE_SITE="$SITE" ${DEVICES_ENV:+"$DEVICES_ENV"} "$@" \
    bash "$WS/tools/caddy/install.sh" ${ARGS:-} 2>"$SCRATCH/stderr")"
  RC=$?
  ERR="$(cat "$SCRATCH/stderr")"
  OUT="$OUT
$ERR"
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

case_ "Linux missing site settings keep the existing system site, exit 3"
printf '%s\n' "$OLD" > "$SITE"
run_linux
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
[ -e "$SITE" ] || fail "the system file was deleted without root"
[ "$(cat "$SITE")" = "$OLD" ] || fail "the system site changed"
echo "$OUT" | grep -qF "service kept" || fail "the retained service was not explained: $OUT"
rm -f "$SITE"

# ── The device rule (ADR-011, amendment of 2027-01-02) ─────────────────────
EXTRAS="NUCLEUS_EXTRA_TAILNET_SERVICES=one.example.test=8081,two.example.test=8082"
LIST="NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.21, 100.64.0.9 100.64.0.64/28,100.64.0.21 100.64.0.9/32"
MATCHER=$'\t@other_device not remote_ip 100.64.0.9 100.64.0.21 100.64.0.64/28'
ANSWER=$'\trespond @other_device "Access denied: this device is not allowed here." 403'
RULE="$MATCHER
$ANSWER"

# block <file> <first line>: one top-level block, its closing brace included.
block() { awk -v first="$2" '$0 == first { on = 1 } on { print } on && $0 == "}" { exit }' "$1"; }
# The rule's lines in a text.
rule_in() { grep '@other_device' <<<"$1"; }

case_ "device rule: in the dashboard site and in each extra site on macOS, own address once"
rm -f "$CADDYFILE"
run "$DASH" "$EXTRAS" "$LIST"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
for host in dash one two; do
  [ "$(rule_in "$(block "$CADDYFILE" "$host.example.test {")")" = "$RULE" ] || fail "$host: no rule or another one: $(block "$CADDYFILE" "$host.example.test {")"
done
[ "$(grep -c '^[a-z].*{$' "$CADDYFILE")" -eq 3 ] || fail "not three sites: $(cat "$CADDYFILE")"
grep -q '^__DEVICE_RULE__' "$CADDYFILE" && fail "the placeholder was left"
mac_rule="$(rule_in "$(block "$CADDYFILE" "dash.example.test {")")"

case_ "device rule: on Linux in the snippet that the dashboard site and each extra site import"
rm -f "$SITE_OUT"
run_linux "$DASH" "$EXTRAS" "$LIST"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
linux_rule="$(rule_in "$(block "$SITE_OUT" "(nucleus_tailnet) {")")"
[ "$linux_rule" = "$RULE" ] || fail "no rule or another one: $(cat "$SITE_OUT")"
for host in dash one two; do
  block "$SITE_OUT" "$host.example.test {" | grep -q $'^\timport nucleus_tailnet$' || fail "$host does not import the snippet"
done
[ "$(grep -c '^[a-z].*{$' "$SITE_OUT")" -eq 3 ] || fail "not three sites: $(cat "$SITE_OUT")"

case_ "device rule: the same text on macOS and on Linux"
[ -n "$mac_rule" ] && [ "$mac_rule" = "$linux_rule" ] || fail "macOS: $mac_rule; Linux: $linux_rule"

case_ "device rule: an extra service without a dashboard has it too, on both systems"
rm -f "$CADDYFILE" "$SITE_OUT"
run NUCLEUS_EXTRA_TAILNET_SERVICES=one.example.test=8081 "$LIST"
[ "$RC" -eq 0 ] || fail "macOS: exit $RC: $OUT"
[ "$(rule_in "$(block "$CADDYFILE" "one.example.test {")")" = "$RULE" ] || fail "macOS: $(cat "$CADDYFILE")"
[ "$(grep '^[a-z].*{$' "$CADDYFILE")" = "one.example.test {" ] || fail "macOS: not the extra site alone: $(cat "$CADDYFILE")"
grep -q 'reverse_proxy localhost:8092' "$CADDYFILE" && fail "macOS: a dashboard site without the URL"
run_linux NUCLEUS_EXTRA_TAILNET_SERVICES=one.example.test=8081 "$LIST"
[ "$RC" -eq 0 ] || fail "Linux: exit $RC: $OUT"
[ "$(rule_in "$(block "$SITE_OUT" "(nucleus_tailnet) {")")" = "$RULE" ] || fail "Linux: $(cat "$SITE_OUT")"
block "$SITE_OUT" "one.example.test {" | grep -q $'^\timport nucleus_tailnet$' || fail "Linux: the extra site does not import the snippet"
[ "$(grep '^[a-z].*{$' "$SITE_OUT")" = "one.example.test {" ] || fail "Linux: not the extra site alone: $(cat "$SITE_OUT")"
grep -q 'reverse_proxy 127.0.0.1:8092' "$SITE_OUT" && fail "Linux: a dashboard site without the URL"

case_ "'any' alone: the sites without a device rule, as they were before it"
rm -f "$CADDYFILE" "$SITE_OUT"
run "$DASH" NUCLEUS_EXTRA_TAILNET_SERVICES=one.example.test=8081 NUCLEUS_CADDY_ALLOWED_DEVICES=any
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
cat > "$SCRATCH/want-mac" <<'EOF'
dash.example.test {
	# Listen only on the tailnet interface. The public DNS A record points
	# here (100.x), which is unroutable off-tailnet, so off-tailnet clients
	# can't even reach this socket.
	bind 100.64.0.9

	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}

	reverse_proxy localhost:8092
}

one.example.test {
	bind 100.64.0.9
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}
	reverse_proxy localhost:8081
}
EOF
[ "$(sed -n '/^dash.example.test {/,$p' "$CADDYFILE")" = "$(cat "$SCRATCH/want-mac")" ] || fail "macOS: $(cat "$CADDYFILE")"
run_linux "$DASH" NUCLEUS_EXTRA_TAILNET_SERVICES=one.example.test=8081 NUCLEUS_CADDY_ALLOWED_DEVICES=any
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
cat > "$SCRATCH/want-linux" <<'EOF'
(nucleus_tailnet) {
	bind 100.64.0.9
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1
	}
}

dash.example.test {
	import nucleus_tailnet
	reverse_proxy 127.0.0.1:8092
}

one.example.test {
	import nucleus_tailnet
	reverse_proxy 127.0.0.1:8081
}
EOF
[ "$(sed -n '/^(nucleus_tailnet) {/,$p' "$SITE_OUT")" = "$(cat "$SCRATCH/want-linux")" ] || fail "Linux: $(cat "$SITE_OUT")"

# refused <text the line must hold> [variable...]: every way to run the
# installer stops with exit 2 and one line on standard error, and writes
# nothing.
PLIST="$WS/tools/caddy/dev.nucleus.caddy.plist"
RENDER="$SCRATCH/render"
mkdir -p "$RENDER"
refused() {
  local want="$1" how f; shift
  for how in "run" "run --dry-run" "run --render-macos $RENDER" "run_linux" "run_linux --dry-run" "run_linux --apply"; do
    for f in "$CADDYFILE" "$SITE" "$SITE_OUT"; do echo "old.example.test { }" > "$f"; done
    rm -f "$PLIST"
    ARGS="${how#"${how%% *}"}"
    "${how%% *}" "$@"
    ARGS=""
    [ "$RC" -eq 2 ] || fail "$how: exit $RC: $OUT"
    [ "$(wc -l < "$SCRATCH/stderr" | tr -d ' ')" -eq 1 ] || fail "$how: not one line on standard error: $ERR"
    grep -qF -- "NUCLEUS_CADDY_ALLOWED_DEVICES" <<<"$ERR" || fail "$how: the line does not name the setting: $ERR"
    grep -qF -- "$want" <<<"$ERR" || fail "$how: the line does not hold $want: $ERR"
    for f in "$CADDYFILE" "$SITE" "$SITE_OUT"; do
      [ "$(cat "$f")" = "old.example.test { }" ] || fail "$how: $f changed"
    done
    [ ! -e "$PLIST" ] || fail "$how: a plist was written"
    [ -z "$(ls -A "$RENDER")" ] || fail "$how: the render folder is not empty"
    [ -z "$(find "$WS/tools/caddy" "$CONF_D" -name '*.new')" ] || fail "$how: a .new file was left"
    [ -z "$(logf caddy)$(logf chown)" ] || fail "$how: caddy or chown ran"
  done
  rm -f "$SITE" "${RENDER:?}"/*
}

case_ "the device setting is missing: exit 2, one line, nothing written"
DEVICES_ENV=""
refused "is not set" "$DASH"
case_ "the device setting is missing and only an extra service is configured: the same"
refused "is not set" NUCLEUS_EXTRA_TAILNET_SERVICES=one.example.test=8081
DEVICES_ENV=NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.21
case_ "the device setting is empty, or holds separators only: the same"
refused "is not set" "$DASH" NUCLEUS_CADDY_ALLOWED_DEVICES=
refused "is not set" "$DASH" "NUCLEUS_CADDY_ALLOWED_DEVICES= , "

case_ "no configured site comes before a missing or bad device setting: exit 3"
DEVICES_ENV="" run
[ "$RC" -eq 3 ] || fail "exit $RC: $OUT"
DEVICES_ENV="" run_linux
[ "$RC" -eq 3 ] || fail "linux: exit $RC: $OUT"
run NUCLEUS_CADDY_ALLOWED_DEVICES=no-address
[ "$RC" -eq 3 ] || fail "bad value: exit $RC: $OUT"

case_ "'any' together with an address is refused"
refused "'any'" "$DASH" "NUCLEUS_CADDY_ALLOWED_DEVICES=any 100.64.0.21"
refused "'any'" "$DASH" "NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.21,any"

for bad in fd7a:115c:a1e0::9 fd7a:115c:a1e0::/48 ::1; do
  case_ "an IPv6 value is refused, and the line says that the sites listen on IPv4 only: $bad"
  refused "'$bad'" "$DASH" "NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.21 $bad"
  grep -qF "the sites listen on IPv4 only" <<<"$ERR" || fail "no word on IPv4: $ERR"
done

for bad in 100.64.0.256 100.64.0.0/33 100.64.0.0/0 0.0.0.0/0 100.64.0 100.64.0.1.2 100.64.0.0/ \
  100.064.0.1 100.64.0.0/08 99999999999999999999.64.0.1 100.64.0.21:443 a-device ANY private_ranges \
  '{' '}' '{env.CF_API_TOKEN}' '100.64.0.21{' '"100.64.0.21"' '*' '#' '`' \\; do
  case_ "a bad value is refused and named: $bad"
  refused "'$bad'" "$DASH" "NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.21 $bad 100.64.0.22"
  grep -qF "IPv6" <<<"$ERR" && fail "called an IPv6 value: $ERR"
done

case_ "the largest and the smallest accepted numbers"
rm -f "$CADDYFILE"
run "$DASH" "NUCLEUS_CADDY_ALLOWED_DEVICES=100.127.255.255 100.64.0.0/10 100.64.0.24/32 0.0.0.0/1"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
grep -qF "not remote_ip 100.64.0.9 100.127.255.255 100.64.0.0/10 100.64.0.24 0.0.0.0/1" "$CADDYFILE" || fail "$(cat "$CADDYFILE")"

case_ "the device setting comes from .env too"
rm -f "$CADDYFILE"
printf 'NUCLEUS_PUBLIC_URL=https://dash.example.test\nNUCLEUS_CADDY_ALLOWED_DEVICES="100.64.0.21 100.64.0.64/28"\n' > "$WS/.env"
DEVICES_ENV="" run
rm -f "$WS/.env"
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(rule_in "$(block "$CADDYFILE" "dash.example.test {")")" = "$RULE" ] || fail "$(cat "$CADDYFILE")"

case_ "no separate Linux Caddy unit in the repository"
[ -e "$REAL_REPO/tools/caddy/caddy.service.example" ] && fail "caddy.service.example is still in the repository"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
