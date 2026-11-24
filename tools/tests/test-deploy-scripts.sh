#!/usr/bin/env bash
# Tests for the ADR-047 deployment scripts: tools/systemd/install.sh and
# check.sh, tools/launchd/install.sh, tools/restart-bots.sh,
# tools/caddy/install.sh
# and dns-point.sh, tools/cloudflared/remove-route.sh,
# tools/deploy/setup-signer-user.sh, install-node-binary.sh and
# tools/syncthing/setup.sh.
#
# Every script runs from a copy of the repository in a temporary directory,
# with a fake HOME and fakes for systemctl, loginctl, launchctl, curl, sudo,
# tailscale and the nucleus binary first on PATH. Nothing real is installed,
# started or sent.
# Usage: ./tools/tests/test-deploy-scripts.sh

# shellcheck source=tools/tests/lib.sh
. "$(dirname "$0")/lib.sh"

# Match the other suites that need the real CLI, including private Cargo
# targets. Refuse a missing fixture once, before creating any test boxes.
NUCLEUS_TEST_REAL_BIN="${NUCLEUS_TEST_REAL_BIN:-${CARGO_TARGET_DIR:-$REAL_REPO/target}/debug/nucleus}"
[ -x "$NUCLEUS_TEST_REAL_BIN" ] || {
  echo "no built nucleus binary at $NUCLEUS_TEST_REAL_BIN (cargo build -p nucleus, or set NUCLEUS_TEST_REAL_BIN)" >&2
  exit 1
}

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
  cp "$REAL_REPO/tools/restart-bots.sh" "$R/tools/restart-bots.sh"
  cp "$REAL_REPO/agents.toml" "$R/agents.toml"
  rm -f "$R/.env"

  cat > "$B/systemctl" <<'EOF'
#!/usr/bin/env bash
# Fake systemctl: logs calls; `show <unit> -p <P> --value` answers from
# $FAKE_STATE/<unit>.<P> (default: ActiveState=active, Result=success,
# LoadState=loaded).
echo "systemctl $*" >> "$FAKE_LOG/systemctl.log"
# $FAKE_BUS_DIR set: a --user call reaches the user manager only with
# XDG_RUNTIME_DIR and DBUS_SESSION_BUS_ADDRESS pointing there (as after
# `su - <user>`, where both are unset, the real one cannot connect).
if [ "$1" = --user ] && [ -n "${FAKE_BUS_DIR:-}" ]; then
  if [ "${XDG_RUNTIME_DIR:-}" != "$FAKE_BUS_DIR" ] || [ "${DBUS_SESSION_BUS_ADDRESS:-}" != "unix:path=$FAKE_BUS_DIR/bus" ]; then
    echo "Failed to connect to bus: No medium found" >&2
    exit 1
  fi
fi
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
# Fake launchctl: logs calls; `print <domain>/<label>` succeeds (loaded) only
# for a label listed in $FAKE_LOADED; `list` shows those with a pid;
# `print-disabled` lists the labels in $FAKE_DISABLED as disabled.
echo "launchctl $*" >> "$FAKE_LOG/launchctl.log"
case "$1" in
  print) l="${2##*/}"; case " ${FAKE_LOADED:-} " in *" $l "*) exit 0 ;; *) exit 113 ;; esac ;;
  list) for l in ${FAKE_LOADED:-}; do printf '123\t0\t%s\n' "$l"; done ;;
  print-disabled)
    printf '\tdisabled services = {\n\t\t"com.example.other" => enabled\n'
    for l in ${FAKE_DISABLED:-}; do printf '\t\t"%s" => disabled\n' "$l"; done
    printf '\t}\n' ;;
esac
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
echo "nucleus $*" >> "$FAKE_LOG/nucleus.log"
# The instance's names come from the real code (core/src/instance_names.rs):
# NUCLEUS_TEST_REAL_BIN is a built nucleus binary (ADR-049 package 2).
if [ "$1 $2" = "instance names" ]; then
  [ -x "${NUCLEUS_TEST_REAL_BIN:-}" ] || { echo "the deploy tests need NUCLEUS_TEST_REAL_BIN (a built nucleus)" >&2; exit 2; }
  exec "$NUCLEUS_TEST_REAL_BIN" "$@"
fi
# ADR-049 S6: `swarm enabled` answers by $FAKE_SWARM (on: exit 0).
if [ "$1 $2" = "swarm enabled" ]; then
  [ "${FAKE_SWARM:-off}" = on ] && { echo "swarm: on"; exit 0; }
  echo "swarm: off"; exit 1
fi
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
    FAKE_LIVE="${FAKE_LIVE:-0}" FAKE_SWARM="${FAKE_SWARM:-off}" FAKE_AAAA="${FAKE_AAAA:-}" FAKE_LOADED="${FAKE_LOADED:-}" FAKE_DISABLED="${FAKE_DISABLED:-}" \
    NUCLEUS_BIN="$B/nucleus" NUCLEUS_USER_RUNTIME_BASE="$BOX/run-user" FAKE_BUS_DIR="${FAKE_BUS_DIR:-}" \
    NUCLEUS_TEST_REAL_BIN="${NUCLEUS_TEST_REAL_BIN:-}" NUCLEUS_FAKE_SYSROOT="$BOX/sys" \
    XDG_CONFIG_HOME="$H/.config" NUCLEUS_TZ=Etc/UTC ${EXTRA_ENV:-} \
    bash "$script" "$@" 2>&1)"
  RC=$?
}
logf() { cat "$L/$1.log" 2>/dev/null; }

UNITS=".config/systemd/user"

# S8 fix round: old fixed-role environments must refuse before any job changes.
for role in control node; do
  for installer in launchd systemd; do
    test_case "$installer refuses obsolete role $role from the workspace"
    new_box
    echo "NUCLEUS_MACHINE_ROLE=$role" > "$R/.env"
    run "tools/$installer/install.sh" --dry-run
    assert_eq "$RC" 2
    assert_contains "$OUT" "LegacyMachineRole"
    assert_contains "$OUT" "NUCLEUS_MACHINE_ROLE is no longer used"
    [ -e "$H/Library/LaunchAgents" ] && fail_test "changed jobs before refusal"
    [ -e "$H/.config/systemd" ] && fail_test "changed jobs before refusal"
    test_case "$installer refuses obsolete role $role from the environment"
    new_box
    EXTRA_ENV="NUCLEUS_MACHINE_ROLE=$role" run "tools/$installer/install.sh" --dry-run
    assert_eq "$RC" 2
    assert_contains "$OUT" "LegacyMachineRole"
  done
