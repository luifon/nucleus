#!/usr/bin/env bash
# Tests for tools/claude-wrapper.zsh (ADR-041 layer 2, ADR-032). Every run
# uses a scratch HOME, a fake `claude` on PATH that prints its arguments, and
# synthetic git repositories; the real settings, the real `claude` and the
# operator's shell are never used.
# Usage: ./tools/tests/test-claude-wrapper.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
WRAPPER="$REAL_REPO/tools/claude-wrapper.zsh"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/claude-wrapper-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "$SCRATCH"' EXIT
FAILED=0
RUN=0
fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

command -v zsh >/dev/null || { echo "SKIP: the Claude wrapper tests require zsh"; exit 0; }
command -v jq >/dev/null || { echo "jq is required"; exit 1; }

FAKE_HOME="$SCRATCH/home"
BIN="$SCRATCH/bin"
mkdir -p "$BIN" "$FAKE_HOME"
# The fake claude prints one argument per line.
cat > "$BIN/claude" <<'EOF'
#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done
EOF
chmod 755 "$BIN/claude"

FILE="$FAKE_HOME/.config/nucleus/sandbox/interactive.json"
SB='{"sandbox":{"enabled":true,"failIfUnavailable":true,"allowUnsandboxedCommands":true,"filesystem":{"allowWrite":["/v"],"denyWrite":["/h/.claude/settings.json"]}}}'
install_file() { mkdir -p "$(dirname "$FILE")"; printf '%s\n' "$1" > "$FILE"; }
uninstall_file() { rm -f "$FILE"; }

# A synthetic Nucleus main checkout with a private skill tree, and a linked
# worktree of it.
MAIN="$SCRATCH/nucleus"
mkdir -p "$MAIN/core/src" "$MAIN/.nucleus/.claude/skills"
touch "$MAIN/core/src/claude_session.rs"
git -C "$MAIN" init -q
git -C "$MAIN" -c user.email=t@example.com -c user.name=t add core
git -C "$MAIN" -c user.email=t@example.com -c user.name=t commit -qm init
git -C "$MAIN" worktree add -q "$SCRATCH/linked" -b linked
OTHER="$SCRATCH/other"
mkdir -p "$OTHER"

# run DIR ARGS… : the function's arguments to claude, one per line.
run() {
  local dir="$1"; shift
  OUT="$(cd "$dir" && env -i HOME="$FAKE_HOME" PATH="$BIN:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin" \
    CLAUDE_CONFIG_DIR="${CLAUDE_CONFIG_DIR:-}" \
    zsh -f -c 'source "$1"; shift; claude "$@"' zsh "$WRAPPER" "$@" 2>&1)"
  RC=$?
}
count_settings() { printf '%s\n' "$OUT" | grep -c -- '^--settings' || true; }
settings_value() { printf '%s\n' "$OUT" | sed -n 's/^--settings=//p'; }

case_ "not installed, outside a checkout: arguments unchanged"
uninstall_file
run "$OTHER" --resume abc
[ "$RC" -eq 0 ] && [ "$OUT" = $'--resume\nabc' ] || fail "$RC: $OUT"

case_ "installed: every start gets the interactive object, in any folder"
install_file "$SB"
run "$OTHER" -p-free-arg
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(settings_value | jq -c .)" = "$(printf '%s' "$SB" | jq -c .)" ] || fail "settings: $OUT"
[ "$(printf '%s\n' "$OUT" | tail -1)" = "-p-free-arg" ] || fail "caller arguments lost: $OUT"

case_ "an instance's Claude configuration does not fall back to the user sandbox"
instance_config="$SCRATCH/claude-config"
mkdir "$instance_config"
CLAUDE_CONFIG_DIR="$instance_config" run "$OTHER" --resume fixture
[ "$RC" -eq 0 ] && [ "$OUT" = $'--resume\nfixture' ] || fail "$RC: $OUT"
printf '%s\n' "$SB" | jq '.sandbox.filesystem.allowWrite = ["/instance"]' > "$instance_config/sandbox-interactive.json"
CLAUDE_CONFIG_DIR="$instance_config" run "$OTHER"
[ "$(settings_value | jq -r '.sandbox.filesystem.allowWrite[0]')" = /instance ] || fail "$OUT"

