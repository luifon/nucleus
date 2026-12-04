#!/usr/bin/env bash
# Tests for the ADR-047 deployment scripts: tools/systemd/install.sh and
# check.sh, tools/launchd/install.sh, tools/restart-bots.sh,
# tools/caddy/install.sh
# and dns-point.sh, tools/cloudflared/remove-route.sh,
# tools/deploy/setup-signer-user.sh, install-node-binary.sh,
# setup-decider.sh, setup-decider-cert.sh, decider-cert-in.sh,
# decider-cert-push.sh and tools/syncthing/setup.sh.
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
  for d in systemd launchd caddy cloudflared deploy syncthing decider newsyslog; do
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
if [ "${args[0]}" = disable ] && [ "${args[1]}" = --now ]; then
  printf '%s\n' inactive > "$FAKE_STATE/${args[2]}.ActiveState"
fi
if [ "${args[0]}" = show ]; then
  unit="${args[1]}" prop="${args[3]}"
  f="$FAKE_STATE/$unit.$prop"
  if [ -f "$f" ]; then cat "$f"; else
    case "$prop" in ActiveState) echo active ;; Result) echo success ;; LoadState) echo loaded ;; UnitFileState) echo enabled ;; esac
  fi
fi
exit 0
EOF
  cat > "$B/systemd-analyze" <<'EOF'
#!/usr/bin/env bash
echo "systemd-analyze $*" >> "$FAKE_LOG/systemd-analyze.log"
[ -z "${FAKE_VERIFY_FAIL:-}" ]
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
if [ "$1" = print ] && [ "$2" = "gui/$(id -u)" ]; then
  [ -z "${FAKE_GUI_UNAVAILABLE:-}" ]
  exit
fi
if [ -n "${FAKE_RELOAD_SCENARIO:-}" ]; then
  phase="$FAKE_STATE/reload-phase"
  current="$(cat "$phase" 2>/dev/null || echo old)"
  case "$1" in
    bootout) printf '%s\n' draining > "$phase"; exit 0 ;;
    bootstrap)
      [ "$current" = gone ] || exit 5
      [ "$FAKE_RELOAD_SCENARIO" != bootstrap-fails ] || exit 5
      printf '%s\n' started > "$phase"; exit 0 ;;
    print)
      case "$current" in
        draining)
          [ "$FAKE_RELOAD_SCENARIO" = stuck ] || printf '%s\n' gone > "$phase"
          exit 0 ;;
        gone) exit 113 ;;
        started)
          if [ "$FAKE_RELOAD_SCENARIO" = exits ]; then
            printf '\tstate = waiting\n\tlast exit code = 78\n'
          else
            printf '\tstate = running\n\tpid = 123\n'
          fi
          exit 0 ;;
        old)
          if [ -n "${FAKE_LOADED_PATH:-}" ]; then
            printf '\tpath = %s\n\tprogram = /usr/bin/true\n' "$FAKE_LOADED_PATH"
          fi
          exit 0 ;;
      esac ;;
  esac
fi
case "$1" in
  bootout) touch "$FAKE_STATE/bootout" ;;
  bootstrap)
    if [ -n "${FAKE_BOOTSTRAP_FAIL:-}" ] && [[ "$3" == *".$FAKE_BOOTSTRAP_FAIL.plist" ]]; then
      exit 5
    fi ;;
  print) l="${2##*/}"; case " ${FAKE_LOADED:-} " in *" $l "*) exit 0 ;; *) exit 113 ;; esac ;;
  list) for l in ${FAKE_LOADED:-}; do printf '123\t0\t%s\n' "$l"; done ;;
  print-disabled)
    printf '\tdisabled services = {\n\t\t"com.example.other" => enabled\n'
    for l in ${FAKE_DISABLED:-}; do printf '\t\t"%s" => disabled\n' "$l"; done
    for l in ${FAKE_DISABLED_LEGACY:-}; do printf '\t\t"%s" => true\n' "$l"; done
    if [ -f "$FAKE_STATE/bootout" ] && [ -n "${FAKE_DISABLED_ON_BOOTOUT:-}" ]; then
      printf '\t\t"%s" => disabled\n' "$FAKE_DISABLED_ON_BOOTOUT"
    fi
    printf '\t}\n' ;;
esac
exit 0
EOF
  cat > "$B/sudo" <<'EOF'
#!/usr/bin/env bash
echo "sudo $*" >> "$FAKE_LOG/sudo.log"
if [ -n "${FAKE_RELOAD_SCENARIO:-}" ]; then
  case "$1" in
    launchctl) exec "$@" ;;
    tee) cat; exit 0 ;;
  esac
fi
exit 0
EOF
  if [ -n "${FAKE_RELOAD_SCENARIO:-}" ]; then
    printf '#!/usr/bin/env bash\nexit 0\n' > "$B/sleep"
  fi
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
if [ "$1 $2" = "instance names" ] || [ "$1 $2" = "instance job-switches" ]; then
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
    FAKE_RELOAD_SCENARIO="${FAKE_RELOAD_SCENARIO:-}" \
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

test_case "systemd dry-run verifies the rendered plan and reports a failed prerequisite"
new_box
EXTRA_ENV=FAKE_VERIFY_FAIL=1 run tools/systemd/install.sh --dry-run --jobs whatsapp
assert_eq "$RC" 2 "$OUT"
assert_contains "$OUT" "rendered systemd units did not verify"
assert_contains "$(logf systemd-analyze)" "nucleus-whatsapp.service"
[ ! -e "$H/$UNITS" ] || fail_test "a failed verification created a unit directory"

test_case "systemd install from a checkout outside the home: every path is that checkout"
new_box
mv "$R" "$BOX/srv-nucleus"; R="$BOX/srv-nucleus"
printf '' > "$R/.env"
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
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
assert_contains "$OUT" "cannot reach the user's systemd manager"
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
printf 'DISCORD_BOT_TOKEN=fixture\nNUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
printf '[instance]\ntest = true\n[swarm]\nenabled = true\n[nodes]\nenabled = true\n' > "$R/nucleus.toml"
export FAKE_SWARM=on FAKE_LIVE=7   # a state that cannot be read: not asked
run tools/systemd/install.sh
assert_eq "$RC" 0
assert_contains "$OUT" "every job"
for u in test-copy-discord.service test-copy-whatsapp.service test-copy-reminders-tick.timer test-copy-node.service test-copy-backup.timer test-copy-swarm-clone.service; do
  [ -f "$H/$UNITS/$u" ] || fail_test "$u missing with the swarm on"
done
assert_contains "$(logf systemctl)" "--user enable test-copy-reminders-tick.timer"
assert_contains "$(logf systemctl)" "--user restart test-copy-discord.service"
assert_not_contains "$(logf nucleus)" "deploy move live"
assert_contains "$(cat "$H/$UNITS/test-copy-reminders-tick.service")" "nucleus-swarm: control"
assert_contains "$(cat "$H/$UNITS/test-copy-backup.service")" "nucleus-swarm: every-node"
unset FAKE_SWARM FAKE_LIVE

test_case "launchd installs every supported job without reading deployment state"
new_box
printf 'DISCORD_BOT_TOKEN=fixture\nNUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
printf '[instance]\ntest = true\n[swarm]\nenabled = true\n[nodes]\nenabled = true\n' > "$R/nucleus.toml"
export FAKE_SWARM=on FAKE_LIVE=3
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0
assert_contains "$OUT" "/test.copy.swarm-report.plist"
assert_not_contains "$OUT" "standby"
assert_contains "$OUT" "/test.copy.node.plist"
assert_contains "$OUT" "/test.copy.whatsapp.plist"
unset FAKE_SWARM FAKE_LIVE

test_case "launchd validates every rendered job template with an XML-sensitive home path"
new_box
mv "$H" "$BOX/home&fixture"
H="$BOX/home&fixture"
printf 'DISCORD_BOT_TOKEN=fixture\nNUCLEUS_LAUNCHD_PREFIX=xml.fixture\n' > "$R/.env"
printf '[instance]\ntest = true\n[swarm]\nenabled = true\n[nodes]\nenabled = true\n' > "$R/nucleus.toml"
run tools/launchd/install.sh
assert_eq "$RC" 0 "$OUT"
for template in "$R/tools/launchd/"*.plist.example; do
  job="${template##*/}"; job="${job%.plist.example}"
  rendered="$H/Library/LaunchAgents/xml.fixture.$job.plist"
  [ -f "$rendered" ] || fail_test "missing rendered $job"
  if [ "$(uname -s)" = Darwin ]; then
    /usr/bin/plutil -lint "$rendered" >/dev/null || fail_test "malformed rendered $job"
  else
    python3 -c 'import plistlib, sys; plistlib.load(open(sys.argv[1], "rb"))' "$rendered" ||
      fail_test "malformed rendered $job"
  fi
done
if [ "$(uname -s)" = Darwin ]; then
  for template in "$REAL_REPO/tools/"{broker/logins-dashboard,caddy/caddy,deploy/signer}.plist.example; do
    rendered="$BOX/$(basename "$template" .example)"
    sed -E 's/__[A-Z0-9_]+__/fixture/g' "$template" > "$rendered"
    /usr/bin/plutil -lint "$rendered" >/dev/null || fail_test "malformed rendered $template"
  done
fi

test_case "test-prefix launchd adoption requires a matching template or exact reviewed digest"
new_box
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
printf '[instance]\ntest = true\n' > "$R/nucleus.toml"
run tools/launchd/install.sh --jobs whatsapp
assert_eq "$RC" 0 "$OUT"
agents="$H/Library/LaunchAgents"
job="$agents/test.copy.whatsapp.plist"
sed '$d' "$job" > "$BOX/legacy"
cp "$BOX/legacy" "$job"
printf 'custom job untouched\n' > "$agents/test.copy.custom-job.plist"
run tools/launchd/install.sh --dry-run --jobs whatsapp --adopt-job whatsapp
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "matches template"
sed 's/exec npm start/true \&\& exec npm start/' "$BOX/legacy" > "$job"
cp "$job" "$BOX/malformed"
if [ "$(uname -s)" = Darwin ]; then
  if /usr/bin/plutil -lint "$job" >/dev/null 2>&1; then
    fail_test "fixture must contain the legacy ampersand error"
  fi
fi
run tools/launchd/install.sh --jobs whatsapp --adopt-job whatsapp
assert_eq "$RC" 2 "$OUT"
digest="$(shasum -a 256 "$job" | cut -d' ' -f1)"
run tools/launchd/install.sh --dry-run --jobs whatsapp --adopt-job "whatsapp=$digest"
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "verified SHA-256 $digest"
cmp -s "$job" "$BOX/malformed" || fail_test "adoption dry run modified the old plist"
run tools/launchd/install.sh --jobs whatsapp --adopt-job "whatsapp=$digest"
assert_eq "$RC" 0 "$OUT"
assert_contains "$(cat "$job")" "nucleus-instance: test.copy"
assert_eq "$(cat "$agents/test.copy.custom-job.plist")" "custom job untouched"
assert_not_contains "$(logf launchctl)" "test.copy.custom-job"

test_case "selected launchd install rolls back the successful prefix after a later failure"
new_box
run tools/launchd/install.sh --jobs backup
assert_eq "$RC" 0 "$OUT"
plist="$H/Library/LaunchAgents/dev.nucleus.backup.plist"
printf '<!-- previous definition -->\n' >> "$plist"
cp "$plist" "$BOX/previous"
EXTRA_ENV=FAKE_BOOTSTRAP_FAIL=whatsapp run tools/launchd/install.sh --jobs backup,whatsapp
assert_eq "$RC" 1 "$OUT"
assert_contains "$OUT" "previous job files and loaded states restored"
cmp -s "$plist" "$BOX/previous" || fail_test "previous prefix definition was not restored"
[ ! -e "$H/Library/LaunchAgents/dev.nucleus.whatsapp.plist" ] || fail_test "failed new job was left behind"

if [ "$(uname -s)" = Darwin ]; then
  test_case "launchd refuses an inaccessible GUI domain before changes"
  new_box
  EXTRA_ENV=FAKE_GUI_UNAVAILABLE=1 run tools/launchd/install.sh --jobs whatsapp
  assert_eq "$RC" 2 "$OUT"
  assert_contains "$OUT" "cannot reach the launchd GUI domain"
  [ ! -e "$H/Library/LaunchAgents" ] || fail_test "created LaunchAgents before the GUI-domain check"
fi

test_case "disabled job families and custom plists survive a full install"
new_box
printf '[swarm]\nenabled = false\n[nodes]\nenabled = false\n' > "$R/nucleus.toml"
agents="$H/Library/LaunchAgents"
mkdir -p "$agents"
for job in custom-one custom-two custom-three; do
  echo '<plist/>' > "$agents/dev.nucleus.$job.plist"
done
printf '<plist/>\n<!-- nucleus-instance: dev.nucleus -->\n' > "$agents/dev.nucleus.retired.plist"
printf '<plist/>\n<!-- nucleus-instance: dev.nucleus -->\n' > "$agents/dev.nucleus.whatsapp.plist"
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "replace $agents/dev.nucleus.whatsapp.plist"
assert_contains "$OUT" "remove $agents/dev.nucleus.retired.plist"
assert_contains "$OUT" "add $agents/dev.nucleus.backup.plist"
for job in custom-one custom-two custom-three; do
  assert_contains "$OUT" "keep $agents/dev.nucleus.$job.plist"
