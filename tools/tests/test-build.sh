#!/usr/bin/env bash
# Tests for tools/build.sh. Uses only the fakes of lib.sh; never calls the real
# cargo, codesign, security, launchctl or pgrep, and never touches the real
# target/release/nucleus or the real databases.
# Usage: ./tools/tests/test-build.sh

# shellcheck source=tools/tests/lib.sh
. "$(dirname "$0")/lib.sh"

BUILD=tools/build.sh

# An installed, signed binary from an earlier build.
seed_installed() {
  mkdir -p "$REPO/target/release/deps"
  printf 'old binary\n#signed:Nucleus Code Signing\n' > "$REPO/target/release/nucleus"
  touch "$REPO/target/release/deps/nucleus-old"
}

# Replace the copied check.sh with a stub that logs its arguments.
stub_check() {
  cat > "$REPO/tools/launchd/check.sh" <<EOF
#!/usr/bin/env bash
echo "check.sh \$*" >> "\$FAKE_LOG/check.log"
exit ${1:-0}
EOF
  chmod +x "$REPO/tools/launchd/check.sh"
}

inode() {
  local value
  value="$(stat -c %i "$1" 2>/dev/null)" || value="$(stat -f %i "$1")"
  printf '%s\n' "$value"
}
release_entries() { (cd "$REPO/target/release" && ls -A); }
copy_sets() { (cd "$REPO/memory/backups" 2>/dev/null && ls -1d pre-install-* 2>/dev/null); }

test_case "successful build: new inode, target/release holds only nucleus"
setup_sandbox
seed_installed
stub_check
before="$(inode "$REPO/target/release/nucleus")"
run_script "$BUILD" --no-job-check
assert_eq "$RC" 0
assert_eq "$(release_entries)" "nucleus" "target/release holds: $(release_entries | xargs)"
[ "$(inode "$REPO/target/release/nucleus")" != "$before" ] || fail_test "inode unchanged"
assert_contains "$(cat "$REPO/target/release/nucleus")" "binary built at"
assert_contains "$(cat "$REPO/target/release/nucleus")" "#signed:Nucleus Code Signing"
assert_contains "$(log_of cargo)" "build --profile install-build --target-dir $REPO/target"
assert_contains "$OUT" "removing old release build output:"
assert_contains "$OUT" "target/release/.fingerprint"
assert_contains "$OUT" "PASS: installed"

test_case "the build output in target/install is not signed in place"
assert_not_contains "$(cat "$REPO/target/install-build/nucleus")" "#signed:"

test_case "the new build is asked for pending databases before the rename, then migrates after it"
assert_matches "$(log_of nucleus)" "^$REPO/target/release/\\.nucleus\\.new\\.[0-9]+ stores pending --root $REPO$"
assert_matches "$(log_of nucleus)" "^$REPO/target/release/nucleus stores migrate --root $REPO$"
assert_eq "$(log_of nucleus | grep -c 'stores copy')" "0" "a copy without pending databases"
assert_contains "$OUT" "no database changes: no copy set"
assert_eq "$(copy_sets)" ""

test_case "another cargo or rustc process: refused before anything is built"
setup_sandbox
seed_installed
cp "$REPO/target/release/nucleus" "$SANDBOX/before"
FAKE_PGREP_cargo="4242 cargo" run_script "$BUILD"
assert_eq "$RC" 1
assert_contains "$OUT" "another build runs"
assert_contains "$OUT" "4242 cargo"
assert_eq "$(log_of cargo)" ""
cmp -s "$SANDBOX/before" "$REPO/target/release/nucleus" || fail_test "binary changed"
FAKE_PGREP_rustc="77 rustc" run_script "$BUILD" --dry-run
assert_eq "$RC" 1
assert_eq "$(log_of cargo)" ""

