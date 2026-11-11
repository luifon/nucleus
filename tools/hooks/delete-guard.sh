#!/usr/bin/env bash
# Claude Code PreToolUse hook for the Bash tool: the delete guard (ADR-041
# layer 1). Reads the hook JSON on stdin and passes it to
# `nucleus delete-guard hook`, which prints nothing (the command may run) or
# a JSON deny decision (the command is refused, with the dry-run list).
#
# Claude Code treats a hook that exits with a status other than 0 or 2 as a
# non-blocking error and runs the command anyway. This wrapper therefore turns
# every failure (no binary, a crash, a signal) into exit 2, which refuses the
# command: the guard fails closed.
#
# The binary: $NUCLEUS_DELETE_GUARD_BIN, else target/release/nucleus of the
# checkout that holds this file.
# Installed by tools/hooks/install-delete-guard.sh.

set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
bin="${NUCLEUS_DELETE_GUARD_BIN:-$here/../../target/release/nucleus}"

if [ ! -x "$bin" ]; then
  echo "Delete guard (ADR-041): the guard binary is missing ($bin), so no Bash command can be checked; the command has not run. Build it with tools/build.sh, or remove the hook from the Claude Code settings." >&2
  exit 2
fi

"$bin" delete-guard hook
status=$?
if [ "$status" -ne 0 ]; then
  echo "Delete guard (ADR-041): the guard failed (exit status $status); the command has not run." >&2
  exit 2
fi
exit 0
