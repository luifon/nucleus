#!/usr/bin/env bash
# Tests for tools/sandbox/install-sandbox-settings.sh (ADR-041 layer 2).
# Every run uses a scratch folder as HOME and passes --settings, --workspace
# and --binary inside it; the real user settings are never read or written,
# and the sandbox is never turned on for a real session. The "binary" is a
# small script that stands in for `nucleus`; one case also runs the built
# nucleus binary when NUCLEUS_TEST_BIN names it.
# Usage: ./tools/tests/test-install-sandbox-settings.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
INSTALL="$REAL_REPO/tools/sandbox/install-sandbox-settings.sh"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/sandbox-install-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "$SCRATCH"' EXIT
FAILED=0
RUN=0

fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

WS="$SCRATCH/nucleus"
mkdir -p "$WS/memory"
FAKE="$SCRATCH/fake-nucleus"
# A stand-in `nucleus sandbox settings`: records its arguments and prints
# $FAKE_OUT (default: an enabled sandbox with two short lists).
cat > "$FAKE" <<EOF
#!/bin/sh
echo "\$*" > "$SCRATCH/args"
[ "\${FAKE_MODE:-}" = fail ] && exit 3
if [ -n "\${FAKE_OUT:-}" ]; then printf '%s\n' "\$FAKE_OUT"; exit 0; fi
echo '{"sandbox":{"enabled":true,"failIfUnavailable":true,"allowUnsandboxedCommands":true,"filesystem":{"allowWrite":["/v","~/.cargo"],"denyWrite":["/h/.claude/settings.json"]}}}'
EOF
chmod 755 "$FAKE"

SETTINGS="$SCRATCH/home/.claude/settings.json"

run() {
  OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --workspace "$WS" --binary "$FAKE" "$@" 2>&1)"
  RC=$?
}
run_uninstall() {
  OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --uninstall 2>&1)"
  RC=$?
}
fresh() {
  rm -rf "$SCRATCH/home"
  mkdir -p "$SCRATCH/home/.claude"
}
sum() { cksum < "$1"; }

case_ "a new settings file gets the generated sandbox object"
fresh
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -c '.sandbox' "$SETTINGS")" = '{"enabled":true,"failIfUnavailable":true,"allowUnsandboxedCommands":true,"filesystem":{"allowWrite":["/v","~/.cargo"],"denyWrite":["/h/.claude/settings.json"]}}' ] \
  || fail "sandbox object: $(jq -c '.sandbox' "$SETTINGS")"
[ "$(cat "$SCRATCH/args")" = "sandbox settings --profile interactive --workspace $WS" ] || fail "binary args: $(cat "$SCRATCH/args")"

case_ "a second run changes nothing"
before="$(sum "$SETTINGS")"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -q "already up to date" || fail "output: $OUT"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "other keys stay; hand-added list entries are replaced and reported"
fresh
cat > "$SETTINGS" <<'EOF'
{"model": "x", "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard"}]}]},
 "sandbox": {"enabled": false, "excludedCommands": ["docker *"], "network": {"allowedDomains": ["example.com"]},
             "filesystem": {"allowWrite": ["/v", "/hand/added"], "denyRead": ["~/.aws"]}}}
EOF
chmod 600 "$SETTINGS"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -r '.model' "$SETTINGS")" = x ] || fail "model changed"
[ "$(jq -r '.hooks.PreToolUse[0].hooks[0].command' "$SETTINGS")" = guard ] || fail "hooks changed"
[ "$(jq -c '.sandbox.excludedCommands' "$SETTINGS")" = '["docker *"]' ] || fail "excludedCommands changed"
[ "$(jq -c '.sandbox.network' "$SETTINGS")" = '{"allowedDomains":["example.com"]}' ] || fail "network changed"
[ "$(jq -c '.sandbox.filesystem.denyRead' "$SETTINGS")" = '["~/.aws"]' ] || fail "denyRead changed"
[ "$(jq -r '.sandbox.enabled' "$SETTINGS")" = true ] || fail "not enabled"
[ "$(jq -c '.sandbox.filesystem.allowWrite' "$SETTINGS")" = '["/v","~/.cargo"]' ] || fail "allowWrite: $(jq -c '.sandbox.filesystem.allowWrite' "$SETTINGS")"
echo "$OUT" | grep -q "replaced: allowWrite entry /hand/added" || fail "hand-added entry not reported: $OUT"
mode="$(stat -c '%a' "$SETTINGS" 2>/dev/null || stat -f '%Lp' "$SETTINGS")"
[ "$mode" = 600 ] || fail "mode $mode"

