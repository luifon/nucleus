#!/usr/bin/env bash
# Tests for the ADR-047 deployment scripts: tools/systemd/install.sh and
# check.sh, tools/launchd/install.sh, tools/restart-bots.sh,
# tools/caddy/install.sh
# and dns-point.sh, tools/syncthing/setup.sh.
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
  for d in systemd launchd caddy deploy syncthing newsyslog; do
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
if [ "$1 $2" = "instance names" ]; then
  [ -x "${NUCLEUS_TEST_REAL_BIN:-}" ] || { echo "the deploy tests need NUCLEUS_TEST_REAL_BIN (a built nucleus)" >&2; exit 2; }
  exec "$NUCLEUS_TEST_REAL_BIN" "$@"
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
    FAKE_AAAA="${FAKE_AAAA:-}" FAKE_LOADED="${FAKE_LOADED:-}" FAKE_DISABLED="${FAKE_DISABLED:-}" \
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
assert_contains "$(cat "$H/$UNITS/nucleus-vault-check.service")" "WorkingDirectory=$R"
assert_contains "$(cat "$H/$UNITS/nucleus-backup.service")" "ExecStart=$R/target/release/nucleus backup"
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
assert_contains "$(logf systemctl)" "--user enable nucleus-vault-check.timer"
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
cp "$R/tools/systemd/nucleus-whatsapp.service.example" "$H/$UNITS/nucleus-whatsapp.service"
cp "$R/tools/systemd/nucleus-backup.service.example" "$H/$UNITS/nucleus-backup.service"
cp "$R/tools/systemd/nucleus-backup.timer.example" "$H/$UNITS/nucleus-backup.timer"
FAKE_BUS_DIR="$BOX/run-user/$(id -u)" FAKE_LIVE=3 run tools/systemd/check.sh
assert_eq "$RC" 1
assert_contains "$OUT" "FAIL  cannot read the user units (no user bus"
assert_eq "$(printf '%s\n' "$OUT" | grep -c 'FAIL')" 1
assert_not_contains "$OUT" "two control planes"
assert_not_contains "$OUT" "nucleus-whatsapp"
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
assert_contains "$OUT" "PASS  nucleus-vault-check — timer active"
run tools/systemd/check.sh --alert
assert_eq "$RC" 1
assert_eq "$OUT" ""

test_case "systemd check: a stopped bot and a failed timer job fail; --alert fires with the evidence"
echo failed > "$S/nucleus-whatsapp.service.ActiveState"
echo exit-code > "$S/nucleus-vault-check.service.Result"
echo inactive > "$S/caddy.service.ActiveState"
run tools/systemd/check.sh --since 123
assert_eq "$RC" 1
assert_contains "$OUT" "FAIL  nucleus-whatsapp — failed"
assert_contains "$OUT" "FAIL  nucleus-vault-check — last run failed"
assert_contains "$OUT" "FAIL  caddy.service — inactive"
run tools/systemd/check.sh --alert
assert_eq "$RC" 0
assert_matches "$OUT" '^\{"context":"homelab services: .*nucleus-whatsapp.*\}$'

# Jobs install locally even with obsolete deployment settings.
test_case "systemd installs every supported job without reading deployment state"
new_box
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
printf '[swarm]\nenabled = true\n[nodes]\nenabled = true\n' > "$R/nucleus.toml"
run tools/systemd/install.sh
assert_eq "$RC" 0
assert_contains "$OUT" "every job"
for u in test-copy-whatsapp.service test-copy-vault-check.timer test-copy-backup.timer; do
  [ -f "$H/$UNITS/$u" ] || fail_test "$u missing"
done
assert_contains "$(logf systemctl)" "--user enable test-copy-vault-check.timer"
assert_contains "$(logf systemctl)" "--user restart test-copy-whatsapp.service"
assert_not_contains "$(logf nucleus)" "deploy move live"

