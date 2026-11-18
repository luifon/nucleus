#!/usr/bin/env bash
# Tests for the homelab network watchdog (tools/netwatch): the Python unit tests
# (fake nmcli, fake probes, fake clock) and tools/netwatch/install.sh.
#
# The install script runs from a copy in a temporary directory, with
# NUCLEUS_NETWATCH_DESTDIR inside it and fakes for install, chown and
# systemctl first on PATH. Nothing real is installed, started or changed;
# no nmcli runs.
# Usage: ./tools/tests/test-netwatch.sh

# shellcheck source=tools/tests/lib.sh
. "$(dirname "$0")/lib.sh"

test_case "python unit tests"
OUT="$(cd "$REAL_REPO/tools/netwatch" && python3 -m unittest discover -s tests 2>&1)"
RC=$?
assert_eq "$RC" 0 "unit tests failed"

# tools/netwatch/install.sh is for the Linux homelab only: it refuses any
# other system (uname), and its tests use getent, sha256sum and GNU stat.
# On another system they are skipped, and the script's own refusal is
# checked instead.
if [ "$(uname -s)" != Linux ]; then
  test_case "install.sh refuses a system that is not Linux (its other tests are skipped on $(uname -s))"
  OUT="$(env -i PATH="/usr/bin:/bin:/usr/sbin:/sbin" HOME="${TMPDIR:-/tmp}" NUCLEUS_NETWATCH_DESTDIR=/nonexistent-netwatch-test \
    bash "$REAL_REPO/tools/netwatch/install.sh" --reader-group "$(id -gn)" 2>&1)"
  RC=$?
  assert_eq "$RC" 2
  assert_contains "$OUT" "for the Linux homelab only"
  echo "  skip: the install.sh tests need Linux (getent, sha256sum, GNU stat)"
  finish
  exit
fi

BOX="$(mktemp -d "${TMPDIR:-/tmp}/nucleus-netwatch-test.XXXXXX")"
trap 'rm -rf "$BOX"' EXIT
R="$BOX/repo"; B="$BOX/bin"; L="$BOX/log"; DEST="$BOX/dest"
mkdir -p "$R/tools" "$B" "$L" "$DEST"
cp -R "$REAL_REPO/tools/netwatch" "$R/tools/netwatch"
GROUP="$(id -gn)"

cat > "$B/systemctl" <<'EOF'
#!/usr/bin/env bash
# is-active is a read-only query (the dry run asks it too): not logged.
if [ "$1" = is-active ]; then [ "${FAKE_ACTIVE:-0}" = 1 ]; exit; fi
echo "systemctl $*" >> "$FAKE_LOG/calls.log"
EOF
cat > "$B/chown" <<'EOF'
#!/usr/bin/env bash
echo "chown $*" >> "$FAKE_LOG/calls.log"
EOF
cat > "$B/install" <<'EOF'
#!/usr/bin/env bash
# Fake install: logs, then runs the real one without -o/-g.
echo "install $*" >> "$FAKE_LOG/calls.log"
args=()
while [ $# -gt 0 ]; do
  case "$1" in -o|-g) shift 2 ;; *) args+=("$1"); shift ;; esac