done
for job in node vault-sync swarm-report swarm-clone discord; do
  assert_not_contains "$OUT" "dev.nucleus.$job.plist"
done
run tools/launchd/install.sh
assert_eq "$RC" 0 "$OUT"
for job in custom-one custom-two custom-three; do
  [ -f "$agents/dev.nucleus.$job.plist" ] || fail_test "$job was removed"
  assert_not_contains "$(logf launchctl)" "dev.nucleus.$job"
done
FAKE_LOADED=dev.nucleus.loaded-only run tools/launchd/install.sh --dry-run --remove-job loaded-only
assert_eq "$RC" 2
assert_contains "$OUT" "cannot remove unowned or missing job"
run tools/launchd/install.sh --remove-job custom-one
assert_eq "$RC" 2
[ -f "$agents/dev.nucleus.custom-one.plist" ] || fail_test "unowned job was removed"
printf '<plist/>\n<!-- nucleus-instance: dev.nucleus -->\n' > "$agents/dev.nucleus.custom-one.plist"
run tools/launchd/install.sh --remove-job custom-one
assert_eq "$RC" 0 "$OUT"
[ ! -e "$agents/dev.nucleus.custom-one.plist" ] || fail_test "explicit removal failed"

test_case "systemd keeps unowned units and selects only enabled job families"
new_box
printf '[swarm]\nenabled = false\n[nodes]\nenabled = false\n' > "$R/nucleus.toml"
mkdir -p "$H/$UNITS"
printf '[Unit]\n' > "$H/$UNITS/nucleus-custom.service"
printf '# nucleus-instance: dev.nucleus\n' > "$H/$UNITS/nucleus-retired.service"
run tools/systemd/install.sh --dry-run
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "keep $H/$UNITS/nucleus-custom.service"
assert_contains "$OUT" "remove $H/$UNITS/nucleus-retired.service"
for job in node vault-sync swarm-report swarm-clone discord; do
  assert_not_contains "$OUT" "nucleus-$job."
done
run tools/systemd/install.sh
assert_eq "$RC" 0 "$OUT"
[ -f "$H/$UNITS/nucleus-custom.service" ] || fail_test "custom unit was removed"
[ ! -f "$H/$UNITS/nucleus-retired.service" ] || fail_test "owned retired unit was kept"

for installer in launchd systemd; do
  test_case "$installer accepts one exact job list and rejects a partial name"
  new_box
  echo DISCORD_BOT_TOKEN=synthetic-token > "$R/.env"
  run "tools/$installer/install.sh" --dry-run --jobs whatsapp,discord
  assert_eq "$RC" 0 "$OUT"
  assert_contains "$OUT" whatsapp
  assert_contains "$OUT" discord
  assert_not_contains "$OUT" reminders-tick
  run "tools/$installer/install.sh" --dry-run --jobs whats,discord
  assert_eq "$RC" 2 "$OUT"
  assert_contains "$OUT" "unknown job: whats"
done

for installer in launchd systemd; do
  test_case "$installer refuses foreign job destinations and permits exact legacy adoption"
  new_box
  case "$installer" in
    launchd) dest="$H/Library/LaunchAgents/dev.nucleus.whatsapp.plist" ;;
    systemd) dest="$H/$UNITS/nucleus-whatsapp.service" ;;
  esac
  mkdir -p "${dest%/*}"
  printf 'custom job\n' > "$dest"
  run "tools/$installer/install.sh" --jobs whatsapp
  assert_eq "$RC" 2 "$OUT"
  assert_eq "$(cat "$dest")" "custom job"
  run "tools/$installer/install.sh" --jobs whatsapp --adopt-job whatsapp
  assert_eq "$RC" 2 "$OUT"
  mv "$dest" "$BOX/custom"
  ln -s "$BOX/custom" "$dest"
  run "tools/$installer/install.sh" --jobs whatsapp --adopt-job whatsapp
  assert_eq "$RC" 2 "$OUT"
  assert_eq "$(cat "$BOX/custom")" "custom job"
  rm "$dest"
  run "tools/$installer/install.sh" --jobs whatsapp
  assert_eq "$RC" 0 "$OUT"
  sed '$d' "$dest" > "$BOX/legacy"
  cp "$BOX/legacy" "$dest"
  run "tools/$installer/install.sh" --dry-run --jobs whatsapp --adopt-job whatsapp
  assert_eq "$RC" 0 "$OUT"
  assert_contains "$OUT" "adopt legacy job whatsapp"
  cmp -s "$BOX/legacy" "$dest" || fail_test "dry run modified legacy job"
  run "tools/$installer/install.sh" --jobs whatsapp --adopt-job whatsapp
  assert_eq "$RC" 0 "$OUT"
  assert_contains "$(cat "$dest")" "nucleus-instance: dev.nucleus"

  test_case "$installer reconciles Discord after its token is removed"
  new_box
  case "$installer" in
    launchd) dest="$H/Library/LaunchAgents/dev.nucleus.discord.plist" ;;
    systemd) dest="$H/$UNITS/nucleus-discord.service" ;;
  esac
  echo DISCORD_BOT_TOKEN=synthetic-token > "$R/.env"
  run "tools/$installer/install.sh" --jobs discord
  assert_eq "$RC" 0 "$OUT"
  : > "$R/.env"
  run "tools/$installer/install.sh" --dry-run
  assert_eq "$RC" 0 "$OUT"
  assert_contains "$OUT" "remove $dest"
  assert_contains "$OUT" "would run:"
  [ -f "$dest" ] || fail_test "dry run pruned Discord"
  run "tools/$installer/install.sh"
  assert_eq "$RC" 0 "$OUT"
  [ ! -e "$dest" ] || fail_test "excluded Discord job was retained"
done

test_case "launchd install from ~/Development/nucleus: the plists are the old __USER_HOME__ rendering"
new_box
mkdir -p "$H/Development"; mv "$R" "$H/Development/nucleus"; R="$H/Development/nucleus"
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
run tools/launchd/install.sh vault-sync
assert_eq "$RC" 0
want="$(sed -e "s|__WORKSPACE_ROOT__|__USER_HOME__/Development/nucleus|g" "$R/tools/launchd/vault-sync.plist.example" \
  | sed -e "s|__USER_HOME__|$H|g" -e "s|__LAUNCHD_PREFIX__|dev.nucleus|g" -e "s|__TZ__|Etc/UTC|g")"
assert_eq "$(sed '/<!-- nucleus-instance: dev.nucleus -->/d' "$H/Library/LaunchAgents/dev.nucleus.vault-sync.plist")" "$want"

test_case "launchd install from a checkout at another path"
new_box
mv "$R" "$BOX/srv-nucleus"; R="$BOX/srv-nucleus"
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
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
assert_contains "$OUT" "/etc/newsyslog.d/nucleus.conf"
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
test_case "the workspace descriptor helper refuses linked and non-regular settings"
new_box
helper="$R/tools/deploy/signer-files.py"
uid="$(id -u)"
printf 'fixture settings\n' > "$R/nucleus.toml"
assert_eq "$(/usr/bin/python3 -I "$helper" read "$R" "$uid" nucleus.toml)" "fixture settings"
ln -s "$R/nucleus.toml" "$R/.env"
/usr/bin/python3 -I "$helper" read "$R" "$uid" .env > "$BOX/read" 2>/dev/null
assert_eq "$?" 1
assert_eq "$(cat "$BOX/read")" ""
rm "$R/.env"
ln "$R/nucleus.toml" "$R/.env"
/usr/bin/python3 -I "$helper" read "$R" "$uid" .env >/dev/null 2>&1
assert_eq "$?" 1
rm "$R/.env"
mkfifo "$R/.env"
/usr/bin/python3 -I "$helper" read "$R" "$uid" .env >/dev/null 2>&1
assert_eq "$?" 1
ln -s "$R" "$BOX/linked-workspace"
/usr/bin/python3 -I "$helper" read "$BOX/linked-workspace" "$uid" nucleus.toml >/dev/null 2>&1
assert_eq "$?" 1

test_case "the Mac root refresh has a nonprivileged usage path"
run tools/deploy/refresh-macos-test-node.sh --help
assert_eq "$RC" 0
assert_contains "$OUT" "BINARY_SHA256 ARCHIVE ARCHIVE_SHA256"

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
assert_contains "$OUT" "NUCLEUS_USER_NAME NUCLEUS_WORKSPACE_ROOT NUCLEUS_TIER2_DIR NUCLEUS_TZ"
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
assert_contains "$OUT" "signer-files.py access $R $(id -u)"
assert_contains "$OUT" "/Library/LaunchDaemons/dev.nucleus.signer.plist"
assert_contains "$OUT" 'signer_socket = "/var/db/nucleus-signer-run/signer.sock"'
assert_contains "$OUT" "signer_client_uid = $(id -u)"
assert_contains "$OUT" "NUCLEUS_USER_NAME NUCLEUS_WORKSPACE_ROOT NUCLEUS_TIER2_DIR NUCLEUS_TZ"
assert_not_contains "$OUT" "useradd"
assert_eq "$(logf sudo)" "" "nothing ran"

for signer_reload in works stuck bootstrap-fails exits; do
  test_case "macOS signer refresh waits for bootout and verifies bootstrap ($signer_reload)"
  FAKE_RELOAD_SCENARIO="$signer_reload"
  new_box
  mkdir -p "$R/memory"
  printf 'NUCLEUS_WORKSPACE_ROOT=%s\n' "$R" > "$R/.env"
  : > "$R/nucleus.toml"
  EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/deploy/setup-signer-user.sh --apply --binary "$TRUE_BIN"
  calls="$(logf launchctl)"
  assert_contains "$calls" 'launchctl bootout system/dev.nucleus.signer'
  assert_not_contains "$calls" 'kickstart'
  case "$signer_reload" in
    works)
      assert_eq "$RC" 0
      assert_contains "$OUT" 'system/dev.nucleus.signer is running (pid 123)'
      assert_contains "$calls" "$(printf 'launchctl bootout system/dev.nucleus.signer\nlaunchctl print system/dev.nucleus.signer\nlaunchctl print system/dev.nucleus.signer')" ;;
    stuck)
      assert_eq "$RC" 1
      assert_contains "$OUT" 'still loaded after bootout'
      assert_not_contains "$calls" 'launchctl bootstrap' ;;
    bootstrap-fails)
      assert_eq "$RC" 1
      assert_contains "$OUT" 'failed to bootstrap system/dev.nucleus.signer' ;;
    exits)
      assert_eq "$RC" 1
      assert_contains "$OUT" 'failed to stay running after bootstrap'
      assert_contains "$OUT" 'last exit code = 78' ;;
  esac
done
unset FAKE_RELOAD_SCENARIO

