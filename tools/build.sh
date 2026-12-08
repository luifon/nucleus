#!/usr/bin/env bash
# Build Nucleus, sign the binary and install it. USE THIS, not bare
# `cargo build --release`.
#
# ADR-030: `target/release/nucleus` holds a macOS privacy grant (Full Disk
# Access) that is pinned to the signing identity. Cargo's own output is ad-hoc
# signed with a hash that changes every build, so an UNSIGNED build silently
# loses the grant — the vault then reads as empty or errors, and no dialog says
# why. Signing here is what keeps the grant attached across rebuilds.
#
# An install, in this order:
#   1. Refuse when another cargo or rustc process runs: one heavy build at a
#      time on the machine.
#   2. Build with the `install-build` profile (Cargo.toml) into
#      target/install-build/, which no job runs.
#   3. Copy the build to a temporary file in target/release/, sign the copy
#      (macOS) and verify it.
#   4. Ask the new build which databases its migrations change (`nucleus
#      stores pending`). A database that a newer build migrated stops the
#      install: the new build would refuse to open it.
#   5. Copy those databases (`nucleus stores copy`: `VACUUM INTO`, one
#      consistent copy each, checked) into memory/backups/pre-install-<date>/
#      together with PREVIOUS_COMMIT, the commit of the build installed
#      before. Only the last 5 sets are kept. No database changes: no set.
#   6. Move the copy over target/release/nucleus by a rename and record this
#      build's commit in memory/installed-commit.
#   7. Migrate the databases with the new binary (`nucleus stores migrate`).
#   8. Restart the resident jobs (launchd KeepAlive, systemd Restart=always)
#      whose program is this checkout's target/release/nucleus. The other
#      jobs start the new file at their next run. The WhatsApp bot does not
#      run the binary and is not restarted (tools/restart-bots.sh does).
#   9. Run the job check on the jobs installed from this checkout
#      (tools/launchd/check.sh --since <build start> --repair --start on
#      macOS, tools/systemd/check.sh on Linux): one PASS / FAIL line per check.
#  10. When step 7, 8 or 9 fails: print the exact commands that go back to the
#      previous build (stop the jobs, put the copied databases back, check out
#      and build the previous commit, start the jobs). Nothing is rolled back
#      automatically; the operator decides.
#
# target/release/nucleus is only ever replaced by a rename, never changed in
# place: macOS stops a signed file that was changed in place when it launches
# it ("Code Signature Invalid", termination reason CODESIGNING), and an
# in-place change also affects the running processes of the old file. If the
# build, the signing, the verification, the database check or the copies
# fail, target/release/nucleus stays unchanged.
#
# target/release/ holds only the installed binary. After every install this
# script deletes every other entry there (deps/, build/, .fingerprint/, … from
# a bare `cargo build --release`), so cargo cannot later change the installed
# file through its hard link to deps/nucleus-<hash>.
#
# The update generations of ADR-043 were removed (ADR-052, sixth round). On a
# machine that still has their files, this script uses none of them and lists
# them once per install for the operator to remove; it refuses only while a
# generations restore or transaction was left unfinished.
#
# Linux: there is no code signing and no Full Disk Access grant. The script
# skips the identity check and the signing; after the install the installed
# file must have the hash of the copy.
#
# Usage:
#   ./tools/build.sh                  # the install above
#   ./tools/build.sh --dry-run        # build, then print what an install would
#                                     # do (databases to copy, sets removed,
#                                     # jobs restarted, old generations files,
#                                     # previous commit); changes nothing else
#   ./tools/build.sh --no-job-check   # the install without step 9
#   NUCLEUS_SIGNED_OUTPUT=/absolute/path ./tools/build.sh # stage a signed executable only
#   ./tools/build.sh --check          # verify the current binary's signature only
#   ./tools/build.sh --features x     # other args go to cargo
#   ./tools/build.sh -p nucleus-core  # args that do not build the whole nucleus
#                                     # binary (another package, --lib, --test,
#                                     # --target, --target-dir, --help, …) only
#                                     # build: no install, cleanup or job check
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO"