done

for role in control node; do
  test_case "real Rust start refuses legacy environment role $role before dispatch"
  new_box
  printf 'exec "$NUCLEUS_TEST_REAL_BIN" --help\n' > "$R/start.sh"
  EXTRA_ENV="NUCLEUS_MACHINE_ROLE=$role" run start.sh
  [ "$RC" != 0 ] || fail_test "the start accepted an obsolete role"
  assert_contains "$OUT" "LegacyMachineRole"
  test_case "real Rust start refuses legacy workspace role $role"
  printf 'NUCLEUS_MACHINE_ROLE=%s\n' "$role" > "$R/.env"
  EXTRA_ENV="NUCLEUS_WORKSPACE_ROOT=$R" run start.sh
  [ "$RC" != 0 ] || fail_test "the start accepted an obsolete workspace role"
  assert_contains "$OUT" "LegacyMachineRole"
done
test_case "real Rust start with the role unset retains its behavior"
new_box
printf 'exec "$NUCLEUS_TEST_REAL_BIN" --help\n' > "$R/start.sh"
run start.sh
assert_eq "$RC" 0
assert_contains "$OUT" "Usage: nucleus"

# ── systemd install ────────────────────────────────────────────────────────
# A binary that exists on Linux (/bin/true) and macOS (/usr/bin/true).
TRUE_BIN="$(type -P true)"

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

test_case "systemd install from a checkout outside the home: every path is that checkout"
new_box
mv "$R" "$BOX/srv-nucleus"; R="$BOX/srv-nucleus"
printf '' > "$R/.env"
run tools/systemd/install.sh
assert_eq "$RC" 0
assert_contains "$OUT" "workspace: $R;"
assert_contains "$(cat "$H/$UNITS/nucleus-vault-sync.service")" "WorkingDirectory=$R"
assert_contains "$(cat "$H/$UNITS/nucleus-generations-supervisor.service")" "root=\\\"$R\\\""
assert_contains "$(cat "$H/$UNITS/nucleus-whatsapp.service")" "Environment=NUCLEUS_WORKSPACE_ROOT=$R"
# Only PATH and the claude binary live under the home.
assert_eq "$(grep -h "$H/" "$H/$UNITS"/* | grep -v -e '^Environment=PATH=' -e '^Environment=NUCLEUS_CLAUDE_BIN=')" ""
assert_not_contains "$(cat "$H/$UNITS"/*)" "__WORKSPACE_ROOT__"

test_case "systemd install refuses an .env whose NUCLEUS_WORKSPACE_ROOT is another checkout"
new_box
printf 'NUCLEUS_WORKSPACE_ROOT=%s\n' "$H/Development/nucleus" > "$R/.env"
run tools/systemd/install.sh
assert_eq "$RC" 2
assert_contains "$OUT" "NUCLEUS_WORKSPACE_ROOT=$H/Development/nucleus, but this script runs from the checkout $R"
[ -e "$H/$UNITS" ] && fail_test "units written"
printf 'NUCLEUS_WORKSPACE_ROOT=%s\n' "$R" > "$R/.env"
run tools/systemd/install.sh
assert_eq "$RC" 0

test_case "systemd install from \`su - <user>\`: finds the user bus in /run/user/<uid>"
new_box
printf '' > "$R/.env"
bus="$BOX/run-user/$(id -u)"; mkdir -p "$bus"; : > "$bus/bus"
FAKE_BUS_DIR="$bus" run tools/systemd/install.sh
assert_eq "$RC" 0
assert_contains "$(logf systemctl)" "--user enable nucleus-reminders-tick.timer"
FAKE_BUS_DIR="$bus" run tools/systemd/check.sh
assert_eq "$RC" 0
assert_contains "$OUT" "PASS  nucleus-whatsapp — running"

test_case "systemd install without a user bus stops before changing anything; check reports one FAIL"
new_box
printf '' > "$R/.env"
FAKE_BUS_DIR="$BOX/run-user/$(id -u)" run tools/systemd/install.sh
assert_eq "$RC" 1
assert_contains "$OUT" "cannot reach the user's systemd manager (no user bus"
assert_contains "$OUT" "nothing changed"
assert_not_contains "$OUT" "installed nucleus-"
[ -e "$H/$UNITS" ] && fail_test "units written without a user bus"
assert_not_contains "$(logf systemctl)" "enable"
FAKE_BUS_DIR="$BOX/run-user/$(id -u)" run tools/systemd/install.sh --dry-run
assert_eq "$RC" 1
FAKE_BUS_DIR="$BOX/run-user/$(id -u)" run tools/systemd/install.sh --uninstall
assert_eq "$RC" 1
# check.sh, with units installed earlier (copied in by hand here).
mkdir -p "$H/$UNITS"
cp "$R/tools/systemd/nucleus-discord.service.example" "$H/$UNITS/nucleus-discord.service"
cp "$R/tools/systemd/nucleus-backup.service.example" "$H/$UNITS/nucleus-backup.service"
cp "$R/tools/systemd/nucleus-backup.timer.example" "$H/$UNITS/nucleus-backup.timer"
FAKE_BUS_DIR="$BOX/run-user/$(id -u)" FAKE_LIVE=3 run tools/systemd/check.sh
assert_eq "$RC" 1
assert_contains "$OUT" "FAIL  cannot read the user units (no user bus"
assert_eq "$(printf '%s\n' "$OUT" | grep -c 'FAIL')" 1
assert_not_contains "$OUT" "two control planes"
assert_not_contains "$OUT" "nucleus-discord"
FAKE_BUS_DIR="$BOX/run-user/$(id -u)" run tools/systemd/check.sh --alert
assert_eq "$RC" 0
assert_contains "$OUT" "cannot read the user units"

# ── systemd check ──────────────────────────────────────────────────────────
test_case "systemd check: everything up passes; --alert stays silent and exits 1"
new_box
printf '' > "$R/.env"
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
echo inactive > "$S/caddy.service.ActiveState"
run tools/systemd/check.sh --since 123
assert_eq "$RC" 1
assert_contains "$OUT" "FAIL  nucleus-whatsapp — failed"
assert_contains "$OUT" "FAIL  nucleus-work-tick — last run failed"
assert_contains "$OUT" "FAIL  caddy.service — inactive"
run tools/systemd/check.sh --alert
assert_eq "$RC" 0
assert_matches "$OUT" '^\{"context":"homelab services: .*nucleus-whatsapp.*\}$'