test_case "launchd installs every supported job without reading deployment state"
new_box
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
printf '[swarm]\nenabled = true\n[nodes]\nenabled = true\n' > "$R/nucleus.toml"
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0
assert_not_contains "$OUT" "standby"
assert_contains "$OUT" "/test.copy.whatsapp.plist"

test_case "launchd validates every rendered job template with an XML-sensitive home path"
new_box
mv "$H" "$BOX/home&fixture"
H="$BOX/home&fixture"
printf 'NUCLEUS_LAUNCHD_PREFIX=xml.fixture\n' > "$R/.env"
printf '[swarm]\nenabled = true\n[nodes]\nenabled = true\n' > "$R/nucleus.toml"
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
  for template in "$REAL_REPO/tools/caddy/caddy.plist.example"; do
    rendered="$BOX/$(basename "$template" .example)"
    sed -E 's/__[A-Z0-9_]+__/fixture/g' "$template" > "$rendered"
    /usr/bin/plutil -lint "$rendered" >/dev/null || fail_test "malformed rendered $template"
  done
fi

test_case "custom-prefix launchd adoption requires a matching template or exact reviewed digest"
new_box
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
: > "$R/nucleus.toml"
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

test_case "launchd --remove-job of a job already removed succeeds; an unowned plist is still refused"
new_box
agents="$H/Library/LaunchAgents"
mkdir -p "$agents"
for flag in --dry-run ""; do
  run tools/launchd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 0 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c '^already removed: dev.nucleus.needs-you-tick$')" 1 "$OUT"
  assert_not_contains "$(logf launchctl)" "bootout"
done
echo '<plist/>' > "$agents/dev.nucleus.needs-you-tick.plist"
run tools/launchd/install.sh --remove-job needs-you-tick
assert_eq "$RC" 2 "$OUT"
assert_contains "$OUT" "cannot remove unowned or missing job: $agents/dev.nucleus.needs-you-tick.plist"
assert_not_contains "$OUT" "already removed"
assert_eq "$(cat "$agents/dev.nucleus.needs-you-tick.plist")" "<plist/>"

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

test_case "systemd --remove-job of a job already removed succeeds; an unowned unit is still refused"
new_box
mkdir -p "$H/$UNITS"
# The fake manager answers active by default; a unit without a file is not
# running here.
for kind in service timer; do
  printf '%s\n' inactive > "$S/nucleus-needs-you-tick.$kind.ActiveState"
done
for flag in --dry-run ""; do
  run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 0 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c '^already removed: nucleus-needs-you-tick$')" 1 "$OUT"
  assert_not_contains "$(logf systemctl)" "disable"
done
# The manager still has the unit loaded from another file: not removed.
printf '%s\n' /elsewhere/nucleus-needs-you-tick.timer > "$S/nucleus-needs-you-tick.timer.FragmentPath"
run tools/systemd/install.sh --dry-run --remove-job needs-you-tick
assert_eq "$RC" 2 "$OUT"
assert_not_contains "$OUT" "already removed"
rm -f "$S/nucleus-needs-you-tick.timer.FragmentPath"
# A unit an older installer wrote without the marker is refused, with its path.
printf '[Unit]\n' > "$H/$UNITS/nucleus-needs-you-tick.timer"
run tools/systemd/install.sh --remove-job needs-you-tick
assert_eq "$RC" 2 "$OUT"
assert_contains "$OUT" "cannot remove unowned unit: $H/$UNITS/nucleus-needs-you-tick.timer"
assert_not_contains "$OUT" "already removed"
assert_eq "$(cat "$H/$UNITS/nucleus-needs-you-tick.timer")" "[Unit]"
assert_not_contains "$(logf systemctl)" "disable"

