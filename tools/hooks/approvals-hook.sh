#!/bin/bash
# Claude Code hook for "ask me first" approvals (ADR-040): runs
# `nucleus approvals hook` from the Nucleus workspace with the hook JSON on
# stdin. The binary prints nothing (the call goes on) or a JSON decision.
#
# Usage (written into the user-level settings by install-approvals-hook.sh):
#   NUCLEUS_APPROVALS_WORKSPACE=<workspace> approvals-hook.sh tool    # PreToolUse
#   NUCLEUS_APPROVALS_WORKSPACE=<workspace> approvals-hook.sh prompt  # UserPromptSubmit
#
# `tool` fails closed: a missing binary, a crash, a signal or no answer
# within $NUCLEUS_APPROVALS_HOOK_LIMIT seconds (default 30) exits 2, which
# refuses the tool call. `prompt` fails open (exit 0): a failure must not
# stop the operator from typing; a prompt hook that fails records no answer,
# so it never grants by failing.
#
# The binary: $NUCLEUS_APPROVALS_BIN, else the copy the installer put next to
# this wrapper (nucleus-approvals). Not the workspace's target/release: a
# session's build rewrites that file (review H3). Run the installer again
# after building to update the copy.

set -u

mode="${1:-tool}"
ws="${NUCLEUS_APPROVALS_WORKSPACE:-}"
here="$(cd "$(dirname "$0")" 2>/dev/null && pwd -P)"
bin="${NUCLEUS_APPROVALS_BIN:-$here/nucleus-approvals}"
limit="${NUCLEUS_APPROVALS_HOOK_LIMIT:-30}"

fail() {
  if [ "$mode" = prompt ]; then
    exit 0
  fi
  echo "Approvals (ADR-040): $1; the tool call has not run." >&2
  exit 2
}

[ -n "$ws" ] || fail "NUCLEUS_APPROVALS_WORKSPACE is not set in the hook entry"
[ -x "$bin" ] || fail "the nucleus binary is missing ($bin); build it, or run tools/hooks/install-approvals-hook.sh again"
cd "$ws" 2>/dev/null || fail "the workspace $ws cannot be entered"

"$bin" approvals hook <&0 &
pid=$!
(
  trap 'exit 0' TERM
  sleep "$limit" &
  s=$!
  trap 'kill "$s" 2>/dev/null; exit 0' TERM
  wait "$s"
  kill -9 "$pid" 2>/dev/null
) &
watch=$!
wait "$pid"
status=$?
kill "$watch" 2>/dev/null
wait "$watch" 2>/dev/null

[ "$status" -eq 0 ] || fail "the approval hook failed or did not answer within ${limit}s (exit status $status)"
exit 0
