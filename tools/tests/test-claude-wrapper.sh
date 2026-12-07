#!/usr/bin/env bash
# Tests for tools/claude-wrapper.zsh (ADR-032). Every run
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

FAKE_HOME="$SCRATCH/home"
BIN="$SCRATCH/bin"
mkdir -p "$BIN" "$FAKE_HOME"
# The fake claude prints one argument per line.
cat > "$BIN/claude" <<'EOF'
#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done
EOF
chmod 755 "$BIN/claude"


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

case_ "not installed, outside a checkout: arguments unchanged"
run "$OTHER" --resume abc
[ "$RC" -eq 0 ] && [ "$OUT" = $'--resume\nabc' ] || fail "$RC: $OUT"

case_ "inside a linked worktree: load private skills from the main checkout"
run "$SCRATCH/linked" --resume abc
[ "$OUT" = "--add-dir=$MAIN/.nucleus"$'\n--resume\nabc' ] || fail "$OUT"

case_ "an explicit --add-dir avoids a duplicate"
run "$MAIN" --add-dir "$MAIN/.nucleus"
[ "$OUT" = "--add-dir"$'\n'"$MAIN/.nucleus" ] || fail "$OUT"

case_ "not installed: a caller's --settings passes unchanged"
run "$OTHER" --settings '{"a":1}'
[ "$OUT" = $'--settings\n{"a":1}' ] || fail "$OUT"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