test_case "systemd --remove-job refuses a unit that still runs without its file"
new_box
mkdir -p "$H/$UNITS"
# The files were deleted and the manager reloaded: the unit is not-found,
# with no fragment, but still runs. It is neither stopped nor reported as
# removed.
for kind in service timer; do
  printf '%s\n' not-found > "$S/nucleus-needs-you-tick.$kind.LoadState"
  printf '\n' > "$S/nucleus-needs-you-tick.$kind.FragmentPath"
  printf '%s\n' inactive > "$S/nucleus-needs-you-tick.$kind.ActiveState"
done
for kind in service timer; do
  for state in active deactivating; do
    printf '%s\n' "$state" > "$S/nucleus-needs-you-tick.$kind.ActiveState"
    for flag in --dry-run ""; do
      run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
      assert_eq "$RC" 2 "$OUT"
      assert_eq "$(printf '%s\n' "$OUT" | grep -c "^error: unit nucleus-needs-you-tick.$kind is still $state but has no unit file; stop it by hand; nothing changed$")" 1 "$OUT"
      assert_not_contains "$OUT" "already removed"
    done
  done
  printf '%s\n' inactive > "$S/nucleus-needs-you-tick.$kind.ActiveState"
done
assert_not_contains "$(logf systemctl)" "disable"
assert_not_contains "$(logf systemctl)" "stop"
# Inactive, failed or no state at all: already removed.
for state in inactive failed ""; do
  for kind in service timer; do
    printf '%s\n' "$state" > "$S/nucleus-needs-you-tick.$kind.ActiveState"
  done
  for flag in --dry-run ""; do
    run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
    assert_eq "$RC" 0 "$OUT"
    assert_eq "$(printf '%s\n' "$OUT" | grep -c '^already removed: nucleus-needs-you-tick$')" 1 "$OUT"
  done
done
assert_not_contains "$(logf systemctl)" "disable"

test_case "systemd --remove-job treats the deleted file's own path as absent"
new_box
mkdir -p "$H/$UNITS"
# The files were deleted without a reload: the manager still reports each
# deleted file's own path as FragmentPath. That counts as absent, and the
# state check decides.
for kind in service timer; do
  printf '%s\n' "$H/$UNITS/nucleus-needs-you-tick.$kind" > "$S/nucleus-needs-you-tick.$kind.FragmentPath"
done
printf '%s\n' inactive > "$S/nucleus-needs-you-tick.service.ActiveState"
printf '%s\n' failed > "$S/nucleus-needs-you-tick.timer.ActiveState"
for flag in --dry-run ""; do
  run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 0 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c '^already removed: nucleus-needs-you-tick$')" 1 "$OUT"
  assert_not_contains "$OUT" "uses a different file"
done
# The same stale path with a timer still activating: refused with its state.
printf '%s\n' activating > "$S/nucleus-needs-you-tick.timer.ActiveState"
for flag in --dry-run ""; do
  run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 2 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c "^error: unit nucleus-needs-you-tick.timer is still activating but has no unit file; stop it by hand; nothing changed$")" 1 "$OUT"
  assert_not_contains "$OUT" "already removed"
done
printf '%s\n' failed > "$S/nucleus-needs-you-tick.timer.ActiveState"
# A FragmentPath that names another file keeps the refusal, whatever the state.
printf '%s\n' /elsewhere/nucleus-needs-you-tick.service > "$S/nucleus-needs-you-tick.service.FragmentPath"
for flag in --dry-run ""; do
  run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 2 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c "^error: loaded unit nucleus-needs-you-tick.service uses a different file: /elsewhere/nucleus-needs-you-tick.service; nothing changed$")" 1 "$OUT"
  assert_not_contains "$OUT" "already removed"
done
assert_not_contains "$(logf systemctl)" "disable"
assert_not_contains "$(logf systemctl)" "stop"