# ── ADR-049 S6: [swarm] enabled ────────────────────────────────────────────
test_case "systemd installs every supported job without reading deployment state"
new_box
printf '' > "$R/.env"
export FAKE_SWARM=on FAKE_LIVE=7   # a state that cannot be read: not asked
run tools/systemd/install.sh
assert_eq "$RC" 0
assert_contains "$OUT" "every job"
for u in nucleus-discord.service nucleus-whatsapp.service nucleus-reminders-tick.timer nucleus-node.service nucleus-backup.timer nucleus-swarm-clone.service; do
  [ -f "$H/$UNITS/$u" ] || fail_test "$u missing with the swarm on"
done
assert_contains "$(logf systemctl)" "--user enable nucleus-reminders-tick.timer"
assert_contains "$(logf systemctl)" "--user restart nucleus-discord.service"
assert_not_contains "$(logf nucleus)" "deploy move live"
assert_contains "$(cat "$H/$UNITS/nucleus-reminders-tick.service")" "nucleus-swarm: control"
assert_contains "$(cat "$H/$UNITS/nucleus-backup.service")" "nucleus-swarm: every-node"
unset FAKE_SWARM FAKE_LIVE

test_case "launchd installs every supported job without reading deployment state"
new_box
printf '' > "$R/.env"
export FAKE_SWARM=on FAKE_LIVE=3
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0
assert_contains "$OUT" "would install dev.nucleus.swarm-report"
assert_not_contains "$OUT" "standby"
assert_contains "$OUT" "would install dev.nucleus.node"
assert_contains "$OUT" "would install dev.nucleus.whatsapp"
unset FAKE_SWARM FAKE_LIVE

test_case "launchd install from ~/Development/nucleus: the plists are the old __USER_HOME__ rendering"
new_box
mkdir -p "$H/Development"; mv "$R" "$H/Development/nucleus"; R="$H/Development/nucleus"
run tools/launchd/install.sh vault-sync
assert_eq "$RC" 0
want="$(sed -e "s|__WORKSPACE_ROOT__|__USER_HOME__/Development/nucleus|g" "$R/tools/launchd/vault-sync.plist.example" \
  | sed -e "s|__USER_HOME__|$H|g" -e "s|__LAUNCHD_PREFIX__|dev.nucleus|g" -e "s|__TZ__|Etc/UTC|g")"
assert_eq "$(cat "$H/Library/LaunchAgents/dev.nucleus.vault-sync.plist")" "$want"

test_case "launchd install from a checkout at another path"
new_box
mv "$R" "$BOX/srv-nucleus"; R="$BOX/srv-nucleus"
run tools/launchd/install.sh vault-sync
assert_eq "$RC" 0
assert_contains "$(cat "$H/Library/LaunchAgents/dev.nucleus.vault-sync.plist")" "<string>$R/memory/"
assert_not_contains "$(cat "$H/Library/LaunchAgents/dev.nucleus.vault-sync.plist")" "Development/nucleus"

test_case "launchd --dry-run keeps Caddy when site settings are missing (F19)"
new_box
mkdir -p "$H/.local/bin" && printf '#!/bin/sh\n' > "$H/.local/bin/caddy" && chmod +x "$H/.local/bin/caddy"
printf 'CF_API_TOKEN=t0ken\n' > "$R/.env"
echo old > "$R/tools/caddy/Caddyfile"
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0
assert_contains "$OUT" "existing Caddy configuration and service kept"
assert_contains "$OUT" "would install the log-rotation policy"
assert_eq "$(cat "$R/tools/caddy/Caddyfile")" old
[ -e "$H/Library/LaunchAgents" ] && fail_test "the dry run created LaunchAgents"
assert_eq "$(logf sudo)" ""

test_case "F19 missing site settings never delete the existing Caddy configuration"
new_box
echo old > "$R/tools/caddy/Caddyfile"
EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/caddy/install.sh
assert_eq "$RC" 3
assert_eq "$(cat "$R/tools/caddy/Caddyfile" 2>/dev/null)" old
assert_contains "$OUT" "kept"

# ── caddy ─────────────────────────────────────────────────────────────────
test_case "caddy on a node with nothing else to serve: exit 3, no Caddyfile"
new_box
printf 'CF_API_TOKEN=t0ken\n' > "$R/.env"
run tools/caddy/install.sh
assert_eq "$RC" 3
[ -f "$R/tools/caddy/Caddyfile" ] && fail_test "a Caddyfile was written"

test_case "caddy on the Linux control plane: a site file for the system Caddy, no unit, no token"
printf 'NUCLEUS_PUBLIC_URL=https://nucleus.example.com\nCF_API_TOKEN=t0ken\n' > "$R/.env"
EXTRA_ENV="NUCLEUS_TAILNET_IP=100.64.0.20 NUCLEUS_FAKE_OS=Linux NUCLEUS_CADDY_CONF_D=$BOX/conf.d" run tools/caddy/install.sh
assert_eq "$RC" 0
assert_contains "$(cat "$R/tools/caddy/nucleus.caddy")" "bind 100.64.0.20"
assert_contains "$(cat "$R/tools/caddy/nucleus.caddy")" "nucleus.example.com {"
assert_not_contains "$(cat "$R/tools/caddy/nucleus.caddy")" "t0ken"
[ -e "$R/tools/caddy/nucleus-caddy.service" ] && fail_test "a separate Caddy unit was rendered"
[ -e "$R/tools/caddy/caddy.env" ] && fail_test "review L8: the token was written into the workspace"
assert_not_contains "$OUT" "t0ken"
assert_contains "$OUT" "--apply"
assert_eq "$(logf sudo)" "" "nothing ran with sudo without --apply"
assert_eq "$(logf systemctl)" "" "no unit was touched"

test_case "caddy --dry-run on a Linux node lists the deletion of the rendered site file and changes nothing (review L6)"
printf 'CF_API_TOKEN=t0ken\n' > "$R/.env"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/caddy/install.sh --dry-run
assert_eq "$RC" 3
assert_contains "$OUT" "existing Caddy configuration and service kept"
[ -f "$R/tools/caddy/nucleus.caddy" ] || fail_test "the dry run deleted the site file"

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
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 0
assert_contains "$OUT" "dry run: nothing changed"
assert_contains "$OUT" "useradd --system"
assert_contains "$OUT" "nucleus-signer.service"
assert_contains "$OUT" "signer_client_uid = $(id -u)"
assert_eq "$(logf sudo)" "" "nothing ran"
# Review M7: a minimal .env for the signer, never a copy of the workspace's.
assert_contains "$OUT" "(only: NUCLEUS_USER_NAME NUCLEUS_WORKSPACE_ROOT NUCLEUS_TIER2_DIR NUCLEUS_TZ)"
assert_not_contains "$OUT" "$R/.env /etc/nucleus-signer/.env"
for os in Linux Darwin; do
  EXTRA_ENV="NUCLEUS_FAKE_OS=$os" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN --user "$(id -un)"
  assert_eq "$RC" 2 "$os: the workspace user is refused as the signer user"
