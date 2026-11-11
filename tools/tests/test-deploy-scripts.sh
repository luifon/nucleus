#!/usr/bin/env bash
# Tests for the ADR-047 deployment scripts: tools/systemd/install.sh and
# check.sh, the role filter of tools/launchd/install.sh, tools/caddy/install.sh
# and dns-point.sh, tools/cloudflared/remove-route.sh,
# tools/deploy/setup-signer-user.sh and tools/syncthing/setup.sh.
#
# Every script runs from a copy of the repository in a temporary directory,
# with a fake HOME and fakes for systemctl, loginctl, launchctl, curl, sudo,
# tailscale and the nucleus binary first on PATH. Nothing real is installed,
# started or sent.
# Usage: ./tools/tests/test-deploy-scripts.sh

# shellcheck source=tools/tests/lib.sh
. "$(dirname "$0")/lib.sh"

new_box() {
  [ -n "${BOX:-}" ] && rm -rf "$BOX"
  BOX="$(mktemp -d "${TMPDIR:-/tmp}/nucleus-deploy-test.XXXXXX")"
  BOX="$(cd "$BOX" && pwd -P)"
  trap 'rm -rf "$BOX"' EXIT
  R="$BOX/repo"; H="$BOX/home"; B="$BOX/bin"; L="$BOX/log"; S="$BOX/state"
  mkdir -p "$R/tools" "$H" "$B" "$L" "$S"
  for d in systemd launchd caddy cloudflared deploy syncthing; do
    cp -R "$REAL_REPO/tools/$d" "$R/tools/$d"
  done
  cp "$REAL_REPO/tools/jobs.toml" "$R/tools/jobs.toml"
  rm -f "$R/.env"

  cat > "$B/systemctl" <<'EOF'
#!/usr/bin/env bash
# Fake systemctl: logs calls; `show <unit> -p <P> --value` answers from
# $FAKE_STATE/<unit>.<P> (default: ActiveState=active, Result=success,
# LoadState=loaded).
echo "systemctl $*" >> "$FAKE_LOG/systemctl.log"
args=("$@"); [ "${args[0]}" = --user ] && args=("${args[@]:1}")
if [ "${args[0]}" = show ]; then
  unit="${args[1]}" prop="${args[3]}"
  f="$FAKE_STATE/$unit.$prop"
  if [ -f "$f" ]; then cat "$f"; else
    case "$prop" in ActiveState) echo active ;; Result) echo success ;; LoadState) echo loaded ;; UnitFileState) echo enabled ;; esac
  fi
fi
exit 0
EOF
  cat > "$B/loginctl" <<'EOF'
#!/usr/bin/env bash
echo "${FAKE_LINGER:-yes}"
EOF
  cat > "$B/launchctl" <<'EOF'
#!/usr/bin/env bash
echo "launchctl $*" >> "$FAKE_LOG/launchctl.log"
exit 0
EOF
  cat > "$B/sudo" <<'EOF'
#!/usr/bin/env bash
echo "sudo $*" >> "$FAKE_LOG/sudo.log"
exit 0
EOF
  cat > "$B/curl" <<'EOF'
#!/usr/bin/env bash
# Fake curl: logs the method, URL and body; answers GETs from $FAKE_CURL_<n>.
echo "curl $*" >> "$FAKE_LOG/curl.log"
for a in "$@"; do last="$a"; done
# A -K - config on stdin (headers with secrets) is logged apart from argv.
case " $* " in *" -K - "*) cat >> "$FAKE_LOG/curl-stdin.log" ;; esac
case "$last" in
  *dns_records\?type=AAAA*) if [ -n "${FAKE_AAAA:-}" ]; then echo '{"result":[{"id":"r6"}]}'; else echo '{"result":[]}'; fi ;;
  */rest/system/status) echo '{"myID":"BBBBBBB-BBBBBBB-BBBBBBB-BBBBBBB-BBBBBBB-BBBBBBB-BBBBBBB-BBBBBBB"}' ;;
  *zones\?name=*) echo '{"result":[{"id":"zone1"}]}' ;;
  *dns_records\?type=A*) echo '{"result":[{"id":"rec1","content":"100.64.0.10","proxied":false}]}' ;;