test_case "systemd --remove-job with a trailing slash in XDG_CONFIG_HOME matches the stale own path"
new_box
mkdir -p "$H/$UNITS"
# Both files absent; the manager reports each deleted file's own path, with
# single slashes. The configured directory ends with a slash, so the unit
# directory is spelled with a repeated slash until it is normalized.
for kind in service timer; do
  printf '%s\n' "$H/$UNITS/nucleus-needs-you-tick.$kind" > "$S/nucleus-needs-you-tick.$kind.FragmentPath"
  printf '%s\n' inactive > "$S/nucleus-needs-you-tick.$kind.ActiveState"
done
for flag in --dry-run ""; do
  EXTRA_ENV="XDG_CONFIG_HOME=$H/.config/" run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 0 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c '^already removed: nucleus-needs-you-tick$')" 1 "$OUT"
  assert_not_contains "$OUT" "uses a different file"
done
assert_not_contains "$(logf systemctl)" "disable"
assert_not_contains "$(logf systemctl)" "stop"

test_case "systemd --remove-job with a trailing slash in XDG_CONFIG_HOME refuses an activating timer with its state"
new_box
mkdir -p "$H/$UNITS"
# The same stale own paths, with the timer still activating.
for kind in service timer; do
  printf '%s\n' "$H/$UNITS/nucleus-needs-you-tick.$kind" > "$S/nucleus-needs-you-tick.$kind.FragmentPath"
done
printf '%s\n' inactive > "$S/nucleus-needs-you-tick.service.ActiveState"
printf '%s\n' activating > "$S/nucleus-needs-you-tick.timer.ActiveState"
for flag in --dry-run ""; do
  EXTRA_ENV="XDG_CONFIG_HOME=$H/.config/" run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 2 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c "^error: unit nucleus-needs-you-tick.timer is still activating but has no unit file; stop it by hand; nothing changed$")" 1 "$OUT"
  assert_not_contains "$OUT" "already removed"
done
assert_not_contains "$(logf systemctl)" "disable"
assert_not_contains "$(logf systemctl)" "stop"

# One file of the pair present, the other absent: the absent unit gets the
# same check as when both are absent. A plain and a trailing-slash
# XDG_CONFIG_HOME give the same result.
for config in "" /; do
  test_case "systemd --remove-job refuses an active service without its file next to a marked timer (XDG_CONFIG_HOME ending '.config$config')"
  new_box
  mkdir -p "$H/$UNITS"
  printf '[Timer]\n# nucleus-instance: dev.nucleus\n' > "$H/$UNITS/nucleus-needs-you-tick.timer"
  # The service file was deleted without a reload and the service still runs.
  for kind in service timer; do
    printf '%s\n' "$H/$UNITS/nucleus-needs-you-tick.$kind" > "$S/nucleus-needs-you-tick.$kind.FragmentPath"
  done
  printf '%s\n' active > "$S/nucleus-needs-you-tick.service.ActiveState"
  for flag in --dry-run ""; do
    EXTRA_ENV="XDG_CONFIG_HOME=$H/.config$config" run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
    assert_eq "$RC" 2 "$OUT"
    assert_eq "$(printf '%s\n' "$OUT" | grep -c "^error: unit nucleus-needs-you-tick.service is still active but has no unit file; stop it by hand; nothing changed$")" 1 "$OUT"
    assert_not_contains "$OUT" "remove $H"
  done
  [ -f "$H/$UNITS/nucleus-needs-you-tick.timer" ] || fail_test "the marked timer was removed although the service still runs"
  assert_not_contains "$(logf systemctl)" "disable"
  assert_not_contains "$(logf systemctl)" "stop"

  test_case "systemd --remove-job removes a marked timer when the service without its file is inactive (XDG_CONFIG_HOME ending '.config$config')"
  new_box
  mkdir -p "$H/$UNITS"
  printf '[Timer]\n# nucleus-instance: dev.nucleus\n' > "$H/$UNITS/nucleus-needs-you-tick.timer"
  for kind in service timer; do
    printf '%s\n' "$H/$UNITS/nucleus-needs-you-tick.$kind" > "$S/nucleus-needs-you-tick.$kind.FragmentPath"
  done
  printf '%s\n' inactive > "$S/nucleus-needs-you-tick.service.ActiveState"
  EXTRA_ENV="XDG_CONFIG_HOME=$H/.config$config" run tools/systemd/install.sh --dry-run --remove-job needs-you-tick
  assert_eq "$RC" 0 "$OUT"
  assert_contains "$OUT" "remove $H/$UNITS/nucleus-needs-you-tick.timer"
  assert_not_contains "$OUT" "already removed"
  [ -f "$H/$UNITS/nucleus-needs-you-tick.timer" ] || fail_test "the dry run removed the timer"
  EXTRA_ENV="XDG_CONFIG_HOME=$H/.config$config" run tools/systemd/install.sh --remove-job needs-you-tick
  assert_eq "$RC" 0 "$OUT"
  assert_not_contains "$OUT" "already removed"
  [ ! -e "$H/$UNITS/nucleus-needs-you-tick.timer" ] || fail_test "the marked timer was kept"
  assert_contains "$(logf systemctl)" "disable --now nucleus-needs-you-tick.timer"
  assert_not_contains "$(logf systemctl)" "disable --now nucleus-needs-you-tick.service"