done
# macOS: a hidden system user from dscl (or the existing one), ACLs with
# chmod +a, a LaunchDaemon.
EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 0
assert_contains "$OUT" "dry run: nothing changed"
case "$OUT" in
  *"user _nucleussigner exists"*) ;;
  *) assert_contains "$OUT" "+ sudo dscl . -create /Users/_nucleussigner UniqueID" ;;
esac
assert_contains "$OUT" "+ sudo chmod +a user:_nucleussigner allow read $R/memory/tasks.db"
# F-C: new files in memory/ take the signer's group (BSD: always the
# folder's group), so tasks.db-wal and -shm, which SQLite creates later with
# the database's mode, stay readable for the broker.
assert_contains "$OUT" "+ sudo chgrp _nucleussigner $R/memory"
assert_contains "$OUT" "+ sudo chmod g+r $R/memory/tasks.db"
assert_contains "$OUT" "/Library/LaunchDaemons/dev.nucleus.signer.plist"
assert_contains "$OUT" 'signer_socket = "/var/db/nucleus-signer-run/signer.sock"'
assert_contains "$OUT" "signer_client_uid = $(id -u)"
assert_contains "$OUT" "(only: NUCLEUS_USER_NAME NUCLEUS_WORKSPACE_ROOT NUCLEUS_TIER2_DIR NUCLEUS_TZ)"
assert_not_contains "$OUT" "useradd"
assert_eq "$(logf sudo)" "" "nothing ran"

test_case "signer setup as root for a workspace user without sudo: no sudo in the plan, keygen through runuser"
new_box
me="$(id -un)"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux NUCLEUS_FAKE_UID=0" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 2 "root without --workspace-user is refused"
assert_contains "$OUT" "--workspace-user <name>"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux NUCLEUS_FAKE_UID=0" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN --workspace-user root
assert_eq "$RC" 2
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux NUCLEUS_FAKE_UID=0" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN --workspace-user no-such-user-x9
assert_eq "$RC" 2
mv "$R" "$BOX/srv-nucleus"; R="$BOX/srv-nucleus"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux NUCLEUS_FAKE_UID=0" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN --workspace-user "$me" --workspace-root "$R"
assert_eq "$RC" 0
assert_contains "$OUT" "dry run: nothing changed"
assert_contains "$OUT" "run as:           root"
assert_contains "$OUT" "workspace user:   $me (uid $(id -u))"
assert_contains "$OUT" "+ install -o root -g root -m 0755 $TRUE_BIN /usr/local/lib/nucleus-signer/nucleus"
assert_contains "$OUT" "+ setfacl -m u:nucleus-signer:r $R/memory/tasks.db"
# F-C: the -wal and -shm SQLite creates later keep the broker's access by
# cause: memory/ is set-group-ID with the signer's group (new files take
# it) and SQLite creates them with tasks.db's mode (0640); no default ACL
# (it would replace the umask of every new file in memory/).
assert_contains "$OUT" "+ chgrp nucleus-signer $R/memory"
assert_contains "$OUT" "+ chmod g+s $R/memory"
assert_contains "$OUT" "+ chmod g+r $R/memory/tasks.db"
assert_not_contains "$OUT" "setfacl -d"
assert_contains "$OUT" "+ install -o root -g nucleus-signer -m 0640 /dev/null /etc/nucleus-signer/.env && … | tee /etc/nucleus-signer/.env"
assert_contains "$OUT" "runuser -u nucleus-signer -- sh -c"
assert_contains "$OUT" "  systemctl enable --now nucleus-signer.service"
assert_contains "$OUT" "signer_tasks_db = \"$R/memory/tasks.db\""
assert_contains "$OUT" "signer_client_uid = $(id -u)"
assert_not_contains "$OUT" "sudo"
# As the workspace user, --workspace-user may name only that user.
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN --workspace-user root
assert_eq "$RC" 2
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN --workspace-user "$me"
assert_eq "$RC" 0
assert_contains "$OUT" "+ sudo install -o root -g root -m 0755 $TRUE_BIN"
assert_contains "$OUT" "sudo -u nucleus-signer sh -c"

test_case "node binary install: sudo as the workspace user, direct as root with --workspace-user"
new_box
me="$(id -un)"; grp="$(id -gn)"
printf 'NUCLEUS_WORKSPACE_ROOT=%s\n' "$R" > "$R/.env"; : > "$R/nucleus.toml"
run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_eq "$RC" 0
assert_contains "$OUT" "+ sudo install -o root -g $grp -m 0640 $R/.env /etc/nucleus-node/.env"
EXTRA_ENV="NUCLEUS_FAKE_UID=0" run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_eq "$RC" 2 "root without --workspace-user is refused"
assert_contains "$OUT" "--workspace-user <name>"
EXTRA_ENV="NUCLEUS_FAKE_UID=0" run tools/deploy/install-node-binary.sh --binary $TRUE_BIN --workspace-user "$me" --workspace-root "$R"
assert_eq "$RC" 0
assert_contains "$OUT" "dry run"
assert_contains "$OUT" "+ install -o root -g $grp -m 0640 $R/.env /etc/nucleus-node/.env"
assert_not_contains "$OUT" "sudo"
# --apply as root runs each step directly (a fake install here).
printf '#!/usr/bin/env bash\necho "install $*" >> "$FAKE_LOG/install.log"\n' > "$B/install"; chmod +x "$B/install"
printf '#!/usr/bin/env bash\necho "mv $*" >> "$FAKE_LOG/install.log"\n' > "$B/mv"; chmod +x "$B/mv"
EXTRA_ENV="NUCLEUS_FAKE_UID=0" run tools/deploy/install-node-binary.sh --binary $TRUE_BIN --workspace-user "$me" --workspace-root "$R" --apply
assert_eq "$RC" 0
rootgrp=root; [ "$(uname -s)" = Darwin ] && rootgrp=wheel
# F-P: the binary is written beside its path and renamed over it, so the
# path always exists (a running daemon starts its children from it).
assert_contains "$(logf install)" "install -o root -g $rootgrp -m 0755 $TRUE_BIN /usr/local/lib/nucleus-node/.nucleus.new"
assert_contains "$(logf install)" "mv -f /usr/local/lib/nucleus-node/.nucleus.new /usr/local/lib/nucleus-node/nucleus"
assert_contains "$(logf install)" "install -o root -g $grp -m 0640 $R/nucleus.toml /etc/nucleus-node/nucleus.toml"
assert_eq "$(logf sudo)" ""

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

