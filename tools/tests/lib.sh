# Shared setup for the tools/ script tests. Source it; do not run it.
#
# setup_sandbox creates a temporary directory with:
#   repo/              copies of tools/build.sh and tools/launchd/check.sh in
#                      the checkout's relative layout, and a stub
#                      tools/launchd/install.sh
#   home/              a fake $HOME with Library/LaunchAgents and
#                      Library/Logs/DiagnosticReports
#   bin/               fakes for launchctl, codesign, security and cargo,
#                      first on PATH
#   state/<label>/     per-label launchd state read by the fake launchctl
#   log/               call logs of the fakes
#
# run_script runs a script from the sandbox with a clean environment. Before
# each run it asserts that launchctl, codesign, security and cargo resolve
# inside the sandbox and that the script is not in the real checkout; if an
# assertion fails it stops without running anything. The sandbox is removed on
# exit.

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TESTS_RUN=0
TESTS_FAILED=0
PREFIX=dev.nucleus

setup_sandbox() {
  [ -n "${SANDBOX:-}" ] && rm -rf "$SANDBOX"
  SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/nucleus-tools-test.XXXXXX")"
  SANDBOX="$(cd "$SANDBOX" && pwd -P)"
  trap 'rm -rf "$SANDBOX"' EXIT
  REPO="$SANDBOX/repo"
  FAKE_HOME="$SANDBOX/home"
  STATE="$SANDBOX/state"
  LOG="$SANDBOX/log"
  mkdir -p "$REPO/tools/launchd" "$FAKE_HOME/Library/LaunchAgents" \
    "$FAKE_HOME/Library/Logs/DiagnosticReports" "$SANDBOX/bin" "$STATE" "$LOG"
  cp "$REAL_REPO/tools/build.sh" "$REPO/tools/build.sh"
  cp "$REAL_REPO/tools/launchd/check.sh" "$REPO/tools/launchd/check.sh"
  write_fakes
}

# --- fakes -------------------------------------------------------------------

write_fakes() {
  local b="$SANDBOX/bin"

  cat > "$b/launchctl" <<'EOF'
#!/usr/bin/env bash
# Fake launchctl. State per label in $FAKE_STATE/<label>/:
#   loaded  (file exists = loaded)    pid, runs, exit, signal, lwcr (one line)
#   kick    what kickstart does: "exit N", "running", "noop", "fail", "signal"
echo "launchctl $*" >> "$FAKE_LOG/launchctl.log"
cmd="$1"; shift
target=""
for a in "$@"; do target="$a"; done
label="${target##*/}"
d="$FAKE_STATE/$label"
get() { cat "$d/$1" 2>/dev/null; }
case "$cmd" in
  print)
    [ -f "$d/loaded" ] || { echo "Could not find service \"$label\" in domain" >&2; exit 113; }
    printf '%s = {\n' "$target"
    printf '\tactive count = 0\n'
    if [ -n "$(get pid)" ]; then
      printf '\tstate = running\n'
    else
      printf '\tstate = not running\n'
    fi
    printf '\truns = %s\n' "$(get runs || echo 0)"
    [ -n "$(get pid)" ] && printf '\tpid = %s\n' "$(get pid)"
    printf '\tlast exit code = %s\n' "$(get exit || echo '(never exited)')"
    [ -n "$(get signal)" ] && printf '\tlast terminating signal = %s\n' "$(get signal)"
    [ -n "$(get lwcr)" ] && printf '\t%s\n' "$(get lwcr)"
    printf '}\n'
    ;;
  kickstart)
    [ -f "$d/loaded" ] || { echo "Could not find service" >&2; exit 113; }
    runs=$(( $(get runs || echo 0) + 1 ))
    kick="$(get kick || echo 'exit 0')"
    case "$kick" in
      "exit "*) echo "$runs" > "$d/runs"; echo "${kick#exit }" > "$d/exit"; rm -f "$d/pid" "$d/signal" ;;
      running)  echo "$runs" > "$d/runs"; echo 4242 > "$d/pid" ;;
      signal)   echo "$runs" > "$d/runs"; echo "Killed: 9" > "$d/signal"; rm -f "$d/pid" ;;
      noop)     ;;
      fail)     echo "Operation not permitted" >&2; exit 1 ;;
    esac
    ;;
  *) ;;