test_case "macOS node agent refresh waits for the loaded job to unload"
FAKE_RELOAD_SCENARIO=works
new_box
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
node_plist="$H/Library/LaunchAgents/dev.nucleus.node.plist"
mkdir -p "${node_plist%/*}"
printf '<plist version="1.0"><dict><key>Label</key><string>dev.nucleus.node</string><key>Program</key><string>/usr/bin/true</string></dict></plist>\n<!-- nucleus-instance: dev.nucleus -->\n' > "$node_plist"
EXTRA_ENV="FAKE_LOADED_PATH=$node_plist" run tools/launchd/install.sh node
assert_eq "$RC" 0 "$OUT"
calls="$(logf launchctl)"
service="gui/$(id -u)/dev.nucleus.node"
assert_contains "$calls" "$(printf 'launchctl bootout %s\nlaunchctl print %s\nlaunchctl print %s' "$service" "$service" "$service")"
assert_not_contains "$calls" kickstart
unset FAKE_RELOAD_SCENARIO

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
assert_contains "$OUT" "signer-files.py access $R $(id -u)"
assert_contains "$OUT" "signer-files.py install $R $(id -u) .env /etc/nucleus-signer nucleus-signer NUCLEUS_USER_NAME"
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
assert_contains "$OUT" "+ sudo /usr/bin/python3 -I $R/tools/deploy/signer-files.py install $R $(id -u) .env /etc/nucleus-node $grp"
EXTRA_ENV="NUCLEUS_FAKE_UID=0" run tools/deploy/install-node-binary.sh --binary $TRUE_BIN
assert_eq "$RC" 2 "root without --workspace-user is refused"
assert_contains "$OUT" "--workspace-user <name>"
EXTRA_ENV="NUCLEUS_FAKE_UID=0" run tools/deploy/install-node-binary.sh --binary $TRUE_BIN --workspace-user "$me" --workspace-root "$R"
assert_eq "$RC" 0
assert_contains "$OUT" "dry run"
assert_contains "$OUT" "+ /usr/bin/python3 -I $R/tools/deploy/signer-files.py install $R $(id -u) .env /etc/nucleus-node $grp"
assert_not_contains "$OUT" "sudo"
# Simulate the binary moves. The actual descriptor helper refuses the
# absent root-owned destination, which this fixture cannot create.
printf '#!/usr/bin/env bash\necho "install $*" >> "$FAKE_LOG/install.log"\n' > "$B/install"; chmod +x "$B/install"
printf '#!/usr/bin/env bash\necho "mv $*" >> "$FAKE_LOG/install.log"\n' > "$B/mv"; chmod +x "$B/mv"
EXTRA_ENV="NUCLEUS_FAKE_UID=0" run tools/deploy/install-node-binary.sh --binary $TRUE_BIN --workspace-user "$me" --workspace-root "$R" --apply
assert_eq "$RC" 1
assert_contains "$OUT" "refused signer workspace file access"
rootgrp=root; [ "$(uname -s)" = Darwin ] && rootgrp=wheel
# F-P: the binary is written beside its path and renamed over it, so the
# path always exists (a running daemon starts its children from it).
assert_contains "$(logf install)" "install -o root -g $rootgrp -m 0755 $TRUE_BIN /usr/local/lib/nucleus-node/.nucleus.new"
assert_contains "$(logf install)" "mv -f /usr/local/lib/nucleus-node/.nucleus.new /usr/local/lib/nucleus-node/nucleus"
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
printf 'DISCORD_BOT_TOKEN=fixture\n' > "$R/.env"
FAKE_LIVE=0 run tools/systemd/install.sh
assert_eq "$RC" 0
[ -f "$H/$UNITS/nucleus-discord.service" ] || fail_test "live discord unit missing"
live_before="$(cat "$H/$UNITS"/nucleus-*)"
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\nDISCORD_BOT_TOKEN=fixture\n' > "$R/.env"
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
    s/(signer-files\.py (?:install|access) __BOX__\/[^ ]+ )\Q$ENV{I}\E /${1}__UID__ /g;
    s|(\.env /etc/nucleus-node )\Q$ENV{G}\E$|${1}__GROUP__|;
    s|(nucleus\.toml /etc/nucleus-node )\Q$ENV{G}\E$|${1}__GROUP__|;
    s/(__UID__ )[^ ]*( (_?nucleussigner|nucleus-signer)$)/${1}__HOME__${2}/;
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
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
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
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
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
assert_contains "$OUT" ".env /etc/test.copy-node"
assert_contains "$OUT" "systemctl --user restart test-copy-node.service"
assert_not_contains "$OUT" "nucleus-node"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/deploy/setup-signer-user.sh --binary $TRUE_BIN
assert_eq "$RC" 0
assert_contains "$OUT" "signer user:      test-copy-signer"
assert_contains "$OUT" 'signer_socket = "/run/test.copy-signer/signer.sock"'
assert_contains "$OUT" 'key_file = "/var/lib/test.copy-signer/node-key.pk8"'
assert_contains "$OUT" "/etc/systemd/system/test-copy-signer.service"
assert_contains "$OUT" "systemctl enable --now test-copy-signer.service"
assert_contains "$OUT" "NUCLEUS_TZ NUCLEUS_LAUNCHD_PREFIX"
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
mv "$R/claude-config/hooks/approvals-hook.sh" "$BOX/wrapper"
ln -s "$H/.claude" "$R/claude-config/hooks/approvals-hook.sh"
OUT="$(hook)"; RC=$?
assert_eq "$RC" 1 "$OUT"
assert_contains "$OUT" "test hook destination is a symbolic link"
assert_eq "$(ls "$H/.claude")" "settings.json"

test_case "test instance delete-guard hook uses its installed config and token state"
new_box
mark_test
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
mkdir -p "$R/tools/hooks" "$H/.config/nucleus"
cp "$REAL_REPO/tools/hooks/"{install-delete-guard.sh,delete-guard.sh} "$R/tools/hooks/"
cp -R "$REAL_REPO/tools/lib" "$R/tools/lib"
printf 'live fixture\n' > "$H/.config/nucleus/delete-guard.toml"
cat > "$B/guard" <<'EOF'
#!/bin/bash
cat "${NUCLEUS_DELETE_GUARD_CONFIG:-$HOME/.config/nucleus/delete-guard.toml}"
printf 'state: %s\n' "${NUCLEUS_DELETE_GUARD_STATE:-unset}"
EOF
chmod +x "$B/guard"
EXTRA_ENV="PATH=$B:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin" run tools/hooks/install-delete-guard.sh --nucleus-root "$R" --binary "$B/guard"
assert_eq "$RC" 0 "$OUT"
installed_cmd="$(jq -r '.hooks.PreToolUse[0].hooks[0].command' "$R/claude-config/settings.json")"
OUT="$(HOME="$H" NUCLEUS_DELETE_GUARD_CONFIG="$H/.config/nucleus/delete-guard.toml" NUCLEUS_DELETE_GUARD_STATE="$H/state" bash -c "$installed_cmd")"
assert_eq "$?" 0 "$OUT"
assert_contains "$OUT" "state: $R/claude-config/delete-guard-state"
assert_contains "$OUT" "[approvals]"
assert_not_contains "$OUT" "live fixture"
OUT="$(HOME="$H" "$R/claude-config/hooks/delete-guard.sh")"
assert_eq "$?" 0 "$OUT"
assert_contains "$OUT" "state: $R/claude-config/delete-guard-state"
assert_contains "$OUT" "[approvals]"
assert_not_contains "$OUT" "live fixture"
assert_eq "$(cat "$H/.config/nucleus/delete-guard.toml")" "live fixture"
mv "$R/claude-config/hooks/delete-guard" "$BOX/guard"
ln -s "$H/.config/nucleus" "$R/claude-config/hooks/delete-guard"
EXTRA_ENV="PATH=$B:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin" run tools/hooks/install-delete-guard.sh --nucleus-root "$R" --binary "$B/guard"
assert_eq "$RC" 1 "$OUT"
assert_contains "$OUT" "test guard destination is a symbolic link"
assert_eq "$(ls "$H/.config/nucleus")" "delete-guard.toml"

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
if [ "$1" = test ] || { [ "$1" = launchctl ] && [ "$2" = print ]; }; then exec "$@"; fi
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
  /usr/bin/python3)
    case "$4" in
      install) "$1" "$2" "$3" read "$5" "$6" "$7" > "$NUCLEUS_FAKE_SYSROOT$8/$7" ;;
      access) : ;;
      *) exit 99 ;;
    esac
    ;;
  tee) cat > "$NUCLEUS_FAKE_SYSROOT$2" ;;
  mv) mv "$2" "$NUCLEUS_FAKE_SYSROOT$3" "$NUCLEUS_FAKE_SYSROOT$4" ;;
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
  case "$os" in
    Linux) g=signer.service ;;
    Darwin)
      g=signer.plist
      OUT="$(printf '%s\n' "$OUT" | awk -v user="$(id -un)" '$0 == "        <string>" user "</string>" { $0="        <string>__WORKSPACE_USER__</string>" } { print }')"
      ;;
  esac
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
printf 'DISCORD_BOT_TOKEN=fixture\n' > "$R/.env"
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
printf 'DISCORD_BOT_TOKEN=fixture\n' > "$R/.env"
run tools/launchd/install.sh
assert_eq "$RC" 0
FAKE_DISABLED="dev.nucleus.discord" EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/restart-bots.sh --dry-run --force
assert_eq "$RC" 0
assert_contains "$OUT" "SKIP  dev.nucleus.discord — disabled"
assert_contains "$OUT" "DRY   dev.nucleus.whatsapp — would bootout"

test_case "launchd recycle respects a hold placed after bootout"
rm -f "$S/bootout" "$L/launchctl.log"
FAKE_DISABLED="dev.nucleus.whatsapp dev.nucleus.nucleus-dashboard" EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin FAKE_DISABLED_ON_BOOTOUT=dev.nucleus.discord" run tools/restart-bots.sh --force
assert_eq "$RC" 0
assert_contains "$OUT" "SKIP  dev.nucleus.discord — disabled"
assert_eq "$(grep -c '^launchctl bootstrap ' "$L/launchctl.log")" 0

test_case "launchd install rejects legacy disabled overrides before changing jobs"
new_box
EXTRA_ENV="FAKE_DISABLED_LEGACY=dev.nucleus.backup" run tools/launchd/install.sh --jobs backup
assert_eq "$RC" 1
assert_contains "$OUT" "dev.nucleus.backup has a launchd disabled override"
assert_eq "$(grep -c '^launchctl bootstrap ' "$L/launchctl.log")" 0

# ── the decider's installation (tools/deploy/setup-decider*.sh) ────────────
# These cases exercise Linux file ownership and GNU command options on the
# host, even though their systemd and privileged calls are simulated.
if [ "$(uname -s)" != Linux ]; then
  echo "Skipping Linux-only decider installer and certificate cases"
  finish
  exit "$?"
fi

# The scripts run as root on their machines. In the tests every root step
# goes through a fake step runner (NUCLEUS_TEST_STEP_RUNNER, honoured only
# with NUCLEUS_FAKE_SYSROOT) that counts the steps, fails the chosen one, and
# applies each step's effect under the box's system root.
decider_fakes() {
  cat > "$BOX/fake-decider" <<'EOF'
#!/usr/bin/env bash
# Fake nucleus-decider: check/keygen/init/pubkey on the settings' files under
# the fake system root; keygen and init refuse an existing file (as the real one).
cmd="$1" cfg="$3"
val() { sed -n "s/^$1 = \"\(.*\)\"/\1/p" "$cfg" | head -1; }
case "$cmd" in
  check) grep -q '^instance = "\(test\|live\)"' "$cfg" || { echo "bad settings" >&2; exit 1; }; echo "instance ok; 2 nodes" ;;
  keygen) k="${NUCLEUS_FAKE_SYSROOT:?}$(val key_file)"; [ ! -e "$k" ] || { echo "exists" >&2; exit 1; }; echo key > "$k"; echo FAKEDECIDERPUB= ;;
  init) f="${NUCLEUS_FAKE_SYSROOT:?}$(val state_file)"; [ ! -e "$f" ] || { echo "exists" >&2; exit 1; }; echo '{}' > "$f"; echo "state file written" ;;
  pubkey) echo FAKEDECIDERPUB= ;;
  *) exit 2 ;;
esac
EOF
  cat > "$BOX/fake-caddy" <<'EOF'
#!/usr/bin/env bash
[ -z "${FAKE_LOG:-}" ] || echo "caddy $*" >> "$FAKE_LOG/caddy.log"
case "$1" in
  version) echo "${FAKE_CADDY_VERSION:-v2.11.4} h1:fake" ;;
  list-modules) printf 'http.handlers.reverse_proxy\n%s\n' "${FAKE_CADDY_MODULE-dns.providers.cloudflare}" ;;
  adapt|validate) [ -f "$3" ] || exit 1; echo '{}' ;;
esac
exit 0
EOF
  cat > "$B/getent" <<'EOF'
#!/usr/bin/env bash
[ "$1" = passwd ] && [ -f "$FAKE_STATE/account.$2" ] && { echo "$2:x:999:999::/:/bin/false"; exit 0; }
exit 2
EOF
  ownership_fakes
  cat > "$B/step-runner" <<'EOF'
