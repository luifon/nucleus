#!/usr/bin/env bash
# Tests for tools/hooks/install-delete-guard.sh. Every run uses a scratch
# folder under /tmp as HOME and passes --settings and --config inside it; the
# real user settings are never read or written.
# Usage: ./tools/tests/test-install-delete-guard.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
INSTALL="$REAL_REPO/tools/hooks/install-delete-guard.sh"
HOOK="$REAL_REPO/tools/hooks/delete-guard.sh"
SCRATCH="$(mktemp -d /tmp/dg-install-test.XXXXXX)"
trap 'rm -rf "$SCRATCH"' EXIT
FAILED=0
RUN=0

fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

run() {
  OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --config "$CONFIG" "$@" 2>&1)"
  RC=$?
}

fresh() {
  rm -rf "$SCRATCH/home"
  mkdir -p "$SCRATCH/home/.claude"
  SETTINGS="$SCRATCH/home/.claude/settings.json"
  CONFIG="$SCRATCH/home/.config/nucleus/delete-guard.toml"
}

entries() { jq --arg c "$HOOK" '[.hooks.PreToolUse[]?.hooks[]? | select(.command == $c)] | length' "$SETTINGS"; }

case_ "no settings file: creates it with one Bash entry, and the config"
fresh
run --protect /tmp/vault-root --protect /tmp/dev-root
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(entries)" = 1 ] || fail "entries: $(entries)"
[ "$(jq -r '.hooks.PreToolUse[0].matcher' "$SETTINGS")" = Bash ] || fail "matcher"
grep -q '^protected = \["/tmp/vault-root", "/tmp/dev-root"\]$' "$CONFIG" || fail "protected line: $(cat "$CONFIG")"
grep -q "^allowed = \[\"$REAL_REPO/memory\"\]$" "$CONFIG" || fail "allowed line: $(cat "$CONFIG")"
[ "$(stat -f '%Lp' "$CONFIG" 2>/dev/null || stat -c '%a' "$CONFIG")" = 600 ] || fail "config mode"

case_ "second run: still one entry, nothing written"
before="$(shasum "$SETTINGS")"
run
[ "$RC" -eq 0 ] || fail "exit $RC"
[ "$(entries)" = 1 ] || fail "entries: $(entries)"
[ "$(shasum "$SETTINGS")" = "$before" ] || fail "settings changed"
case "$OUT" in *"already up to date"*"not changed"*) ;; *) fail "output: $OUT" ;; esac

case_ "existing settings with other hooks and keys: kept, entry added"
fresh
cat > "$SETTINGS" <<'EOF'
{"model": "x", "permissions": {"allow": ["Bash(ls:*)"]},
 "hooks": {"PreToolUse": [{"matcher": "Write|Edit", "hooks": [{"type": "command", "command": "/x/write-guard.sh"}]}],
           "PostToolUse": [{"matcher": "Skill", "hooks": [{"type": "command", "command": "/x/stamp"}]}]}}
EOF
chmod 640 "$SETTINGS"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(entries)" = 1 ] || fail "entries"
[ "$(jq -r .model "$SETTINGS")" = x ] || fail "model lost"
[ "$(jq -r '.permissions.allow[0]' "$SETTINGS")" = 'Bash(ls:*)' ] || fail "permissions lost"
[ "$(jq '.hooks.PreToolUse | length' "$SETTINGS")" = 2 ] || fail "PreToolUse length"
[ "$(jq -r '.hooks.PostToolUse[0].hooks[0].command' "$SETTINGS")" = /x/stamp ] || fail "PostToolUse lost"
[ "$(stat -f '%Lp' "$SETTINGS" 2>/dev/null || stat -c '%a' "$SETTINGS")" = 640 ] || fail "mode not kept"
run
[ "$(entries)" = 1 ] || fail "second run added an entry"

case_ "invalid JSON: not changed, exit 1"
fresh
printf '{"broken": ' > "$SETTINGS"
before="$(shasum "$SETTINGS")"
run
[ "$RC" -eq 1 ] || fail "exit $RC"
[ "$(shasum "$SETTINGS")" = "$before" ] || fail "file changed"
[ ! -e "$CONFIG" ] || fail "config written although settings failed"

case_ "existing config: not changed"
fresh
mkdir -p "$(dirname "$CONFIG")"
echo 'protected = ["/keep"]' > "$CONFIG"
run --protect /other
[ "$(cat "$CONFIG")" = 'protected = ["/keep"]' ] || fail "config changed"

case_ "--uninstall: removes only the guard entry"
fresh
cat > "$SETTINGS" <<'EOF'
{"hooks": {"PreToolUse": [{"matcher": "Write|Edit", "hooks": [{"type": "command", "command": "/x/write-guard.sh"}]}]}}
EOF
run
run --uninstall
[ "$RC" -eq 0 ] || fail "exit $RC"
[ "$(entries)" = 0 ] || fail "entry still present"
[ "$(jq -r '.hooks.PreToolUse[0].hooks[0].command' "$SETTINGS")" = /x/write-guard.sh ] || fail "other hook lost"
[ "$(jq '.hooks.PreToolUse | length' "$SETTINGS")" = 1 ] || fail "empty matcher group left behind"

case_ "relative folder: refused"
fresh
run --protect relative/dir
[ "$RC" -eq 1 ] || fail "exit $RC"
[ ! -e "$SETTINGS" ] || fail "settings written"

echo "install tests: $((RUN - 0)) cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
