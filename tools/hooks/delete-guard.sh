#!/bin/bash
# Claude Code PreToolUse hook for the Bash tool: the delete guard (ADR-041
# layer 1). Reads the hook JSON on stdin and passes it to `delete-guard hook`,
# which prints nothing (the command may run) or a JSON deny decision (the
# command is refused, with the dry-run list).
#
# The installer copies this file and the `delete-guard` binary to the same
# folder (default ~/.local/share/nucleus/hooks/), so the hook does not depend
# on a checkout or a build folder.
#
# Claude Code treats a hook that exits with a status other than 0 or 2 as a
# non-blocking error and runs the command anyway, unless the hook entry has
# "onFailure": "block" (the installer sets it). This wrapper also turns every
# failure into exit 2, which refuses the command: no binary, a crash, a
# signal, or no answer within $NUCLEUS_DELETE_GUARD_WRAPPER_LIMIT seconds
# (default 30; the binary itself refuses after 20 and the hook entry's
# timeout is 60).
#
# The binary: $NUCLEUS_DELETE_GUARD_BIN, else `delete-guard` next to this file.

set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
bin="${NUCLEUS_DELETE_GUARD_BIN:-$here/delete-guard}"
limit="${NUCLEUS_DELETE_GUARD_WRAPPER_LIMIT:-30}"

if [ ! -x "$bin" ]; then
  echo "Delete guard (ADR-041): the guard binary is missing ($bin), so no Bash command can be checked; the command has not run. Install it with tools/hooks/install-delete-guard.sh, or remove the hook from the Claude Code settings." >&2
  exit 2
fi

# The binary runs in the background with the hook input as its standard
# input; a watchdog kills it when the limit passes.
"$bin" hook <&0 &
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

if [ "$status" -ne 0 ]; then
  echo "Delete guard (ADR-041): the guard failed or did not answer within ${limit}s (exit status $status); the command has not run." >&2
  exit 2
fi
exit 0