case_ "installed, inside a checkout: settings and the private skill folder"
run "$MAIN"
[ "$(count_settings)" = 1 ] || fail "$OUT"
printf '%s\n' "$OUT" | grep -qx -- "--add-dir=$MAIN/.nucleus" || fail "no --add-dir: $OUT"

case_ "an --add-dir that already names .nucleus does not skip the settings"
run "$MAIN" --add-dir "$MAIN/.nucleus"
[ "$(count_settings)" = 1 ] || fail "settings skipped: $OUT"
[ "$(printf '%s\n' "$OUT" | grep -c -- '--add-dir')" = 1 ] || fail "duplicate --add-dir: $OUT"

case_ "a caller's own sandbox (a Nucleus profile) passes unchanged, without --add-dir, from a linked worktree"
for form in sep eq; do
  narrow='{"sandbox":{"enabled":true,"failIfUnavailable":true,"allowUnsandboxedCommands":false,"filesystem":{"allowWrite":[],"denyWrite":["/x"]}}}'
  if [ "$form" = sep ]; then run "$SCRATCH/linked" --settings "$narrow" --session-id s; want="--settings"$'\n'"$narrow"$'\n--session-id\ns'
  else run "$SCRATCH/linked" "--settings=$narrow" --session-id s; want="--settings=$narrow"$'\n--session-id\ns'; fi
  [ "$RC" -eq 0 ] && [ "$OUT" = "$want" ] || fail "$form: $OUT"
done
run "$SCRATCH/linked" --settings '{"sandbox":{"enabled":false}}'
[ "$OUT" = $'--settings\n{"sandbox":{"enabled":false}}' ] || fail "off profile changed: $OUT"

case_ "a caller's settings without a sandbox key are composed into one object"
run "$OTHER" --settings '{"statusLine":{"type":"command","command":"x"}}' --resume r
[ "$(count_settings)" = 1 ] || fail "$OUT"
v="$(settings_value)"
[ "$(printf '%s' "$v" | jq -r '.statusLine.command')" = x ] || fail "caller key lost: $v"
[ "$(printf '%s' "$v" | jq -c '.sandbox')" = "$(printf '%s' "$SB" | jq -c '.sandbox')" ] || fail "sandbox: $v"
printf '%s\n' "$OUT" | grep -qx -- '--resume' || fail "$OUT"
printf '%s\n' "$OUT" | grep -qx -- '{"statusLine":{"type":"command","command":"x"}}' && fail "the raw caller value is still passed: $OUT"
printf '{"model":"m"}' > "$SCRATCH/caller.json"
run "$OTHER" "--settings=$SCRATCH/caller.json"
[ "$(settings_value | jq -r '.model + (.sandbox.enabled | tostring)')" = mtrue ] || fail "file form: $OUT"

case_ "refusals: an incomplete file, two --settings, unreadable caller settings"
install_file '{"sandbox":{"enabled":true}}'
run "$OTHER"
[ "$RC" -ne 0 ] && ! printf '%s\n' "$OUT" | grep -q -- '^--' || fail "incomplete file started: $RC $OUT"
install_file '{'
run "$OTHER"
[ "$RC" -ne 0 ] || fail "invalid JSON started: $OUT"
install_file "$SB"
run "$OTHER" --settings '{"a":1}' --settings '{"b":2}'
[ "$RC" -ne 0 ] || fail "two --settings started: $OUT"
run "$OTHER" --settings "$SCRATCH/missing.json"
[ "$RC" -ne 0 ] || fail "unreadable caller settings started: $OUT"
install_file "$(printf '%s' "$SB" | jq -c '.extra = 1')"
run "$OTHER"
[ "$RC" -ne 0 ] || fail "a widened file (extra top-level key) started: $OUT"

case_ "not installed: a caller's --settings passes unchanged"
uninstall_file
run "$OTHER" --settings '{"a":1}'
[ "$OUT" = $'--settings\n{"a":1}' ] || fail "$OUT"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
