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
# Usage: ./tools/deploy/install-node-binary.sh [--apply] [--binary <path>]

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
APPLY=0
BINARY="$ROOT/target/release/nucleus"
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --binary) BINARY="${2:?}"; shift ;;
    *) echo "usage: $0 [--apply] [--binary <path>]" >&2; exit 2 ;;
  esac
  shift
done
[ "$(id -u)" != 0 ] || { echo "run this as the workspace user (it uses sudo)" >&2; exit 2; }
GROUP="$(id -gn)"
ROOTGRP=root
[ "$(uname -s)" = Darwin ] && ROOTGRP=wheel

step() { printf '+ %s\n' "$*"; if [ "$APPLY" = 1 ]; then "$@"; fi; }

if [ "$APPLY" = 1 ]; then
  [ -x "$BINARY" ] || { echo "$BINARY is missing; build it first" >&2; exit 1; }
  grep -q '^NUCLEUS_WORKSPACE_ROOT=' "$ROOT/.env" || { echo "$ROOT/.env does not set NUCLEUS_WORKSPACE_ROOT" >&2; exit 1; }
fi
step sudo install -d -o root -g "$ROOTGRP" -m 0755 /usr/local/lib/nucleus-node
step sudo install -o root -g "$ROOTGRP" -m 0755 "$BINARY" /usr/local/lib/nucleus-node/nucleus
step sudo install -d -o root -g "$ROOTGRP" -m 0755 /etc/nucleus-node
step sudo install -o root -g "$GROUP" -m 0640 "$ROOT/nucleus.toml" /etc/nucleus-node/nucleus.toml
step sudo install -o root -g "$GROUP" -m 0640 "$ROOT/.env" /etc/nucleus-node/.env
echo "then: restart the node job (systemctl --user restart nucleus-node.service, or ./tools/launchd/install.sh node)"
[ "$APPLY" = 1 ] || echo "dry run: nothing changed"
