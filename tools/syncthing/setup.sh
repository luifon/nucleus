#!/usr/bin/env bash
# Set up Syncthing for the ADR-047 vault sync on this machine (the homelab or
# the Mac): the vault folder and the news widget's feed folder, shared with
# one peer, over the tailnet only.
#
# What it configures, through Syncthing's REST API on loopback:
#   - the GUI/API on 127.0.0.1:8384 only;
#   - listening on this machine's tailnet address only (tcp://<ip>:22000),
#     no global or local discovery, no relays, no NAT traversal, no usage
#     reporting: peers are reached at their tailnet address, nothing leaves
#     the tailnet;
#   - the peer device, at its tailnet address, no auto-accepted folders, no
#     introducer;
#   - the vault folder (id nucleus-vault) at the vault path, send-receive,
#     with a trash-can version history of 30 days; BEFORE it is shared,
#     `nucleus vault-sync stignore` writes the credential block into the
#     vault's .stignore, so a credential note never leaves this machine;
#   - the news feed folder (id nucleus-news-feed): news-fetcher on the
#     homelab writes it, the notch widget on the Mac reads it and writes its
#     votes back.
# Then it prints this machine's device ID (for the peer's run) and the API
# key for NUCLEUS_SYNCTHING_API_KEY in .env.
#
# Syncthing itself is installed and started by the operator first:
#   Linux: the distribution's syncthing package; then
#          systemctl --user enable --now syncthing.service   (linger on)
#   macOS: brew install syncthing && brew services start syncthing
#
# A DRY RUN unless --apply: it prints every API call (method, path, body).
#
# Usage:
#   ./tools/syncthing/setup.sh --tailnet-ip <this machine's 100.x> \
#       --peer-name <name> --peer-id <peer device ID> --peer-ip <peer's 100.x> \
#       [--vault <path>] [--feed-dir <path>] [--apply]
#
# --vault defaults to [obsidian] vault_path (~/Documents/Obsidian);
# --feed-dir to ~/nucleus-news-feed (outside ~/Sync). Run it on both machines, each
# naming the other. Rollback: remove the folders and the device in the
# Syncthing GUI (or DELETE /rest/config/folders/<id>); the files stay.
#
# Environment: SYNCTHING_URL (default http://127.0.0.1:8384),
# SYNCTHING_API_KEY (default: NUCLEUS_SYNCTHING_API_KEY from .env, then the
# apikey in Syncthing's config.xml), NUCLEUS_BIN (default
# <root>/target/release/nucleus).

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
if [ -f "$ROOT/.env" ]; then set -a; . "$ROOT/.env"; set +a; fi

URL="${SYNCTHING_URL:-http://127.0.0.1:8384}"
NUCLEUS_BIN="${NUCLEUS_BIN:-$ROOT/target/release/nucleus}"
APPLY=0 TAILNET_IP="" PEER_NAME="" PEER_ID="" PEER_IP=""
VAULT="${HOME}/Documents/Obsidian"
# Outside ~/Sync, Syncthing's default folder: a shared folder nested in
# another is synced twice (review L14).
FEED="${HOME}/nucleus-news-feed"

while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --tailnet-ip) TAILNET_IP="${2:?}"; shift ;;
    --peer-name) PEER_NAME="${2:?}"; shift ;;
    --peer-id) PEER_ID="${2:?}"; shift ;;
    --peer-ip) PEER_IP="${2:?}"; shift ;;
    --vault) VAULT="${2:?}"; shift ;;
    --feed-dir) FEED="${2:?}"; shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

