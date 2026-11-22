#!/usr/bin/env bash
# Tests for tools/stamp-skill-last-used.py, the `Skill` PostToolUse hook that
# records a skill use through `nucleus skills record-use` (ADR-049 §4.4).
# Every run uses scratch workspaces and a fake `nucleus` binary that logs its
# arguments, working folder and stdin; the real workspace, the real binary and
# the real settings are never used. A built debug nucleus in CARGO_TARGET_DIR
# (or target), overridden by NUCLEUS_TEST_REAL_BIN, enables one more case
# running the real recorder in a scratch workspace.
# Usage: ./tools/tests/test-skill-use-hook.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
HOOK="$REAL_REPO/tools/stamp-skill-last-used.py"
NUCLEUS_TEST_REAL_BIN="${NUCLEUS_TEST_REAL_BIN:-${CARGO_TARGET_DIR:-$REAL_REPO/target}/debug/nucleus}"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/skill-use-hook-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "$SCRATCH"' EXIT
FAILED=0
RUN=0
fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

H="$SCRATCH/home"
mkdir -p "$H"
PAYLOAD='{"session_id":"sess-1","tool_name":"Skill","tool_input":{"skill":"probe"}}'

# A workspace with a private skill whose SKILL.md must stay unchanged, and a
# fake recorder. $2 is the fake's behaviour: ok, fail, hang.
make_ws() {
  local ws="$1" mode="${2:-ok}"
  mkdir -p "$ws/memory" "$ws/.nucleus/.claude/skills/probe" "$ws/target/release"
  printf -- '---\nname: probe\ndescription: "x"\n---\nbody\n' > "$ws/.nucleus/.claude/skills/probe/SKILL.md"
  cat > "$ws/target/release/nucleus" <<EOF
#!/bin/sh
{ echo "args: \$*"; echo "cwd: \$(pwd -P)"; echo "stdin: \$(cat)"; } > "$ws/recorder.log"
case "$mode" in
  fail) echo "recorder error" >&2; echo "recorder output"; exit 3 ;;
  store) exit 11 ;;
  hang) echo \$\$ > "$ws/recorder.pid"; sleep 60 ;;
esac
exit 0
EOF
  chmod 755 "$ws/target/release/nucleus"
}

# Run the hook with a clean environment; sets OUT, RC, SECS.
hook() {
  local project="$1" payload="$2" start end
  start=$(date +%s)
  OUT="$(printf '%s' "$payload" | env -i HOME="$H" PATH=/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin CLAUDE_PROJECT_DIR="$project" python3 "$HOOK" 2>&1)"
  RC=$?
  end=$(date +%s)
  SECS=$((end - start))
}

case_ "a Skill call runs the recorder from the workspace with the payload, prints nothing and exits 0"
WS="$SCRATCH/ws-ok"; make_ws "$WS" ok
hook "$WS" "$PAYLOAD"
[ "$RC" = 0 ] || fail "exit $RC"
[ -z "$OUT" ] || fail "printed: $OUT"
grep -q '^args: skills record-use$' "$WS/recorder.log" || fail "arguments: $(cat "$WS/recorder.log")"
grep -q "^cwd: $WS\$" "$WS/recorder.log" || fail "working folder: $(cat "$WS/recorder.log")"
grep -q '"session_id":"sess-1"' "$WS/recorder.log" || fail "payload not passed"
grep -q 'last_used' "$WS/.nucleus/.claude/skills/probe/SKILL.md" && fail "the frontmatter stamp was written"

case_ "another tool, a payload that is not JSON, or no project: the recorder is not called"
WS="$SCRATCH/ws-other"; make_ws "$WS" ok
for p in '{"tool_name":"Bash","tool_input":{"command":"ls"}}' 'not json' ''; do
  hook "$WS" "$p"
  [ "$RC" = 0 ] || fail "exit $RC for [$p]"
  [ -z "$OUT" ] || fail "printed for [$p]: $OUT"
done
[ -e "$WS/recorder.log" ] && fail "the recorder ran"
OUT="$(printf '%s' "$PAYLOAD" | env -i HOME="$H" PATH=/usr/bin:/bin python3 "$HOOK" 2>&1)"; RC=$?
[ "$RC" = 0 ] && [ -z "$OUT" ] || fail "no project: exit $RC, output [$OUT]"

LOG_REL=memory/logs/skill-use-failures.log
# One line per failure: a UTC time, a tab, the kind; nothing else.
log_is() {
  local f="$1/$LOG_REL" want="$2"
  [ -f "$f" ] || { fail "no failure log"; return; }
  last="$(tail -n 1 "$f")"
  printf '%s' "$last" | grep -Eq "^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z	$want\$" || fail "log line [$last], want kind $want"
  grep -q probe "$f" && fail "the log names the skill"
  grep -q sess-1 "$f" && fail "the log holds payload text"
}