test_case "pending databases are copied into a dated set with the previous commit, before the install"
setup_sandbox
seed_installed
stub_check
mkdir -p "$REPO/memory"; printf 'abc1234\n' > "$REPO/memory/installed-commit"
FAKE_PENDING="memory/tasks.db 7 -> 8,memory/usage.db 3 -> 4" run_script "$BUILD" --no-job-check
assert_eq "$RC" 0
set_dir="$(copy_sets)"
assert_matches "$set_dir" "^pre-install-[0-9]{8}-[0-9]{6}$"
assert_eq "$(cd "$REPO/memory/backups/$set_dir" && ls -1 | xargs)" "PREVIOUS_COMMIT tasks.db usage.db"
assert_eq "$(cat "$REPO/memory/backups/$set_dir/PREVIOUS_COMMIT")" "abc1234"
assert_contains "$OUT" "databases this build changes:"
assert_contains "$OUT" "memory/tasks.db 7 -> 8"
# The copy ran with the new build before the rename, the migration after it.
order="$(log_of nucleus | awk '{print $3}' | xargs)"
assert_eq "$order" "pending copy migrate"
assert_matches "$(log_of nucleus)" "\\.nucleus\\.new\\.[0-9]+ stores copy --root $REPO --to $REPO/memory/backups/pre-install-"
assert_eq "$(cat "$REPO/memory/installed-commit")" "unknown" "the sandbox is not a git checkout"

test_case "only the last 5 copy sets are kept"
setup_sandbox
seed_installed
mkdir -p "$REPO/memory/backups"
for d in 20260101-000000 20260102-000000 20260103-000000 20260104-000000 20260105-000000; do
  mkdir "$REPO/memory/backups/pre-install-$d"
done
mkdir "$REPO/memory/backups/other-folder"
FAKE_PENDING="memory/tasks.db 7 -> 8" run_script "$BUILD" --no-job-check
assert_eq "$RC" 0
assert_eq "$(copy_sets | wc -l | tr -d ' ')" "5"
[ -d "$REPO/memory/backups/pre-install-20260101-000000" ] && fail_test "the oldest set was kept"
[ -d "$REPO/memory/backups/pre-install-20260102-000000" ] || fail_test "a set within the last 5 was removed"
[ -d "$REPO/memory/backups/other-folder" ] || fail_test "a folder that is not a copy set was removed"
assert_contains "$OUT" "removed old copy set memory/backups/pre-install-20260101-000000"

test_case "a database a newer build migrated: refused, binary unchanged, nothing copied"
setup_sandbox
seed_installed
stub_check
cp "$REPO/target/release/nucleus" "$SANDBOX/before"
FAKE_PENDING_EXIT=1 FAKE_PENDING="memory/a.db 1 -> 2" run_script "$BUILD"
assert_eq "$RC" 1
assert_contains "$OUT" "does not know"
assert_contains "$OUT" "the new build refuses a database"
cmp -s "$SANDBOX/before" "$REPO/target/release/nucleus" || fail_test "binary changed"
assert_eq "$(copy_sets)" ""
assert_eq "$(find "$REPO/target/release" -name '.nucleus.new.*')" ""
assert_eq "$(log_of check)" ""

test_case "a failed copy: refused, binary unchanged"
setup_sandbox
seed_installed
cp "$REPO/target/release/nucleus" "$SANDBOX/before"
FAKE_COPY_EXIT=1 FAKE_PENDING="memory/a.db 1 -> 2" run_script "$BUILD"
assert_eq "$RC" 1
assert_contains "$OUT" "copying the databases failed"
cmp -s "$SANDBOX/before" "$REPO/target/release/nucleus" || fail_test "binary changed"
[ -d "$REPO/target/release/deps" ] || fail_test "cleanup ran after a failed install"

test_case "signing fails: target/release/nucleus unchanged, no temporary file"
setup_sandbox
seed_installed
stub_check
cp "$REPO/target/release/nucleus" "$SANDBOX/before"
FAKE_CODESIGN_SIGN_FAIL=1 run_script "$BUILD"
[ "$RC" -ne 0 ] || fail_test "exit code 0"
cmp -s "$SANDBOX/before" "$REPO/target/release/nucleus" || fail_test "binary changed"
assert_eq "$(find "$REPO/target/release" -name '.nucleus.new.*')" ""
assert_eq "$(log_of check)" ""
assert_eq "$(log_of nucleus)" ""

test_case "verification fails: target/release/nucleus unchanged, no temporary file"
setup_sandbox
seed_installed
stub_check
cp "$REPO/target/release/nucleus" "$SANDBOX/before"
FAKE_CODESIGN_VERIFY_FAIL=1 run_script "$BUILD"
[ "$RC" -ne 0 ] || fail_test "exit code 0"
cmp -s "$SANDBOX/before" "$REPO/target/release/nucleus" || fail_test "binary changed"
assert_eq "$(find "$REPO/target/release" -name '.nucleus.new.*')" ""
[ -d "$REPO/target/release/deps" ] || fail_test "cleanup ran after a failed install"