done

test_case "systemd --remove-job with a '.' component in XDG_CONFIG_HOME matches the simplified stale own path"
new_box
mkdir -p "$H/$UNITS"
# Both files absent; the manager reports each deleted file's own path in
# simplified form, while the configured directory ends with "/./".
for kind in service timer; do
  printf '%s\n' "$H/$UNITS/nucleus-needs-you-tick.$kind" > "$S/nucleus-needs-you-tick.$kind.FragmentPath"
  printf '%s\n' inactive > "$S/nucleus-needs-you-tick.$kind.ActiveState"
done
for flag in --dry-run ""; do
  EXTRA_ENV="XDG_CONFIG_HOME=$H/.config/./" run tools/systemd/install.sh ${flag:+"$flag"} --remove-job needs-you-tick
  assert_eq "$RC" 0 "$OUT"
  assert_eq "$(printf '%s\n' "$OUT" | grep -c '^already removed: nucleus-needs-you-tick$')" 1 "$OUT"
  assert_not_contains "$OUT" "uses a different file"
done
assert_not_contains "$(logf systemctl)" "disable"
assert_not_contains "$(logf systemctl)" "stop"

for installer in launchd systemd; do
  test_case "$installer accepts one exact job list and rejects a partial name"
  new_box
  : > "$R/.env"
  run "tools/$installer/install.sh" --dry-run --jobs whatsapp,backup
  assert_eq "$RC" 0 "$OUT"
  assert_contains "$OUT" whatsapp
  assert_contains "$OUT" backup
  assert_not_contains "$OUT" vault-check
  run "tools/$installer/install.sh" --dry-run --jobs whats,backup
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
done

test_case "launchd install from ~/Development/nucleus: the plists are the old __USER_HOME__ rendering"
new_box
mkdir -p "$H/Development"; mv "$R" "$H/Development/nucleus"; R="$H/Development/nucleus"
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
run tools/launchd/install.sh vault-check
assert_eq "$RC" 0
want="$(sed -e "s|__WORKSPACE_ROOT__|__USER_HOME__/Development/nucleus|g" "$R/tools/launchd/vault-check.plist.example" \
  | sed -e "s|__USER_HOME__|$H|g" -e "s|__LAUNCHD_PREFIX__|dev.nucleus|g" -e "s|__TZ__|Etc/UTC|g")"
assert_eq "$(sed '/<!-- nucleus-instance: dev.nucleus -->/d' "$H/Library/LaunchAgents/dev.nucleus.vault-check.plist")" "$want"