# ── review round 2: one live state for every script ────────────────────────
test_case "caddy on macOS: the token reaches the plist without a command line (review N-L9)"
new_box
printf '#!/usr/bin/env bash\necho "sed $*" >> "$FAKE_LOG/argv.log"\nexec /usr/bin/sed "$@"\n' > "$B/sed"
chmod +x "$B/sed"
printf 'NUCLEUS_PUBLIC_URL=https://nucleus.example.com\nCF_API_TOKEN=t0ken\n' > "$R/.env"
EXTRA_ENV="NUCLEUS_TAILNET_IP=100.64.0.20 NUCLEUS_FAKE_OS=Darwin" run tools/caddy/install.sh
assert_eq "$RC" 0
plist="$R/tools/caddy/dev.nucleus.caddy.plist"
assert_contains "$(cat "$plist")" "<string>t0ken</string>"
assert_not_contains "$(cat "$plist")" "__CF_API_TOKEN__"
assert_eq "$(stat -c %a "$plist" 2>/dev/null || stat -f %Lp "$plist")" 600
assert_not_contains "$(logf argv)" "t0ken"

# ── review round 3 ─────────────────────────────────────────────────────────
test_case "systemd install of a test instance (ADR-049 review F7): units under its own prefix, the live units untouched"
new_box
printf '' > "$R/.env"
FAKE_LIVE=0 run tools/systemd/install.sh
assert_eq "$RC" 0
[ -f "$H/$UNITS/nucleus-discord.service" ] || fail_test "live discord unit missing"
live_before="$(cat "$H/$UNITS"/nucleus-*)"
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
: > "$L/systemctl.log"
FAKE_LIVE=0 run tools/systemd/install.sh
assert_eq "$RC" 0
[ -f "$H/$UNITS/test-copy-discord.service" ] || fail_test "test discord unit missing"
[ -f "$H/$UNITS/test-copy-reminders-tick.timer" ] || fail_test "test reminders timer missing"
assert_eq "$(cat "$H/$UNITS"/nucleus-*)" "$live_before"
assert_not_contains "$(logf systemctl)" " nucleus-"
assert_contains "$(logf systemctl)" "--user enable test-copy-reminders-tick.timer"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux"
: > "$L/systemctl.log"
FAKE_LIVE=0 run tools/restart-bots.sh
assert_contains "$(logf systemctl)" "--user restart test-copy-discord.service"
assert_not_contains "$(logf systemctl)" "restart nucleus-"
EXTRA_ENV=""

# ── default prefix: byte-identical output (ADR-049 package 2) ──────────────
# The live instance (NUCLEUS_LAUNCHD_PREFIX unset) must get exactly the
# paths and names it got before the instance prefix reached the node and
# signer scripts. Each output is compared with tools/tests/golden/<name>,
# recorded from the scripts before that change, after this machine's
# details are replaced (box folder, user, uid, group, binary).
GOLDEN="$REAL_REPO/tools/tests/golden"
normalize() {
  # The ACL walk above the box folder depends on where the box is created:
  # those lines are dropped.
  BOXP="$BOX" TRUEP="$TRUE_BIN" U="$(id -un)" G="$(id -gn)" I="$(id -u)" perl -pe '
    s/\Q$ENV{BOXP}\E/__BOX__/g; s/\Q$ENV{TRUEP}\E/__TRUE__/g;
    s/(workspace user(?:\s*:\s+| )|run as(?:\s*:\s+| )|then, as )\Q$ENV{U}\E(?=[\s,:])/${1}__USER__/g;
    s/(\(group )\Q$ENV{G}\E(?=\))/${1}__GROUP__/g;
    s/( -g )\Q$ENV{G}\E(?= -m 0640 __BOX__\/repo\/\S+ \/etc\/nucleus-node\/)/${1}__GROUP__/g;
    s/(\(uid |signer_client_uid = )\Q$ENV{I}\E(?=\)|$)/${1}__UID__/g;
    s/-g (wheel|root) /-g __ROOTGRP__ /g;
    $_ = "" if /(setfacl -m u:\S+:x|allow search) \// && !/__BOX__/;'
}
golden() {  # <name> <text>
  local got; got="$(printf '%s\n' "$2" | normalize)"
  if [ "${UPDATE_GOLDEN:-0}" = 1 ]; then printf '%s\n' "$got" > "$GOLDEN/$1"; return 0; fi
  if [ "$got" != "$(cat "$GOLDEN/$1")" ]; then
    fail_test "$1 differs from the golden output:
$(diff <(cat "$GOLDEN/$1") <(printf '%s\n' "$got") | head -20)"
  fi
}

test_case "default prefix: node and signer manifests match their recorded output"
new_box
printf '' > "$R/.env"
FAKE_LIVE=3 run tools/systemd/install.sh
assert_eq "$RC" 0
golden systemd-node.service "$(cat "$H/$UNITS/nucleus-node.service")"
mkdir -p "$H/Library/LaunchAgents"
FAKE_LIVE=3 run tools/launchd/install.sh node
assert_eq "$RC" 0
golden launchd-node.plist "$(cat "$H/Library/LaunchAgents/dev.nucleus.node.plist")"
printf 'NUCLEUS_WORKSPACE_ROOT=%s\n' "$R" > "$R/.env"; : > "$R/nucleus.toml"
run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
golden node-binary.out "$OUT"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
golden signer-linux.out "$OUT"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux NUCLEUS_FAKE_UID=0" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN --workspace-user "$(id -un)" --workspace-root "$R"
golden signer-linux-root.out "$OUT"
EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
golden signer-darwin.out "$(printf '%s\n' "$OUT" | grep -v 'dscl\|exists')"