#!/usr/bin/env bash
# The fake root: one call per step of the script.
set -eu
n=$(( $(cat "$FAKE_STATE/steps" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$FAKE_STATE/steps"
echo "$*" >> "$FAKE_LOG/steps.log"
if [ "$n" = "${FAKE_FAIL_AT:-0}" ]; then echo "injected failure at step $n" >&2; exit 98; fi
map() { case "$1" in "${BOX_ROOT:?}"/*) printf '%s' "$1" ;; /*) printf '%s%s' "${NUCLEUS_FAKE_SYSROOT:?}" "$1" ;; *) printf '%s' "$1" ;; esac; }
mapped() { local a; for a in "$@"; do printf '%s\0' "$(map "$a")"; done; }
cmd="$1"; shift
# Every step that can create or change a file runs under fake-as: what it
# creates belongs to the step's user (root, or the user it runs as), unless
# the ownership fakes (install -o/-g, chown, chgrp, setfacl) recorded
# otherwise (the tests' `can` and `assert_access`).
as() { local u="$1"; shift; mapfile -d '' a < <(mapped "$@"); exec "${FAKE_ROOTBIN:?}/fake-as" "$u" "$NUCLEUS_FAKE_SYSROOT" -- "${a[@]}"; }
case "$cmd" in
  useradd) eval "last=\${$#}"; touch "$FAKE_STATE/account.$last" ;;
  userdel) rm -f "${FAKE_STATE:?}/account.$1" ;;
  usermod|systemctl|ufw|firewall-cmd) echo "$cmd $*" >> "$FAKE_LOG/system.log" ;;
  install|chown|chgrp|chmod|setfacl) as root "$FAKE_ROOTBIN/$cmd" "$@" ;;
  runuser) u="$2"; shift 2; [ "$1" = -- ] && shift; as "$u" "$@" ;;
  setpriv) u="$1"; shift; as "$u" "$@" ;;
  sh|rm|mv|cat|ln) as root "$cmd" "$@" ;;
  /*) as root "$cmd" "$@" ;;
  *) echo "unexpected root command $cmd" >&2; exit 99 ;;
esac
EOF
  chmod +x "$BOX/fake-decider" "$BOX/fake-caddy" "$B/getent" "$B/step-runner"
}
# ── owners, groups and modes across user boundaries ───────────────────────
# The tests run as one user, so a real root step's owner and group cannot be
# set. The ownership fakes in $BOX/rootbin (install, chown, chgrp, chmod,
# setfacl) apply the mode for real and record owner and group; fake-as runs a
# command as if by a given user and attributes what it created to that user
# (a redirection, mkdir, cp, a key generator …) unless a fake recorded
# otherwise. `can` then answers whether a user can read or change a path
# (folders above it included) from those records and the real modes: the
# review's H1 (a result file root:root 0640 that the receiving user cannot
# read) is a failing assertion here.
ownership_fakes() {
  FAKE_ROOTBIN="$BOX/rootbin"; mkdir -p "$FAKE_ROOTBIN"
  cat > "$FAKE_ROOTBIN/own-lib.sh" <<'EOF'
own_run_record() {  # <path> <owner|-> <group|->
  [ -n "${FAKE_RUN_RECORDS:-}" ] || { echo "an ownership fake ran outside fake-as" >&2; exit 97; }
  printf '%s\t%s\t%s\n' "$(stat -c %i -- "$1")" "$2" "$3" >> "$FAKE_RUN_RECORDS"
}
EOF
  cat > "$FAKE_ROOTBIN/install" <<'EOF'
#!/usr/bin/env bash
# Fake install: the real one with the mode; owner and group recorded (the
# defaults are the running user's, as for a real install).
. "$(dirname "$0")/own-lib.sh"
o="$FAKE_AS_USER" g="$FAKE_AS_USER" m="" dir=0 args=()
while [ $# -gt 0 ]; do case "$1" in -o) o="$2"; shift 2 ;; -g) g="$2"; shift 2 ;; -m) m="$2"; shift 2 ;; -d) dir=1; shift ;; --) shift; args+=("$@"); break ;; *) args+=("$1"); shift ;; esac; done
mo=(); [ -z "$m" ] || mo=(-m "$m")
if [ "$dir" = 1 ]; then
  /usr/bin/install -d "${mo[@]}" "${args[@]}" || exit
  for a in "${args[@]}"; do own_run_record "$a" "$o" "$g"; done
else
  src="${args[0]}" dst="${args[${#args[@]}-1]}"
  [ -d "$dst" ] && dst="$dst/${src##*/}"
  mkdir -p "${dst%/*}"
  /usr/bin/install "${mo[@]}" "$src" "$dst" || exit
  own_run_record "$dst" "$o" "$g"
fi
EOF
  cat > "$FAKE_ROOTBIN/chown" <<'EOF'
#!/usr/bin/env bash
. "$(dirname "$0")/own-lib.sh"
[ "$1" = -h ] && shift
spec="$1"; shift; o="${spec%%:*}" g=-; case "$spec" in *:*) g="${spec#*:}" ;; esac
for p in "$@"; do own_run_record "$p" "$o" "$g"; done
EOF
  cat > "$FAKE_ROOTBIN/chgrp" <<'EOF'
#!/usr/bin/env bash
. "$(dirname "$0")/own-lib.sh"
[ "$1" = -h ] && shift
g="$1"; shift
for p in "$@"; do own_run_record "$p" - "$g"; done
EOF
  cat > "$FAKE_ROOTBIN/chmod" <<'EOF'
#!/usr/bin/env bash
exec /usr/bin/chmod "$@"
EOF
  cat > "$FAKE_ROOTBIN/setfacl" <<'EOF'
#!/usr/bin/env bash
# Only `setfacl -m u:<user>:<perms> <path>…`.
[ "$1" = -m ] || { echo "fake setfacl: only -m" >&2; exit 2; }
e="$2"; shift 2
case "$e" in u:*:*) ;; *) echo "fake setfacl: only u:<user>:<perms>" >&2; exit 2 ;; esac
for p in "$@"; do printf '%s\t+acl\t%s\n' "$(stat -c %i -- "$p")" "${e#u:}" >> "${FAKE_RUN_RECORDS:?}"; done
EOF
  cat > "$FAKE_ROOTBIN/fake-as" <<'EOF'
#!/usr/bin/env bash
# fake-as <user> <tree> -- <command…>
set -u
user="$1" tree="$2"; shift 2; [ "${1:-}" = -- ] && shift
owners="${FAKE_STATE:?}/owners" acls="$FAKE_STATE/acls"
before="$(mktemp)"; find "$tree" -printf '%i\t%p\n' 2>/dev/null > "$before"
FAKE_RUN_RECORDS="$(mktemp)"; export FAKE_AS_USER="$user" FAKE_RUN_RECORDS
PATH="$(dirname "$0"):$PATH" "$@"; rc=$?
touch "$owners" "$acls"
after="$(mktemp)"; find "$tree" -printf '%i\t%p\n' 2>/dev/null > "$after"
# One pass: a path that is the same file as before keeps its record unless
# a fake recorded a change; a new name of a file that existed (mv, ln)
# keeps that file's owner; anything else was created now, by <user>.
awk -F'\t' -v OFS='\t' -v user="$user" -v own_out="$owners.add" -v acl_out="$acls.add" '
  FILENAME == ARGV[1] { own[$1] = $2 "\t" $3; next }
  FILENAME == ARGV[2] { bp[$2] = $1; if (!($1 in bi)) bi[$1] = $2; next }
  FILENAME == ARGV[3] { if ($2 == "+acl") acl[$1] = acl[$1] "\034" $3; else { ro[$1] = $2; rg[$1] = $3 }; next }
  {
    ino = $1; p = $2; new = 1
    if ((p in bp) && bp[p] == ino) { base = (p in own) ? own[p] : "root\troot"; new = 0 }
    else if (ino in bi) { q = bi[ino]; base = (q in own) ? own[q] : "root\troot" }
    else base = user "\t" user
    split(base, b, "\t")
    if (ino in ro) { o = ro[ino]; g = rg[ino]; if (o == "-") o = b[1]; if (g == "-") g = b[2]; print p, o, g > own_out }
    else if (new) print p, b[1], b[2] > own_out
    if (ino in acl) { n = split(acl[ino], a, "\034"); for (i = 2; i <= n; i++) print p, a[i] > acl_out }
  }' "$owners" "$before" "$FAKE_RUN_RECORDS" "$after"