case_ "a failing recorder: the hook still exits 0, prints nothing and logs the failure's kind (C8-1)"
WS="$SCRATCH/ws-fail"; make_ws "$WS" fail
hook "$WS" "$PAYLOAD"
[ "$RC" = 0 ] || fail "exit $RC"
[ -z "$OUT" ] || fail "printed: $OUT"
[ -e "$WS/recorder.log" ] || fail "the recorder did not run"
log_is "$WS" failed
WS="$SCRATCH/ws-store"; make_ws "$WS" store
hook "$WS" "$PAYLOAD"
log_is "$WS" store
WS="$SCRATCH/ws-ok2"; make_ws "$WS" ok
hook "$WS" "$PAYLOAD"
[ -e "$WS/$LOG_REL" ] && fail "a success was logged"

case_ "the failure log is bounded: at its limit it moves to .1 and starts again"
WS="$SCRATCH/ws-rot"; make_ws "$WS" fail
mkdir -p "$WS/memory/logs"
head -c 65536 /dev/zero | tr '\0' 'x' > "$WS/$LOG_REL"
hook "$WS" "$PAYLOAD"
[ "$(wc -c < "$WS/$LOG_REL.1")" -eq 65536 ] || fail "the full log was not moved"
[ "$(wc -l < "$WS/$LOG_REL")" -eq 1 ] || fail "the new log has not one line"

case_ "a missing recorder binary: exit 0, logged"
WS="$SCRATCH/ws-missing"; make_ws "$WS" ok; rm "$WS/target/release/nucleus"
hook "$WS" "$PAYLOAD"
[ "$RC" = 0 ] && [ -z "$OUT" ] || fail "exit $RC, output [$OUT]"
log_is "$WS" missing-binary