test_case "test-instance prefix: the node job's paths and the signer's names come from the prefix (ADR-049 package 2)"
new_box
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
FAKE_LIVE=3 run tools/systemd/install.sh
assert_eq "$RC" 0
unit="$(cat "$H/$UNITS/test-copy-node.service")"
assert_contains "$unit" "ExecStart=/usr/local/lib/test.copy-node/nucleus node serve"
assert_contains "$unit" "WorkingDirectory=/etc/test.copy-node"
assert_not_contains "$unit" "/usr/local/lib/nucleus-node"
assert_not_contains "$unit" "/etc/nucleus-node"
mkdir -p "$H/Library/LaunchAgents"
FAKE_LIVE=3 run tools/launchd/install.sh node
plist="$(cat "$H/Library/LaunchAgents/test.copy.node.plist")"
assert_contains "$plist" "<string>/usr/local/lib/test.copy-node/nucleus</string>"
assert_contains "$plist" "<string>/etc/test.copy-node</string>"
assert_not_contains "$plist" "nucleus-node"
printf 'NUCLEUS_WORKSPACE_ROOT=%s\nNUCLEUS_LAUNCHD_PREFIX=test.copy\n' "$R" > "$R/.env"; : > "$R/nucleus.toml"
run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_contains "$OUT" "/usr/local/lib/test.copy-node/nucleus"
assert_contains "$OUT" "/etc/test.copy-node/.env"
assert_contains "$OUT" "systemctl --user restart test-copy-node.service"
assert_not_contains "$OUT" "nucleus-node"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 0
assert_contains "$OUT" "signer user:      test-copy-signer"
assert_contains "$OUT" 'signer_socket = "/run/test.copy-signer/signer.sock"'
assert_contains "$OUT" 'key_file = "/var/lib/test.copy-signer/node-key.pk8"'
assert_contains "$OUT" "/etc/systemd/system/test-copy-signer.service"
assert_contains "$OUT" "systemctl enable --now test-copy-signer.service"
assert_contains "$OUT" "NUCLEUS_TZ NUCLEUS_LAUNCHD_PREFIX)"
for live in /run/nucleus-signer /etc/nucleus-signer /var/lib/nucleus-signer /usr/local/lib/nucleus-signer "system/nucleus-signer.service"; do
  assert_not_contains "$OUT" "$live"
done
EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_contains "$OUT" 'signer_socket = "/var/db/test.copy-signer-run/signer.sock"'
assert_contains "$OUT" "/Library/LaunchDaemons/test.copy.signer.plist"
assert_contains "$OUT" "_testcopysigner"
assert_not_contains "$OUT" "dev.nucleus.signer"
# The rendered signer unit: every path under the prefix.
rendered="$(sed -e 's|nucleus-signer|test.copy-signer|g' "$R/tools/deploy/nucleus-signer.service.example")"
assert_contains "$rendered" "RuntimeDirectory=test.copy-signer"
assert_contains "$rendered" "ReadWritePaths=/run/test.copy-signer"
assert_contains "$rendered" "ExecStart=/usr/local/lib/test.copy-signer/nucleus node signer"
# No shell program built from the names (P2-01): the manifest is rendered by
# the script itself.
assert_not_contains "$OUT" "sh -c sed"

# ── package 2 fix round ────────────────────────────────────────────────────
mark_test() { printf '[instance]\ntest = true\n' > "$R/nucleus.toml"; }

test_case "P2-01: a test instance's install refuses a missing, default or unsafe prefix before any root step"
new_box
mark_test
mkdir -p "$R/memory"
for pfx in "" dev.nucleus dev DEV.NUCLEUS n.uc.leus "../escape" "test';id;#" "a b" "-x"; do
  printf 'NUCLEUS_WORKSPACE_ROOT=%s\nNUCLEUS_LAUNCHD_PREFIX=%s\n' "$R" "$pfx" > "$R/.env"
  EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
  assert_eq "$RC" 2 "signer, prefix [$pfx]"
  assert_not_contains "$OUT" "+ sudo"
  run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
  assert_eq "$RC" 2 "node binary, prefix [$pfx]"
  assert_not_contains "$OUT" "+ sudo"
  run tools/systemd/install.sh --dry-run
  [ "$RC" != 0 ] || fail_test "systemd, prefix [$pfx] was accepted"
done
[ -e "$BOX/sys" ] && [ -n "$(find "$BOX/sys" -mindepth 1 2>/dev/null)" ] && fail_test "something was written under the system root"
printf 'NUCLEUS_WORKSPACE_ROOT=%s\nNUCLEUS_LAUNCHD_PREFIX=test.copy\n' "$R" > "$R/.env"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 0
assert_contains "$OUT" "signer user:      test-copy-signer"

test_case "P2-02: the root installers refuse a destination that is a symbolic link or a folder of another install"
new_box
mark_test
mkdir -p "$R/memory" "$BOX/outside" "$BOX/sys/usr/local/lib" "$BOX/sys/etc"
printf 'NUCLEUS_WORKSPACE_ROOT=%s\nNUCLEUS_LAUNCHD_PREFIX=test.copy\n' "$R" > "$R/.env"
ln -s "$BOX/outside" "$BOX/sys/usr/local/lib/test.copy-node"
run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_eq "$RC" 2 "a link"
assert_contains "$OUT" "symbolic link"
rm "$BOX/sys/usr/local/lib/test.copy-node"
mkdir "$BOX/sys/usr/local/lib/test.copy-node"
run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_eq "$RC" 2 "a folder without this prefix's marker"
printf 'test.copy\n' > "$BOX/sys/usr/local/lib/test.copy-node/.nucleus-instance"
run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_eq "$RC" 0
assert_contains "$OUT" "/usr/local/lib/test.copy-node/.nucleus-instance"
ln -s "$BOX/outside" "$BOX/sys/etc/test.copy-signer"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 2 "signer folder is a link"
assert_eq "$(ls "$BOX/outside")" ""

test_case "P2-03: another prefix never prunes or uninstalls the live plists or units"
new_box
mkdir -p "$H/Library/LaunchAgents" "$H/$UNITS"
echo '<plist/>' > "$H/Library/LaunchAgents/dev.nucleus.node.plist"
echo '<plist/>' > "$H/Library/LaunchAgents/dev.nucleus.discord.plist"
printf 'NUCLEUS_LAUNCHD_PREFIX=dev\n' > "$R/.env"
run tools/launchd/install.sh --uninstall
assert_eq "$RC" 0
[ -f "$H/Library/LaunchAgents/dev.nucleus.node.plist" ] || fail_test "the live node plist was removed"
[ -f "$H/Library/LaunchAgents/dev.nucleus.discord.plist" ] || fail_test "the live discord plist was removed"
# A plist of this prefix without its marker is not touched either.
echo '<plist/>' > "$H/Library/LaunchAgents/dev.node.plist"
run tools/launchd/install.sh --uninstall
[ -f "$H/Library/LaunchAgents/dev.node.plist" ] || fail_test "an unmarked plist was removed"
printf '<plist/>\n<!-- nucleus-instance: dev -->\n' > "$H/Library/LaunchAgents/dev.node.plist"
run tools/launchd/install.sh --uninstall
[ -f "$H/Library/LaunchAgents/dev.node.plist" ] && fail_test "this prefix's marked plist was kept"
# A test instance's prefix that overlaps the live one is refused outright.
mark_test
printf 'NUCLEUS_LAUNCHD_PREFIX=dev\n' > "$R/.env"
run tools/launchd/install.sh --uninstall
assert_eq "$RC" 2