[ ! -f "$owners.add" ] || { cat "$owners.add" >> "$owners"; rm -f "${owners:?}.add"; }
[ ! -f "$acls.add" ] || { cat "$acls.add" >> "$acls"; rm -f "${acls:?}.add"; }
rm -f "${after:?}"
rm -f "${before:?}" "${FAKE_RUN_RECORDS:?}"
exit "$rc"
EOF
  chmod +x "$FAKE_ROOTBIN"/*
}
# own_set <path> <owner> <group>: a folder the test makes as an install would.
own_set() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$S/owners"; }
# The records and the real modes, read once per check (no process per path).
declare -A OWN=() MODE=() ACL=()
access_snapshot() {
  local p o g m e
  OWN=() MODE=() ACL=()
  if [ -f "$S/owners" ]; then while IFS=$'\t' read -r p o g; do OWN["$p"]="$o	$g"; done < "$S/owners"; fi
  if [ -f "$S/acls" ]; then while IFS=$'\t' read -r p e; do ACL["$p|${e%%:*}"]="${e#*:}"; done < "$S/acls"; fi
  while IFS=$'\t' read -r p m; do MODE["$p"]="$m"; done < <(find "$BOX/sys" "$BOX/srv" "$BOX/job" -printf '%p\t%m\n' 2>/dev/null)
}
own_get() { [ -n "${OWN[$1]+x}" ] && printf '%s' "${OWN[$1]}" || printf 'root\troot'; }
may() {  # <user> <r|w|x> <path>: one permission check (the primary group has the user's name)
  local u="$1" want="$2" p="$3" rec o g mode bits acl
  [ -n "${MODE[$p]+x}" ] || return 1
  [ "$u" = root ] && return 0
  rec="${OWN[$p]:-root	root}"; o="${rec%%	*}" g="${rec#*	}"
  mode=$((8#${MODE[$p]}))
  if [ "$u" = "$o" ]; then bits=$(((mode >> 6) & 7)); elif [ "$u" = "$g" ]; then bits=$(((mode >> 3) & 7)); else bits=$((mode & 7)); fi
  acl="${ACL[$p|$u]:-}"
  if [ -n "$acl" ] && [ "$u" != "$o" ]; then
    bits=0
    case "$acl" in *r*) bits=$((bits | 4)) ;; esac
    case "$acl" in *w*) bits=$((bits | 2)) ;; esac
    case "$acl" in *x*) bits=$((bits | 1)) ;; esac
  fi
  case "$want" in r) [ $((bits & 4)) != 0 ] ;; w) [ $((bits & 2)) != 0 ] ;; x) [ $((bits & 1)) != 0 ] ;; esac
}
# can <user> <read|change> <path>: read: every folder above it up to the
# fake root searchable and the path readable; change: the path writable, or
# its entry replaceable (its folder writable, searchable, not sticky).
can() {
  local u="$1" how="$2" p="$3" d
  d="${p%/*}"
  while [ "$d" != "$BOX/sys" ] && [ "$d" != "$BOX/srv" ] && [ "$d" != "$BOX/job" ] && [ "$d" != "$BOX" ] && [ -n "$d" ]; do
    may "$u" x "$d" || return 1
    d="${d%/*}"
  done
  case "$how" in
    read) may "$u" r "$p" ;;
    change)
      may "$u" w "$p" && return 0
      d="${p%/*}"
      [ $((8#${MODE[$d]:-755} & 01000)) = 0 ] && may "$u" w "$d" && may "$u" x "$d" ;;
  esac
}
# assert_access <read|change> <path> <users allowed…>: each user of $USERS
# can exactly when listed (root always can). Call access_snapshot first.
assert_access() {
  local how="$1" p="$2" u allowed; shift 2
  [ -n "${MODE[$p]+x}" ] || { fail_test "no $p (to check who can $how it)"; return; }
  for u in $USERS; do
    allowed=0; case " $* " in *" $u "*) allowed=1 ;; esac
    if can "$u" "$how" "$p"; then
      [ "$allowed" = 1 ] || fail_test "$u can $how $p ($(own_get "$p" | tr '\t' :) ${MODE[$p]})"
    else
      [ "$allowed" = 0 ] || fail_test "$u cannot $how $p ($(own_get "$p" | tr '\t' :) ${MODE[$p]})"
    fi
  done
}
decider_config() {  # <state folder> [instance kind] → $BOX/decider.toml
  sed -e "s|__DEC_STATE__|$1|g" -e "s|^instance = \"test\"|instance = \"${2:-live}\"|" "$REAL_REPO/tools/decider/decider.toml.example" > "$BOX/decider.toml"
  [ -f "$BOX/delivery.pub" ] || ssh-keygen -q -t ed25519 -N '' -C job -f "$BOX/delivery" </dev/null
}
DEC_ARGS() { echo "--config $BOX/decider.toml --binary $BOX/fake-decider --caddy $BOX/fake-caddy --name decider.example.com --port 8443"; }
ROOTENV() { echo "NUCLEUS_FAKE_OS=Linux NUCLEUS_FAKE_UID=0 NUCLEUS_FAKE_ROOT_UID=$(id -u) NUCLEUS_TEST_STEP_RUNNER=$B/step-runner BOX_ROOT=$BOX FAKE_ROOTBIN=$BOX/rootbin FAKE_FAIL_AT=${1:-0}"; }
# shellcheck disable=SC2046

test_case "decider setup: a dry run prints every step and changes nothing"
new_box; decider_fakes; decider_config /var/lib/nucleus-decider
run tools/deploy/setup-decider.sh $(DEC_ARGS) --delivery-key "$BOX/delivery.pub"
assert_eq "$RC" 0 "$OUT"
for want in "+ useradd --system --user-group --no-create-home --home-dir /var/lib/nucleus-decider --shell /usr/sbin/nologin nucleus-decider" \
  "+ install -o root -g root -m 0755 $BOX/fake-decider /usr/local/lib/nucleus-decider/nucleus-decider" \
  "+ install -o root -g nucleus-decider -m 0640 $BOX/decider.toml /etc/nucleus-decider/decider.toml" \
  "+ install -d -o nucleus-decider -g nucleus-decider -m 0700 /var/lib/nucleus-decider" \
  "+ setsid --wait setpriv --reuid=nucleus-decider --regid=nucleus-decider --clear-groups -- /usr/local/lib/nucleus-decider/nucleus-decider check --config /etc/nucleus-decider/decider.toml" \
  "keygen --config /etc/nucleus-decider/decider.toml" "init --config /etc/nucleus-decider/decider.toml" \
  "+ install -o root -g root -m 0755 $BOX/fake-caddy /usr/local/lib/nucleus-decider-tls/caddy" \
  "+ install -d -o root -g nucleus-decider-tls -m 0750 /etc/nucleus-decider-tls/tls" \
  "--shell /bin/sh nucleus-decider-certin" "+ usermod -p * nucleus-decider-certin" \
  "/var/lib/nucleus-decider-certin/.ssh/authorized_keys" "/etc/systemd/system/nucleus-decider.service" \
  "/etc/systemd/system/nucleus-decider-tls.service" "/etc/systemd/system/nucleus-decider-certin.path" \
  "+ systemctl restart nucleus-decider.service" "NUCLEUS_DECIDER_URL=https://decider.example.com:8443" \
  "open TCP 8443" "dry run: nothing changed"; do
  assert_contains "$OUT" "$want"
done
assert_not_contains "$OUT" ".nucleus-instance" "the live instance gets no markers"
assert_not_contains "$OUT" ":443"
assert_not_contains "$OUT" "runuser" "no root terminal handed to another user (L11)"
# Review L7: the front's configuration is checked before it is installed.
adapt_line="$(printf '%s\n' "$OUT" | grep -n '^+ /usr/local/lib/nucleus-decider-tls/caddy adapt' | cut -d: -f1)"
install_line="$(printf '%s\n' "$OUT" | grep -n 'nucleus-decider-tls/Caddyfile$' | head -1 | cut -d: -f1)"
[ -n "$adapt_line" ] && [ -n "$install_line" ] && [ "$adapt_line" -lt "$install_line" ] || fail_test "the Caddyfile is installed before it is checked ($adapt_line, $install_line)"
assert_contains "$OUT" "+ systemctl reset-failed nucleus-decider-certin.path"
assert_contains "$OUT" "+ systemctl start nucleus-decider-certin.path nucleus-decider-certin.timer"
[ -z "$(find "$BOX/sys" -mindepth 1 2>/dev/null)" ] || fail_test "the dry run wrote under the system root"
[ ! -e "$L/steps.log" ] || fail_test "the dry run ran a step"
run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply
assert_eq "$RC" 1 "--apply as a user"
assert_contains "$OUT" "--apply needs root"

test_case "decider setup refuses a missing front binary, ports 80 and 443, a public listen and files outside the state folder"
new_box; decider_fakes; decider_config /var/lib/nucleus-decider
run tools/deploy/setup-decider.sh --config "$BOX/decider.toml" --binary "$BOX/fake-decider" --caddy "$BOX/no-caddy" --name decider.example.com --port 8443
assert_eq "$RC" 2; assert_contains "$OUT" "This script downloads nothing"
for p in 80 443 1023 70000 7390 x; do
  run tools/deploy/setup-decider.sh --config "$BOX/decider.toml" --binary "$BOX/fake-decider" --caddy "$BOX/fake-caddy" --name decider.example.com --port "$p"
  assert_eq "$RC" 2 "port $p: $OUT"
done
run tools/deploy/setup-decider.sh --config "$BOX/decider.toml" --binary "$BOX/fake-decider" --caddy "$BOX/fake-caddy" --name decider --port 8443
assert_eq "$RC" 2 "a short name"
sed -i 's|^listen = .*|listen = "192.0.2.10:7390"|' "$BOX/decider.toml"
run tools/deploy/setup-decider.sh $(DEC_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "loopback"
decider_config /var/lib/elsewhere
run tools/deploy/setup-decider.sh $(DEC_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "must be in /var/lib/nucleus-decider"
decider_config /var/lib/nucleus-decider test
run tools/deploy/setup-decider.sh $(DEC_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "this is the live instance"
decider_config /var/lib/nucleus-decider
printf 'command="x" ssh-ed25519 AAAA\n' > "$BOX/bad.pub"
run tools/deploy/setup-decider.sh $(DEC_ARGS) --delivery-key "$BOX/bad.pub"; assert_eq "$RC" 2 "a key with options"

test_case "decider setup: the settings template and a test prefix's own names"
new_box; decider_fakes
run tools/deploy/setup-decider.sh --print-config-template
assert_eq "$RC" 0
assert_contains "$OUT" 'state_file = "/var/lib/nucleus-decider/state.json"'
assert_contains "$OUT" 'instance = "live"'
printf '[instance]\ntest = true\n' > "$R/nucleus.toml"; printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
run tools/deploy/setup-decider.sh --print-config-template
assert_contains "$OUT" 'key_file = "/var/lib/test.copy-decider/decider.key"'
assert_contains "$OUT" 'instance = "test"'
decider_config /var/lib/test.copy-decider test
run tools/deploy/setup-decider.sh $(DEC_ARGS)
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "prepare-decider-dir /var/lib/test.copy-decider .nucleus-instance test.copy"
assert_contains "$OUT" "useradd --system --user-group --no-create-home --home-dir /var/lib/test.copy-decider --shell /usr/sbin/nologin test-copy-decider"
assert_contains "$OUT" "/etc/systemd/system/test-copy-decider-tls.service"
for live in /usr/local/lib/nucleus-decider /etc/nucleus-decider /var/lib/nucleus-decider " nucleus-decider.service"; do assert_not_contains "$OUT" "$live"; done
# A folder of this prefix without its marker is another install's: refused.
mkdir -p "$BOX/sys/etc/test.copy-decider"
run tools/deploy/setup-decider.sh $(DEC_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "was not created for the prefix test.copy"
rmdir "$BOX/sys/etc/test.copy-decider"; ln -s "$BOX" "$BOX/sys/etc/test.copy-decider"
run tools/deploy/setup-decider.sh $(DEC_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "symbolic link"
rm "$BOX/sys/etc/test.copy-decider"
touch "$S/account.test-copy-decider"
run tools/deploy/setup-decider.sh $(DEC_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "the account test-copy-decider exists"

decider_apply_loop() {  # <label> <script> <check function> [args…]: fail every step in turn, then run again
  local label="$1" script="$2" check="$3"; shift 3
  local fail_at=0 total=0
  while :; do
    rm -rf "${BOX:?}/sys"; rm -f "${S:?}"/account.* "${S:?}/steps" "${S:?}/owners" "${S:?}/acls" "${L:?}/steps.log"; mkdir -p "$BOX/sys"
    EXTRA_ENV="$(ROOTENV "$fail_at")" run "$script" "$@" --apply
    if [ "$fail_at" = 0 ]; then
      assert_eq "$RC" 0 "$label baseline: $OUT"
      total="$(cat "$S/steps")"
    else
      assert_eq "$RC" 98 "$label interrupted at step $fail_at: $OUT"
      EXTRA_ENV="$(ROOTENV 0)" run "$script" "$@" --apply
      assert_eq "$RC" 0 "$label retry after step $fail_at ($(sed -n "${fail_at}p" "$L/steps.log")): $OUT"
    fi
    "$check" "$fail_at"
    [ "$CURRENT_FAILED" = 0 ] || { echo "    (at step $fail_at: $(sed -n "${fail_at}p" "$L/steps.log"))"; break; }
    [ "$fail_at" -lt "$total" ] || break
    fail_at=$((fail_at + 1))
  done
  [ "$total" -gt 15 ] || fail_test "$label: only $total steps were counted"
}
decider_installed() {  # <base> <user>
  local sr="$BOX/sys" b="$1" u="$2" f d a
  for f in "/usr/local/lib/$b/nucleus-decider" "/usr/local/lib/$b/decider-cert-in" "/etc/$b/decider.toml" "/var/lib/$b/decider.key" "/var/lib/$b/state.json" \
           "/usr/local/lib/$b-tls/caddy" "/etc/$b-tls/Caddyfile" "/var/lib/$b-certin/.ssh/authorized_keys" \
           "/etc/systemd/system/$u.service" "/etc/systemd/system/$u-tls.service" "/etc/systemd/system/$u-certin.path" "/etc/systemd/system/$u-certin.service" \
           "/etc/systemd/system/$u-certin.timer"; do
    [ -f "$sr$f" ] || fail_test "missing $f"
  done
  for d in "/var/lib/$b-certin/inbox" "/var/lib/$b-certin/stage" "/var/lib/$b-certin/result" "/etc/$b-tls/tls" "/var/lib/$b-tls"; do [ -d "$sr$d" ] || fail_test "missing $d"; done
  # Review H3: the units run only the root-owned installed copies.
  for f in "$sr"/etc/systemd/system/"$u"*; do assert_not_contains "$(cat "$f")" "$BOX" "$f names a path of the checkout or the inputs"; done
  for a in "$u" "$u-tls" "$u-certin"; do [ -f "$S/account.$a" ] || fail_test "no account $a"; done
}
check_live_decider() {
  decider_installed nucleus-decider nucleus-decider
  local cf unit; cf="$(cat "$BOX/sys/etc/nucleus-decider-tls/Caddyfile" 2>/dev/null)"
  assert_contains "$cf" "https://decider.example.com:8443 {"
  assert_contains "$cf" "reverse_proxy 127.0.0.1:7390"
  assert_contains "$cf" "auto_https off"
  assert_contains "$cf" "max_size 8192"
  assert_contains "$cf" "admin unix//run/nucleus-decider-tls/admin.sock"
  assert_not_contains "$cf" "__"
  assert_contains "$(cat "$BOX/sys/var/lib/nucleus-decider-certin/.ssh/authorized_keys" 2>/dev/null)" \
    'restrict,command="/usr/local/lib/nucleus-decider/decider-cert-in receive --inbox /var/lib/nucleus-decider-certin/inbox --result /var/lib/nucleus-decider-certin/result --name decider.example.com" ssh-ed25519 '
  unit="$(cat "$BOX/sys/etc/systemd/system/nucleus-decider.service" 2>/dev/null)"
  assert_contains "$unit" "ExecStart=/usr/local/lib/nucleus-decider/nucleus-decider serve --config /etc/nucleus-decider/decider.toml"
  assert_contains "$unit" "ReadWritePaths=/var/lib/nucleus-decider"
  assert_not_contains "$unit" "nucleus-instance"
  assert_contains "$(cat "$BOX/sys/etc/systemd/system/nucleus-decider-certin.service" 2>/dev/null)" "--name decider.example.com --unit nucleus-decider-tls.service"
  # The root installer may write only the front's certificate folder, the
  # result, the inbox and its stage; no start limit, a time limit (M1, M2).
  local in_unit; in_unit="$(cat "$BOX/sys/etc/systemd/system/nucleus-decider-certin.service" 2>/dev/null)"
  for want in "ReadWritePaths=/etc/nucleus-decider-tls/tls /var/lib/nucleus-decider-certin/result /var/lib/nucleus-decider-certin/inbox /var/lib/nucleus-decider-certin/stage" \
    "ProtectSystem=strict" "StartLimitIntervalSec=0" "TimeoutStartSec=120" "PrivateNetwork=yes" "CapabilityBoundingSet=CAP_CHOWN CAP_DAC_OVERRIDE CAP_FOWNER" \
    "--stage /var/lib/nucleus-decider-certin/stage --from-user nucleus-decider-certin" "--path-unit nucleus-decider-certin.path"; do
    assert_contains "$in_unit" "$want"
  done
  assert_contains "$(cat "$BOX/sys/etc/systemd/system/nucleus-decider-certin.path" 2>/dev/null)" "PathExists=/var/lib/nucleus-decider-certin/inbox/bundle.pem"
  assert_contains "$(cat "$BOX/sys/etc/systemd/system/nucleus-decider-certin.timer" 2>/dev/null)" "OnUnitInactiveSec=5min"
  # Review L6: the front is skipped, not restarted in a loop, before a certificate.
  assert_contains "$(cat "$BOX/sys/etc/systemd/system/nucleus-decider-tls.service" 2>/dev/null)" "ConditionPathExists=/etc/nucleus-decider-tls/tls/cert.pem"
  public_server_access nucleus-decider nucleus-decider
}
# Every file of the public side that one user writes and another reads
# (review H1): who can read it and who can change it.
public_server_access() {  # <base> <user>
  local sr="$BOX/sys" b="$1" u="$2" f
  USERS="$u $u-tls $u-certin someone-else"
  local all="$USERS"
  access_snapshot
  assert_access read "$sr/etc/$b/decider.toml" "$u"
  assert_access change "$sr/etc/$b/decider.toml"
  assert_access read "$sr/var/lib/$b/decider.key" "$u"
  assert_access read "$sr/var/lib/$b/state.json" "$u"
  for f in "/usr/local/lib/$b/nucleus-decider" "/usr/local/lib/$b/decider-cert-in" "/usr/local/lib/$b-tls/caddy" \
           "/etc/systemd/system/$u.service" "/etc/systemd/system/$u-tls.service" "/etc/systemd/system/$u-certin.path" \
           "/etc/systemd/system/$u-certin.service" "/etc/systemd/system/$u-certin.timer" "/var/lib/$b-certin/.ssh/authorized_keys"; do
    assert_access read "$sr$f" $all
    assert_access change "$sr$f"
  done
  assert_access read "$sr/etc/$b-tls/Caddyfile" "$u-tls"
  assert_access change "$sr/etc/$b-tls/Caddyfile"
  assert_access read "$sr/etc/$b-tls/tls" "$u-tls"
  assert_access change "$sr/etc/$b-tls/tls"
  assert_access read "$sr/var/lib/$b-certin/inbox" "$u-certin"
  assert_access change "$sr/var/lib/$b-certin/inbox" "$u-certin"
  assert_access read "$sr/var/lib/$b-certin/result" "$u-certin"
  assert_access change "$sr/var/lib/$b-certin/result"
  assert_access read "$sr/var/lib/$b-certin/stage"
  assert_access change "$sr/var/lib/$b-certin/stage"
}
test_case "decider setup --apply can be repeated after a failure at every step (live names)"
new_box; decider_fakes; decider_config /var/lib/nucleus-decider
decider_apply_loop live tools/deploy/setup-decider.sh check_live_decider $(DEC_ARGS) --delivery-key "$BOX/delivery.pub"
# Once more on the installed state: the key and the state are kept.
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "key exists: /var/lib/nucleus-decider/decider.key (never replaced)"
assert_contains "$OUT" "state file exists: /var/lib/nucleus-decider/state.json (never replaced)"
assert_contains "$OUT" "FAKEDECIDERPUB="

check_test_decider() {
  local d
  decider_installed test.copy-decider test-copy-decider
  for d in /var/lib/test.copy-decider /etc/test.copy-decider /usr/local/lib/test.copy-decider /etc/test.copy-decider-tls \
           /usr/local/lib/test.copy-decider-tls /var/lib/test.copy-decider-tls /var/lib/test.copy-decider-certin; do
    assert_eq "$(cat "$BOX/sys$d/.nucleus-instance" 2>/dev/null)" test.copy "marker of $d"
  done
  assert_contains "$(cat "$BOX/sys/etc/systemd/system/test-copy-decider-tls.service" 2>/dev/null)" "# nucleus-instance: test.copy"
  [ ! -e "$BOX/sys/var/lib/nucleus-decider" ] || fail_test "the live state folder was written"
  public_server_access test.copy-decider test-copy-decider
}
test_case "decider setup --apply of a test prefix: markers first, repeatable after every step, beside the live names"
new_box; decider_fakes
printf '[instance]\ntest = true\n' > "$R/nucleus.toml"; printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
decider_config /var/lib/test.copy-decider test
sed -i 's|^listen = .*|listen = "127.0.0.1:7391"|' "$BOX/decider.toml"
decider_apply_loop test tools/deploy/setup-decider.sh check_test_decider $(DEC_ARGS) --delivery-key "$BOX/delivery.pub"

test_case "decider setup: the firewall rule only with --apply-firewall, and the removal keeps the key"
new_box; decider_fakes; decider_config /var/lib/nucleus-decider
printf '#!/bin/sh\nexit 0\n' > "$B/ufw"; chmod +x "$B/ufw"
run tools/deploy/setup-decider.sh $(DEC_ARGS)
assert_contains "$OUT" "  ufw allow 8443/tcp"; assert_not_contains "$OUT" "+ ufw"
run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply-firewall
assert_contains "$OUT" "+ ufw allow 8443/tcp"
# Review M6: firewalld gets the one port, running and saved, never a reload.
rm -f "${B:?}/ufw"; printf '#!/bin/sh\nexit 0\n' > "$B/firewall-cmd"; chmod +x "$B/firewall-cmd"
run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply-firewall
assert_contains "$OUT" "+ firewall-cmd --add-port=8443/tcp"
assert_contains "$OUT" "+ firewall-cmd --permanent --add-port=8443/tcp"
assert_contains "$OUT" "applied above: one port added with firewall-cmd, running and saved, no reload"
assert_not_contains "$OUT" "--reload"
rm -f "${B:?}/firewall-cmd"
if ! PATH="$B:/usr/bin:/bin" command -v ufw >/dev/null && ! PATH="$B:/usr/bin:/bin" command -v firewall-cmd >/dev/null; then
  run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply-firewall
  assert_contains "$OUT" "plain nftables or iptables, a cloud security group"
fi
run tools/deploy/setup-decider.sh --remove
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "+ systemctl disable --now nucleus-decider-certin.path"
assert_contains "$OUT" "+ rm -rf /var/lib/nucleus-decider-certin"
assert_contains "$OUT" "kept: /etc/nucleus-decider (settings), /var/lib/nucleus-decider"
printf '%s\n' "$OUT" | grep -qx '+ rm -rf /var/lib/nucleus-decider' && fail_test "the removal deletes the decider's key"
printf '%s\n' "$OUT" | grep -qx '+ userdel nucleus-decider' && fail_test "the removal deletes the decider's account"
assert_contains "$OUT" "+ systemctl disable --now nucleus-decider-certin.timer"
assert_contains "$OUT" "AllowUsers/AllowGroups entry for"
assert_contains "$OUT" "/usr/local/bin/nucleus-decider"

test_case "decider setup refuses files root would run that others can change (review H3), a wrong pin, and a test instance on the live ports (L8)"
new_box; decider_fakes; decider_config /var/lib/nucleus-decider
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider.sh $(DEC_ARGS) --caddy-sha256 "$(printf '0%.0s' $(seq 64))" --apply
assert_eq "$RC" 2; assert_contains "$OUT" "does not have the SHA-256 given by --caddy-sha256"
[ -z "$(find "$BOX/sys" -mindepth 1 2>/dev/null)" ] || fail_test "a refused run changed something"
for f in "$BOX/fake-decider:the decider binary" "$BOX/fake-caddy:the web server binary" "$BOX/decider.toml:the settings file" \
         "$R/tools/deploy/decider-cert-in.sh:the helper" "$R/tools/deploy/decider-certin.service.example:the helper"; do
  chmod g+w "${f%%:*}"
  EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply
  assert_eq "$RC" 2 "${f%%:*} writable by its group: $OUT"; assert_contains "$OUT" "${f#*:} ${f%%:*}"
  chmod g-w "${f%%:*}"
done
chmod g+w "$R/tools/deploy"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply
assert_eq "$RC" 2; assert_contains "$OUT" "run this from a root-owned copy of the repository"
chmod g-w "$R/tools/deploy"
EXTRA_ENV="$(ROOTENV 0) NUCLEUS_FAKE_ROOT_UID=4242" run tools/deploy/setup-decider.sh $(DEC_ARGS) --apply
assert_eq "$RC" 2; assert_contains "$OUT" "is not owned by root or is writable by others"
# A test instance on the live decider's front port is refused.
mkdir -p "$BOX/sys/etc/nucleus-decider-tls"; printf 'https://decider.example.com:8443 {\n}\n' > "$BOX/sys/etc/nucleus-decider-tls/Caddyfile"
printf '[instance]\ntest = true\n' > "$R/nucleus.toml"; printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
decider_config /var/lib/test.copy-decider test
sed -i 's|^listen = .*|listen = "127.0.0.1:7391"|' "$BOX/decider.toml"
run tools/deploy/setup-decider.sh $(DEC_ARGS)
assert_eq "$RC" 2; assert_contains "$OUT" "port 8443 is the live decider's"

# ── the certificate job (setup-decider-cert.sh) ─────────────────────────────
cert_inputs() {
  printf 'OTHER=1\nCF_API_TOKEN=tok-secret-value-123\n' > "$BOX/dns.env"; chmod 0600 "$BOX/dns.env"
  printf 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHostKeyOfThePublicServerForTestsOnly01 root@server\n' > "$BOX/host.pub"
}
CERT_ARGS() { echo "--name decider.example.com --front-port 8443 --ssh-host 192.0.2.10 --ssh-port 2222 --host-key $BOX/host.pub --caddy $BOX/fake-caddy --token-file $BOX/dns.env"; }

test_case "decider certificate job: a dry run prints every step, never the token"
new_box; decider_fakes; cert_inputs
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS)
assert_eq "$RC" 0 "$OUT"
for want in "useradd --system --user-group --no-create-home --home-dir /var/lib/nucleus-decider-cert/caddy --shell /usr/sbin/nologin nucleus-decider-cert" \
  "useradd --system --user-group --no-create-home --home-dir /var/lib/nucleus-decider-cert/push --shell /usr/sbin/nologin nucleus-decider-certpush" \
  "+ install -o root -g root -m 0755 $BOX/fake-caddy /usr/local/lib/nucleus-decider-cert/caddy" \
  "/usr/local/lib/nucleus-decider-cert/decider-cert-push" "/etc/nucleus-decider-cert/caddy.json" "/etc/nucleus-decider-cert/known_hosts" \
  "extract-dns-token $BOX/dns.env CF_API_TOKEN /etc/nucleus-decider-cert/dns-token" \
  "setpriv --reuid=nucleus-decider-certpush --regid=nucleus-decider-certpush --clear-groups -- sh -eu -c" "ssh-keygen -q -t ed25519" \
  "validate /usr/local/lib/nucleus-decider-cert/caddy /etc/nucleus-decider-cert/caddy.json /run/credentials/nucleus-decider-cert.service/dns-token" \
  "/etc/systemd/system/nucleus-decider-cert.service" "/etc/systemd/system/nucleus-decider-cert-push.timer" \
  "+ systemctl enable nucleus-decider-cert.service nucleus-decider-cert-push.timer" "nucleus-decider-certin@192.0.2.10 port 2222" \
  "served check https://decider.example.com:8443" "dry run: nothing changed"; do
  assert_contains "$OUT" "$want"
done
assert_not_contains "$OUT" "tok-secret-value-123"
assert_not_contains "$OUT" "set -a" "the token file is never sourced"
[ -z "$(find "$BOX/sys" -mindepth 1 2>/dev/null)" ] || fail_test "the dry run wrote under the system root"

test_case "decider certificate job refuses a Caddy without the DNS module or older than 2.8, a readable or group-writable token file and a missing variable"
new_box; decider_fakes; cert_inputs
EXTRA_ENV="FAKE_CADDY_MODULE=" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS)
assert_eq "$RC" 2; assert_contains "$OUT" "no dns.providers.cloudflare module"
EXTRA_ENV="FAKE_CADDY_VERSION=v2.7.6" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS)
assert_eq "$RC" 2; assert_contains "$OUT" "needs Caddy 2.8 or later"
chmod 0644 "$BOX/dns.env"
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "readable or writable by others"
# Review M3: a token file writable by its group gives that group root.
chmod 0620 "$BOX/dns.env"
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "writable by its group"
printf 'OTHER=1\n' > "$BOX/dns.env"; chmod 0600 "$BOX/dns.env"
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "has no CF_API_TOKEN"
cert_inputs; : > "$BOX/host.pub"
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS); assert_eq "$RC" 2; assert_contains "$OUT" "holds no SSH host public key"
cert_inputs
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --dns-provider 'x;y'; assert_eq "$RC" 2
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS | sed 's/--front-port 8443//'); assert_eq "$RC" 2; assert_contains "$OUT" "--front-port"

test_case "decider certificate job: the token file is parsed, never run as shell (review M3)"
new_box; decider_fakes; cert_inputs
# Valid for systemd, code for a shell that sources the file.
printf 'X=a touch %s/pwned-word\nY=$(touch %s/pwned-subst)\nCF_API_TOKEN=tok-secret-value-123\n' "$BOX" "$BOX" > "$BOX/dns.env"; chmod 0600 "$BOX/dns.env"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_eq "$RC" 0 "$OUT"
[ ! -e "$BOX/pwned-word" ] && [ ! -e "$BOX/pwned-subst" ] || fail_test "a line of the token file was run"
assert_eq "$(cat "$BOX/sys/etc/nucleus-decider-cert/dns-token" 2>/dev/null)" tok-secret-value-123 "only the value, without a newline"
assert_eq "$(wc -c < "$BOX/sys/etc/nucleus-decider-cert/dns-token")" 20
# A quoted value; a value that is not one plain token is refused.
printf 'CF_API_TOKEN="tok-quoted-456"\n' > "$BOX/dns.env"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_eq "$(cat "$BOX/sys/etc/nucleus-decider-cert/dns-token" 2>/dev/null)" tok-quoted-456
printf 'CF_API_TOKEN=two words\n' > "$BOX/dns.env"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_eq "$RC" 2; assert_contains "$OUT" "is not one plain token"

test_case "decider certificate job: the Caddy binary is root-owned and pinned (review M7), the scripts root-owned (review H3)"
new_box; decider_fakes; cert_inputs
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --caddy-sha256 "$(printf '0%.0s' $(seq 64))" --apply
assert_eq "$RC" 2; assert_contains "$OUT" "does not have the SHA-256 given by --caddy-sha256"
[ -z "$(find "$BOX/sys" -mindepth 1 2>/dev/null)" ] || fail_test "a refused run changed something"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --caddy-sha256 "$(sha256sum "$BOX/fake-caddy" | cut -d' ' -f1)" --apply
assert_eq "$RC" 0 "the right pin: $OUT"
assert_eq "$(sha256sum < "$BOX/sys/usr/local/lib/nucleus-decider-cert/caddy")" "$(sha256sum < "$BOX/fake-caddy")" "the unit runs the root-owned copy"
chmod g+w "$BOX/fake-caddy"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_eq "$RC" 2; assert_contains "$OUT" "the Caddy binary $BOX/fake-caddy"; assert_contains "$OUT" "writable by its group or by others"
chmod g-w "$BOX/fake-caddy"
# Not root's (the uid that stands for root in the tests is another one).
EXTRA_ENV="$(ROOTENV 0) NUCLEUS_FAKE_ROOT_UID=4242" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_eq "$RC" 2; assert_contains "$OUT" "is not owned by root or is writable by others; run this from a root-owned copy"
chmod g+w "$R/tools/deploy/decider-cert-push.sh"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_eq "$RC" 2; assert_contains "$OUT" "the helper $R/tools/deploy/decider-cert-push.sh"
chmod g-w "$R/tools/deploy/decider-cert-push.sh"
chmod g+w "$R/tools/deploy/setup-decider-cert.sh"
run tools/deploy/setup-decider-cert.sh $(CERT_ARGS)
assert_eq "$RC" 0 "a dry run as a user reads nothing as root: $OUT"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_eq "$RC" 2; assert_contains "$OUT" "setup-decider-cert.sh (uid"
chmod g-w "$R/tools/deploy/setup-decider-cert.sh"

check_cert_job() {
  local sr="$BOX/sys" f j u p st=/var/lib/nucleus-decider-cert
  for f in /usr/local/lib/nucleus-decider-cert/decider-cert-push /usr/local/lib/nucleus-decider-cert/caddy /etc/nucleus-decider-cert/caddy.json \
           /etc/nucleus-decider-cert/known_hosts /etc/nucleus-decider-cert/dns-token $st/push/id_ed25519 $st/push/id_ed25519.pub \
           /etc/systemd/system/nucleus-decider-cert.service /etc/systemd/system/nucleus-decider-cert-push.service /etc/systemd/system/nucleus-decider-cert-push.timer; do
    [ -f "$sr$f" ] || fail_test "missing $f"
  done
  [ -f "$S/account.nucleus-decider-cert" ] && [ -f "$S/account.nucleus-decider-certpush" ] || fail_test "no accounts"
  j="$(cat "$sr/etc/nucleus-decider-cert/caddy.json" 2>/dev/null)"
  assert_contains "$j" '"automate": ["decider.example.com"]'
  assert_contains "$j" '"api_token": "{file./run/credentials/nucleus-decider-cert.service/dns-token}"'
  assert_contains "$j" '"admin": { "disabled": true'
  assert_not_contains "$j" '"email"'
  printf '%s' "$j" | python3 -c 'import json,sys; json.load(sys.stdin)' || fail_test "caddy.json is not JSON"
  # Review H2: the token is a credential of the issuer's unit, in no
  # environment; the pusher is another user, the units run root-owned copies.
  u="$(cat "$sr/etc/systemd/system/nucleus-decider-cert.service" 2>/dev/null)"
  assert_contains "$u" "LoadCredential=dns-token:/etc/nucleus-decider-cert/dns-token"
  assert_not_contains "$u" "EnvironmentFile"
  assert_contains "$u" "User=nucleus-decider-cert"
  assert_contains "$u" "ExecStart=/usr/local/lib/nucleus-decider-cert/caddy run --config /etc/nucleus-decider-cert/caddy.json"
  assert_contains "$u" "ProtectProc=invisible"
  p="$(cat "$sr/etc/systemd/system/nucleus-decider-cert-push.service" 2>/dev/null)"
  assert_contains "$p" "User=nucleus-decider-certpush"
  assert_contains "$p" "StartLimitIntervalSec=0"
  assert_contains "$p" "ExecStartPre=+/usr/local/lib/nucleus-decider-cert/decider-cert-push export --data $st/caddy --issuer-key acme-v02.api.letsencrypt.org-directory --name decider.example.com --issuer nucleus-decider-cert --out $st/out --group nucleus-decider-certpush"
  assert_contains "$p" "--cert-dir $st/out --name decider.example.com --front-port 8443 --target nucleus-decider-certin@192.0.2.10 --port 2222"
  assert_contains "$p" "--status $st/status/status.json"
  assert_contains "$p" "ReadWritePaths=$st/status"
  assert_contains "$(cat "$sr/etc/systemd/system/nucleus-decider-cert-push.timer" 2>/dev/null)" "OnCalendar=hourly"
  for f in "$u" "$p"; do assert_not_contains "$f" "$BOX" "a unit names a path of the checkout or the inputs"; done
  assert_contains "$(cat "$sr/etc/nucleus-decider-cert/known_hosts" 2>/dev/null)" "[192.0.2.10]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHostKeyOfThePublicServerForTestsOnly01"
  # The token is in exactly one installed file and in no log.
  assert_eq "$(grep -rl "tok-secret-value-123" "$sr" 2>/dev/null)" "$sr/etc/nucleus-decider-cert/dns-token"
  if grep -rq "tok-secret-value-123" "$L" 2>/dev/null; then fail_test "the token was logged"; fi
  # Who can read and change what (reviews H1, H2, M8).
  USERS="nucleus-decider-cert nucleus-decider-certpush someone-else"
  access_snapshot
  assert_access read "$sr/etc/nucleus-decider-cert/dns-token"
  assert_access change "$sr/etc/nucleus-decider-cert/dns-token"
  assert_access read "$sr/etc/nucleus-decider-cert/caddy.json" nucleus-decider-cert
  assert_access change "$sr/etc/nucleus-decider-cert/caddy.json"
  for f in /etc/nucleus-decider-cert/known_hosts /usr/local/lib/nucleus-decider-cert/caddy /usr/local/lib/nucleus-decider-cert/decider-cert-push \
           /etc/systemd/system/nucleus-decider-cert.service /etc/systemd/system/nucleus-decider-cert-push.service /etc/systemd/system/nucleus-decider-cert-push.timer; do
    assert_access read "$sr$f" $USERS
    assert_access change "$sr$f"
  done
  assert_access change "$sr$st"
  assert_access read "$sr$st/caddy" nucleus-decider-cert
  assert_access change "$sr$st/caddy" nucleus-decider-cert
  assert_access read "$sr$st/push/id_ed25519" nucleus-decider-certpush
  assert_access change "$sr$st/push" nucleus-decider-certpush
  assert_access read "$sr$st/out" nucleus-decider-certpush
  assert_access change "$sr$st/out"
  assert_access read "$sr$st/status" $USERS
  assert_access change "$sr$st/status" nucleus-decider-certpush
}
test_case "decider certificate job --apply can be repeated after a failure at every step; the token only in its credential file"
new_box; decider_fakes; cert_inputs
decider_apply_loop cert tools/deploy/setup-decider-cert.sh check_cert_job $(CERT_ARGS)
assert_not_contains "$OUT" "tok-secret-value-123"
assert_contains "$OUT" "ssh-ed25519 "
assert_contains "$OUT" "can now be read by root and by the issuer's Caddy only"
EXTRA_ENV="$(ROOTENV 0)" run tools/deploy/setup-decider-cert.sh $(CERT_ARGS) --apply
assert_contains "$OUT" "delivery key exists: /var/lib/nucleus-decider-cert/push/id_ed25519 (never replaced)"

test_case "decider certificate job: the renewal test and the removal"
new_box; decider_fakes; cert_inputs
run tools/deploy/setup-decider-cert.sh --force-renewal
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "+ systemctl stop nucleus-decider-cert.service"
assert_contains "$OUT" "+ mv /var/lib/nucleus-decider-cert/caddy/certificates /var/lib/nucleus-decider-cert/caddy/certificates.replaced-"
assert_contains "$OUT" "systemctl start nucleus-decider-cert-push.service"
run tools/deploy/setup-decider-cert.sh --remove
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "+ systemctl disable --now nucleus-decider-cert-push.timer"
assert_contains "$OUT" "+ userdel nucleus-decider-cert"
assert_contains "$OUT" "+ userdel nucleus-decider-certpush"

# ── the certificate's way: push → forced command → root installer ──────────
make_certs() {  # → $BOX/pki: a test CA and bundles (good, wrong name, key mismatch, expired)
  local p="$BOX/pki"; mkdir -p "$p"
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$p/ca.key" -out "$p/ca.pem" -subj /CN=Test-CA -days 30 2>/dev/null
  leaf() {  # <name> <host> [extra x509 args]
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$p/$1.key" -out "$p/$1.csr" -subj "/CN=$2" 2>/dev/null
    printf 'subjectAltName=DNS:%s\n' "$2" > "$p/$1.ext"
    openssl x509 -req -in "$p/$1.csr" -CA "$p/ca.pem" -CAkey "$p/ca.key" -CAcreateserial -out "$p/$1.crt" -extfile "$p/$1.ext" "${@:3}" 2>/dev/null
    cat "$p/$1.crt" "$p/ca.pem" "$p/$1.key" > "$p/$1.bundle"
  }
  leaf good decider.example.com -days 20
  leaf other other.example.com -days 20
  leaf old decider.example.com -not_before 20200101000000Z -not_after 20200201000000Z
  leaf good2 decider.example.com -days 25
  leaf future decider.example.com -not_before "$(date -u -d '+5 days' +%Y%m%d%H%M%SZ)" -not_after "$(date -u -d '+30 days' +%Y%m%d%H%M%SZ)"
  cat "$p/good.crt" "$p/other.key" > "$p/mismatch.bundle"
}
cert_in() { bash "$R/tools/deploy/decider-cert-in.sh" "$@"; }

test_case "decider certificate receiver: the validation refuses what the front must not serve"
new_box; make_certs
P="$BOX/pki"
OUT="$(cert_in check --name decider.example.com --ca-file "$P/ca.pem" < "$P/good.bundle")"; assert_eq "$?" 0 "$OUT"
assert_matches "$OUT" '^[0-9]{10}$'
for c in "other.bundle:wrong-name" "mismatch.bundle:key-mismatch" "old.bundle:expired" "future.bundle:untrusted-chain"; do
  OUT="$(cert_in check --name decider.example.com --ca-file "$P/ca.pem" < "$P/${c%%:*}")"; RC=$?
  assert_eq "$RC" 1 "${c%%:*}"; assert_eq "$OUT" "refused ${c#*:}"
done
OUT="$(cert_in check --name decider.example.com < "$P/good.bundle")"; assert_eq "$OUT" "refused untrusted-chain" "the system store does not know the test CA"
OUT="$(cat "$P/good.bundle" "$P/other.key" | cert_in check --name decider.example.com --ca-file "$P/ca.pem")"; assert_eq "$OUT" "refused key-count"
OUT="$(head -c 70000 /dev/zero | cert_in check --name decider.example.com)"; assert_eq "$OUT" "refused too-large"
OUT="$(cert_in check --name 'a b' < "$P/good.bundle")"; assert_eq "$OUT" "refused usage"

test_case "decider certificate: delivery, group-only read, reload of the front only, the previous pair back on a failed reload"
new_box; make_certs; ownership_fakes
P="$BOX/pki" IN="$BOX/srv/certin" TLSD="$BOX/srv/tls" J="$BOX/job"
CD="$J/caddy/certificates/acme-v02.api.letsencrypt.org-directory/decider.example.com"
mkdir -p "$BOX/srv" "$J"
# The certificate machine's folders as setup-decider-cert.sh makes them, and
# the issuer's Caddy data (its own files).
FAKE_STATE="$S" "$FAKE_ROOTBIN/fake-as" root "$J" -- sh -eu -c '
  install -d -o root -g root -m 0755 "$1"
  install -d -o nucleus-decider-cert -g nucleus-decider-cert -m 0700 "$1/caddy"
  install -d -o nucleus-decider-certpush -g nucleus-decider-certpush -m 0700 "$1/push"
  install -d -o root -g nucleus-decider-certpush -m 0750 "$1/out"
  install -d -o nucleus-decider-certpush -g nucleus-decider-certpush -m 0755 "$1/status"' layout "$J"
issue() {  # <leaf name> [CA folder]: the issuer's Caddy obtains a certificate
  local d="$J/caddy/certificates/${2:-acme-v02.api.letsencrypt.org-directory}/decider.example.com"
  FAKE_STATE="$S" "$FAKE_ROOTBIN/fake-as" nucleus-decider-cert "$J" -- sh -eu -c 'umask 077; mkdir -p "$1"; cat "$2.crt" "$3" > "$1/decider.example.com.crt"; cat "$2.key" > "$1/decider.example.com.key"' \
    issue "$d" "$P/$1" "$P/ca.pem"
}
# The public server's folders as setup-decider.sh makes them.
FAKE_STATE="$S" "$FAKE_ROOTBIN/fake-as" root "$BOX/srv" -- sh -eu -c '
  install -d -o root -g root -m 0755 "$1"
  install -d -o nucleus-decider-certin -g nucleus-decider-certin -m 0700 "$1/inbox"
  install -d -o root -g root -m 0700 "$1/stage"
  install -d -o root -g nucleus-decider-certin -m 0750 "$1/result"
  install -d -o root -g nucleus-decider-tls -m 0750 "$2"' layout "$IN" "$TLSD"
issue good
cat > "$B/systemctl" <<'EOF'
#!/usr/bin/env bash
echo "systemctl $*" >> "$FAKE_LOG/systemctl.log"
case "$1" in
  is-active) [ -f "$FAKE_STATE/front-active" ] ;;
  is-failed) [ -f "$FAKE_STATE/path-failed" ] ;;
  reset-failed) rm -f "${FAKE_STATE:?}/path-failed" ;;
  start) case "$2" in *.path) ;; *) : > "$FAKE_STATE/front-active" ;; esac ;;
  reload) [ "${FAKE_RELOAD_FAIL:-0}" = 0 ] ;;
esac
EOF
# The receiving user's uid (the tests run as one user; FAKE_CERTIN_UID makes
# it another one).
cat > "$B/id" <<'EOF'
#!/usr/bin/env bash
if [ "$1 $2 $3" = "-u -- nucleus-decider-certin" ]; then echo "${FAKE_CERTIN_UID:-$(/usr/bin/id -u)}"; exit 0; fi
exec /usr/bin/id "$@"
EOF
chmod +x "$B/id"
# The fake ssh is the public server: the forced command (the receiver) and,
# as the path unit would, the root installer.
INSTALL_ARGS="--inbox $IN/inbox --stage $IN/stage --from-user nucleus-decider-certin --result $IN/result --result-group nucleus-decider-certin --tls-dir $TLSD --group nucleus-decider-tls --name decider.example.com --unit test-front.service --path-unit nucleus-decider-certin.path"
cat > "$B/ssh" <<EOF
#!/usr/bin/env bash
echo "ssh \$*" >> "\$FAKE_LOG/ssh.log"
[ "\${FAKE_SSH:-ok}" = ok ] || { echo "ssh: connect to host: Connection refused" >&2; exit 255; }
cat > "$BOX/sent.pem"
# The receiver as the receiving user (what it creates is its own), the
# installer as root.
FAKE_STATE="\$FAKE_STATE" "$FAKE_ROOTBIN/fake-as" nucleus-decider-certin "$IN/inbox" -- bash "$R/tools/deploy/decider-cert-in.sh" receive --inbox "$IN/inbox" --result "$IN/result" --name decider.example.com --wait 20 --min-interval 0 --ca-file "$P/ca.pem" < "$BOX/sent.pem" > "$BOX/recv.out" &
r=\$!
# A path unit activates on publication, not a fixed interval after SSH.
for ((i=0; i<200; i++)); do
  [ ! -f "$IN/inbox/bundle.pem" ] || break
  kill -0 "\$r" 2>/dev/null || break
  sleep 0.05
done
if [ -f "$IN/inbox/bundle.pem" ]; then
  FAKE_STATE="\$FAKE_STATE" "$FAKE_ROOTBIN/fake-as" root "$BOX/srv" -- bash "$R/tools/deploy/decider-cert-in.sh" install $INSTALL_ARGS --ca-file "$P/ca.pem" >> "\$FAKE_LOG/install.log" 2>&1
fi
wait \$r; rc=\$?
# The front serves what is installed (when it runs).
if [ "\${FAKE_FRONT:-up}" = up ] && [ -f "$TLSD/cert.pem" ]; then cp "$TLSD/cert.pem" "\$FAKE_STATE/served.pem"; fi
cat "$BOX/recv.out"; exit \$rc
EOF
# What the decider's front serves (openssl s_client), else the real openssl.
cat > "$B/openssl" <<'EOF'
#!/usr/bin/env bash
if [ "$1" = s_client ]; then
  [ "${FAKE_FRONT:-up}" = up ] && [ -f "$FAKE_STATE/served.pem" ] || { echo "connect: Connection refused" >&2; exit 1; }
  echo CONNECTED; cat "$FAKE_STATE/served.pem"; exit 0
fi
exec /usr/bin/openssl "$@"
EOF
# setpriv: the tests run as one user (fake-as attributes what is created).
cat > "$B/setpriv" <<'EOF'
#!/usr/bin/env bash
while [ $# -gt 0 ] && [ "$1" != -- ]; do shift; done
shift
exec "$@"
EOF
chmod +x "$B/systemctl" "$B/ssh" "$B/openssl" "$B/setpriv"
# One run of the push unit: the root export (as ExecStartPre=+), then the
# push as the pusher.
push() {
  local e=(env -i HOME="$H" PATH="$B:/usr/bin:/bin" TMPDIR="$BOX" FAKE_LOG="$L" FAKE_STATE="$S" FAKE_SSH="${FAKE_SSH:-ok}" FAKE_RELOAD_FAIL="${FAKE_RELOAD_FAIL:-0}" FAKE_FRONT="${FAKE_FRONT:-up}")
  OUT="$("${e[@]}" "$FAKE_ROOTBIN/fake-as" root "$J" -- bash "$R/tools/deploy/decider-cert-push.sh" export --data "$J/caddy" \
      --issuer-key acme-v02.api.letsencrypt.org-directory --name decider.example.com --issuer nucleus-decider-cert --out "$J/out" --group nucleus-decider-certpush 2>&1 \
    && "${e[@]}" "$FAKE_ROOTBIN/fake-as" nucleus-decider-certpush "$J" -- bash "$R/tools/deploy/decider-cert-push.sh" push --cert-dir "$J/out" \
      --name decider.example.com --front-port 8443 --target nucleus-decider-certin@192.0.2.10 --port 2222 \
      --key "$J/push/id_ed25519" --known-hosts "$BOX/kh" --status "$J/status/status.json" "$@" 2>&1)"; RC=$?
}
STATUS_FILE="$J/status/status.json"
not_after() { sed -n 's/.*"not_after_wall":\([0-9]*\).*/\1/p' "$STATUS_FILE"; }
push
assert_eq "$RC" 0 "$OUT"; assert_contains "$OUT" "delivered: the public server installed the certificate"
assert_contains "$(cat "$STATUS_FILE")" '"result":"delivered"'; assert_contains "$(cat "$STATUS_FILE")" '"format":1'
end_ms="$(not_after)"
assert_eq "$end_ms" "$(( $(date -u -d "$(openssl x509 -in "$P/good.crt" -noout -enddate | sed 's/notAfter=//')" +%s) * 1000 ))" "the delivered certificate's end"
assert_eq "$(stat -c '%a' "$STATUS_FILE")" 644
assert_eq "$(stat -c '%a' "$TLSD/key.pem")" 640
# Review H2: the pusher reads the exported pair, nothing of the issuer's;
# the node (someone else) reads the status, only the pusher changes it.
USERS="nucleus-decider-cert nucleus-decider-certpush someone-else"
access_snapshot
for f in cert.pem key.pem; do
  assert_access read "$J/out/$f" nucleus-decider-certpush
  assert_access change "$J/out/$f"
