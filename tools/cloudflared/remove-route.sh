#!/usr/bin/env bash
# Remove one hostname's ingress rule from a cloudflared config (ADR-047: the
# install removes the Mac's route to the dashboard). ADR-011 already took the
# dashboard off the tunnel; this makes sure no copy of the route is left on a
# machine that no longer serves the dashboard, whatever state its config is
# in. Every other rule (and the catch-all) is kept.
#
# Usage:
#   ./tools/cloudflared/remove-route.sh [--config <file>] [--host <hostname>]           # dry run
#   ./tools/cloudflared/remove-route.sh [--config <file>] [--host <hostname>] --apply
#
# Defaults: --config ~/.cloudflared/config.yml, --host = the host of
# NUCLEUS_PUBLIC_URL (.env). --apply keeps a copy at <file>.pre-adr047.bak,
# writes the new file, and runs `cloudflared tunnel ingress validate` when
# cloudflared is installed (restoring the copy when it fails). Restart the
# tunnel afterwards. Rollback: restore the .bak copy and restart.
#
# The config is read as the list-of-rules shape the templates here use
# (`- hostname: …` followed by indented keys); a rule is removed from its
# `- hostname:` line up to the next `- ` line at the same indent.

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
if [ -f "$WORKSPACE_ROOT/.env" ]; then set -a; . "$WORKSPACE_ROOT/.env"; set +a; fi

CONFIG="$HOME/.cloudflared/config.yml"
HOST="$(echo "${NUCLEUS_PUBLIC_URL:-}" | sed -E 's#^[a-z]+://##; s#/.*$##')"
APPLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --config) CONFIG="${2:-}"; shift ;;
    --host) HOST="${2:-}"; shift ;;
    --apply) APPLY=1 ;;
    *) echo "usage: $0 [--config <file>] [--host <hostname>] [--apply]" >&2; exit 2 ;;
  esac
  shift
done
[ -n "$HOST" ] || { echo "no hostname (set NUCLEUS_PUBLIC_URL or pass --host)" >&2; exit 2; }
if [ ! -f "$CONFIG" ]; then
  echo "$CONFIG does not exist: no route to remove"
  exit 0
fi

new="$(awk -v host="$HOST" '
  function indent(s) { match(s, /^[ ]*/); return RLENGTH }
  {
    line = $0
    if (skipping) {
      if (line ~ /^[ ]*- / && indent(line) <= skip_indent) { skipping = 0 }
      else if (line !~ /^[ ]*$/ && indent(line) <= skip_indent) { skipping = 0 }
      else { next }
    }
    if (line ~ /^[ ]*- hostname:[ ]*/) {
      h = line; sub(/^[ ]*- hostname:[ ]*/, "", h); gsub(/["'"'"' ]/, "", h)
      if (h == host) { skipping = 1; skip_indent = indent(line); removed++; next }
    }
    print line
  }
  END { if (removed == 0) exit 3 }
' "$CONFIG")" || rc=$?
if [ "${rc:-0}" = 3 ]; then
  echo "$CONFIG has no route for $HOST: nothing to remove"
  exit 0
elif [ "${rc:-0}" != 0 ]; then
  echo "could not read $CONFIG" >&2; exit 1
fi

echo "would remove the route for $HOST from $CONFIG; the result:"
printf '%s\n' "$new" | sed 's/^/  | /'
if [ "$APPLY" != 1 ]; then
  echo "dry run: nothing changed"
  exit 0
fi
cp -p "$CONFIG" "$CONFIG.pre-adr047.bak"
printf '%s\n' "$new" > "$CONFIG"
if command -v cloudflared >/dev/null 2>&1; then
  if ! cloudflared tunnel --config "$CONFIG" ingress validate; then
    cp -p "$CONFIG.pre-adr047.bak" "$CONFIG"
    echo "the new config did not validate; restored $CONFIG" >&2
    exit 1
  fi
fi
echo "removed; the previous config is $CONFIG.pre-adr047.bak. Restart the tunnel (cloudflared service restart)."