CN="${NUCLEUS_CODESIGN_CN:-Nucleus Code Signing}"
IDENTIFIER="${NUCLEUS_CODESIGN_ID:-dev.nucleus}"
BIN="target/release/nucleus"
BUILT="target/install-build/nucleus"
JOB_CHECK="$REPO/tools/launchd/check.sh"
SYSTEMD_CHECK="$REPO/tools/systemd/check.sh"
COPIES_DIR="memory/backups"
KEEP_SETS=5
INSTALLED_COMMIT="memory/installed-commit"
OS="$(uname -s)"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

verify() {
  local path="${1:-$BIN}"
  [ -f "$path" ] || { echo "✖ $path not built" >&2; return 1; }
  if [ "$OS" = Linux ]; then
    [ -x "$path" ] || { echo "✖ $path is not executable" >&2; return 1; }
    echo "✓ $path (Linux: no code signing; sha256 $(sha256_of "$path"))"
    return 0
  fi
  if ! codesign --verify --strict "$path" 2>/dev/null; then
    echo "✖ $path fails signature verification" >&2; return 1
  fi
  local auth
  auth="$(codesign -dvvv "$path" 2>&1 | grep '^Authority=' | head -1 | cut -d= -f2- || true)"
  if [ "$auth" != "$CN" ]; then
    echo "✖ $path is signed by '${auth:-adhoc}', expected '$CN'" >&2
    echo "  Its Full Disk Access grant does NOT apply. Run ./tools/build.sh" >&2
    return 1
  fi
  echo "✓ $path signed by $CN"
}

if [ "${1:-}" = "--check" ]; then verify; exit $?; fi

# Returns 0 when the cargo arguments build the complete `nucleus` binary into
# target/install-build/nucleus. Any argument that selects another package or
# target, or that moves the output, makes the run build-only.
builds_nucleus() {
  while [ $# -gt 0 ]; do
    case "$1" in
      -p|--package|--bin)   [ "${2:-}" = nucleus ] || return 1; shift ;;
      -pnucleus|--package=nucleus|--bin=nucleus) ;;
      -p*|--package=*|--bin=*) return 1 ;;
      --exclude)            [ "${2:-}" != nucleus ] || return 1; shift ;;
      --exclude=nucleus)    return 1 ;;
      --lib|--example|--example=*|--examples|--test|--test=*|--tests \
        |--bench|--bench=*|--benches|--target|--target=*|--target-dir \
        |--target-dir=*|-h|--help|-V|--version) return 1 ;;
    esac
    shift
  done
  return 0
}

# The launchd label prefix, read from .env the way tools/launchd/install.sh
# reads it. A subshell, so .env does not change the environment of cargo.
launchd_prefix() {
  (
    set +eu
    if [ -f .env ]; then set -a; . ./.env >/dev/null 2>&1; set +a; fi
    printf '%s\n' "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
  )
}

JOB_CHECK_ON=1
DRY_RUN=0
CARGO_ARGS=()
for arg in "$@"; do
  case "$arg" in
    --no-job-check) JOB_CHECK_ON=0 ;;
    --dry-run) DRY_RUN=1 ;;
    --release|-r|--profile|--profile=*)
      echo "✖ $arg: build.sh chooses the cargo profile (install-build)" >&2; exit 2 ;;
    *) CARGO_ARGS+=("$arg") ;;
  esac
done

# 1. One heavy build at a time.
others="$(pgrep -lx cargo 2>/dev/null || true; pgrep -lx rustc 2>/dev/null || true)"
if [ -n "$others" ]; then
  echo "✖ another build runs (one heavy build at a time); wait until it ends:" >&2
  printf '%s\n' "$others" | sed 's/^/  /' >&2
  exit 1
fi

INSTALL=1
builds_nucleus ${CARGO_ARGS[@]+"${CARGO_ARGS[@]}"} || INSTALL=0