done
assert_access read "$CD/decider.example.com.key" nucleus-decider-cert
assert_access read "$STATUS_FILE" $USERS
assert_access change "$STATUS_FILE" nucleus-decider-certpush
# Review H1: the result crosses from root to the receiving user, the pair
# from root to the front's user only.
USERS="nucleus-decider-certin nucleus-decider-tls nucleus-decider someone-else"
access_snapshot
assert_access read "$IN/result/result" nucleus-decider-certin
assert_access change "$IN/result/result"
for f in cert.pem key.pem; do
  assert_access read "$TLSD/$f" nucleus-decider-tls
  assert_access change "$TLSD/$f"
done
assert_eq "$(openssl x509 -in "$TLSD/cert.pem" -noout -fingerprint)" "$(openssl x509 -in "$P/good.crt" -noout -fingerprint)"
assert_contains "$(logf systemctl)" "systemctl start test-front.service"
assert_contains "$(logf ssh)" "-o StrictHostKeyChecking=yes -o UserKnownHostsFile=$BOX/kh"
assert_contains "$(logf ssh)" "nucleus-decider-certin@192.0.2.10"
push
assert_eq "$RC" 0 "$OUT"; assert_contains "$OUT" "the front serves the current certificate"; assert_contains "$(cat "$STATUS_FILE")" '"result":"unchanged"'
assert_eq "$(grep -c . "$L/ssh.log")" 1 "no second delivery of the pair the front serves"
# Review M5: the public server rebuilt (the front serves nothing): the
# unchanged pair is delivered again.
rm -f "${S:?}/served.pem"
FAKE_FRONT=down push
assert_eq "$RC" 0 "$OUT"; assert_contains "$OUT" "delivered"
assert_eq "$(grep -c . "$L/ssh.log")" 2 "delivered again to a front that serves nothing"
push
assert_eq "$(grep -c . "$L/ssh.log")" 3 "and again while the front still serves nothing"
# A staging certificate (a --staging run) is never taken.
issue good2 acme-staging-v02.api.letsencrypt.org-directory
push
assert_eq "$RC" 0; assert_eq "$(grep -c . "$L/ssh.log")" 3 "the staging certificate is not exported"
assert_eq "$(openssl x509 -in "$J/out/cert.pem" -noout -fingerprint)" "$(openssl x509 -in "$P/good.crt" -noout -fingerprint)"
push --force
assert_eq "$RC" 0 "$OUT"; assert_eq "$(grep -c . "$L/ssh.log")" 4 "--force delivers again"
assert_not_contains "$(logf systemctl)" "reload" "the same pair again: nothing reloaded"
# A failed reload puts the previous pair back and is reported.
cp "$TLSD/cert.pem" "$BOX/before.pem"
issue good2
FAKE_RELOAD_FAIL=1 push
assert_eq "$RC" 1 "$OUT"; assert_contains "$OUT" "delivery failed"; assert_contains "$OUT" "not-installed reload-failed"
assert_eq "$(cat "$TLSD/cert.pem")" "$(cat "$BOX/before.pem")" "the previous certificate is back"
assert_contains "$(cat "$STATUS_FILE")" '"result":"delivery-failed"'
assert_eq "$(not_after)" "$end_ms" "the end of the certificate still installed"
FAKE_SSH=down push
assert_eq "$RC" 1; assert_contains "$OUT" "Connection refused"
assert_eq "$(not_after)" "$end_ms"
push
assert_eq "$RC" 0 "$OUT (the same bundle again after a failed install)"; assert_contains "$(cat "$STATUS_FILE")" '"result":"delivered"'
assert_contains "$(logf systemctl)" "systemctl reload test-front.service"
assert_eq "$(openssl x509 -in "$TLSD/cert.pem" -noout -fingerprint)" "$(openssl x509 -in "$P/good2.crt" -noout -fingerprint)"
# Review L2: no rollback to an older certificate (good ends before good2).
issue good
push
assert_eq "$RC" 1 "$OUT"; assert_contains "$OUT" "refused older-than-installed"
assert_eq "$(openssl x509 -in "$TLSD/cert.pem" -noout -fingerprint)" "$(openssl x509 -in "$P/good2.crt" -noout -fingerprint)"
issue good2