tailnet() { [[ "$1" =~ ^100\.([0-9]+)\.[0-9]+\.[0-9]+$ ]] && [ "${BASH_REMATCH[1]}" -ge 64 ] && [ "${BASH_REMATCH[1]}" -le 127 ]; }
# The option names are written out: ${v,,} needs bash 4 (macOS has 3.2).
tailnet "$TAILNET_IP" || { echo "--tailnet-ip must be a tailnet address (100.64.0.0/10), got '$TAILNET_IP'" >&2; exit 2; }
tailnet "$PEER_IP" || { echo "--peer-ip must be a tailnet address (100.64.0.0/10), got '$PEER_IP'" >&2; exit 2; }
[[ "$PEER_ID" =~ ^[A-Z2-7]{7}(-[A-Z2-7]{7}){7}$ ]] || { echo "--peer-id must be a Syncthing device ID (8 groups of 7)" >&2; exit 2; }
[[ "$PEER_NAME" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "--peer-name: letters, digits, . _ - only" >&2; exit 2; }
case "$URL" in http://127.0.0.1:*|http://localhost:*|http://\[::1\]:*) ;; *) echo "SYNCTHING_URL must be on loopback" >&2; exit 2 ;; esac

api_key() {
  [ -n "${SYNCTHING_API_KEY:-}" ] && { echo "$SYNCTHING_API_KEY"; return; }
  [ -n "${NUCLEUS_SYNCTHING_API_KEY:-}" ] && { echo "$NUCLEUS_SYNCTHING_API_KEY"; return; }
  local f
  for f in "$HOME/.local/state/syncthing/config.xml" "$HOME/.config/syncthing/config.xml" \
           "$HOME/Library/Application Support/Syncthing/config.xml"; do
    if [ -f "$f" ]; then sed -n 's:.*<apikey>\(.*\)</apikey>.*:\1:p' "$f" | head -1; return; fi
  done
}
KEY="$(api_key)"
if [ -z "$KEY" ] && [ "$APPLY" = 1 ]; then
  echo "no API key: start Syncthing once (it writes config.xml) or set SYNCTHING_API_KEY" >&2; exit 1
fi

# One API call: printed always, sent only with --apply.
call() {  # <method> <path> [json body]
  local method="$1" path="$2" body="${3:-}"
  printf '+ %s %s%s\n' "$method" "$path" "${body:+ $body}"
  [ "$APPLY" = 1 ] || return 0
  local args=(-fsS -X "$method" --noproxy '*')
  [ -n "$body" ] && args+=(-H "Content-Type: application/json" --data "$body")
  # The key reaches curl on stdin (a config line), never in its argv, which
  # other local users can read (review L9).
  printf 'header = "X-API-Key: %s"\n' "$KEY" | curl -K - "${args[@]}" "$URL$path"
}

json_str() { printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'; }

echo "Syncthing setup for the ADR-047 vault sync — $( [ "$APPLY" = 1 ] && echo APPLY || echo 'dry run: nothing is changed' )"
MY_ID="(this machine's device ID)"
if [ "$APPLY" = 1 ]; then
  MY_ID="$(call GET /rest/system/status | sed -n 's/.*"myID"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)"
  [ -n "$MY_ID" ] || { echo "could not read this machine's device ID from $URL" >&2; exit 1; }
fi

# GUI and API on loopback only; nothing outside the tailnet.
call PATCH /rest/config/gui '{"address":"127.0.0.1:8384"}'
call PATCH /rest/config/options "{\"listenAddresses\":[\"tcp://$TAILNET_IP:22000\",\"quic://$TAILNET_IP:22000\"],\"globalAnnounceEnabled\":false,\"localAnnounceEnabled\":false,\"relaysEnabled\":false,\"natEnabled\":false,\"urAccepted\":-1,\"crashReportingEnabled\":false,\"autoUpgradeIntervalH\":0}"

# The peer, at its tailnet address only.
call PUT "/rest/config/devices/$PEER_ID" "{\"deviceID\":\"$PEER_ID\",\"name\":\"$(json_str "$PEER_NAME")\",\"addresses\":[\"tcp://$PEER_IP:22000\",\"quic://$PEER_IP:22000\"],\"autoAcceptFolders\":false,\"introducer\":false}"

# Credential notes stay out of the sync: the .stignore block first.
printf '+ %s vault-sync stignore\n' "$NUCLEUS_BIN"
if [ "$APPLY" = 1 ]; then
  [ -d "$VAULT" ] || { echo "the vault $VAULT does not exist" >&2; exit 1; }
  "$NUCLEUS_BIN" vault-sync stignore
  grep -q "BEGIN nucleus vault-sync" "$VAULT/.stignore" || { echo "$VAULT/.stignore has no credential block; not sharing the vault" >&2; exit 1; }
fi

folder() {  # <id> <label> <path>
  local devs="[{\"deviceID\":\"$PEER_ID\"}]"
  [ "$APPLY" = 1 ] && devs="[{\"deviceID\":\"$MY_ID\"},{\"deviceID\":\"$PEER_ID\"}]"
  call PUT "/rest/config/folders/$1" "{\"id\":\"$1\",\"label\":\"$2\",\"path\":\"$(json_str "$3")\",\"type\":\"sendreceive\",\"devices\":$devs,\"fsWatcherEnabled\":true,\"rescanIntervalS\":3600,\"versioning\":{\"type\":\"trashcan\",\"params\":{\"cleanoutDays\":\"30\"}}}"
}
[ "$APPLY" = 1 ] && mkdir -p "$FEED"
folder nucleus-vault "Obsidian vault (Nucleus)" "$VAULT"
folder nucleus-news-feed "Nucleus news feed" "$FEED"

cat <<EOF

This machine's device ID (give it to the peer's run):  $MY_ID
Put the API key in .env as NUCLEUS_SYNCTHING_API_KEY (it is in Syncthing's
config.xml; GUI → Settings → API Key), and in nucleus.toml set
[vault_sync] enabled = true, folder_id = "nucleus-vault" and the peer under
[[vault_sync.peers]] (tools/deploy/nucleus.*.toml.example).
The tailnet policy must allow TCP and UDP 22000 between the two machines
(docs/ADR-047-implementation-notes.md, "Tailnet policy").
EOF
[ "$APPLY" = 1 ] || echo "dry run: nothing changed"