if [ "$INSTALL" = 0 ]; then
  [ "$DRY_RUN" = 0 ] || { echo "✖ --dry-run needs a build of the whole nucleus binary" >&2; exit 2; }
  echo "build only: the arguments do not build the whole nucleus binary (no install, no cleanup, no job check)"
  exec cargo build --profile install-build ${CARGO_ARGS[@]+"${CARGO_ARGS[@]}"}
fi

# The update generations (ADR-043, removed): an unfinished restore or
# transaction stops the install; their other files are listed for removal.
GEN_DIR=""
if [ -s memory/generations-location ]; then
  GEN_DIR="$(head -1 memory/generations-location)"
elif [ -d generations ]; then
  GEN_DIR="$REPO/generations"
fi
if [ -e memory/restore-in-progress.json ] || { [ -n "$GEN_DIR" ] && [ -e "$GEN_DIR/txn.json" ]; }; then
  echo "✖ a restore or transaction of the removed update generations was left unfinished" >&2
  [ -e memory/restore-in-progress.json ] && echo "  $REPO/memory/restore-in-progress.json" >&2
  [ -n "$GEN_DIR" ] && [ -e "$GEN_DIR/txn.json" ] && echo "  $GEN_DIR/txn.json" >&2
  echo "  Check the databases and that file with the previous build first; this script does not install over it." >&2
  exit 1
fi
old_generations_files() {
  local f
  [ -n "$GEN_DIR" ] && [ -e "$GEN_DIR" ] && printf '%s\n' "$GEN_DIR"
  for f in memory/generations-location memory/generations.lock memory/generations-supervisor.lock \
    memory/generations-supervisor.log memory/generations-supervisor.progress memory/writers.lock \
    memory/writers.d memory/authorization-epoch.json memory/authorization-epoch.lock \
    memory/tasks-stopped-by-install target/.generations-space-reserve; do
    [ -e "$f" ] && printf '%s\n' "$REPO/$f"
  done
  if [ "$OS" != Linux ]; then
    f="$HOME/Library/LaunchAgents/$(launchd_prefix).generations-supervisor.plist"
    [ -e "$f" ] && printf '%s  (unload: launchctl bootout gui/%s/%s; then delete the file)\n' "$f" "$(id -u)" "$(launchd_prefix).generations-supervisor"
  else
    for f in "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/nucleus-generations-supervisor".{service,timer}; do
      [ -e "$f" ] && printf '%s  (stop: systemctl --user disable --now %s; then delete the file)\n' "$f" "$(basename "$f")"
    done
  fi
  return 0
}

# The commit of the build installed now: memory/installed-commit, or, before
# the first install by this script, the installed generation's source.
previous_commit() {
  if [ -s "$INSTALLED_COMMIT" ]; then head -1 "$INSTALLED_COMMIT"; return; fi
  if [ -n "$GEN_DIR" ] && [ -f "$GEN_DIR/state.json" ]; then
    local n rev
    n="$(sed -n 's/.*"installed"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$GEN_DIR/state.json" | head -1)"
    if [ -n "$n" ]; then
      rev="$(sed -n 's/.*"source_rev"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$GEN_DIR/$(printf 'gen-%06d' "$n")/generation.json" 2>/dev/null | head -1)"
      [ -n "$rev" ] && { echo "$rev"; return; }
    fi
  fi
  echo unknown
}

# The jobs installed from this checkout: their installed definition names
# this checkout. A build in another worktree never touches them.
this_checkouts_jobs() {
  local f
  if [ "$OS" != Linux ]; then
    for f in "$HOME/Library/LaunchAgents/$(launchd_prefix)".*.plist; do
      [ -f "$f" ] || continue
      local label service
      label="$(basename "$f" .plist)"; service="${label#"$(launchd_prefix)".}"
      [ "$service" = caddy ] && continue
      [ -f "tools/launchd/$service.plist.example" ] || continue
      grep -qF "$REPO/" "$f" && printf '%s\n' "$service"
    done
  else
    for f in "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"/nucleus-*.service; do
      [ -f "$f" ] || continue
      grep -qF "$REPO/" "$f" && basename "$f" .service
    done
  fi
  return 0
}

