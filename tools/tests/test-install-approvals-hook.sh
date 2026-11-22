#!/usr/bin/env bash
# Tests for tools/hooks/install-approvals-hook.sh and tools/hooks/approvals-hook.sh.
# Every run uses a scratch folder as HOME and passes --settings, --dest and
# --workspace inside it; the real user settings are never read or written,
# and nothing is installed. The "binary" is a small script that stands in
# for `nucleus`.
# Usage: ./tools/tests/test-install-approvals-hook.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
INSTALL="$REAL_REPO/tools/hooks/install-approvals-hook.sh"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/approvals-install-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "$SCRATCH"' EXIT
FAILED=0
RUN=0

fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

WS="$SCRATCH/nucleus"
mkdir -p "$WS/target/release" "$WS/memory"
# A stand-in `nucleus`: records its arguments, its input and its folder.
cat > "$WS/target/release/nucleus" <<EOS
#!/bin/sh
[ "\${FAKE_MODE:-}" = sleep ] && exec sleep 100
[ "\${FAKE_MODE:-}" = crash ] && exit 3
echo "\$*" > "$SCRATCH/args"
pwd > "$SCRATCH/cwd"
cat > "$SCRATCH/seen"
echo '{"answer":1}'
EOS
chmod 755 "$WS/target/release/nucleus"

SETTINGS="$SCRATCH/home/.claude/settings.json"
DEST="$SCRATCH/home/.local/share/nucleus/hooks"

run() {
  OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --dest "$DEST" --workspace "$WS" "$@" 2>&1)"
  RC=$?
}

fresh() {
  rm -rf "$SCRATCH/home"
  mkdir -p "$SCRATCH/home/.claude"
}

count() { jq "[.hooks.$1[]?.hooks[]? | select(.command | contains(\"approvals-hook.sh\"))] | length" "$SETTINGS"; }

case_ "installing twice leaves one entry per event and keeps other hooks"
fresh
cat > "$SETTINGS" <<'EOF'
{"model": "x", "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "other-hook"}]}]}}
EOF
run; [ "$RC" -eq 0 ] || fail "first run: $OUT"
run; [ "$RC" -eq 0 ] || fail "second run: $OUT"
[ "$(count PreToolUse)" = 1 ] || fail "PreToolUse entries: $(count PreToolUse)"
[ "$(count UserPromptSubmit)" = 1 ] || fail "UserPromptSubmit entries: $(count UserPromptSubmit)"
[ "$(jq -r '.model' "$SETTINGS")" = x ] || fail "other settings were changed"
jq -e '.hooks.PreToolUse[] | select(.hooks[0].command == "other-hook")' "$SETTINGS" >/dev/null || fail "the other hook was removed"
jq -e '.hooks.PreToolUse[] | select(.matcher == "*") | .hooks[0].onFailure == "block"' "$SETTINGS" >/dev/null || fail "the tool entry does not fail closed"
echo "$OUT" | grep -q "already up to date" || fail "the second run changed the file: $OUT"

case_ "publishing the binary always sees the instance binding"
mkdir "$SCRATCH/bin"
cat > "$SCRATCH/bin/mv" <<'EOF'
#!/bin/sh
for last do :; done
case "$last" in
  */nucleus-approvals) [ -f "$(dirname "$last")/instance-root" ] || exit 19 ;;
esac
exec /bin/mv "$@"
EOF
chmod 755 "$SCRATCH/bin/mv"
fresh
printf '%s\n' '{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"other-hook"}]}]}}' > "$SETTINGS"
PATH="$SCRATCH/bin:$PATH" run
[ "$RC" -eq 0 ] || fail "install published the binary before its binding: $OUT"

case_ "the tool entry runs the wrapper from the workspace with the hook input"
cmd="$(jq -r '.hooks.PreToolUse[] | select(.matcher == "*") | .hooks[0].command' "$SETTINGS")"
answer="$(printf '{"hook_event_name":"PreToolUse"}' | sh -c "$cmd")"
rc=$?
[ "$rc" -eq 0 ] || fail "exit $rc"
[ "$answer" = '{"answer":1}' ] || fail "answer: $answer"
[ "$(cat "$SCRATCH/args")" = "approvals hook" ] || fail "args: $(cat "$SCRATCH/args")"
[ "$(cat "$SCRATCH/cwd")" = "$WS" ] || fail "cwd: $(cat "$SCRATCH/cwd")"
grep -q PreToolUse "$SCRATCH/seen" || fail "input not passed"

case_ "every tool reaches the hook: the matcher is not a tool list (review H5/T7)"
for tool in Bash Monitor PowerShell Write Edit MultiEdit NotebookEdit Read Task mcp__claude_ai_Gmail__send_message; do
  # Claude Code's matcher: "*" matches every tool name.
  m="$(jq -r '.hooks.PreToolUse[] | select(.hooks[0].command | contains("approvals-hook.sh")) | .matcher' "$SETTINGS")"
  [ "$m" = "*" ] || fail "$tool: matcher $m"
  answer="$(printf '{"hook_event_name":"PreToolUse","tool_name":"%s"}' "$tool" | sh -c "$cmd")"
  grep -q "\"$tool\"" "$SCRATCH/seen" || fail "$tool: the input did not reach the binary"