case_ "a recorder that does not return is killed; the hook returns within its limit"
WS="$SCRATCH/ws-hang"; make_ws "$WS" hang
hook "$WS" "$PAYLOAD"
[ "$RC" = 0 ] || fail "exit $RC"
[ -z "$OUT" ] || fail "printed: $OUT"
[ "$SECS" -le 9 ] || fail "the hook took ${SECS}s"
pid="$(cat "$WS/recorder.pid" 2>/dev/null)"
[ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && { fail "the recorder still runs"; kill -9 "$pid"; }
log_is "$WS" timeout

case_ "a live worktree records in its main checkout; a test-instance worktree in itself"
MAIN="$SCRATCH/main"; WT="$SCRATCH/wt"
make_ws "$MAIN" ok
git init -q "$MAIN" && git -C "$MAIN" -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m init
git -C "$MAIN" worktree add -q "$WT" 2>/dev/null
make_ws "$WT" ok
hook "$WT" "$PAYLOAD"
[ -e "$MAIN/recorder.log" ] || fail "a live worktree did not use the main checkout's recorder"
[ -e "$WT/recorder.log" ] && fail "a live worktree used its own recorder"
rm -f "$MAIN/recorder.log"
printf '[instance]\ntest = true\n' > "$WT/nucleus.toml"
hook "$WT" "$PAYLOAD"
[ -e "$WT/recorder.log" ] || fail "a test worktree did not use its own recorder"
[ -e "$MAIN/recorder.log" ] && fail "a test worktree used the main checkout's recorder"

case_ "the --settings entry (--workspace) records in the named workspace from any folder; the project entry does nothing in a Nucleus session (C4)"
WS="$SCRATCH/ws-named"; make_ws "$WS" ok
OTHER="$SCRATCH/clone"; mkdir -p "$OTHER"
OUT="$(printf '%s' "$PAYLOAD" | env -i HOME="$H" PATH=/usr/bin:/bin:/opt/homebrew/bin CLAUDE_PROJECT_DIR="$OTHER" NUCLEUS_SESSION=worker python3 "$HOOK" --workspace "$WS" 2>&1)"; RC=$?
[ "$RC" = 0 ] && [ -z "$OUT" ] || fail "exit $RC, output [$OUT]"
grep -q "^cwd: $WS\$" "$WS/recorder.log" 2>/dev/null || fail "the named workspace's recorder did not run"
WS="$SCRATCH/ws-project"; make_ws "$WS" ok
OUT="$(printf '%s' "$PAYLOAD" | env -i HOME="$H" PATH=/usr/bin:/bin CLAUDE_PROJECT_DIR="$WS" NUCLEUS_SESSION=chat python3 "$HOOK" 2>&1)"; RC=$?
[ "$RC" = 0 ] && [ -z "$OUT" ] || fail "exit $RC, output [$OUT]"
[ -e "$WS/recorder.log" ] && fail "the project entry recorded in a Nucleus session"
OUT="$(printf '%s' "$PAYLOAD" | env -i HOME="$H" PATH=/usr/bin:/bin CLAUDE_PROJECT_DIR="$WS" python3 "$HOOK" --workspace relative/path 2>&1)"; RC=$?
[ "$RC" = 0 ] && [ ! -e "$WS/recorder.log" ] || fail "a relative workspace was used"

case_ "C4-2: a link in place of the failure log (or its folder) is never written through"
WS="$SCRATCH/ws-link"; make_ws "$WS" fail
printf '{"hooks":{}}' > "$SCRATCH/victim.json"
mkdir -p "$WS/memory/logs"
ln -s "$SCRATCH/victim.json" "$WS/$LOG_REL"
hook "$WS" "$PAYLOAD"
[ "$RC" = 0 ] || fail "exit $RC"
[ "$(cat "$SCRATCH/victim.json")" = '{"hooks":{}}' ] || fail "the link's target changed: $(cat "$SCRATCH/victim.json")"
rm "$WS/$LOG_REL"; rmdir "$WS/memory/logs"
mkdir -p "$SCRATCH/elsewhere"
ln -s "$SCRATCH/elsewhere" "$WS/memory/logs"
hook "$WS" "$PAYLOAD"
[ -z "$(ls "$SCRATCH/elsewhere")" ] || fail "a file was written through a linked folder"

if [ -x "${NUCLEUS_TEST_REAL_BIN:-}" ] && command -v sqlite3 >/dev/null; then
  case_ "the real recorder stores one row for a private skill and one count for an unknown name"
  WS="$SCRATCH/ws-real"
  mkdir -p "$WS/memory" "$WS/.nucleus/.claude/skills/probe" "$WS/target/release"
  printf -- '---\nname: probe\ndescription: "x"\nlast_used: 2026-01-02\n---\nbody\n' > "$WS/.nucleus/.claude/skills/probe/SKILL.md"
  printf 'NUCLEUS_USER_NAME=Tester\nNUCLEUS_WORKSPACE_ROOT=%s\nNUCLEUS_TIER2_DIR=%s/tier2\n' "$WS" "$WS" > "$WS/.env"
  cp "$REAL_REPO/nucleus.toml.example" "$WS/nucleus.toml"
  cp "$NUCLEUS_TEST_REAL_BIN" "$WS/target/release/nucleus"
  before="$(cat "$WS/.nucleus/.claude/skills/probe/SKILL.md")"
  hook "$WS" "$PAYLOAD"
  [ "$RC" = 0 ] && [ -z "$OUT" ] || fail "exit $RC, output [$OUT]"
  [ "$SECS" -le 5 ] || fail "the real recorder took ${SECS}s"
  hook "$WS" '{"tool_name":"Skill","tool_input":{"skill":"invented-elsewhere"}}'
  db="$WS/memory/skill_learner.db"
  rows="$(sqlite3 -readonly "$db" "SELECT skill, tree, source, session_id FROM skill_uses ORDER BY id")"
  [ "$rows" = "$(printf 'probe|personal|import|\nprobe|personal|hook|sess-1')" ] || fail "rows: [$rows]"
  [ "$(sqlite3 -readonly "$db" "SELECT SUM(uses) FROM skill_use_unknown")" = 1 ] || fail "unknown count"
  label="$(sqlite3 -readonly "$db" "SELECT agent_label FROM skill_uses WHERE source = 'hook'")"
  # This test runs from a terminal or the operator's own Claude session.
  case "$label" in operator|unknown) ;; *) fail "label [$label]" ;; esac
  sqlite3 -readonly "$db" .dump | grep -q invented-elsewhere && fail "the unknown name was stored"
  [ "$(cat "$WS/.nucleus/.claude/skills/probe/SKILL.md")" = "$before" ] || fail "the SKILL.md changed"
  [ -e "$WS/$LOG_REL" ] && fail "the real recorder's success was logged: $(cat "$WS/$LOG_REL")"
  # A second use by the same session on the same day adds no row (C8-2).
  hook "$WS" "$PAYLOAD"
  [ "$(sqlite3 -readonly "$db" "SELECT COUNT(*) FROM skill_uses WHERE source = 'hook'")" = 1 ] || fail "a second row for the same session and day"
else
  echo "skip: the real-recorder case needs NUCLEUS_TEST_REAL_BIN and sqlite3"
fi

echo "$RUN cases, $FAILED failures"
[ "$FAILED" = 0 ]