test_case "launchd install from a checkout at another path"
new_box
mv "$R" "$BOX/srv-nucleus"; R="$BOX/srv-nucleus"
printf '[nodes]\nenabled = true\n' > "$R/nucleus.toml"
run tools/launchd/install.sh vault-check
assert_eq "$RC" 0
assert_contains "$(cat "$H/Library/LaunchAgents/dev.nucleus.vault-check.plist")" "<string>$R/memory/"
assert_not_contains "$(cat "$H/Library/LaunchAgents/dev.nucleus.vault-check.plist")" "Development/nucleus"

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

test_case "launchd --dry-run stops and shows the line when a site has no device setting"
new_box
mkdir -p "$H/.local/bin" && printf '#!/bin/sh\n' > "$H/.local/bin/caddy" && chmod +x "$H/.local/bin/caddy"
printf 'NUCLEUS_PUBLIC_URL=https://nucleus.example.com\nCF_API_TOKEN=t0ken\n' > "$R/.env"
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 2
assert_contains "$OUT" "NUCLEUS_CADDY_ALLOWED_DEVICES is not set"
assert_contains "$OUT" "Caddy configuration could not be rendered (exit 2); nothing changed"
[ -e "$R/tools/caddy/Caddyfile" ] && fail_test "a Caddyfile was written"
[ -e "$H/Library/LaunchAgents" ] && fail_test "the dry run created LaunchAgents"
assert_eq "$(logf sudo)" ""

test_case "launchd --dry-run goes on when the device setting is there"
new_box
mkdir -p "$H/.local/bin" && printf '#!/bin/sh\n' > "$H/.local/bin/caddy" && chmod +x "$H/.local/bin/caddy"
printf 'NUCLEUS_PUBLIC_URL=https://nucleus.example.com\nNUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.10\nCF_API_TOKEN=t0ken\n' > "$R/.env"
run tools/launchd/install.sh --dry-run
assert_eq "$RC" 0 "$OUT"
assert_contains "$OUT" "would run: sudo launchctl bootstrap system"
assert_not_contains "$OUT" "NUCLEUS_CADDY_ALLOWED_DEVICES"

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
printf 'NUCLEUS_PUBLIC_URL=https://nucleus.example.com\nNUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.10\nCF_API_TOKEN=t0ken\n' > "$R/.env"
EXTRA_ENV="NUCLEUS_TAILNET_IP=100.64.0.20 NUCLEUS_FAKE_OS=Linux NUCLEUS_CADDY_CONF_D=$BOX/conf.d" run tools/caddy/install.sh
assert_eq "$RC" 0
assert_contains "$(cat "$R/tools/caddy/nucleus.caddy")" "bind 100.64.0.20"
assert_contains "$(cat "$R/tools/caddy/nucleus.caddy")" "@other_device not remote_ip 100.64.0.20 100.64.0.10"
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

# ── syncthing ──────────────────────────────────────────────────────────────
ST_ARGS=(--tailnet-ip 100.64.0.20 --peer-name mac --peer-ip 100.64.0.10 --peer-id AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA)
test_case "syncthing setup: dry run sends nothing; refuses a non-tailnet address and --feed-dir"
new_box
mkdir -p "$H/vault"
run tools/syncthing/setup.sh "${ST_ARGS[@]}" --vault "$H/vault"
assert_eq "$RC" 0
assert_contains "$OUT" '+ PATCH /rest/config/options {"listenAddresses":["tcp://100.64.0.20:22000"'
assert_contains "$OUT" '"globalAnnounceEnabled":false'
assert_contains "$OUT" '"relaysEnabled":false'
assert_contains "$OUT" "+ PUT /rest/config/folders/nucleus-vault"
assert_contains "$OUT" "\"path\":\"$H/vault\""
# Only the vault is shared: the news feed folder went with the news
# fetcher (ADR-052, round 10).
assert_not_contains "$OUT" "nucleus-news-feed"
assert_eq "$(grep -c '/rest/config/folders/' <<<"$OUT")" 1
assert_eq "$(logf curl)" ""
run tools/syncthing/setup.sh "${ST_ARGS[@]}" --vault "$H/vault" --feed-dir "$H/feed"
assert_eq "$RC" 2
run tools/syncthing/setup.sh --tailnet-ip 192.168.1.5 --peer-name mac --peer-ip 100.64.0.10 --peer-id AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA-AAAAAAA
assert_eq "$RC" 2