# Review M1: the inbox belongs to the receiving user; what it plants there is
# moved into root's stage and refused without being opened.
inst() { env -i PATH="$B:/usr/bin:/bin" FAKE_LOG="$L" FAKE_STATE="$S" FAKE_CERTIN_UID="${FAKE_CERTIN_UID:-}" TMPDIR="$BOX" \
  "$FAKE_ROOTBIN/fake-as" root "$BOX/srv" -- timeout 20 bash "$R/tools/deploy/decider-cert-in.sh" install $INSTALL_ARGS --ca-file "$P/ca.pem" 2>&1; }
before="$(cat "$IN/result/result")"
ln -s "$TLSD/key.pem" "$IN/inbox/bundle.pem"
OUT="$(inst)"; assert_eq "$?" 0 "$OUT"; assert_contains "$OUT" "not a regular file (symbolic link)"
mkfifo "$IN/inbox/bundle.pem"
started=$(date +%s); OUT="$(inst)"; RC=$?; took=$(( $(date +%s) - started ))
assert_eq "$RC" 0 "a FIFO: $OUT"; assert_contains "$OUT" "not a regular file (fifo)"
[ "$took" -lt 5 ] || fail_test "a FIFO in the inbox held the installer ${took}s"
{ printf 'nucleus-delivery %s\n' 0123456789abcdef0123456789abcdef; cat "$P/good2.bundle"; } > "$IN/inbox/bundle.pem"
OUT="$(FAKE_CERTIN_UID=4242 inst)"; assert_contains "$OUT" "refused an inbox entry (owner"
head -c 70000 /dev/zero > "$IN/inbox/bundle.pem"
OUT="$(inst)"; assert_contains "$OUT" "refused an inbox entry (owner"
assert_eq "$(cat "$IN/result/result")" "$before" "no result for planted entries"
[ ! -e "$IN/inbox/bundle.pem" ] && [ -z "$(ls -A "$IN/stage")" ] || fail_test "a planted entry was left"
assert_eq "$(openssl x509 -in "$TLSD/cert.pem" -noout -fingerprint)" "$(openssl x509 -in "$P/good2.crt" -noout -fingerprint)" "the installed pair is unchanged"