esac
exit 0
EOF

  cat > "$b/plutil" <<'EOF'
#!/usr/bin/env bash
# The generated fixtures are XML plists with one key per line: StartInterval,
# KeepAlive and ProgramArguments (first element) can be extracted.
[ "$#" -eq 6 ] && [ "$1 $3 $4 $5" = "-extract raw -o -" ] || exit 2
case "$2" in
  StartInterval) value="$(sed -n 's|.*<key>StartInterval</key><integer>\([0-9][0-9]*\)</integer>.*|\1|p' "$6")" ;;
  KeepAlive) grep -q '<key>KeepAlive</key><true/>' "$6" && value=true || value="" ;;
  ProgramArguments.0) value="$(sed -n 's|.*<key>ProgramArguments</key><array><string>\([^<]*\)</string>.*|\1|p' "$6")" ;;
  *) exit 2 ;;
esac
[ -n "$value" ] || exit 1
printf '%s\n' "$value"
EOF

  cat > "$b/pgrep" <<'EOF'
#!/usr/bin/env bash
# Fake pgrep: FAKE_PGREP_<name> is the process list for `pgrep -lx <name>`.
echo "pgrep $*" >> "$FAKE_LOG/pgrep.log"
name=""; for a in "$@"; do name="$a"; done
var="FAKE_PGREP_$name"
[ -n "${!var:-}" ] || exit 1
printf '%s\n' "${!var}"
EOF

  cat > "$b/uname" <<'EOF'
#!/usr/bin/env bash
# Fake uname: the operating system build.sh takes its path for.
echo "uname $*" >> "$FAKE_LOG/uname.log"
echo "${FAKE_UNAME:-Darwin}"
EOF

  cat > "$b/codesign" <<'EOF'
#!/usr/bin/env bash
# Fake codesign. Signing appends "#signed:<CN>" to the file.
#   FAKE_CODESIGN_SIGN_FAIL=1    signing fails
#   FAKE_CODESIGN_VERIFY_FAIL=1  --verify fails
echo "codesign $*" >> "$FAKE_LOG/codesign.log"
file=""; for a in "$@"; do file="$a"; done
case "$1" in
  --force)
    [ "${FAKE_CODESIGN_SIGN_FAIL:-0}" = 1 ] && { echo "signing failed" >&2; exit 1; }
    cn=""; prev=""
    for a in "$@"; do [ "$prev" = --sign ] && cn="$a"; prev="$a"; done
    printf '\n#signed:%s\n' "$cn" >> "$file"
    ;;
  --verify)
    [ "${FAKE_CODESIGN_VERIFY_FAIL:-0}" = 1 ] && exit 1
    grep -q '^#signed:' "$file" || exit 1
    ;;
  -dvvv)
    cn="$(grep '^#signed:' "$file" | tail -1 | cut -d: -f2-)"
    [ -n "$cn" ] && echo "Authority=$cn" >&2
    ;;
esac
exit 0
EOF

  cat > "$b/security" <<'EOF'
#!/usr/bin/env bash
echo "security $*" >> "$FAKE_LOG/security.log"
[ "${FAKE_SECURITY_NO_IDENTITY:-0}" = 1 ] && exit 0
echo '  1) 0123456789ABCDEF "Nucleus Code Signing" (CSSMERR_TP_NOT_TRUSTED)'
EOF

  cat > "$b/cargo" <<'EOF'
#!/usr/bin/env bash
# Fake cargo build: writes <target-dir>/install-build/nucleus and fills
# <target-dir>/release/ with the entries a release build leaves behind.
echo "cargo $*" >> "$FAKE_LOG/cargo.log"
tdir="target"; prev=""
for a in "$@"; do [ "$prev" = --target-dir ] && tdir="$a"; prev="$a"; done
mkdir -p "$tdir/install-build/deps" "$tdir/release/deps" "$tdir/release/build" \
  "$tdir/release/.fingerprint" "$tdir/release/incremental"