case_ "uninstall removes only the owned keys"
run_uninstall
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -c '.sandbox' "$SETTINGS")" = '{"excludedCommands":["docker *"],"network":{"allowedDomains":["example.com"]},"filesystem":{"denyRead":["~/.aws"]}}' ] \
  || fail "after uninstall: $(jq -c '.sandbox' "$SETTINGS")"
[ "$(jq -r '.model' "$SETTINGS")" = x ] || fail "model changed"

case_ "uninstall after a plain install leaves no sandbox object"
fresh
echo '{"model":"y"}' > "$SETTINGS"
run; run_uninstall
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -c . "$SETTINGS")" = '{"model":"y"}' ] || fail "left: $(jq -c . "$SETTINGS")"

case_ "a symlinked settings file: the target changes, the link stays"
fresh
mkdir -p "$SCRATCH/home/dotfiles"
echo '{}' > "$SCRATCH/home/dotfiles/settings.json"
ln -s "$SCRATCH/home/dotfiles/settings.json" "$SETTINGS"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ -L "$SETTINGS" ] || fail "the link was replaced"
[ "$(jq -r '.sandbox.enabled' "$SCRATCH/home/dotfiles/settings.json")" = true ] || fail "target not changed"

case_ "invalid JSON is not changed"
fresh
printf '{ not json' > "$SETTINGS"
before="$(sum "$SETTINGS")"
run
[ "$RC" -ne 0 ] || fail "exit 0"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "generated settings that do not turn the sandbox on are refused"
fresh
echo '{"model":"z"}' > "$SETTINGS"
before="$(sum "$SETTINGS")"
FAKE_OUT='{"sandbox":{"enabled":false}}' run
[ "$RC" -ne 0 ] || fail "exit 0"
echo "$OUT" | grep -q "do not turn the sandbox on" || fail "output: $OUT"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"
FAKE_OUT='not json' run
[ "$RC" -ne 0 ] || fail "not json: exit 0"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "a failing binary changes nothing"
FAKE_MODE=fail run
[ "$RC" -ne 0 ] || fail "exit 0"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "a missing binary changes nothing"
OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --workspace "$WS" --binary "$SCRATCH/none" 2>&1)"; RC=$?
[ "$RC" -ne 0 ] || fail "exit 0"
echo "$OUT" | grep -q "missing or not executable" || fail "output: $OUT"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "a held lock refuses"
mkdir "$SETTINGS.sandbox-settings.lock"
run
[ "$RC" -ne 0 ] || fail "exit 0"
echo "$OUT" | grep -q "another installer runs" || fail "output: $OUT"
rmdir "$SETTINGS.sandbox-settings.lock"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "a relative workspace is refused"
OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --workspace rel --binary "$FAKE" 2>&1)"; RC=$?
[ "$RC" -ne 0 ] || fail "exit 0"
echo "$OUT" | grep -q "absolute" || fail "output: $OUT"

if [ -n "${NUCLEUS_TEST_BIN:-}" ]; then
  case_ "the built nucleus binary produces settings the installer accepts"
  fresh
  cat > "$WS/nucleus.toml" <<'EOF'
[obsidian]
vault_path = "~/Vault"

[sandbox.extra_write]
interactive = ["~/extra-target"]
EOF
  OUT="$(HOME="$SCRATCH/home" NUCLEUS_TIER2_DIR="$SCRATCH/home/.claude/projects/x/memory" "$INSTALL" --settings "$SETTINGS" --workspace "$WS" --binary "$NUCLEUS_TEST_BIN" 2>&1)"; RC=$?
  [ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
  jq -e --arg v "$SCRATCH/home/Vault" --arg m "$WS/memory" '.sandbox.enabled == true
      and (.sandbox.filesystem.allowWrite | index($v)) != null
      and (.sandbox.filesystem.allowWrite | index($m)) != null
      and (.sandbox.filesystem.allowWrite | index("~/extra-target")) != null
      and (.sandbox.filesystem.denyWrite | index($m + "/approvals.db")) != null' "$SETTINGS" >/dev/null \
    || fail "settings: $(jq -c .sandbox "$SETTINGS")"
fi

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
