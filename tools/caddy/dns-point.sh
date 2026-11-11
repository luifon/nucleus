#!/usr/bin/env bash
# Point the dashboard hostname's DNS record at a tailnet address (ADR-011,
# ADR-047). The dashboard is reachable only on the tailnet because its public
# A record holds a 100.x address that only tailnet members can route to; the
# machine that serves it is the one that address belongs to. Moving the
# dashboard from the Mac to the homelab is this one record change, made after
# the homelab's Caddy answers on its own address.
#
# Usage:
#   ./tools/caddy/dns-point.sh --to <tailnet IPv4>            # dry run: show the change
#   ./tools/caddy/dns-point.sh --to <tailnet IPv4> --apply    # make it
#
# Reads from .env: NUCLEUS_PUBLIC_URL (the hostname), CF_API_TOKEN (Zone:DNS:
# Edit), and CF_ZONE_ID (optional; found from the hostname's last two labels
# otherwise). The record stays DNS-only (not proxied). Refuses an address
# outside 100.64.0.0/10, so the dashboard can never be pointed at a public
# address by this script. Rollback: run it again with the previous address
# (the dry run prints it).
#
# Requires curl and python3.

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
if [ -f "$WORKSPACE_ROOT/.env" ]; then set -a; . "$WORKSPACE_ROOT/.env"; set +a; fi

TO="" APPLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --to) TO="${2:-}"; shift ;;
    --apply) APPLY=1 ;;
    *) echo "usage: $0 --to <tailnet IPv4> [--apply]" >&2; exit 2 ;;
  esac
  shift
done

in_tailnet_range() {
  python3 -I -c 'import ipaddress,sys; sys.exit(0 if ipaddress.ip_address(sys.argv[1]) in ipaddress.ip_network("100.64.0.0/10") else 1)' "$1" 2>/dev/null
}
[ -n "$TO" ] || { echo "--to is required" >&2; exit 2; }
in_tailnet_range "$TO" || { echo "$TO is not a tailnet address (100.64.0.0/10); refused" >&2; exit 2; }

HOST="$(echo "${NUCLEUS_PUBLIC_URL:-}" | sed -E 's#^[a-z]+://##; s#/.*$##')"
: "${HOST:?NUCLEUS_PUBLIC_URL not set in .env}"
: "${CF_API_TOKEN:?CF_API_TOKEN not set in .env}"
API="${CF_API_BASE:-https://api.cloudflare.com/client/v4}"

cf() { curl -fsS -H "Authorization: Bearer $CF_API_TOKEN" -H "Content-Type: application/json" "$@"; }
json() { python3 -I -c "import json,sys; d=json.load(sys.stdin); $1"; }

ZONE="${CF_ZONE_ID:-}"
if [ -z "$ZONE" ]; then
  apex="$(echo "$HOST" | awk -F. '{print $(NF-1)"."$NF}')"
  ZONE="$(cf "$API/zones?name=$apex" | json 'r=d["result"]; print(r[0]["id"] if r else "")')"
  [ -n "$ZONE" ] || { echo "no zone found for $apex; set CF_ZONE_ID" >&2; exit 1; }
fi

rec="$(cf "$API/zones/$ZONE/dns_records?type=A&name=$HOST")"
count="$(printf '%s' "$rec" | json 'print(len(d["result"]))')"
[ "$count" = 1 ] || { echo "expected one A record for $HOST, found $count" >&2; exit 1; }
id="$(printf '%s' "$rec" | json 'print(d["result"][0]["id"])')"
cur="$(printf '%s' "$rec" | json 'print(d["result"][0]["content"])')"
proxied="$(printf '%s' "$rec" | json 'print(str(d["result"][0].get("proxied", False)).lower())')"

echo "A $HOST: $cur (proxied: $proxied) -> $TO (proxied: false)"
if [ "$cur" = "$TO" ] && [ "$proxied" = false ]; then
  echo "already pointing there; nothing to do"
  exit 0
fi
if [ "$APPLY" != 1 ]; then
  echo "dry run: nothing changed (rollback value: --to $cur)"
  exit 0
fi
cf -X PATCH "$API/zones/$ZONE/dns_records/$id" --data "{\"content\":\"$TO\",\"proxied\":false}" >/dev/null
echo "updated; rollback: $0 --to $cur --apply"
