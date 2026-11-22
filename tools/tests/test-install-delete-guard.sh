#!/usr/bin/env bash
# Tests for tools/hooks/install-delete-guard.sh and tools/hooks/delete-guard.sh.
# Every run uses a scratch folder as HOME and passes --settings,
# --config, --dest and --binary inside it; the real user settings are never
# read or written, and nothing is installed. The "binary" is a small script
# that stands in for the guard.
# Usage: ./tools/tests/test-install-delete-guard.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
INSTALL="$REAL_REPO/tools/hooks/install-delete-guard.sh"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/dg-install-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "$SCRATCH"' EXIT
FAILED=0
RUN=0

fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

# A stand-in guard binary: copies its input to $SCRATCH/seen and prints a
# fixed answer; `sleep` mode never answers.
FAKE="$SCRATCH/fake-guard"
cat > "$FAKE" <<EOS
#!/bin/sh
[ "\${FAKE_MODE:-}" = sleep ] && exec sleep 100
cat > "$SCRATCH/seen"
echo '{"answer":1}'
EOS
chmod 755 "$FAKE"

run() {
  OUT="$(HOME="$SCRATCH/home" NUCLEUS_WORKSPACE_ROOT="$SCRATCH/nucleus" "$INSTALL" --settings "$SETTINGS" --config "$CONFIG" --dest "$DEST" --binary "$FAKE" "$@" 2>&1)"
  RC=$?
}

fresh() {
  rm -rf "$SCRATCH/home"
  mkdir -p "$SCRATCH/home/.claude"
  SETTINGS="$SCRATCH/home/.claude/settings.json"
  CONFIG="$SCRATCH/home/.config/nucleus/delete-guard.toml"
  DEST="$SCRATCH/home/.local/share/nucleus/hooks"
}

entries() { jq '[.hooks.PreToolUse[]?.hooks[]? | select(.command | contains("delete-guard.sh"))] | length' "$SETTINGS"; }
hook_cmd() { jq -r '[.hooks.PreToolUse[]?.hooks[]? | select(.command | contains("delete-guard.sh"))][0].command' "$SETTINGS"; }
# GNU stat first (on Linux `stat -f` is file-system status and succeeds).
mode() { stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"; }

case_ "no settings file: creates it with one Bash entry, copies the files, writes the config"
fresh
run --protect /tmp/vault-root --protect /tmp/dev-root
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(entries)" = 1 ] || fail "entries: $(entries)"
[ "$(jq -r '.hooks.PreToolUse[0].matcher' "$SETTINGS")" = Bash ] || fail "matcher"
[ "$(jq -r '.hooks.PreToolUse[0].hooks[0].onFailure' "$SETTINGS")" = block ] || fail "onFailure"
[ "$(jq -r '.hooks.PreToolUse[0].hooks[0].timeout' "$SETTINGS")" = 60 ] || fail "timeout"
[ -x "$DEST/delete-guard" ] && [ -x "$DEST/delete-guard.sh" ] || fail "files not copied"
case "$(hook_cmd)" in *"$DEST/delete-guard.sh"*) ;; *) fail "command: $(hook_cmd)" ;; esac
case "$(hook_cmd)" in *"$REAL_REPO"*) fail "command names the checkout" ;; esac
grep -q '^protected = \["/tmp/vault-root", "/tmp/dev-root"\]$' "$CONFIG" || fail "protected line: $(cat "$CONFIG")"
grep -q "^allowed = \[\"$SCRATCH/nucleus/memory\"\]$" "$CONFIG" || fail "allowed line: $(cat "$CONFIG")"
[ "$(mode "$CONFIG")" = 600 ] || fail "config mode"
grep -q '^\[approvals\]$' "$CONFIG" || fail "no [approvals] table: $(cat "$CONFIG")"
grep -q "^program = \"$DEST/nucleus-approvals\"$" "$CONFIG" || fail "approvals program: $(cat "$CONFIG")"
grep -q "^workspace = \"$SCRATCH/nucleus\"$" "$CONFIG" || fail "approvals workspace: $(cat "$CONFIG")"

case_ "second run: still one entry, settings not written"
before="$(cksum < "$SETTINGS")"
run
[ "$RC" -eq 0 ] || fail "exit $RC"
[ "$(entries)" = 1 ] || fail "entries: $(entries)"
[ "$(cksum < "$SETTINGS")" = "$before" ] || fail "settings changed"
case "$OUT" in *"already up to date"*"not changed"*) ;; *) fail "output: $OUT" ;; esac

case_ "the hook command runs the wrapper, which passes the input and the answer"
printf '{"probe":2}' | sh -c "$(hook_cmd)" > "$SCRATCH/answer"; rc=$?
[ "$rc" -eq 0 ] || fail "exit $rc"
[ "$(cat "$SCRATCH/answer")" = '{"answer":1}' ] || fail "answer: $(cat "$SCRATCH/answer")"
[ "$(cat "$SCRATCH/seen")" = '{"probe":2}' ] || fail "input: $(cat "$SCRATCH/seen")"

case_ "the wrapper refuses when the binary does not answer in time"
start=$(date +%s)
printf '{}' | FAKE_MODE=sleep NUCLEUS_DELETE_GUARD_WRAPPER_LIMIT=1 sh -c "$(hook_cmd)" 2>/dev/null; rc=$?
[ "$rc" -eq 2 ] || fail "exit $rc"
[ $(( $(date +%s) - start )) -lt 10 ] || fail "took too long"