esac
exit 0
EOF
  cat > "$B/nucleus" <<'EOF'
#!/usr/bin/env bash
# Fake nucleus: `vault-sync stignore` writes the block into $FAKE_VAULT;
# `deploy move live` exits $FAKE_LIVE (default 0: live).
echo "nucleus $*" >> "$FAKE_LOG/nucleus.log"
if [ "$1 $2 $3" = "deploy move live" ]; then exit "${FAKE_LIVE:-0}"; fi
if [ "$1 $2" = "vault-sync stignore" ]; then
  printf '// BEGIN nucleus vault-sync\n(?i)passwords\n// END nucleus vault-sync\n' >> "$FAKE_VAULT/.stignore"
fi
EOF
  cat > "$B/tailscale" <<'EOF'
#!/usr/bin/env bash
if [ "$1 $2" = "status --json" ]; then
  echo '{"Self":{"TailscaleIPs":["100.64.0.20"]},"Peer":{"k":{"TailscaleIPs":["100.64.0.10"]}}}'
  exit 0
fi
echo 100.64.0.20
EOF
  chmod +x "$B"/*
}

# run <script relative to repo> [args]  → OUT, RC
run() {
  local script="$R/$1"; shift
  case "$script" in "$REAL_REPO"/*) echo "ABORT: $script is in the real checkout" >&2; exit 99 ;; esac
  OUT="$(env -i HOME="$H" PATH="$B:/usr/bin:/bin" TMPDIR="$BOX" \
    FAKE_LOG="$L" FAKE_STATE="$S" FAKE_VAULT="$H/vault" FAKE_LINGER="${FAKE_LINGER:-yes}" \
    FAKE_LIVE="${FAKE_LIVE:-0}" FAKE_AAAA="${FAKE_AAAA:-}" NUCLEUS_BIN="$B/nucleus" \
    XDG_CONFIG_HOME="$H/.config" NUCLEUS_TZ=Etc/UTC ${EXTRA_ENV:-} \
    bash "$script" "$@" 2>&1)"
  RC=$?
}
logf() { cat "$L/$1.log" 2>/dev/null; }

UNITS=".config/systemd/user"

# ── systemd install ────────────────────────────────────────────────────────
test_case "systemd install, role control: control jobs installed with \$HOME and TZ, node jobs not"
new_box
printf 'NUCLEUS_MACHINE_ROLE=control\n' > "$R/.env"
run tools/systemd/install.sh
assert_eq "$RC" 0
assert_eq "$(ls "$H/$UNITS/nucleus-reminders-tick.timer" 2>/dev/null)" "$H/$UNITS/nucleus-reminders-tick.timer"
[ -f "$H/$UNITS/nucleus-whatsapp.service" ] || fail_test "whatsapp unit missing"
[ -f "$H/$UNITS/nucleus-node.service" ] && fail_test "the node daemon is a node job"
assert_contains "$(cat "$H/$UNITS/nucleus-distiller.timer")" "OnCalendar=*-*-* 04:00:00 Etc/UTC"
assert_contains "$(cat "$H/$UNITS/nucleus-discord.service")" "ExecStart=$H/Development/nucleus/target/release/nucleus discord"
assert_not_contains "$(cat "$H/$UNITS"/*)" "__USER_HOME__"
assert_contains "$(logf systemctl)" "--user enable nucleus-reminders-tick.timer"
assert_contains "$(logf systemctl)" "--user restart nucleus-discord.service"
assert_not_contains "$(logf systemctl)" "enable nucleus-reminders-tick.service"
[ -f "$H/$UNITS/nucleus-backup-offsite.service" ] && fail_test "a system unit template was installed as a user unit"

test_case "systemd install: switching to role node removes the control jobs; dry run changes nothing"
printf 'NUCLEUS_MACHINE_ROLE=node\n' > "$R/.env"
before="$(ls "$H/$UNITS")"
run tools/systemd/install.sh --dry-run
assert_eq "$RC" 0
assert_eq "$(ls "$H/$UNITS")" "$before"
assert_contains "$OUT" "removing nucleus-discord (not a job of role node"
assert_contains "$OUT" "would install nucleus-node"
run tools/systemd/install.sh
[ -f "$H/$UNITS/nucleus-discord.service" ] && fail_test "discord left on a node"
[ -f "$H/$UNITS/nucleus-node.service" ] || fail_test "node daemon missing"
[ -f "$H/$UNITS/nucleus-backup.timer" ] || fail_test "backup runs on both roles"
assert_contains "$(logf systemctl)" "--user disable --now nucleus-discord.service"

test_case "systemd install warns when linger is off"
new_box
FAKE_LINGER=no run tools/systemd/install.sh --no-start
assert_eq "$RC" 0
assert_contains "$OUT" "loginctl enable-linger"
assert_not_contains "$(logf systemctl)" " start "

test_case "systemd install --dry-run creates nothing (review L7)"
new_box
run tools/systemd/install.sh --dry-run
assert_eq "$RC" 0
[ -e "$H/.config/systemd" ] && fail_test "the dry run created the units directory"

test_case "systemd install, role control before the import: control jobs standby, both-role jobs enabled (review H4)"
new_box
printf 'NUCLEUS_MACHINE_ROLE=control\n' > "$R/.env"
FAKE_LIVE=1 run tools/systemd/install.sh --dry-run
assert_contains "$OUT" "would install nucleus-discord (standby: not enabled)"
FAKE_LIVE=1 run tools/systemd/install.sh
assert_eq "$RC" 0
assert_contains "$OUT" "standby nucleus-discord"
[ -f "$H/$UNITS/nucleus-discord.service" ] || fail_test "the unit file is installed"
assert_not_contains "$(logf systemctl)" "enable nucleus-discord"
assert_not_contains "$(logf systemctl)" "restart nucleus-discord"
assert_not_contains "$(logf systemctl)" "enable nucleus-reminders-tick"
assert_contains "$(logf systemctl)" "--user disable --now nucleus-discord.service"
assert_contains "$(logf systemctl)" "--user enable nucleus-backup.timer"
assert_contains "$(logf systemctl)" "--user enable nucleus-generations-supervisor.timer"
# check.sh: a unit in standby is a warning, not a failure.
echo disabled > "$S/nucleus-discord.service.UnitFileState"
echo inactive > "$S/nucleus-discord.service.ActiveState"
run tools/systemd/check.sh
assert_contains "$OUT" "WARN  nucleus-discord — installed, not enabled"
assert_not_contains "$OUT" "FAIL  nucleus-discord"
# --first-control-plane enables them (a control plane without a move).
: > "$L/systemctl.log"
FAKE_LIVE=1 run tools/systemd/install.sh --first-control-plane
assert_contains "$(logf systemctl)" "--user enable nucleus-discord.service"
# After the import (live) they are enabled.
: > "$L/systemctl.log"
FAKE_LIVE=0 run tools/systemd/install.sh
assert_contains "$(logf systemctl)" "--user enable nucleus-discord.service"

# ── systemd check ──────────────────────────────────────────────────────────
test_case "systemd check: everything up passes; --alert stays silent and exits 1"
new_box
printf 'NUCLEUS_MACHINE_ROLE=control\n' > "$R/.env"
run tools/systemd/install.sh
run tools/systemd/check.sh
assert_eq "$RC" 0
assert_contains "$OUT" "PASS  nucleus-whatsapp — running"
assert_contains "$OUT" "PASS  nucleus-reminders-tick — timer active"
run tools/systemd/check.sh --alert
assert_eq "$RC" 1
assert_eq "$OUT" ""

test_case "systemd check: a stopped bot and a failed tick fail; --alert fires with the evidence"
echo failed > "$S/nucleus-whatsapp.service.ActiveState"
echo exit-code > "$S/nucleus-work-tick.service.Result"
echo inactive > "$S/nucleus-caddy.service.ActiveState"
run tools/systemd/check.sh --since 123
assert_eq "$RC" 1
assert_contains "$OUT" "FAIL  nucleus-whatsapp — failed"
assert_contains "$OUT" "FAIL  nucleus-work-tick — last run failed"
assert_contains "$OUT" "FAIL  nucleus-caddy.service — inactive"
run tools/systemd/check.sh --alert
assert_eq "$RC" 0
assert_matches "$OUT" '^\{"context":"homelab services: .*nucleus-whatsapp.*\}$'

# ── launchd role filter ────────────────────────────────────────────────────
test_case "launchd install, role node: node jobs only; installed control plists removed"
new_box
mkdir -p "$H/Library/LaunchAgents"
echo '<plist/>' > "$H/Library/LaunchAgents/dev.nucleus.discord.plist"
printf 'NUCLEUS_MACHINE_ROLE=node\n' > "$R/.env"
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0
assert_contains "$OUT" "removing dev.nucleus.discord (not a job of role node"
assert_contains "$OUT" "would install dev.nucleus.node"
assert_not_contains "$OUT" "would install dev.nucleus.whatsapp"
[ -f "$H/Library/LaunchAgents/dev.nucleus.discord.plist" ] || fail_test "dry run removed a plist"
run tools/launchd/install.sh vault
assert_eq "$RC" 0
[ -f "$H/Library/LaunchAgents/dev.nucleus.vault-sync.plist" ] || fail_test "vault-sync not installed"
[ -f "$H/Library/LaunchAgents/dev.nucleus.vault-check.plist" ] && fail_test "vault-check is a control job"
assert_not_contains "$(cat "$H/Library/LaunchAgents/dev.nucleus.vault-sync.plist")" "__USER_HOME__"

test_case "launchd install, role control before the import: control jobs written but disabled (review H4)"
new_box
printf 'NUCLEUS_MACHINE_ROLE=control\n' > "$R/.env"
FAKE_LIVE=1 run tools/launchd/install.sh discord
assert_eq "$RC" 0
[ -f "$H/Library/LaunchAgents/dev.nucleus.discord.plist" ] || fail_test "plist not written"
assert_contains "$(logf launchctl)" "disable gui/$(id -u)/dev.nucleus.discord"
assert_not_contains "$(logf launchctl)" "bootstrap"
assert_contains "$OUT" "standby dev.nucleus.discord"

test_case "launchd --dry-run lists the Caddy removal on a node and changes nothing (review L6)"
new_box
mkdir -p "$H/.local/bin" && printf '#!/bin/sh\n' > "$H/.local/bin/caddy" && chmod +x "$H/.local/bin/caddy"
printf 'NUCLEUS_MACHINE_ROLE=node\nCF_API_TOKEN=t0ken\nNUCLEUS_PUBLIC_URL=https://nucleus.example.com\n' > "$R/.env"
echo old > "$R/tools/caddy/Caddyfile"
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0
assert_contains "$OUT" "would delete $R/tools/caddy/Caddyfile"
assert_contains "$OUT" "would install the log-rotation policy"
assert_eq "$(cat "$R/tools/caddy/Caddyfile")" old
[ -e "$H/Library/LaunchAgents" ] && fail_test "the dry run created LaunchAgents"
assert_eq "$(logf sudo)" ""

# ── caddy ─────────────────────────────────────────────────────────────────
test_case "caddy on a node with nothing else to serve: exit 3, no Caddyfile"
new_box
printf 'NUCLEUS_MACHINE_ROLE=node\nNUCLEUS_PUBLIC_URL=https://nucleus.example.com\nCF_API_TOKEN=t0ken\n' > "$R/.env"
run tools/caddy/install.sh
assert_eq "$RC" 3
[ -f "$R/tools/caddy/Caddyfile" ] && fail_test "a Caddyfile was written"

test_case "caddy on the Linux control plane: Caddyfile on the tailnet address, unit, no token in the workspace"
printf 'NUCLEUS_MACHINE_ROLE=control\nNUCLEUS_PUBLIC_URL=https://nucleus.example.com\nCF_API_TOKEN=t0ken\n' > "$R/.env"
EXTRA_ENV="NUCLEUS_TAILNET_IP=100.64.0.20" run tools/caddy/install.sh
assert_eq "$RC" 0
assert_contains "$(cat "$R/tools/caddy/Caddyfile")" "bind 100.64.0.20"
assert_contains "$(cat "$R/tools/caddy/Caddyfile")" "nucleus.example.com {"
assert_not_contains "$(cat "$R/tools/caddy/Caddyfile" "$R/tools/caddy/nucleus-caddy.service")" "t0ken"
[ -e "$R/tools/caddy/caddy.env" ] && fail_test "review L8: the token was written into the workspace"
assert_not_contains "$OUT" "t0ken"
assert_contains "$OUT" "sudo systemctl enable nucleus-caddy.service"
assert_eq "$(logf sudo)" "" "nothing ran with sudo without --apply"

test_case "caddy --dry-run lists the deletion and changes nothing (review L6)"
printf 'NUCLEUS_MACHINE_ROLE=node\nNUCLEUS_PUBLIC_URL=https://nucleus.example.com\nCF_API_TOKEN=t0ken\n' > "$R/.env"
run tools/caddy/install.sh --dry-run
assert_eq "$RC" 3
assert_contains "$OUT" "would delete $R/tools/caddy/Caddyfile"
[ -f "$R/tools/caddy/Caddyfile" ] || fail_test "the dry run deleted the Caddyfile"

test_case "dns-point refuses a public address and makes no change in a dry run"
printf 'NUCLEUS_PUBLIC_URL=https://nucleus.example.com\nCF_API_TOKEN=t0ken\n' > "$R/.env"
run tools/caddy/dns-point.sh --to 203.0.113.5
assert_eq "$RC" 2
assert_contains "$OUT" "not a tailnet address"
run tools/caddy/dns-point.sh --to 100.64.0.20
assert_eq "$RC" 0
assert_contains "$OUT" "100.64.0.10 (proxied: false) -> 100.64.0.20"
assert_not_contains "$(logf curl)" "PATCH"
run tools/caddy/dns-point.sh --to 100.64.0.20 --apply
assert_contains "$(logf curl)" "-X PATCH"
assert_contains "$OUT" "rollback: "
assert_not_contains "$(logf curl)" "t0ken"
assert_contains "$(logf curl-stdin)" "Authorization: Bearer t0ken"

test_case "dns-point refuses a CGNAT address that is no device of the tailnet, and an existing AAAA record (review L10)"
run tools/caddy/dns-point.sh --to 100.64.0.99
assert_eq "$RC" 2
assert_contains "$OUT" "not a device of this tailnet"
FAKE_AAAA=1 run tools/caddy/dns-point.sh --to 100.64.0.20 --apply
assert_eq "$RC" 1
assert_contains "$OUT" "AAAA"

# ── cloudflared ────────────────────────────────────────────────────────────
test_case "remove-route removes only the dashboard's rule"
new_box
cat > "$H/config.yml" <<'EOF'
tunnel: x
ingress:
  - hostname: other.example.com
    service: http://localhost:4000
  - hostname: nucleus.example.com
    service: http://localhost:8092
  - service: http_status:404
EOF
orig="$(cat "$H/config.yml")"
run tools/cloudflared/remove-route.sh --config "$H/config.yml" --host nucleus.example.com
assert_eq "$RC" 0
assert_eq "$(cat "$H/config.yml")" "$orig" "dry run changed the file"
run tools/cloudflared/remove-route.sh --config "$H/config.yml" --host nucleus.example.com --apply
assert_eq "$RC" 0
assert_not_contains "$(cat "$H/config.yml")" "nucleus.example.com"
assert_not_contains "$(cat "$H/config.yml")" "8092"
assert_contains "$(cat "$H/config.yml")" "other.example.com"
assert_contains "$(cat "$H/config.yml")" "http_status:404"
assert_eq "$(cat "$H/config.yml.pre-adr047.bak")" "$orig"
run tools/cloudflared/remove-route.sh --config "$H/config.yml" --host nucleus.example.com --apply
assert_contains "$OUT" "nothing to remove"

# ── signer user ────────────────────────────────────────────────────────────
test_case "signer setup is a dry run by default and names its own user, never the workspace user"
new_box
run tools/deploy/setup-signer-user.sh --binary /bin/true
assert_eq "$RC" 0
assert_contains "$OUT" "dry run: nothing changed"
assert_contains "$OUT" "useradd --system"
assert_contains "$OUT" "nucleus-signer.service"
assert_contains "$OUT" "signer_client_uid = $(id -u)"
assert_eq "$(logf sudo)" "" "nothing ran"
# Review M7: a minimal .env for the signer, never a copy of the workspace's.
assert_contains "$OUT" "(only: NUCLEUS_USER_NAME NUCLEUS_WORKSPACE_ROOT NUCLEUS_TIER2_DIR NUCLEUS_TZ)"
assert_not_contains "$OUT" "$R/.env /etc/nucleus-signer/.env"
run tools/deploy/setup-signer-user.sh --binary /bin/true --user "$(id -un)"
assert_eq "$RC" 2

# ── syncthing ──────────────────────────────────────────────────────────────
ST_ARGS=(--tailnet-ip 100.64.0.20 --peer-name mac --peer-ip 100.64.0.10 --peer-id AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA)
test_case "syncthing setup: dry run sends nothing; refuses a non-tailnet address"
new_box
mkdir -p "$H/vault"
run tools/syncthing/setup.sh "${ST_ARGS[@]}" --vault "$H/vault"
assert_eq "$RC" 0
assert_contains "$OUT" '+ PATCH /rest/config/options {"listenAddresses":["tcp://100.64.0.20:22000"'
assert_contains "$OUT" '"globalAnnounceEnabled":false'
assert_contains "$OUT" '"relaysEnabled":false'
assert_contains "$OUT" "+ PUT /rest/config/folders/nucleus-vault"
assert_contains "$OUT" "\"path\":\"$H/nucleus-news-feed\""
assert_eq "$(logf curl)" ""
run tools/syncthing/setup.sh --tailnet-ip 192.168.1.5 --peer-name mac --peer-ip 100.64.0.10 --peer-id AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA
assert_eq "$RC" 2

test_case "syncthing setup --apply: the credential block is written before the vault is shared"
EXTRA_ENV="SYNCTHING_API_KEY=s3cr3tk3y NUCLEUS_BIN=$B/nucleus" run tools/syncthing/setup.sh "${ST_ARGS[@]}" --vault "$H/vault" --apply
assert_eq "$RC" 0
assert_contains "$(cat "$H/vault/.stignore")" "BEGIN nucleus vault-sync"
st_line="$(grep -n '' "$L/nucleus.log" | head -1)"
assert_contains "$st_line" "vault-sync stignore"
assert_contains "$(logf curl)" "/rest/config/folders/nucleus-vault"
assert_contains "$(logf curl)" "BBBBBBB-BBBBBBB"
assert_contains "$OUT" "This machine's device ID (give it to the peer's run):  BBBBBBB"
assert_not_contains "$(logf curl)" "s3cr3tk3y"
assert_contains "$(logf curl-stdin)" "X-API-Key: s3cr3tk3y"

finish