# Of those, the resident ones whose program is this checkout's binary.
resident_binary_jobs() {
  local service f
  for service in $(this_checkouts_jobs); do
    if [ "$OS" != Linux ]; then
      f="$HOME/Library/LaunchAgents/$(launchd_prefix).$service.plist"
      [ "$(plutil -extract KeepAlive raw -o - "$f" 2>/dev/null)" = true ] || continue
      [ "$(plutil -extract ProgramArguments.0 raw -o - "$f" 2>/dev/null)" = "$REPO/$BIN" ] || continue
    else
      f="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$service.service"
      grep -q '^Restart=always' "$f" || continue
      grep -qF "ExecStart=$REPO/$BIN " "$f" || continue
    fi
    printf '%s\n' "$service"
  done
  return 0
}

# The pre-install sets beyond the newest KEEP_SETS, oldest first.
sets_to_remove() {
  local sets n
  sets="$(find "$COPIES_DIR" -mindepth 1 -maxdepth 1 -type d -name 'pre-install-*' 2>/dev/null | sort)"
  [ -n "$sets" ] || return 0
  n="$(printf '%s\n' "$sets" | wc -l | tr -d ' ')"
  [ "$n" -gt "$KEEP_SETS" ] || return 0
  printf '%s\n' "$sets" | head -n "$((n - KEEP_SETS))"
}