touch "$tdir/release/nucleus.d" "$tdir/release/.cargo-lock"
# The fake build is a script that answers the `stores` commands build.sh
# runs (logged to nucleus.log with the path it ran from):
#   FAKE_PENDING="memory/a.db 1 -> 2,memory/b.db 0 -> 3"  what `stores pending` prints
#   FAKE_PENDING_EXIT=1   `stores pending` refuses a database
#   FAKE_COPY_EXIT=1      `stores copy` fails
#   FAKE_MIGRATE_EXIT=1   `stores migrate` fails
cat > "$tdir/install-build/deps/nucleus-0123" <<SCRIPT
#!/bin/sh
# binary built at $$ $RANDOM
echo "\$0 \$*" >> "\$FAKE_LOG/nucleus.log"
[ "\$1" = stores ] || exit 0
case "\$2" in
  pending)
    [ "\${FAKE_PENDING_EXIT:-0}" = 0 ] || { echo "memory/a.db holds migration version(s) [9] that this build does not know" >&2; exit 1; }
    [ -z "\${FAKE_PENDING:-}" ] || printf "%s\n" "\$FAKE_PENDING" | tr , "\n"
    ;;
  copy)
    [ "\${FAKE_COPY_EXIT:-0}" = 0 ] || { echo "copy failed" >&2; exit 1; }
    to=""; prev=""
    for a in "\$@"; do [ "\$prev" = --to ] && to="\$a"; prev="\$a"; done
    mkdir -p "\$to"
    printf "%s\n" "\$FAKE_PENDING" | tr , "\n" | while read -r db rest; do
      echo "copy of \$db" > "\$to/\$(basename "\$db")"
      echo "copied \$db -> \$to/\$(basename "\$db")"
    done
    ;;
  migrate)
    [ "\${FAKE_MIGRATE_EXIT:-0}" = 0 ] || { echo "memory/a.db 1 -> ? error: failed" ; exit 1; }
    ;;
esac
exit 0
SCRIPT
chmod 755 "$tdir/install-build/deps/nucleus-0123"
cp "$tdir/install-build/deps/nucleus-0123" "$tdir/install-build/nucleus"
exit "${FAKE_CARGO_EXIT:-0}"
EOF

  cat > "$REPO/tools/launchd/install.sh" <<'EOF'