done
exec /usr/bin/install "${args[@]}"
EOF
chmod +x "$B"/*

run_install() {  # [env assignments...] -- args
  local envs=()
  while [ $# -gt 0 ] && [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift
  case "$(command -v -- "$R/tools/netwatch/install.sh")" in "$BOX"/*) ;; *) echo "ABORT: not sandboxed" >&2; exit 99 ;; esac
  OUT="$(env -i PATH="$B:/usr/bin:/bin:/usr/sbin:/sbin" HOME="$BOX" FAKE_LOG="$L" \
    NUCLEUS_NETWATCH_DESTDIR="$DEST" "${envs[@]}" bash "$R/tools/netwatch/install.sh" "$@" 2>&1)"
  RC=$?
}

test_case "dry run prints the plan and changes nothing"
run_install -- --reader-group "$GROUP"
assert_eq "$RC" 0
assert_contains "$OUT" "dry run: nothing is changed"
assert_contains "$OUT" "+ systemctl enable nucleus-netwatch.service"
assert_contains "$OUT" "+ systemctl start nucleus-netwatch.service"
assert_contains "$OUT" "netwatch.py: new (sha256 $(sha256sum "$R/tools/netwatch/netwatch.py" | cut -d' ' -f1))"
assert_contains "$OUT" "-m 2750 $DEST/var/log/nucleus-netwatch"
assert_eq "$(find "$DEST" -mindepth 1 | wc -l | tr -d ' ')" 0 "dry run wrote files"
assert_eq "$(cat "$L/calls.log" 2>/dev/null)" "" "dry run ran commands"

test_case "the reader group is required and must exist"
run_install --
assert_eq "$RC" 2
assert_contains "$OUT" "--reader-group"
run_install -- --reader-group no-such-group-netwatch-test
assert_eq "$RC" 2
assert_contains "$OUT" "no group"
run_install -- --reader-group root
assert_eq "$RC" 2

test_case "apply needs root"
run_install NUCLEUS_FAKE_UID=1000 -- --reader-group "$GROUP" --apply
assert_eq "$RC" 2
assert_contains "$OUT" "needs root"
assert_eq "$(find "$DEST" -mindepth 1 | wc -l | tr -d ' ')" 0

test_case "apply as root installs the script, config, log dir and unit"
run_install NUCLEUS_FAKE_UID=0 -- --reader-group "$GROUP" --apply
assert_eq "$RC" 0
for f in usr/local/lib/nucleus-netwatch/netwatch.py etc/nucleus-netwatch/netwatch.toml \
  etc/systemd/system/nucleus-netwatch.service; do
  [ -f "$DEST/$f" ] || fail_test "missing $f"
done
assert_eq "$(stat -c %a "$DEST/var/log/nucleus-netwatch")" 2750
assert_eq "$(stat -c %a "$DEST/usr/local/lib/nucleus-netwatch/netwatch.py")" 644
assert_contains "$OUT" "config ok"
CALLS="$(cat "$L/calls.log")"
assert_contains "$CALLS" "install -d -o root -g $GROUP -m 2750 $DEST/var/log/nucleus-netwatch"
assert_contains "$CALLS" "systemctl daemon-reload"
assert_contains "$CALLS" "systemctl enable nucleus-netwatch.service"
assert_contains "$CALLS" "systemctl start nucleus-netwatch.service"
assert_contains "$(cat "$DEST/etc/systemd/system/nucleus-netwatch.service")" "ReadWritePaths=/var/log/nucleus-netwatch"

test_case "an existing config is kept; an existing log is regrouped"
echo 'interval = 60' > "$DEST/etc/nucleus-netwatch/netwatch.toml"
touch "$DEST/var/log/nucleus-netwatch/events.jsonl"
: > "$L/calls.log"
run_install NUCLEUS_FAKE_UID=0 -- --reader-group "$GROUP" --apply
assert_eq "$RC" 0
assert_contains "$OUT" "exists: kept (checked: config ok)"
assert_eq "$(cat "$DEST/etc/nucleus-netwatch/netwatch.toml")" "interval = 60"
assert_contains "$(cat "$L/calls.log")" "chown -h root:$GROUP $DEST/var/log/nucleus-netwatch/events.jsonl"
assert_eq "$(stat -c %a "$DEST/var/log/nucleus-netwatch/events.jsonl")" 640

test_case "a re-install lists each overwrite and restarts the running service"
echo "# changed in the checkout" >> "$R/tools/netwatch/netwatch.py"
: > "$L/calls.log"
run_install NUCLEUS_FAKE_UID=0 FAKE_ACTIVE=1 -- --reader-group "$GROUP"
assert_eq "$RC" 0
assert_contains "$OUT" "$DEST/usr/local/lib/nucleus-netwatch/netwatch.py: exists: REPLACED"
assert_contains "$OUT" "+# changed in the checkout"
assert_contains "$OUT" "nucleus-netwatch.service: exists, unchanged"
assert_contains "$OUT" "is running: it is restarted"
assert_contains "$OUT" "+ systemctl restart nucleus-netwatch.service"
assert_eq "$(cat "$L/calls.log")" "" "dry run ran commands"
run_install NUCLEUS_FAKE_UID=0 FAKE_ACTIVE=1 -- --reader-group "$GROUP" --apply
assert_eq "$RC" 0
assert_contains "$(cat "$L/calls.log")" "systemctl restart nucleus-netwatch.service"
assert_not_contains "$(cat "$L/calls.log")" "systemctl start "
assert_contains "$(tail -1 "$DEST/usr/local/lib/nucleus-netwatch/netwatch.py")" "changed in the checkout"

test_case "a symlinked log file is refused"
mv "$DEST/var/log/nucleus-netwatch/events.jsonl" "$BOX/events.real"
ln -s "$BOX/events.real" "$DEST/var/log/nucleus-netwatch/events.jsonl"
: > "$L/calls.log"
run_install NUCLEUS_FAKE_UID=0 -- --reader-group "$GROUP" --apply
assert_eq "$RC" 2
assert_contains "$OUT" "not a regular file"
assert_not_contains "$(cat "$L/calls.log")" "chown"
rm "$DEST/var/log/nucleus-netwatch/events.jsonl"; mv "$BOX/events.real" "$DEST/var/log/nucleus-netwatch/events.jsonl"

test_case "the dry run checks an existing config"
echo 'intervall = 60' > "$DEST/etc/nucleus-netwatch/netwatch.toml"
run_install -- --reader-group "$GROUP"
assert_eq "$RC" 2
assert_contains "$OUT" "not valid for the new script"
echo 'interval = 60' > "$DEST/etc/nucleus-netwatch/netwatch.toml"

test_case "a bad config stops the install before the unit"
echo 'intervall = 60' > "$DEST/etc/nucleus-netwatch/netwatch.toml"
: > "$L/calls.log"
run_install NUCLEUS_FAKE_UID=0 -- --reader-group "$GROUP" --apply
assert_eq "$RC" 2
assert_not_contains "$(cat "$L/calls.log")" "systemctl"

finish