# Print the commands that go back to PREV with the copies in SET (may be
# empty) and the jobs of this checkout.
print_go_back() {
  local prev="$1" set="$2" uid service db jobs
  uid="$(id -u)"
  jobs="$(this_checkouts_jobs)"
  echo
  echo "To go back to the previous build ($prev), run from $REPO:"
  if [ "$prev" = unknown ]; then
    echo "  (the previous commit is not recorded: find it with 'git log' or 'git reflog')"
  fi
  echo "  # 1. stop the jobs of this checkout"
  for service in $jobs; do
    if [ "$OS" != Linux ]; then echo "  launchctl bootout gui/$uid/$(launchd_prefix).$service"
    else echo "  systemctl --user stop $service.service $( [ -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$service.timer" ] && echo "$service.timer")"; fi
  done
  if [ -n "$set" ] && [ -d "$set" ]; then
    echo "  # 2. put back the databases copied before this install"
    for db in "$set"/*.db; do
      [ -f "$db" ] || continue
      echo "  rm -f memory/$(basename "$db")-wal memory/$(basename "$db")-shm"
      echo "  cp -p $set/$(basename "$db") memory/$(basename "$db")"
    done
  else
    echo "  # 2. no database was changed by this install: nothing to put back"
  fi
  echo "  # 3. build and install the previous commit"
  echo "  git checkout ${prev%+changes}"
  echo "  ./tools/build.sh --no-job-check"
  echo "  # 4. start the jobs again and check them"
  for service in $jobs; do
    if [ "$OS" != Linux ]; then echo "  launchctl bootstrap gui/$uid $HOME/Library/LaunchAgents/$(launchd_prefix).$service.plist"
    else echo "  systemctl --user start $service.service $( [ -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$service.timer" ] && echo "$service.timer")"; fi
  done
  if [ "$OS" != Linux ]; then echo "  ./tools/launchd/check.sh"; else echo "  ./tools/systemd/check.sh"; fi
  case "$prev" in *+changes) echo "  (the previous build had uncommitted changes; the commit alone does not rebuild it exactly)" ;; esac
}

# No -v: a self-signed certificate is untrusted by design and never appears in
# the "valid identities" list. Trust is irrelevant here — the privacy grant
# matches on the leaf certificate hash, not on a trust chain.
if [ "$DRY_RUN" = 0 ] && [ "$OS" != Linux ] && ! security find-identity -p codesigning | grep -qF "$CN"; then
  echo "✖ no code-signing identity '$CN' in the keychain." >&2
  echo "  Run ./tools/codesign/create-identity.sh first (ADR-030)." >&2
  exit 1
fi

SINCE="$(date +%s)"
STAMP="$(date +%Y%m%d-%H%M%S)"
SET="$COPIES_DIR/pre-install-$STAMP"
SOURCE_REV="$(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || true)"
if [ -n "$SOURCE_REV" ] && [ -n "$(git -C "$REPO" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
  SOURCE_REV="$SOURCE_REV+changes"
fi
PREV="$(previous_commit)"

# 2. Build. --target-dir: the jobs run $REPO/target/release/nucleus, so the
# build must land in $REPO/target whatever CARGO_TARGET_DIR or a cargo
# config says.
cargo build --profile install-build --target-dir "$REPO/target" ${CARGO_ARGS[@]+"${CARGO_ARGS[@]}"}
[ -f "$BUILT" ] || { echo "✖ cargo did not produce $BUILT" >&2; exit 1; }

if [ "$DRY_RUN" = 1 ]; then
  echo "dry run: nothing is signed, copied, installed or restarted"
  echo "build: ${SOURCE_REV:-unknown commit}; installed now: $PREV"
  if ! pending="$("$REPO/$BUILT" stores pending --root "$REPO")"; then
    echo "✖ the new build refuses a database (see above); an install would stop here" >&2
    exit 1
  fi
  if [ -n "$pending" ]; then
    echo "databases this build changes (copied to $REPO/$SET):"
    printf '%s\n' "$pending" | sed 's/^/  /'
  else
    echo "databases this build changes: none (no copy set)"
  fi
  old=""
  if [ -n "$pending" ]; then
    # The new set counts as one of the kept sets.
    old="$(KEEP_SETS=$((KEEP_SETS - 1)) sets_to_remove)"
  fi
  [ -z "$old" ] || { echo "copy sets an install would remove (only the last $KEEP_SETS are kept):"; printf '%s\n' "$old" | sed "s|^|  $REPO/|"; }
  jobs="$(resident_binary_jobs)"
  echo "jobs an install restarts: ${jobs:-none}"
  checked="$(this_checkouts_jobs)"
  echo "jobs the check covers: $(printf '%s' "$checked" | tr '\n' ' ' | sed 's/ $//')"
  [ -n "$checked" ] || echo "  (none installed from this checkout: the check would be skipped)"
  gen="$(old_generations_files)"
  [ -z "$gen" ] || { echo "files of the removed update generations, no longer used (remove them by hand):"; printf '%s\n' "$gen" | sed 's/^/  /'; }
  exit 0
fi

# 3. Sign a copy. The copy is in target/release/, on the same file system as
# $BIN, so the `mv` below is a rename.
mkdir -p target/release
NEW="target/release/.nucleus.new.$$"
trap 'rm -f "$NEW"' EXIT
trap 'exit 130' INT TERM
cp "$BUILT" "$NEW"
chmod 755 "$NEW"

# --force because the linker already ad-hoc signed it; we replace that.
if [ "$OS" != Linux ]; then
  codesign --force --options runtime --sign "$CN" --identifier "$IDENTIFIER" "$NEW"
fi
verify "$NEW"
if [ -n "${NUCLEUS_SIGNED_OUTPUT:-}" ]; then
  case "$NUCLEUS_SIGNED_OUTPUT" in /*) ;; *) echo "NUCLEUS_SIGNED_OUTPUT needs an absolute path" >&2; exit 2 ;; esac
  (set -o noclobber; cat "$NEW" > "$NUCLEUS_SIGNED_OUTPUT")
  chmod 755 "$NUCLEUS_SIGNED_OUTPUT"
  verify "$NUCLEUS_SIGNED_OUTPUT"
  echo "staged signed executable: $NUCLEUS_SIGNED_OUTPUT"
  exit 0
fi
NEW_SHA="$(sha256_of "$NEW")"

# 4. Which databases the new build changes.
if ! pending="$("$REPO/$NEW" stores pending --root "$REPO")"; then
  echo "✖ the new build refuses a database (see above); $BIN is unchanged" >&2
  exit 1
fi

# 5. Copy them before anything runs the new build.
COPIED=""
if [ -n "$pending" ]; then
  echo "databases this build changes:"
  printf '%s\n' "$pending" | sed 's/^/  /'
  if ! "$REPO/$NEW" stores copy --root "$REPO" --to "$REPO/$SET"; then
    echo "✖ copying the databases failed (see above); $BIN is unchanged" >&2
    exit 1
  fi
  printf '%s\n' "$PREV" > "$SET/PREVIOUS_COMMIT"
  COPIED="$SET"
  while IFS= read -r old; do
    [ -n "$old" ] || continue
    rm -rf -- "$old"
    echo "removed old copy set $old"
  done <<< "$(sets_to_remove)"
else
  echo "no database changes: no copy set"
fi

# 6. Install by a rename.
mv -f "$NEW" "$BIN"
verify "$BIN"
if [ "$OS" = Linux ] && [ "$(sha256_of "$BIN")" != "$NEW_SHA" ]; then
  echo "✖ $BIN does not have the hash of the new build ($NEW_SHA)" >&2
  exit 1
fi
mkdir -p memory
printf '%s\n' "${SOURCE_REV:-unknown}" > "$INSTALLED_COMMIT"
echo "installed $BIN (${SOURCE_REV:-unknown commit}; previous: $PREV)"

# target/release/ holds only the installed binary.
removed="$(find target/release -mindepth 1 -maxdepth 1 ! -name nucleus -print | sort)"
if [ -n "$removed" ]; then
  echo "removing old release build output:"
  while IFS= read -r entry; do
    rm -rf -- "$entry"
    echo "  $entry"
  done <<< "$removed"
fi

gen="$(old_generations_files)"
if [ -n "$gen" ]; then
  echo "files of the removed update generations, no longer used (remove them by hand):"
  printf '%s\n' "$gen" | sed 's/^/  /'
fi

FAILED=0
# 7. Migrate with the new binary.
if ! "$REPO/$BIN" stores migrate --root "$REPO"; then
  echo "✖ the migration of the databases failed (see above)" >&2
  FAILED=1
fi

# 8. Restart the resident jobs of this checkout's binary.
for service in $(resident_binary_jobs); do
  if [ "$OS" != Linux ]; then
    label="$(launchd_prefix).$service"
    launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1 || { echo "not loaded, not restarted: $label"; continue; }
    if launchctl kickstart -k "gui/$(id -u)/$label"; then echo "restarted $label"
    else echo "✖ restarting $label failed" >&2; FAILED=1; fi
  else
    systemctl --user is-active --quiet "$service.service" || { echo "not active, not restarted: $service"; continue; }
    if systemctl --user restart "$service.service"; then echo "restarted $service"
    else echo "✖ restarting $service failed" >&2; FAILED=1; fi
  fi
done

# 9. The job check.
if [ "$JOB_CHECK_ON" = 0 ]; then
  echo "job check skipped (--no-job-check)"
else
  jobs="$(this_checkouts_jobs | tr '\n' ',' | sed 's/,$//')"
  if [ -z "$jobs" ]; then
    echo "job check skipped: no job is installed from this checkout"
  elif [ "$OS" != Linux ]; then
    echo "checking launchd jobs (tools/launchd/check.sh --since $SINCE --repair --start --jobs $jobs)"
    "$JOB_CHECK" --since "$SINCE" --repair --start --jobs "$jobs" || FAILED=1
  else
    echo "checking systemd units (tools/systemd/check.sh)"
    "$SYSTEMD_CHECK" --since "$SINCE" || FAILED=1
  fi
fi

if [ "$FAILED" = 1 ]; then
  echo
  echo "✖ $BIN is installed, and a check after the install failed (see above)." >&2
  print_go_back "$PREV" "$COPIED"
  exit 1
fi
echo "PASS: installed ${SOURCE_REV:-unknown commit}"