case_ "a missing binary: the wrapper refuses"
mv "$DEST/delete-guard" "$DEST/delete-guard.away"
printf '{}' | sh -c "$(hook_cmd)" 2>"$SCRATCH/err"; rc=$?
[ "$rc" -eq 2 ] || fail "exit $rc"
grep -q "binary is missing" "$SCRATCH/err" || fail "message: $(cat "$SCRATCH/err")"
mv "$DEST/delete-guard.away" "$DEST/delete-guard"

case_ "a missing wrapper: the settings command refuses"
mv "$DEST/delete-guard.sh" "$DEST/delete-guard.sh.away"
printf '{}' | sh -c "$(hook_cmd)" 2>"$SCRATCH/err"; rc=$?
[ "$rc" -eq 2 ] || fail "exit $rc"
grep -q "is missing" "$SCRATCH/err" || fail "message: $(cat "$SCRATCH/err")"
mv "$DEST/delete-guard.sh.away" "$DEST/delete-guard.sh"

case_ "existing settings with other hooks and keys: kept; an old checkout entry is replaced"
fresh
cat > "$SETTINGS" <<'JSON'
{"model": "x", "permissions": {"allow": ["Bash(ls:*)"]},
 "hooks": {"PreToolUse": [{"matcher": "Write|Edit", "hooks": [{"type": "command", "command": "/x/write-guard.sh"}]},
                          {"matcher": "Bash", "hooks": [{"type": "command", "command": "/old/checkout/tools/hooks/delete-guard.sh", "timeout": 60}]}],
           "PostToolUse": [{"matcher": "Skill", "hooks": [{"type": "command", "command": "/x/stamp"}]}]}}
JSON
chmod 640 "$SETTINGS"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(entries)" = 1 ] || fail "entries: $(entries)"
case "$(hook_cmd)" in *"/old/checkout"*) fail "old entry kept" ;; esac
[ "$(jq -r .model "$SETTINGS")" = x ] || fail "model lost"
[ "$(jq -r '.permissions.allow[0]' "$SETTINGS")" = 'Bash(ls:*)' ] || fail "permissions lost"
[ "$(jq '.hooks.PreToolUse | length' "$SETTINGS")" = 2 ] || fail "PreToolUse length"
[ "$(jq -r '.hooks.PostToolUse[0].hooks[0].command' "$SETTINGS")" = /x/stamp ] || fail "PostToolUse lost"
[ "$(mode "$SETTINGS")" = 640 ] || fail "mode not kept"

case_ "a symlinked settings file: the link stays, its target is changed"
fresh
mkdir -p "$SCRATCH/dotfiles"
echo '{"model": "y"}' > "$SCRATCH/dotfiles/settings.json"
ln -s "$SCRATCH/dotfiles/settings.json" "$SETTINGS"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ -L "$SETTINGS" ] || fail "the link was replaced"
[ "$(jq '[.hooks.PreToolUse[]?.hooks[]?] | length' "$SCRATCH/dotfiles/settings.json")" = 1 ] || fail "target not changed"

case_ "invalid JSON: not changed, exit 1"
fresh
printf '{"broken": ' > "$SETTINGS"
before="$(cksum < "$SETTINGS")"
run
[ "$RC" -eq 1 ] || fail "exit $RC"
[ "$(cksum < "$SETTINGS")" = "$before" ] || fail "file changed"
[ ! -e "$CONFIG" ] || fail "config written although settings failed"

case_ "existing config: not changed, exit 0"
fresh
mkdir -p "$(dirname "$CONFIG")"
echo 'protected = ["/keep"]' > "$CONFIG"
run --protect /other
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(cat "$CONFIG")" = 'protected = ["/keep"]' ] || fail "config changed"
case "$OUT" in *"has no [approvals] table"*) ;; *) fail "no hint about [approvals]: $OUT" ;; esac

case_ "a held lock: not changed, exit 1"
fresh
echo '{}' > "$SETTINGS"
mkdir "$SETTINGS.nucleus-settings.lock"
before="$(cksum < "$SETTINGS")"
run
[ "$RC" -eq 1 ] || fail "exit $RC"
[ "$(cksum < "$SETTINGS")" = "$before" ] || fail "file changed"
rmdir "$SETTINGS.nucleus-settings.lock"

case_ "--uninstall: removes only the guard entry"
fresh
cat > "$SETTINGS" <<'JSON'
{"hooks": {"PreToolUse": [{"matcher": "Write|Edit", "hooks": [{"type": "command", "command": "/x/write-guard.sh"}]}]}}
JSON
run
run --uninstall
[ "$RC" -eq 0 ] || fail "exit $RC"
[ "$(entries)" = 0 ] || fail "entry still present"
[ "$(jq -r '.hooks.PreToolUse[0].hooks[0].command' "$SETTINGS")" = /x/write-guard.sh ] || fail "other hook lost"
[ "$(jq '.hooks.PreToolUse | length' "$SETTINGS")" = 1 ] || fail "empty matcher group left behind"

case_ "relative folder or missing binary: refused before any change"
fresh
run --protect relative/dir
[ "$RC" -eq 1 ] || fail "exit $RC"
[ ! -e "$SETTINGS" ] || fail "settings written"
OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --config "$CONFIG" --dest "$DEST" --binary "$SCRATCH/none" 2>&1)"; RC=$?
[ "$RC" -eq 1 ] || fail "exit $RC"
[ ! -e "$SETTINGS" ] || fail "settings written without a binary"

echo "install tests: $RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
