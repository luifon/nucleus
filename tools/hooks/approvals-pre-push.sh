#!/bin/sh
# git pre-push check for "ask me first" approvals (ADR-040, review H4/H6).
#
# git runs a pre-push hook before every push with the remote's name and URL
# as arguments and one line per ref update on stdin. This script hands both
# to `nucleus approvals pre-push`, which lets the operator's own terminal
# push and lets any other caller (a session, a detached process) push only
# what an approval covers: the URL, each commit and each remote ref.
#
# The installer (install-approvals-hook.sh) copies this file next to the
# hook binary with __WORKSPACE__ and __BIN__ filled in. It is not run from
# the repository: chain it from the machine-wide pre-push hook (the global
# core.hooksPath folder), before the repository's own pre-push:
#
#   "$HOME/.local/share/nucleus/hooks/approvals-pre-push" "$@" || exit 1
#
# Any failure stops the push (fail closed).

ws='__WORKSPACE__'
bin="${NUCLEUS_APPROVALS_BIN:-__BIN__}"
if [ ! -x "$bin" ]; then
  echo "Approvals (ADR-040): $bin is missing, so the push cannot be checked and was stopped. Run tools/hooks/install-approvals-hook.sh again." >&2
  exit 1
fi
cd "$ws" 2>/dev/null || { echo "Approvals (ADR-040): the workspace $ws cannot be entered; the push was stopped." >&2; exit 1; }
# The repository's folder: git runs the hook from the work tree's top.
NUCLEUS_APPROVALS_REPO="${OLDPWD:-}" exec "$bin" approvals pre-push "$1" "$2"