# Review M2: one delivery at a time, none within the interval; both answer
# "wait"; a failed path unit is reset and started by the installer.
recv() { env -i PATH="$B:/usr/bin:/bin" TMPDIR="$BOX" bash "$R/tools/deploy/decider-cert-in.sh" receive --inbox "$IN/inbox" --result "$IN/result" --name decider.example.com --wait 1 --ca-file "$P/ca.pem" "$@" < "$P/good2.bundle" 2>&1; }
flock "$IN/inbox/.lock" sleep 3 & holder=$!
sleep 0.3
OUT="$(recv --min-interval 0)"; assert_eq "$OUT" "not-installed wait" "a second delivery while one is pending"
wait "$holder"
: > "$IN/inbox/.last"
OUT="$(recv)"; assert_eq "$OUT" "not-installed wait" "a delivery within the interval"
rm -f "${IN:?}/inbox/bundle.pem"
: > "$S/path-failed"
OUT="$(inst)"
assert_contains "$(logf systemctl)" "systemctl reset-failed nucleus-decider-certin.path"
assert_contains "$(logf systemctl)" "systemctl start nucleus-decider-certin.path"
[ ! -f "$S/path-failed" ] || fail_test "the failed path unit was not reset"
# The pusher reports the wait and exits 0 (the next run delivers).
: > "$IN/inbox/.last"
cat > "$B/ssh" <<EOF
#!/usr/bin/env bash
cat > /dev/null
env -i PATH="$B:/usr/bin:/bin" TMPDIR="$BOX" bash "$R/tools/deploy/decider-cert-in.sh" receive --inbox "$IN/inbox" --result "$IN/result" --name decider.example.com --wait 1 --ca-file "$P/ca.pem" < "$P/good2.bundle"
EOF
push --force
assert_eq "$RC" 0 "$OUT"; assert_contains "$(cat "$STATUS_FILE")" '"result":"wait"'
# A FIFO the issuer planted is read as the issuer and ends at the time
# limit; the exported pair stays.
rm -f "${CD:?}/decider.example.com.crt"; mkfifo "$CD/decider.example.com.crt"
started=$(date +%s); push; took=$(( $(date +%s) - started ))
[ "$took" -lt 30 ] || fail_test "a FIFO in the issuer's folder stalled the export (${took}s)"
assert_contains "$OUT" "no certificate for decider.example.com yet"
rm -f "${CD:?}/decider.example.com.crt"
rm -f "${J:?}/out/cert.pem" "${J:?}/out/key.pem"
push
assert_eq "$RC" 1; assert_contains "$(cat "$STATUS_FILE")" '"result":"no-certificate"'

finish