#!/usr/bin/env bash
# Stub install.sh: logs its arguments and clears the LWCR line of the job.
echo "install.sh $*" >> "$FAKE_LOG/install.log"
rm -f "$FAKE_STATE/dev.nucleus.$1/lwcr"
echo "installed dev.nucleus.$1"
EOF

  chmod +x "$b"/* "$REPO/tools/launchd/install.sh" "$REPO/tools/build.sh" \
    "$REPO/tools/launchd/check.sh"
}

# --- jobs --------------------------------------------------------------------

# add_job <service> [start_interval] [keep_alive] [checkout]
#   installs a plist that runs <checkout>/target/release/nucleus (default: the
#   sandbox repo) and marks the job loaded; keep_alive=1 adds KeepAlive.
add_job() {
  local service="$1" interval="${2:-}" keep="${3:-}" checkout="${4:-$REPO}" label="$PREFIX.$1"
  local plist="$FAKE_HOME/Library/LaunchAgents/$label.plist"
  {
    echo '<?xml version="1.0" encoding="UTF-8"?>'
    echo '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">'
    echo '<plist version="1.0"><dict>'
    echo "<key>Label</key><string>$label</string>"
    echo "<key>ProgramArguments</key><array><string>$checkout/target/release/nucleus</string><string>$service</string></array>"
    [ -n "$interval" ] && echo "<key>StartInterval</key><integer>$interval</integer>"
    [ -n "$keep" ] && echo "<key>KeepAlive</key><true/>"
    echo '</dict></plist>'
  } > "$plist"
  touch "$REPO/tools/launchd/$service.plist.example"
  mkdir -p "$STATE/$label"
  touch "$STATE/$label/loaded"
  echo 0 > "$STATE/$label/runs"
}

# job_set <service> <key> <value>   ("" removes the key)
job_set() {
  local f="$STATE/$PREFIX.$1/$2"
  if [ -z "$3" ]; then rm -f "$f"; else printf '%s\n' "$3" > "$f"; fi
}

# --- running -----------------------------------------------------------------

assert_sandboxed() {
  local script="$1" tool path
  for tool in launchctl codesign security cargo uname plutil pgrep; do
    path="$(PATH="$SANDBOX/bin:/usr/bin:/bin:/usr/sbin:/sbin" command -v "$tool")"
    case "$path" in
      "$SANDBOX"/*) ;;
      *) echo "ABORT: $tool resolves to '$path', outside the sandbox" >&2; exit 99 ;;
    esac
  done
  case "$script" in
    "$SANDBOX"/*) ;;
    *) echo "ABORT: $script is not inside the sandbox" >&2; exit 99 ;;
  esac
  case "$script" in
    "$REAL_REPO"/*) echo "ABORT: $script is in the real checkout" >&2; exit 99 ;;
  esac
}

# run_script <path relative to repo> [args...]  → sets OUT and RC
run_script() {
  local script="$REPO/$1"; shift
  assert_sandboxed "$script"
  OUT="$(env -i \
    HOME="$FAKE_HOME" \
    PATH="$SANDBOX/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
    TMPDIR="$SANDBOX" \
    FAKE_STATE="$STATE" FAKE_LOG="$LOG" \
    NUCLEUS_JOB_START_TIMEOUT="${NUCLEUS_JOB_START_TIMEOUT:-0.3}" \
    NUCLEUS_JOB_POLL_INTERVAL="${NUCLEUS_JOB_POLL_INTERVAL:-0.1}" \
    FAKE_CODESIGN_SIGN_FAIL="${FAKE_CODESIGN_SIGN_FAIL:-0}" \
    FAKE_CODESIGN_VERIFY_FAIL="${FAKE_CODESIGN_VERIFY_FAIL:-0}" \
    FAKE_SECURITY_NO_IDENTITY="${FAKE_SECURITY_NO_IDENTITY:-0}" \
    FAKE_CARGO_EXIT="${FAKE_CARGO_EXIT:-0}" \
    FAKE_UNAME="${FAKE_UNAME:-Darwin}" \
    FAKE_PENDING="${FAKE_PENDING:-}" \
    FAKE_PENDING_EXIT="${FAKE_PENDING_EXIT:-0}" \
    FAKE_COPY_EXIT="${FAKE_COPY_EXIT:-0}" \
    FAKE_MIGRATE_EXIT="${FAKE_MIGRATE_EXIT:-0}" \
    FAKE_PGREP_cargo="${FAKE_PGREP_cargo:-}" \
    FAKE_PGREP_rustc="${FAKE_PGREP_rustc:-}" \
    bash "$script" "$@" 2>&1)"
  RC=$?
}

# --- assertions --------------------------------------------------------------

CURRENT_TEST="" CURRENT_FAILED=0
test_case() {
  CURRENT_TEST="$1" CURRENT_FAILED=0
  TESTS_RUN=$((TESTS_RUN + 1))
  echo "- $1"
}

fail_test() {
  [ "$CURRENT_FAILED" = 1 ] || TESTS_FAILED=$((TESTS_FAILED + 1))
  CURRENT_FAILED=1
  echo "  ✖ $CURRENT_TEST: $1"
  [ -n "${OUT:-}" ] && printf '%s\n' "$OUT" | sed 's/^/      | /'
}

assert_eq() { [ "$1" = "$2" ] || fail_test "${3:-expected '$2', got '$1'}"; }
# Read the entire fixture so a match cannot close the pipe before printf
# finishes writing. The harnesses use pipefail.
assert_contains() {
  printf '%s\n' "$1" | grep -F -- "$2" >/dev/null || fail_test "${3:-missing '$2'}"
}
assert_not_contains() {
  if printf '%s\n' "$1" | grep -F -- "$2" >/dev/null; then fail_test "${3:-unexpected '$2'}"; fi
}
assert_matches() {
  printf '%s\n' "$1" | grep -E -- "$2" >/dev/null || fail_test "${3:-no line matches /$2/}"
}
log_of() { cat "$LOG/$1.log" 2>/dev/null; }

finish() {
  echo
  if [ "$TESTS_FAILED" -eq 0 ]; then
    echo "$TESTS_RUN tests passed"
  else
    echo "$TESTS_FAILED of $TESTS_RUN tests failed"
  fi
  [ "$TESTS_FAILED" -eq 0 ]
}