test_case "P2-04: in a test instance the approval hook goes only into the instance's own Claude folder"
new_box
mark_test
mkdir -p "$R/memory" "$R/tools/hooks"
cp "$REAL_REPO/tools/hooks/install-approvals-hook.sh" "$REAL_REPO/tools/hooks/approvals-hook.sh" "$REAL_REPO/tools/hooks/approvals-pre-push.sh" "$R/tools/hooks/"
cp -R "$REAL_REPO/tools/lib" "$R/tools/lib"
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
mkdir -p "$H/.claude"; echo '{}' > "$H/.claude/settings.json"
hook() { env -i HOME="$H" PATH="$B:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin" NUCLEUS_BIN="$B/nucleus" NUCLEUS_TEST_REAL_BIN="$NUCLEUS_TEST_REAL_BIN" NUCLEUS_FAKE_SYSROOT="$BOX/sys" FAKE_LOG="$L" bash "$R/tools/hooks/install-approvals-hook.sh" --workspace "$R" "$@" 2>&1; }
OUT="$(hook)"; RC=$?
assert_eq "$RC" 0 "$OUT"
assert_eq "$(cat "$H/.claude/settings.json")" "{}"
[ -e "$H/.local/share/nucleus/hooks" ] && fail_test "the shared hook folder was written"
assert_contains "$(cat "$R/claude-config/settings.json")" "approvals-hook.sh"
[ -x "$R/claude-config/hooks/approvals-hook.sh" ] || fail_test "the hook is not in the instance's folder"
OUT="$(hook --settings "$H/.claude/settings.json")"; RC=$?
assert_eq "$RC" 1 "a destination outside the instance's folder"
assert_eq "$(cat "$H/.claude/settings.json")" "{}"

test_case "P2-05: the secret guard of a test instance reads its own skill trees, not the OS user's"
new_box
mark_test
mkdir -p "$H/.claude/skills/liveprivname" "$R/claude-config/skills/ownprivname"
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
cp "$REAL_REPO/tools/check-secrets.sh" "$R/tools/check-secrets.sh"
guard() { (cd "$R" && printf '%s\n' "$1" | env -i HOME="$H" PATH="$B:/usr/bin:/bin" NUCLEUS_BIN="$B/nucleus" NUCLEUS_TEST_REAL_BIN="$NUCLEUS_TEST_REAL_BIN" bash "$R/tools/check-secrets.sh" >/dev/null 2>&1); }
guard "mentions ownprivname here"; [ "$?" != 0 ] || fail_test "the instance's own private skill name is not blocked"
guard "mentions liveprivname here"; assert_eq "$?" 0 "the OS user's skill names are not read"

# P2-06 (the skill-use hook of a test worktree uses its own workspace) is
# tested in tools/tests/test-skill-use-hook.sh since the record of skill use
# replaced the frontmatter stamp (ADR-049 §4.4).

test_case "prefixed signer apply can resume after every interrupted root step"
for os in Linux Darwin; do
  fail_at=0
  while :; do
    new_box
    mkdir -p "$R/memory"
    : > "$R/memory/tasks.db"
    printf '[instance]\ntest = true\n' > "$R/nucleus.toml"
    printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
    cat > "$B/sudo" <<'FAKE'
#!/usr/bin/env bash
set -eu
if [ "$1" = sh ] && [ "$2" = -c ] && [ "$4" = marker ]; then exec "$@"; fi
counter="$FAKE_STATE/steps"
step=$(( $(cat "$counter" 2>/dev/null || echo 0) + 1 ))
printf '%s\n' "$step" > "$counter"
if [ "$step" = "$FAKE_FAIL_AT" ]; then
  echo "injected root step $step" >&2
  exit 98
fi
case "$1" in
  sh)
    [ "$5" = prepare-signer-dir ] || exit 99
    "$1" "$2" "$3" "$4" "$5" "$NUCLEUS_FAKE_SYSROOT$6" "$7" "$8"
    ;;
  useradd) : > "$FAKE_STATE/account" ;;
  dscl)
    printf '%s\n' "$6" > "$FAKE_STATE/${4##*/}.$5"
    case "$4:$5" in /Users/*:UniqueID) : > "$FAKE_STATE/account" ;; esac
    ;;
  install)
    shift
    dest="${!#}"
    case "$dest" in "$NUCLEUS_FAKE_SYSROOT"/*|"$FAKE_STATE"/*) exit 99 ;; esac
    dest="$NUCLEUS_FAKE_SYSROOT$dest"
    if [ "$1" = -d ]; then
      mkdir -p "$dest"
    else
      mkdir -p "${dest%/*}"
      arg=("$@")
      cp "${arg[${#arg[@]}-2]}" "$dest"
    fi
    ;;
  tee) cat > "$NUCLEUS_FAKE_SYSROOT$2" ;;
  setfacl|chmod|chgrp|systemctl) ;;
  *) echo "unexpected fake root command $1" >&2; exit 99 ;;
esac
FAKE
    cat > "$B/getent" <<'FAKE'
#!/usr/bin/env bash
if [ "$2" = test-copy-signer ]; then
  [ -f "$FAKE_STATE/account" ]
else
  [ ! -x /usr/bin/getent ] || exec /usr/bin/getent "$@"
fi
FAKE
    cat > "$B/dscl" <<'FAKE'
#!/usr/bin/env bash
if [ "$2" = -read ] && [ -f "$FAKE_STATE/${3##*/}.$4" ]; then
  printf '%s: %s\n' "$4" "$(cat "$FAKE_STATE/${3##*/}.$4")"
  exit 0
fi
exit 1
FAKE
    chmod +x "$B/sudo" "$B/getent" "$B/dscl"
    EXTRA_ENV="NUCLEUS_FAKE_OS=$os FAKE_FAIL_AT=$fail_at" run tools/deploy/setup-signer-user.sh --binary "$TRUE_BIN" --apply
    if [ "$fail_at" = 0 ]; then
      assert_eq "$RC" 0 "$os baseline: $OUT"
      step_count="$(cat "$S/steps")"
      if [ "$os" = Darwin ]; then
        uid_file="$(find "$S" -name '*.UniqueID' -print -quit)"
        group_file="${uid_file%.UniqueID}.PrimaryGroupID"
        signer_uid="$(cat "$uid_file")"
        printf '%s\n' "$((signer_uid + 1))" > "$group_file"
        EXTRA_ENV="NUCLEUS_FAKE_OS=$os FAKE_FAIL_AT=0" run tools/deploy/setup-signer-user.sh --binary "$TRUE_BIN" --apply
        assert_eq "$RC" 2 "Darwin refuses a mismatched signer UID: $OUT"
        assert_contains "$OUT" "repair the group to match the existing user"
        assert_eq "$(cat "$uid_file")" "$signer_uid" "Darwin preserves existing signer UID"
      fi
    else
      assert_eq "$RC" 98 "$os interrupted at step $fail_at: $OUT"
      EXTRA_ENV="NUCLEUS_FAKE_OS=$os FAKE_FAIL_AT=0" run tools/deploy/setup-signer-user.sh --binary "$TRUE_BIN" --apply
      assert_eq "$RC" 0 "$os retry after step $fail_at: $OUT"
    fi
    case "$os" in Linux) state=/var/lib/test.copy-signer ;; Darwin) state=/var/db/test.copy-signer ;; esac
    assert_eq "$(cat "$BOX/sys$state/.nucleus-instance")" test.copy "$os state marker"
    [ -f "$S/account" ] || fail_test "$os account was not created"
    [ "$fail_at" -lt "$step_count" ] || break
    fail_at=$((fail_at + 1))
  done
