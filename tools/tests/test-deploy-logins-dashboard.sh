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
for want in "would run: install -d -o root" "would run: sudo -u $NEWUSER mkdir -m 0700 $SCRATCH/var/logins/run" \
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
            "--binary /x;rm" "--prefix bad_prefix!" "nosuchstep" "--platform windows" "--manifest rel"; do
  # shellcheck disable=SC2086
  OUT="$("$DEPLOY" "${paths[@]}" $args 2>&1)"; RC=$?
  [ "$RC" -eq 2 ] || fail "accepted ($RC): $args"
done
# A space in a path, passed as one argument (review: the word-split case
# above tested an unknown step, not the path check).
OUT="$("$DEPLOY" "${paths[@]}" --web-dist "/a b" 2>&1)"; RC=$?
[ "$RC" -eq 2 ] || fail "a path with a space was accepted ($RC)"
echo "$OUT" | grep -q "web-dist: /a b must be an absolute path" || fail "not refused by the path check: $OUT"
OUT="$("$DEPLOY" "${paths[@]}" --web-dist "$SCRATCH/web-src/copy" 2>&1)"; RC=$?
[ "$RC" -eq 2 ] || fail "a copy inside the source was accepted"

# Review M6: folders the script did not create are never deleted, replaced
# or re-owned; every delete is listed with its entries first.
MARK=".deployed-by-nucleus-logins-dashboard"
case_ "existing folders without the marker are refused"
mkdir -p "$SCRATCH/etc/logins" "$SCRATCH/opt/web"
echo keep > "$SCRATCH/etc/logins/allowlist.toml"
echo keep > "$SCRATCH/opt/web/index.html"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --manifest "$SCRATCH/manifest" dirs web config 2>&1)"; RC=$?
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -qF "problem: $SCRATCH/etc/logins exists and was not created by this script" || fail "config dir not refused: $OUT"
echo "$OUT" | grep -qF "problem: $SCRATCH/opt/web exists and was not created by this script" || fail "page copy not refused: $OUT"
if echo "$OUT" | grep -qE "would run: (rm -rf|mv) $SCRATCH/opt/web( |$)"; then fail "a removal of the unmarked page copy was planned: $OUT"; fi
if echo "$OUT" | grep -F "would run: install -d" | grep -qF "$SCRATCH/etc/logins"; then fail "the unmarked config folder would be re-owned: $OUT"; fi
[ -f "$SCRATCH/etc/logins/allowlist.toml" ] && [ -f "$SCRATCH/opt/web/index.html" ] || fail "a file was removed"

case_ "a marked page copy is replaced, and the dry run lists what it removes"
rm -rf "$SCRATCH/etc" "$SCRATCH/opt"
mkdir -p "$SCRATCH/opt/web/assets"
touch "$SCRATCH/opt/web/$MARK" "$SCRATCH/opt/web/index.html" "$SCRATCH/opt/web/assets/a.js"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --manifest "$SCRATCH/manifest" web 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -qF "removes: $SCRATCH/opt/web (4 entries)" || fail "no listing with the count: $OUT"
echo "$OUT" | grep -qF "    $SCRATCH/opt/web/assets/a.js" || fail "entries not listed: $OUT"
echo "$OUT" | grep -qF "would record in $SCRATCH/manifest: $SCRATCH/opt/web" || fail "not recorded: $OUT"
[ -f "$SCRATCH/opt/web/assets/a.js" ] || fail "the dry run removed a file"

case_ "uninstall removes only what the manifest names, each with its marker"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --manifest "$SCRATCH/no-manifest" uninstall 2>&1)"; RC=$?
[ "$RC" -eq 1 ] || fail "exit $RC without a manifest: $OUT"
echo "$OUT" | grep -qF "no manifest at $SCRATCH/no-manifest" || fail "output: $OUT"
if echo "$OUT" | grep -q "would run: rm"; then fail "a removal without a manifest: $OUT"; fi
mkdir -p "$SCRATCH/etc/nucleus-broker"
echo keep > "$SCRATCH/etc/nucleus-broker/allowlist.toml"
printf '%s\n' "$SCRATCH/opt/web" "$SCRATCH/etc/nucleus-broker" > "$SCRATCH/manifest"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --config-dir "$SCRATCH/etc/nucleus-broker" --manifest "$SCRATCH/manifest" uninstall 2>&1)"; RC=$?
[ "$RC" -eq 1 ] || fail "exit $RC with an unmarked path in the manifest: $OUT"
echo "$OUT" | grep -qF "problem: $SCRATCH/etc/nucleus-broker is in the manifest but has no $MARK" || fail "output: $OUT"
if echo "$OUT" | grep -q "would run: rm"; then fail "a removal was planned despite the problem: $OUT"; fi
printf '%s\n' "$SCRATCH/opt/web" > "$SCRATCH/manifest"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --config-dir "$SCRATCH/etc/nucleus-broker" --manifest "$SCRATCH/manifest" uninstall 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -qF "removes: $SCRATCH/opt/web (4 entries)" || fail "no listing: $OUT"
echo "$OUT" | grep -qF "would run: rm -rf $SCRATCH/opt/web" || fail "no removal of the marked copy: $OUT"
if echo "$OUT" | grep -qF "rm -rf $SCRATCH/etc/nucleus-broker"; then fail "the --config-dir option decided a removal: $OUT"; fi
[ -f "$SCRATCH/etc/nucleus-broker/allowlist.toml" ] && [ -f "$SCRATCH/opt/web/index.html" ] || fail "the dry run removed a file"

