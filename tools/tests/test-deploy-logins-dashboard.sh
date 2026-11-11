#!/usr/bin/env bash
# Tests for tools/broker/deploy-logins-dashboard.sh (ADR-045 logins
# dashboard). Only the dry run and --render are exercised: no user is
# created, nothing is installed, no service is loaded. Every path given to
# the script is inside a scratch folder, and the test checks that the dry run
# created none of them.
# Usage: ./tools/tests/test-deploy-logins-dashboard.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
DEPLOY="$REAL_REPO/tools/broker/deploy-logins-dashboard.sh"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/logins-deploy-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "${SCRATCH:?}"' EXIT
FAILED=0
RUN=0

fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

mkdir -p "$SCRATCH/web-src"
echo '<!doctype html>' > "$SCRATCH/web-src/index.html"
# A user name that does not exist on any machine.
NEWUSER="_nlt-$$"
paths=(--web-src "$SCRATCH/web-src" --web-dist "$SCRATCH/opt/web" --config-dir "$SCRATCH/etc/logins"
       --state-dir "$SCRATCH/var/logins" --broker-socket "$SCRATCH/run/broker.sock" --binary "$SCRATCH/bin/nucleus")

for platform in macos linux; do
  case_ "render ($platform): every placeholder is replaced"
  out="$SCRATCH/render-$platform"
  OUT="$("$DEPLOY" --render "$out" --platform "$platform" --user "$NEWUSER" --prefix test.prefix --proxy-uids 0,77 "${paths[@]}" 2>&1)"; RC=$?
  [ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
  if grep -rl '__[A-Z_]*__' "$out" >/dev/null 2>&1; then fail "placeholder left: $(grep -rho '__[A-Z_]*__' "$out" | sort -u | tr '\n' ' ')"; fi
  grep -q "totp_secret_file = \"$SCRATCH/var/logins/totp/operator-totp\"" "$out/nucleus.toml" || fail "toml: $(cat "$out/nucleus.toml")"
  grep -q "reverse_proxy unix/$SCRATCH/var/logins/run/proxy.sock" "$out/caddy-site.txt" || fail "caddy site"
  if [ "$platform" = macos ]; then
    f="$out/test.prefix.nucleus-logins-dashboard.plist"
    [ -f "$f" ] || fail "no plist"
    if command -v plutil >/dev/null 2>&1; then plutil -lint "$f" >/dev/null || fail "plist does not lint"; fi
    for want in "<string>$NEWUSER</string>" "<string>$SCRATCH/var/logins/run/proxy.sock</string>" "<string>0,77</string>" \
                "<string>$SCRATCH/bin/nucleus</string>" "<string>$SCRATCH/opt/web</string>" "<string>$SCRATCH/etc/logins</string>"; do
      grep -qF "$want" "$f" || fail "plist lacks $want"
    done
  else
    f="$out/nucleus-logins-dashboard.service"
    [ -f "$f" ] || fail "no unit"
    for want in "User=$NEWUSER" "ExecStart=$SCRATCH/bin/nucleus dashboard" "Environment=NUCLEUS_DASHBOARD_PROXY_SOCKET=$SCRATCH/var/logins/run/proxy.sock" \
                "Environment=NUCLEUS_DASHBOARD_PROXY_UIDS=0,77" "SupplementaryGroups=nucleus-broker-clients" "LimitCORE=0"; do
      grep -qxF "$want" "$f" || fail "unit lacks $want"
    done
  fi
done

case_ "the dry run prints the plan and changes nothing"
if [ "$(uname -s)" = Darwin ]; then native=macos; else native=linux; fi
OUT="$("$DEPLOY" --user "$NEWUSER" --uid 4242 --gid 4242 --prefix test.prefix "${paths[@]}" 2>&1)"; RC=$?
echo "$OUT" | grep -q '^DRY RUN' || fail "no dry-run banner: $OUT"
[ "$RC" -eq 1 ] || fail "exit $RC (the missing binary is a problem): $OUT"
echo "$OUT" | grep -q "problem: $SCRATCH/bin/nucleus is missing" || fail "missing binary not reported"
for want in "would run: install -d -o root" "would run: install -d -o $NEWUSER -g $NEWUSER -m 0700 $SCRATCH/var/logins/run" \
            "would run: cp -R $SCRATCH/web-src $SCRATCH/opt/web.new" "totp-setup" "uid = " "executable = \"$SCRATCH/bin/nucleus\""; do
  echo "$OUT" | grep -qF -- "$want" || fail "plan lacks: $want"
done
if [ "$native" = macos ]; then
  echo "$OUT" | grep -qF "would run: launchctl bootstrap system /Library/LaunchDaemons/test.prefix.nucleus-logins-dashboard.plist" || fail "no bootstrap line"
  echo "$OUT" | grep -qF "would run: dscl . -create /Users/$NEWUSER UniqueID 4242" || echo "  (uid 4242 is taken on this machine; the user lines are not checked)"
else
  echo "$OUT" | grep -qF "would run: systemctl enable --now nucleus-logins-dashboard.service" || fail "no systemctl line"
fi
for p in "$SCRATCH/opt" "$SCRATCH/etc" "$SCRATCH/var" "$SCRATCH/run"; do
  [ ! -e "$p" ] || fail "the dry run created $p"
done

case_ "one step only"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" config 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -q "^config" || fail "output: $OUT"
if echo "$OUT" | grep -q "^daemon"; then fail "ran another step"; fi

case_ "--apply needs root"
if [ "$(id -u)" -ne 0 ]; then
  OUT="$("$DEPLOY" --apply --user "$NEWUSER" "${paths[@]}" 2>&1)"; RC=$?
  [ "$RC" -ne 0 ] || fail "exit 0"
  echo "$OUT" | grep -q "needs root" || fail "output: $OUT"
  [ ! -e "$SCRATCH/etc" ] || fail "something was created"
else
  echo "  (running as root: not checked)"
fi

case_ "unsafe values are refused"
for args in "--user bad/name" "--uid 12x" "--proxy-uids 0;1" "--config-dir relative" "--state-dir /a/../b" \
            "--web-dist /a b" "--binary /x;rm" "--prefix bad_prefix!" "nosuchstep" "--platform windows"; do
  # shellcheck disable=SC2086
  OUT="$("$DEPLOY" "${paths[@]}" $args 2>&1)"; RC=$?
  [ "$RC" -eq 2 ] || fail "accepted ($RC): $args"
done
OUT="$("$DEPLOY" "${paths[@]}" --web-dist "$SCRATCH/web-src/copy" 2>&1)"; RC=$?
[ "$RC" -eq 2 ] || fail "a copy inside the source was accepted"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