done

test_case "P2-08: one OS user does not get signers of both kinds"
new_box
mark_test
mkdir -p "$R/memory" "$BOX/sys/etc/nucleus-signer"
printf 'NUCLEUS_WORKSPACE_ROOT=%s\nNUCLEUS_LAUNCHD_PREFIX=test.copy\n' "$R" > "$R/.env"
printf '[nodes]\nsigner_client_uid = %s\n' "$(id -u)" > "$BOX/sys/etc/nucleus-signer/nucleus.toml"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 2
assert_contains "$OUT" "use a separate OS user"
assert_contains "$OUT" "the live instance's signer is installed at"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_eq "$RC" 2
printf '[nodes]\nsigner_client_uid = 99999\n' > "$BOX/sys/etc/nucleus-signer/nucleus.toml"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 0 "another user's live signer"
# The live install refuses when this user's test signer is installed.
rm -rf "$BOX/sys/etc/nucleus-signer" "$R/nucleus.toml"; : > "$R/.env"
mkdir -p "$BOX/sys/etc/test.copy-signer"
printf 'test.copy\n' > "$BOX/sys/etc/test.copy-signer/.nucleus-instance"
printf '[nodes]\nsigner_client_uid = %s\n' "$(id -u)" > "$BOX/sys/etc/test.copy-signer/nucleus.toml"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 2
assert_contains "$OUT" "the signer of the test instance test.copy is installed at"
# A second test prefix is not "another kind": the text names the prefix
# (F-F; the acceptance runs two test instances under two OS users).
printf 'NUCLEUS_WORKSPACE_ROOT=%s\nNUCLEUS_LAUNCHD_PREFIX=test.other\n' "$R" > "$R/.env"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 2
assert_contains "$OUT" "the signer of the test instance test.copy is installed at"
assert_contains "$OUT" "one signer per workspace OS user"

test_case "P2-10: the rendered default signer manifests are byte-identical to the recorded templates"
new_box
for os in Linux Darwin; do
  EXTRA_ENV="NUCLEUS_FAKE_OS=$os" run tools/deploy/setup-signer-user.sh --print-manifest --user __SIGNER__
  assert_eq "$RC" 0
  case "$os" in Linux) g=signer.service ;; *) g=signer.plist ;; esac
  [ "$OUT" = "$(cat "$GOLDEN/$g")" ] || fail_test "$os manifest differs from $g: $(diff <(cat "$GOLDEN/$g") <(printf '%s\n' "$OUT") | head -5)"
done

test_case "a test instance's Claude folder is ignored by git, and a force-staged login file is refused by the secret guard"
new_box
g="$BOX/gitrepo"
mkdir -p "$g/tools" "$g/claude-config"
cp "$REAL_REPO/.gitignore" "$g/.gitignore"
cp "$REAL_REPO/tools/check-secrets.sh" "$g/tools/check-secrets.sh"
git -C "$g" init -q && git -C "$g" add .gitignore tools && git -C "$g" -c user.name=t -c user.email=t@example.invalid commit -q -m init
printf '{"claudeAiOauth":{"accessToken":"x"}}\n' > "$g/claude-config/.credentials.json"
assert_eq "$(git -C "$g" status --porcelain)" ""
git -C "$g" add -f claude-config/.credentials.json
OUT="$(cd "$g" && git diff --cached --no-color | env -i HOME="$H" PATH=/usr/bin:/bin bash tools/check-secrets.sh 2>&1)"; RC=$?
assert_eq "$RC" 2
assert_contains "$OUT" "claude-config/.credentials.json"

test_case "systemd check fails a disabled job and daily recycle keeps it paused"
new_box
run tools/systemd/install.sh
assert_eq "$RC" 0
echo disabled > "$S/nucleus-discord.service.UnitFileState"
run tools/systemd/check.sh
assert_eq "$RC" 1
assert_contains "$OUT" "nucleus-discord — installed but disabled"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/restart-bots.sh --dry-run --force
assert_eq "$RC" 0
assert_contains "$OUT" "SKIP  nucleus-discord — not enabled"
assert_contains "$OUT" "DRY   nucleus-whatsapp — would systemctl"

test_case "launchd daily recycle keeps a disabled job paused"
new_box
run tools/launchd/install.sh
assert_eq "$RC" 0
FAKE_DISABLED="dev.nucleus.discord" EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/restart-bots.sh --dry-run --force
assert_eq "$RC" 0
assert_contains "$OUT" "SKIP  dev.nucleus.discord — disabled"
assert_contains "$OUT" "DRY   dev.nucleus.whatsapp — would bootout"

finish