test_case "syncthing setup --apply: the credential block is written before the vault is shared"
EXTRA_ENV="SYNCTHING_API_KEY=s3cr3tk3y NUCLEUS_BIN=$B/nucleus" run tools/syncthing/setup.sh "${ST_ARGS[@]}" --vault "$H/vault" --apply
assert_eq "$RC" 0
assert_contains "$(cat "$H/vault/.stignore")" "BEGIN nucleus vault-sync"
st_line="$(grep -n '' "$L/nucleus.log" | head -1)"
assert_contains "$st_line" "vault-sync stignore"
assert_contains "$(logf curl)" "/rest/config/folders/nucleus-vault"
assert_not_contains "$(logf curl)" "nucleus-news-feed"
assert_eq "$(test -e "$H/nucleus-news-feed" && echo made || echo absent)" "absent"
assert_contains "$(logf curl)" "BBBBBBB-BBBBBBB"
assert_contains "$OUT" "This machine's device ID (give it to the peer's run):  BBBBBBB"
assert_not_contains "$(logf curl)" "s3cr3tk3y"
assert_contains "$(logf curl-stdin)" "X-API-Key: s3cr3tk3y"

# ── review round 2: one live state for every script ────────────────────────
test_case "caddy on macOS: the token reaches the plist without a command line (review N-L9)"
new_box
printf '#!/usr/bin/env bash\necho "sed $*" >> "$FAKE_LOG/argv.log"\nexec /usr/bin/sed "$@"\n' > "$B/sed"
chmod +x "$B/sed"
printf 'NUCLEUS_PUBLIC_URL=https://nucleus.example.com\nNUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.10\nCF_API_TOKEN=t0ken\n' > "$R/.env"
EXTRA_ENV="NUCLEUS_TAILNET_IP=100.64.0.20 NUCLEUS_FAKE_OS=Darwin" run tools/caddy/install.sh
assert_eq "$RC" 0
plist="$R/tools/caddy/dev.nucleus.caddy.plist"
assert_contains "$(cat "$plist")" "<string>t0ken</string>"
assert_not_contains "$(cat "$plist")" "__CF_API_TOKEN__"
assert_eq "$(stat -c %a "$plist" 2>/dev/null || stat -f %Lp "$plist")" 600
assert_not_contains "$(logf argv)" "t0ken"

# ── review round 3 ─────────────────────────────────────────────────────────
test_case "systemd installation under a custom prefix leaves the default units alone"
new_box
: > "$R/.env"
FAKE_LIVE=0 run tools/systemd/install.sh
assert_eq "$RC" 0
[ -f "$H/$UNITS/nucleus-whatsapp.service" ] || fail_test "live whatsapp unit missing"
live_before="$(cat "$H/$UNITS"/nucleus-*)"
printf 'NUCLEUS_LAUNCHD_PREFIX=test.copy\n' > "$R/.env"
: > "$L/systemctl.log"
FAKE_LIVE=0 run tools/systemd/install.sh
assert_eq "$RC" 0
[ -f "$H/$UNITS/test-copy-whatsapp.service" ] || fail_test "test whatsapp unit missing"
[ -f "$H/$UNITS/test-copy-vault-check.timer" ] || fail_test "test vault-check timer missing"
assert_eq "$(cat "$H/$UNITS"/nucleus-*)" "$live_before"
assert_not_contains "$(logf systemctl)" " nucleus-"
assert_contains "$(logf systemctl)" "--user enable test-copy-vault-check.timer"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux"
: > "$L/systemctl.log"
FAKE_LIVE=0 run tools/restart-bots.sh
assert_contains "$(logf systemctl)" "--user restart test-copy-whatsapp.service"
assert_not_contains "$(logf systemctl)" "restart nucleus-"
EXTRA_ENV=""