# Review round 2 N2: a folder in the state folder (which the dashboard user
# owns) that is a symbolic link, not a folder, or has another mode is never
# followed or re-owned; a missing one is created by the user itself.
case_ "a symbolic link in the state folder is refused, not followed"
rm -rf "$SCRATCH/var" "$SCRATCH/target"
mkdir -p "$SCRATCH/var/logins" "$SCRATCH/target"
chmod 0700 "$SCRATCH/var/logins"
touch "$SCRATCH/var/logins/$MARK"
chmod 0755 "$SCRATCH/target"
ln -s "$SCRATCH/target" "$SCRATCH/var/logins/run"
mkdir -m 0755 "$SCRATCH/var/logins/totp"
printf x > "$SCRATCH/var/logins/tier2"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --manifest "$SCRATCH/manifest" --log-dir "$SCRATCH/log" dirs 2>&1)"; RC=$?
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -qF "problem: $SCRATCH/var/logins/run is a symbolic link; not followed" || fail "link not refused: $OUT"
echo "$OUT" | grep -qF "problem: $SCRATCH/var/logins/totp does not have mode 0700; not changed" || fail "mode not refused: $OUT"
echo "$OUT" | grep -qF "problem: $SCRATCH/var/logins/tier2 exists and is not a folder" || fail "file not refused: $OUT"
if echo "$OUT" | grep -E "would run: (install|chown|chmod|mkdir|sudo)" | grep -qF "$SCRATCH/var/logins"; then fail "a change in the state folder was planned: $OUT"; fi
target_mode="$(stat -c '%a' "$SCRATCH/target" 2>/dev/null)" || target_mode="$(stat -f '%Lp' "$SCRATCH/target")"
[ "$target_mode" = 755 ] || fail "the link target changed"

case_ "existing user folders are kept; missing ones are made by the user"
rm -f "$SCRATCH/var/logins/run" "$SCRATCH/var/logins/tier2"
chmod 0700 "$SCRATCH/var/logins/totp"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --manifest "$SCRATCH/manifest" --log-dir "$SCRATCH/log" dirs 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -qF "ok: $SCRATCH/var/logins/totp (the user's, 0700); not changed" || fail "existing folder not kept: $OUT"
for d in run tier2; do
  echo "$OUT" | grep -qF "would run: sudo -u $NEWUSER mkdir -m 0700 $SCRATCH/var/logins/$d" || fail "$d not made by the user: $OUT"
done
if echo "$OUT" | grep -qE "would run: install -d .*$SCRATCH/var/logins/"; then fail "a folder in the state folder is made as root: $OUT"; fi
if [ "$native" = macos ]; then
  echo "$OUT" | grep -qF "would run: install -o $NEWUSER -g $NEWUSER -m 0600 /dev/null $SCRATCH/log/dashboard.log" || fail "log file not planned: $OUT"
fi

case_ "a new state folder is root's until its marker is written"
rm -rf "$SCRATCH/var"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --manifest "$SCRATCH/manifest" --log-dir "$SCRATCH/log" dirs 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
first="$(echo "$OUT" | grep -n "install -d -o root .* -m 0700 $SCRATCH/var/logins\$" | cut -d: -f1)"
mark="$(echo "$OUT" | grep -n "$SCRATCH/var/logins/$MARK" | head -1 | cut -d: -f1)"
own="$(echo "$OUT" | grep -n "would run: chown -h $NEWUSER:$NEWUSER $SCRATCH/var/logins\$" | cut -d: -f1)"
[ -n "$first" ] && [ -n "$mark" ] && [ -n "$own" ] && [ "$first" -lt "$mark" ] && [ "$mark" -lt "$own" ] || fail "order root folder, marker, chown not kept: $OUT"

case_ "check: the folders above the state and log folders must be root's"
OUT="$("$DEPLOY" --user "$NEWUSER" "${paths[@]}" --manifest "$SCRATCH/manifest" --log-dir "$SCRATCH/log" check 2>&1)"; RC=$?
if [ "$(id -u)" -ne 0 ]; then
  echo "$OUT" | grep -qF "problem: $SCRATCH is not owned by root" || fail "a user-owned parent was accepted: $OUT"
fi

# Review L1: an existing user that this script did not create is refused.
case_ "an existing shared user is refused"
OUT="$("$DEPLOY" --user nobody "${paths[@]}" --manifest "$SCRATCH/manifest" check user 2>&1)"; RC=$?
[ "$RC" -eq 1 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -qF "nobody exists but was not created by this script" || fail "output: $OUT"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
