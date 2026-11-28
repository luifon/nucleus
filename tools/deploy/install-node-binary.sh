#!/usr/bin/env bash
# Install the node daemon's binary and configuration root-owned (ADR-047).
#
# `nucleus node serve` refuses to start when its own user can change the
# daemon's binary or its configuration (the daemon's remote workers run as
# that user). This copies the workspace's build to
# /usr/local/lib/nucleus-node/nucleus and nucleus.toml and .env to
# /etc/nucleus-node, root-owned, the configuration readable by the
# workspace user's group (0640). The .env must set NUCLEUS_WORKSPACE_ROOT to
# the writable workspace (the workspace's own .env does). The node job
# (tools/jobs.toml, job `node`) runs from there. Run it again after every
# build and every change of nucleus.toml or .env on the node.
#
# A DRY RUN unless --apply. Linux and macOS.
#
# Run it as the workspace user, who has sudo (every root step runs under
# sudo), or as root naming the workspace user (--workspace-user), for a
# workspace user without sudo (ADR-047 §6): every root step then runs
# directly. As root without --workspace-user it refuses. No step needs the
# workspace user's own identity: its files are only read, and the
# configuration's group is that user's primary group.
#
# Usage: ./tools/deploy/install-node-binary.sh [--apply] [--binary <path>]
#        ./tools/deploy/install-node-binary.sh --workspace-user <name> --workspace-root <checkout> [--apply]   # as root
# NUCLEUS_FAKE_UID is for the tests only.

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
APPLY=0
BINARY=""
WS_USER_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --binary) BINARY="${2:?}"; shift ;;
    --workspace-root) ROOT="${2:?}"; shift ;;
    --workspace-user) WS_USER_ARG="${2:?}"; shift ;;
    *) echo "usage: $0 [--apply] [--binary <path>] [--workspace-user <name> --workspace-root <checkout>]" >&2; exit 2 ;;
  esac
  shift
done
[ -d "$ROOT" ] || { echo "the workspace root $ROOT does not exist" >&2; exit 2; }
ROOT="$(cd "$ROOT" && pwd -P)"
BINARY="${BINARY:-$ROOT/target/release/nucleus}"
if [ "${NUCLEUS_FAKE_UID:-$(id -u)}" = 0 ]; then
  [ -n "$WS_USER_ARG" ] || { echo "run as root, name the workspace user: --workspace-user <name> --workspace-root <checkout> (or run this as the workspace user, with sudo)" >&2; exit 2; }
  [ "$WS_USER_ARG" != root ] || { echo "the workspace user cannot be root" >&2; exit 2; }
  id -u "$WS_USER_ARG" >/dev/null 2>&1 || { echo "no user $WS_USER_ARG on this machine" >&2; exit 2; }
  WS_USER="$WS_USER_ARG"
  SUDO=""
else
  if [ -n "$WS_USER_ARG" ] && [ "$WS_USER_ARG" != "$(id -un)" ]; then
    echo "--workspace-user $WS_USER_ARG: run as root for another workspace user; as $(id -un) the workspace user is $(id -un)" >&2; exit 2
  fi
  WS_USER="$(id -un)"
  SUDO=sudo
fi
# ADR-049: the paths come from one place, `nucleus instance names`
# (instance-names.sh): /usr/local/lib/nucleus-node and /etc/nucleus-node for
# the live instance; a test instance's own, or a refusal.
# shellcheck source=tools/deploy/instance-names.sh
. "$SCRIPT_DIR/instance-names.sh"
case "${NUCLEUS_FAKE_OS:-$(uname -s)}" in Darwin) NAMES_OS=macos ;; *) NAMES_OS=linux ;; esac
instance_names "$ROOT" "$NAMES_OS" || { echo "refused: the node's install names (see above)" >&2; exit 2; }
LIBDIR="$NODE_LIB"
ETC="$NODE_ETC"
GROUP="$(id -gn "$WS_USER")"
# P2-02: no symbolic link, no foreign owner, a non-default prefix's folder
# carries its marker. P2-08: no signer of the other kind for this user.
for d in "$LIBDIR" "$ETC"; do check_dest "$d" dir || exit 2; done
for f in "$LIBDIR/nucleus" "$ETC/nucleus.toml" "$ETC/.env"; do check_dest "$f" file || exit 2; done
check_other_kind_signer "$(id -u "$WS_USER")" "$NAMES_OS" || exit 2
ROOTGRP=root
[ "$(uname -s)" = Darwin ] && ROOTGRP=wheel

step() { printf '+ %s\n' "$*"; if [ "$APPLY" = 1 ]; then "$@"; fi; }
# A step that needs root: under sudo as the workspace user, directly as root.
root_step() { if [ -n "$SUDO" ]; then step sudo "$@"; else step "$@"; fi; }

echo "node binary install — workspace user $WS_USER (group $GROUP), workspace $ROOT, run as $( [ -n "$SUDO" ] && echo "$WS_USER with sudo" || echo root )$( [ "$APPLY" = 1 ] || echo '; dry run' )"

if [ "$APPLY" = 1 ]; then
  [ -x "$BINARY" ] || { echo "$BINARY is missing; build it first" >&2; exit 1; }
  /usr/bin/python3 -I "$SCRIPT_DIR/signer-files.py" read "$ROOT" "$(id -u "$WS_USER")" .env | grep '^NUCLEUS_WORKSPACE_ROOT=' >/dev/null || { echo "$ROOT/.env does not set NUCLEUS_WORKSPACE_ROOT" >&2; exit 1; }
fi
root_step install -d -o root -g "$ROOTGRP" -m 0755 "$LIBDIR"
# F-P: a new file beside the path, then a rename over it, so the path
# always holds a whole binary (a running daemon starts its clone receiver
# from it; it names the replaced file in its log until it is restarted).
root_step install -o root -g "$ROOTGRP" -m 0755 "$BINARY" "$LIBDIR/.nucleus.new"
root_step mv -f "$LIBDIR/.nucleus.new" "$LIBDIR/nucleus"
root_step install -d -o root -g "$ROOTGRP" -m 0755 "$ETC"
for file in nucleus.toml .env; do
  root_step /usr/bin/python3 -I "$SCRIPT_DIR/signer-files.py" install "$ROOT" "$(id -u "$WS_USER")" "$file" "$ETC" "$GROUP"
done
if [ -z "$INSTANCE_DEFAULT" ]; then
  marker="$(mktemp)"; trap 'rm -f "$marker"' EXIT; printf '%s\n' "$INSTANCE_PREFIX" > "$marker"; chmod 0644 "$marker"
  root_step install -o root -g "$ROOTGRP" -m 0644 "$marker" "$LIBDIR/$INSTANCE_MARKER"
  root_step install -o root -g "$ROOTGRP" -m 0644 "$marker" "$ETC/$INSTANCE_MARKER"
fi
echo "then, as $WS_USER: restart the node job (systemctl --user restart $NODE_USER_UNIT, or ./tools/launchd/install.sh node)"
[ "$APPLY" = 1 ] || echo "dry run: nothing changed"