test_case "a failed migration: the new binary stays, the commands to go back are printed"
setup_sandbox
seed_installed
stub_check
mkdir -p "$REPO/memory"; printf 'abc1234\n' > "$REPO/memory/installed-commit"
add_job nucleus-dashboard "" 1
FAKE_MIGRATE_EXIT=1 FAKE_PENDING="memory/tasks.db 7 -> 8" run_script "$BUILD"
assert_eq "$RC" 1
assert_contains "$OUT" "the migration of the databases failed"
assert_contains "$(cat "$REPO/target/release/nucleus")" "binary built at"
assert_contains "$OUT" "To go back to the previous build (abc1234)"
assert_contains "$OUT" "launchctl bootout gui/$(id -u)/dev.nucleus.nucleus-dashboard"
set_dir="$(copy_sets)"
assert_contains "$OUT" "rm -f memory/tasks.db-wal memory/tasks.db-shm"
assert_contains "$OUT" "cp -p memory/backups/$set_dir/tasks.db memory/tasks.db"
assert_contains "$OUT" "git checkout abc1234"
assert_contains "$OUT" "./tools/build.sh --no-job-check"
assert_contains "$OUT" "launchctl bootstrap gui/$(id -u) $FAKE_HOME/Library/LaunchAgents/dev.nucleus.nucleus-dashboard.plist"

test_case "resident jobs of this checkout's binary are restarted; other jobs and checkouts are not"
setup_sandbox
seed_installed
stub_check
add_job nucleus-dashboard "" 1
add_job needs-you-tick 60
add_job distiller "" 1 /elsewhere/checkout
run_script "$BUILD"
assert_eq "$RC" 0
assert_contains "$(log_of launchctl)" "kickstart -k gui/$(id -u)/dev.nucleus.nucleus-dashboard"
assert_not_contains "$(log_of launchctl)" "kickstart -k gui/$(id -u)/dev.nucleus.needs-you-tick"
assert_not_contains "$(log_of launchctl)" "dev.nucleus.distiller"
assert_contains "$OUT" "restarted dev.nucleus.nucleus-dashboard"
assert_matches "$(log_of check)" "^check.sh --since [0-9]+ --repair --start --jobs (needs-you-tick,nucleus-dashboard|nucleus-dashboard,needs-you-tick)$"

test_case "a job not loaded is not restarted"
setup_sandbox
seed_installed
stub_check
add_job nucleus-dashboard "" 1
job_set nucleus-dashboard loaded ""
run_script "$BUILD" --no-job-check
assert_eq "$RC" 0
assert_contains "$OUT" "not loaded, not restarted: dev.nucleus.nucleus-dashboard"
assert_not_contains "$(log_of launchctl)" "kickstart"

test_case "-p nucleus-core only builds: no install, no cleanup, no check"
setup_sandbox
seed_installed
stub_check
add_job needs-you-tick 60
cp "$REPO/target/release/nucleus" "$SANDBOX/before"
run_script "$BUILD" -p nucleus-core
assert_eq "$RC" 0
assert_contains "$OUT" "build only"
cmp -s "$SANDBOX/before" "$REPO/target/release/nucleus" || fail_test "binary changed"
[ -d "$REPO/target/release/deps" ] || fail_test "cleanup ran"
assert_eq "$(log_of codesign)" ""
assert_eq "$(log_of check)" ""
assert_contains "$(log_of cargo)" "build --profile install-build -p nucleus-core"

test_case "-p nucleus is a full build"
setup_sandbox
stub_check
run_script "$BUILD" -p nucleus --no-job-check
assert_eq "$RC" 0
assert_eq "$(release_entries)" "nucleus"

test_case "--release is refused"
setup_sandbox
run_script "$BUILD" --release
assert_eq "$RC" 2
assert_eq "$(log_of cargo)" ""

test_case "--no-job-check does not run check.sh"
setup_sandbox
stub_check
add_job needs-you-tick 60
run_script "$BUILD" --no-job-check
assert_eq "$RC" 0
assert_eq "$(log_of check)" ""
assert_not_contains "$(log_of cargo)" "--no-job-check"