done

case_ "the hook runs the installed copy, not the workspace's build output"
printf '#!/bin/sh\necho rebuilt >&2; exit 9\n' > "$WS/target/release/nucleus"
answer="$(printf '{"hook_event_name":"PreToolUse"}' | sh -c "$cmd")"; rc=$?
[ "$rc" -eq 0 ] && [ "$answer" = '{"answer":1}' ] || fail "a rebuilt workspace binary changed the hook: rc=$rc $answer"

case_ "the pre-push check is installed with the workspace filled in and fails closed"
[ -x "$DEST/approvals-pre-push" ] || fail "pre-push check not installed"
grep -q "__WORKSPACE__\|__BIN__" "$DEST/approvals-pre-push" && fail "placeholders left"
out="$(printf 'refs/heads/main a refs/heads/main b\n' | (cd "$SCRATCH" && "$DEST/approvals-pre-push" origin https://example.invalid/r.git))"
[ "$(cat "$SCRATCH/args")" = "approvals pre-push origin https://example.invalid/r.git" ] || fail "pre-push args: $(cat "$SCRATCH/args")"
grep -q "refs/heads/main" "$SCRATCH/seen" || fail "pre-push stdin not passed"
mv "$DEST/nucleus-approvals" "$DEST/nucleus-approvals.off"
printf '' | "$DEST/approvals-pre-push" origin x >/dev/null 2>&1; [ $? -ne 0 ] || fail "a missing binary let the push go"
mv "$DEST/nucleus-approvals.off" "$DEST/nucleus-approvals"

case_ "a missing binary, a crash or a timeout refuses the tool call but never blocks a prompt"
pcmd="$(jq -r '.hooks.UserPromptSubmit[0].hooks[0].command' "$SETTINGS")"
mv "$DEST/nucleus-approvals" "$DEST/nucleus-approvals.off"
echo '{}' | sh -c "$cmd" >/dev/null 2>&1; [ $? -eq 2 ] || fail "missing binary: tool call not refused"
echo '{}' | sh -c "$pcmd" >/dev/null 2>&1; [ $? -eq 0 ] || fail "missing binary: prompt blocked"
mv "$DEST/nucleus-approvals.off" "$DEST/nucleus-approvals"
echo '{}' | FAKE_MODE=crash sh -c "$cmd" >/dev/null 2>&1; [ $? -eq 2 ] || fail "crash: tool call not refused"
echo '{}' | FAKE_MODE=crash sh -c "$pcmd" >/dev/null 2>&1; [ $? -eq 0 ] || fail "crash: prompt blocked"
echo '{}' | FAKE_MODE=sleep NUCLEUS_APPROVALS_HOOK_LIMIT=1 sh -c "$cmd" >/dev/null 2>&1; [ $? -eq 2 ] || fail "timeout: tool call not refused"
mv "$DEST/approvals-hook.sh" "$DEST/approvals-hook.sh.off"
echo '{}' | sh -c "$cmd" >/dev/null 2>&1; [ $? -eq 2 ] || fail "missing wrapper: tool call not refused"
echo '{}' | sh -c "$pcmd" >/dev/null 2>&1; [ $? -eq 0 ] || fail "missing wrapper: prompt blocked"
mv "$DEST/approvals-hook.sh.off" "$DEST/approvals-hook.sh"

case_ "uninstall removes both entries only"
run --uninstall; [ "$RC" -eq 0 ] || fail "uninstall: $OUT"
[ "$(count PreToolUse)" = 0 ] || fail "PreToolUse left"
[ "$(count UserPromptSubmit)" = 0 ] || fail "UserPromptSubmit left"
jq -e '.hooks.PreToolUse[] | select(.hooks[0].command == "other-hook")' "$SETTINGS" >/dev/null || fail "the other hook was removed"

case_ "a file that is not JSON is not changed"
fresh
echo 'not json' > "$SETTINGS"
run; [ "$RC" -ne 0 ] || fail "accepted a broken file"
[ "$(cat "$SETTINGS")" = "not json" ] || fail "the broken file was changed"

case_ "a symlinked settings file is changed at its target"
fresh
mkdir -p "$SCRATCH/dotfiles"
echo '{}' > "$SCRATCH/dotfiles/settings.json"
ln -s "$SCRATCH/dotfiles/settings.json" "$SETTINGS"
run; [ "$RC" -eq 0 ] || fail "symlink: $OUT"
[ -L "$SETTINGS" ] || fail "the symlink was replaced"
[ "$(jq '[.hooks.PreToolUse[].hooks[]] | length' "$SCRATCH/dotfiles/settings.json")" = 1 ] || fail "target not changed"

echo
echo "$RUN tests, $FAILED failures"
[ "$FAILED" -eq 0 ]