test_case "P2-03: another prefix never prunes or uninstalls the live plists or units"
new_box
mkdir -p "$H/Library/LaunchAgents" "$H/$UNITS"
echo '<plist/>' > "$H/Library/LaunchAgents/dev.nucleus.node.plist"
echo '<plist/>' > "$H/Library/LaunchAgents/dev.nucleus.whatsapp.plist"
printf 'NUCLEUS_LAUNCHD_PREFIX=dev\n' > "$R/.env"
run tools/launchd/install.sh --uninstall
assert_eq "$RC" 0
[ -f "$H/Library/LaunchAgents/dev.nucleus.node.plist" ] || fail_test "the live node plist was removed"
[ -f "$H/Library/LaunchAgents/dev.nucleus.whatsapp.plist" ] || fail_test "the live whatsapp plist was removed"
# A plist of this prefix without its marker is not touched either.
echo '<plist/>' > "$H/Library/LaunchAgents/dev.node.plist"
run tools/launchd/install.sh --uninstall
[ -f "$H/Library/LaunchAgents/dev.node.plist" ] || fail_test "an unmarked plist was removed"
printf '<plist/>\n<!-- nucleus-instance: dev -->\n' > "$H/Library/LaunchAgents/dev.node.plist"
run tools/launchd/install.sh --uninstall
[ -f "$H/Library/LaunchAgents/dev.node.plist" ] && fail_test "this prefix's marked plist was kept"
test_case "systemd check fails a disabled job and daily recycle keeps it paused"
new_box
: > "$R/.env"
run tools/systemd/install.sh
assert_eq "$RC" 0
echo disabled > "$S/nucleus-whatsapp.service.UnitFileState"
run tools/systemd/check.sh
assert_eq "$RC" 1
assert_contains "$OUT" "nucleus-whatsapp — installed but disabled"
EXTRA_ENV="NUCLEUS_FAKE_OS=Linux" run tools/restart-bots.sh --dry-run --force
assert_eq "$RC" 0
assert_contains "$OUT" "SKIP  nucleus-whatsapp — not enabled"
assert_contains "$OUT" "DRY   nucleus-dashboard — would systemctl"

test_case "launchd daily recycle keeps a disabled job paused"
new_box
: > "$R/.env"
run tools/launchd/install.sh
assert_eq "$RC" 0
FAKE_DISABLED="dev.nucleus.whatsapp" EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin" run tools/restart-bots.sh --dry-run --force
assert_eq "$RC" 0
assert_contains "$OUT" "SKIP  dev.nucleus.whatsapp — disabled"
assert_contains "$OUT" "DRY   dev.nucleus.nucleus-dashboard — would bootout"

test_case "launchd recycle respects a hold placed after bootout"
rm -f "$S/bootout" "$L/launchctl.log"
FAKE_DISABLED="dev.nucleus.whatsapp dev.nucleus.nucleus-dashboard" EXTRA_ENV="NUCLEUS_FAKE_OS=Darwin FAKE_DISABLED_ON_BOOTOUT=dev.nucleus.whatsapp" run tools/restart-bots.sh --force
assert_eq "$RC" 0
assert_contains "$OUT" "SKIP  dev.nucleus.whatsapp — disabled"
assert_eq "$(grep -c '^launchctl bootstrap ' "$L/launchctl.log")" 0

test_case "launchd install rejects legacy disabled overrides before changing jobs"
new_box
EXTRA_ENV="FAKE_DISABLED_LEGACY=dev.nucleus.backup" run tools/launchd/install.sh --jobs backup
assert_eq "$RC" 1
assert_contains "$OUT" "dev.nucleus.backup has a launchd disabled override"
assert_eq "$(grep -c '^launchctl bootstrap ' "$L/launchctl.log")" 0


finish