test_case "without --no-job-check, check.sh runs with --since, --repair, --start and this checkout's jobs"
setup_sandbox
stub_check
add_job needs-you-tick 60
start="$(date +%s)"
run_script "$BUILD" --features x
assert_eq "$RC" 0
assert_matches "$(log_of check)" "^check.sh --since [0-9]+ --repair --start --jobs needs-you-tick$"
since="$(log_of check | awk '{print $3}')"
[ "$since" -ge "$start" ] || fail_test "--since $since is before the build started ($start)"
assert_contains "$(log_of cargo)" "--features x"

test_case "no job installed from this checkout: job check skipped"
setup_sandbox
stub_check
add_job needs-you-tick 60 "" /elsewhere/checkout
run_script "$BUILD"
assert_eq "$RC" 0
assert_contains "$OUT" "job check skipped: no job is installed from this checkout"
assert_eq "$(log_of check)" ""

test_case "failing job check: exit non-zero, new binary stays installed, commands to go back printed"
setup_sandbox
seed_installed
add_job needs-you-tick 60
job_set needs-you-tick loaded ""
run_script "$BUILD"
[ "$RC" -ne 0 ] || fail_test "exit code 0"
assert_contains "$OUT" "FAIL  dev.nucleus.needs-you-tick — not loaded"
assert_contains "$OUT" "is installed, and a check after the install failed"
assert_contains "$OUT" "To go back to the previous build (unknown)"
assert_contains "$OUT" "the previous commit is not recorded"
assert_contains "$OUT" "no database was changed by this install: nothing to put back"
assert_contains "$(cat "$REPO/target/release/nucleus")" "binary built at"
assert_eq "$(release_entries)" "nucleus"

test_case "passing job check with the real check.sh: exit 0"
setup_sandbox
add_job needs-you-tick 60
run_script "$BUILD"
assert_eq "$RC" 0
assert_contains "$OUT" "PASS  dev.nucleus.needs-you-tick — started, exited 0"

test_case "old generations files: listed, not used; the previous commit comes from the installed generation"
setup_sandbox
seed_installed
stub_check
mkdir -p "$REPO/memory/writers.d" "$REPO/generations/gen-000009"
printf '%s\n' "$REPO/generations" > "$REPO/memory/generations-location"
touch "$REPO/memory/writers.lock" "$REPO/memory/generations.lock" "$REPO/memory/authorization-epoch.json"
printf '{\n  "format": 1,\n  "last_number": 9,\n  "installed": 9,\n  "known_good": 9\n}' > "$REPO/generations/state.json"
printf '{\n  "number": 9,\n  "source_rev": "f00dbee",\n  "sha256": "x"\n}' > "$REPO/generations/gen-000009/generation.json"
add_job generations-supervisor 60
touch "$REPO/tools/launchd/generations-supervisor.plist.example"
FAKE_PENDING="memory/tasks.db 7 -> 8" run_script "$BUILD" --no-job-check
assert_eq "$RC" 0
assert_contains "$OUT" "files of the removed update generations, no longer used (remove them by hand):"
for f in generations memory/generations-location memory/generations.lock memory/writers.lock memory/writers.d memory/authorization-epoch.json; do
  assert_contains "$OUT" "  $REPO/$f"
  [ -e "$REPO/$f" ] || fail_test "$f was removed"
done
assert_contains "$OUT" "dev.nucleus.generations-supervisor.plist  (unload: launchctl bootout gui/$(id -u)/dev.nucleus.generations-supervisor; then delete the file)"
assert_eq "$(cat "$REPO/memory/backups/$(copy_sets)/PREVIOUS_COMMIT")" "f00dbee"
assert_contains "$OUT" "previous: f00dbee"

test_case "an unfinished generations restore or transaction: refused before the build"
setup_sandbox
seed_installed
mkdir -p "$REPO/memory"
touch "$REPO/memory/restore-in-progress.json"
run_script "$BUILD"
assert_eq "$RC" 1
assert_contains "$OUT" "left unfinished"
assert_eq "$(log_of cargo)" ""
rm -f "$REPO/memory/restore-in-progress.json"
mkdir -p "$REPO/generations"; touch "$REPO/generations/txn.json"
run_script "$BUILD"
assert_eq "$RC" 1
assert_contains "$OUT" "$REPO/generations/txn.json"

test_case "--dry-run: builds, reports, and changes nothing"
setup_sandbox
seed_installed
stub_check
mkdir -p "$REPO/memory/backups"
for d in 20260101-000000 20260102-000000 20260103-000000 20260104-000000 20260105-000000; do
  mkdir "$REPO/memory/backups/pre-install-$d"
done
add_job nucleus-dashboard "" 1
add_job needs-you-tick 60
mkdir -p "$REPO/generations"
cp "$REPO/target/release/nucleus" "$SANDBOX/before"
FAKE_SECURITY_NO_IDENTITY=1 FAKE_PENDING="memory/tasks.db 7 -> 8" run_script "$BUILD" --dry-run
assert_eq "$RC" 0
assert_contains "$OUT" "dry run: nothing is signed, copied, installed or restarted"
assert_contains "$OUT" "memory/tasks.db 7 -> 8"
assert_contains "$OUT" "copy sets an install would remove (only the last 5 are kept):"
assert_contains "$OUT" "$REPO/memory/backups/pre-install-20260101-000000"
assert_not_contains "$OUT" "pre-install-20260102-000000"
assert_contains "$OUT" "jobs an install restarts: nucleus-dashboard"
assert_contains "$OUT" "  $REPO/generations"
cmp -s "$SANDBOX/before" "$REPO/target/release/nucleus" || fail_test "binary changed"
[ -d "$REPO/target/release/deps" ] || fail_test "cleanup ran"
assert_eq "$(copy_sets | wc -l | tr -d ' ')" "5"
assert_eq "$(log_of codesign)" ""
assert_eq "$(log_of check)" ""
assert_not_contains "$(log_of launchctl)" "kickstart"
assert_eq "$(log_of nucleus | awk '{print $3}' | xargs)" "pending"
[ -e "$REPO/memory/installed-commit" ] && fail_test "the dry run recorded a commit"

test_case "--check verifies the installed binary only"
setup_sandbox
seed_installed
run_script "$BUILD" --check
assert_eq "$RC" 0
assert_contains "$OUT" "✓ target/release/nucleus signed by Nucleus Code Signing"
assert_eq "$(log_of cargo)" ""

test_case "--check fails for an ad-hoc signed binary"
setup_sandbox
mkdir -p "$REPO/target/release"
echo "unsigned" > "$REPO/target/release/nucleus"
run_script "$BUILD" --check
assert_eq "$RC" 1
assert_contains "$OUT" "fails signature verification"

test_case "--check fails when no binary is installed"
setup_sandbox
run_script "$BUILD" --check
assert_eq "$RC" 1
assert_contains "$OUT" "target/release/nucleus not built"

test_case "no signing identity: nothing built"
setup_sandbox
FAKE_SECURITY_NO_IDENTITY=1 run_script "$BUILD"
assert_eq "$RC" 1
assert_eq "$(log_of cargo)" ""

test_case "Linux: no identity check and no signing; the build moves into place"
setup_sandbox
seed_installed
stub_check
FAKE_UNAME=Linux FAKE_SECURITY_NO_IDENTITY=1 run_script "$BUILD"
assert_eq "$RC" 0
assert_eq "$(log_of security)" ""
assert_eq "$(log_of codesign)" ""
assert_contains "$(cat "$REPO/target/release/nucleus")" "binary built at"
assert_not_contains "$(cat "$REPO/target/release/nucleus")" "#signed:"
assert_contains "$OUT" "Linux: no code signing; sha256"
assert_contains "$OUT" "job check skipped: no job is installed from this checkout"
assert_eq "$(log_of check)" ""
assert_eq "$(release_entries)" "nucleus"

test_case "Linux: --check needs an executable file, not a signature"
setup_sandbox
mkdir -p "$REPO/target/release"
echo "unsigned" > "$REPO/target/release/nucleus"
chmod 755 "$REPO/target/release/nucleus"
FAKE_UNAME=Linux run_script "$BUILD" --check
assert_eq "$RC" 0
assert_contains "$OUT" "Linux: no code signing"
chmod 644 "$REPO/target/release/nucleus"
FAKE_UNAME=Linux run_script "$BUILD" --check
assert_eq "$RC" 1
assert_contains "$OUT" "is not executable"

finish
