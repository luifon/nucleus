#!/usr/bin/env bash
# Install the Nucleus systemd *user* units on a Linux machine (ADR-047): the
# counterpart of tools/launchd/install.sh.
#
# Every tools/systemd/nucleus-*.service.example (and .timer.example) that is
# generated from tools/jobs.toml is rendered (__USER_HOME__ → $HOME,
# __WORKSPACE_ROOT__ → the checkout this script runs from, __TZ__ →
# NUCLEUS_TZ or the system zone) into ~/.config/systemd/user/. A scheduled
# job is enabled through its timer, a resident one through its service.
# Hand-written templates in this folder (the off-site backup's system units)
# are not touched: they are system units, installed as root (see their
# headers).
#
# User bus: from `su - <user>` (no XDG_RUNTIME_DIR / DBUS_SESSION_BUS_ADDRESS)
# the script points both at /run/user/<uid> when that folder exists
# (tools/systemd/user-bus.sh). When `systemctl --user` still cannot reach
# the user manager, it stops with an error before changing anything.
#
# The jobs run without a login session only with linger on: the script
# checks `loginctl show-user` and prints the command when it is off (it does
# not run it: enabling linger for another user needs root).
#
# Usage:
#   ./tools/systemd/install.sh                 # install all jobs (+ prune)
#   ./tools/systemd/install.sh --dry-run       # print what would change
#   ./tools/systemd/install.sh --jobs whatsapp,backup # exact job names
#   ./tools/systemd/install.sh --remove-job old-job   # explicitly remove one job
#   ./tools/systemd/install.sh --no-start      # install and enable, start nothing now
#   ./tools/systemd/install.sh --uninstall     # stop, disable and remove every Nucleus unit
#
# Environment: SYSTEMCTL (default systemctl), LOGINCTL (default loginctl),
# XDG_CONFIG_HOME (default ~/.config), NUCLEUS_BIN (default
# <root>/target/release/nucleus), NUCLEUS_USER_RUNTIME_BASE (default
# /run/user) — the tests point these at fakes.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
SYSTEMCTL="${SYSTEMCTL:-systemctl}"
LOGINCTL="${LOGINCTL:-loginctl}"
NUCLEUS_BIN="${NUCLEUS_BIN:-$WORKSPACE_ROOT/target/release/nucleus}"
DEST="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
# One spelling of the unit directory for every comparison and destination
# path, the simplified form the user manager reports as FragmentPath:
# repeated slashes (a trailing slash in XDG_CONFIG_HOME or HOME) are
# collapsed into one, then every `.` component (`/./` inside, a trailing
# `/.`) is removed. `..` components are kept and symbolic links are not
# resolved.
DEST="$(printf '%s\n' "$DEST" | tr -s /)"
while [[ "$DEST" == */./* ]]; do DEST="${DEST//\/.\//\/}"; done
DEST="${DEST%/.}"
GENERATED_TAG="GENERATED from tools/jobs.toml"

refuse_legacy_role() {
  if [ "${NUCLEUS_MACHINE_ROLE+x}" = x ]; then
    echo "LegacyMachineRole: NUCLEUS_MACHINE_ROLE is no longer used; remove it from .env and the process environment after checking the actual writer" >&2
    exit 2
  fi
}
refuse_legacy_role
if [ -f "$WORKSPACE_ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$WORKSPACE_ROOT/.env"
  set +a
fi
refuse_legacy_role

# shellcheck source=tools/deploy/workspace-root.sh
. "$WORKSPACE_ROOT/tools/deploy/workspace-root.sh"
check_workspace_root "$WORKSPACE_ROOT" || exit 2

if [ -z "${NUCLEUS_TZ:-}" ]; then
  NUCLEUS_TZ="$( (timedatectl show -p Timezone --value 2>/dev/null) || true)"
  [ -n "$NUCLEUS_TZ" ] || NUCLEUS_TZ="$(readlink /etc/localtime 2>/dev/null | sed 's|.*zoneinfo/||')"
  NUCLEUS_TZ="${NUCLEUS_TZ:-UTC}"
fi

. "$WORKSPACE_ROOT/tools/deploy/job-selection.sh"
JOB_PLATFORM=systemd
parse_job_selection "$@"

# shellcheck source=tools/systemd/user-bus.sh
. "$SCRIPT_DIR/user-bus.sh"
ensure_user_bus
if ! user_bus_ok; then
  echo "error: cannot reach the user's systemd manager ($(user_bus_hint)); nothing changed" >&2
  exit 1
fi

run() {
  if [ "$DRY_RUN" = 1 ]; then
    echo "would run: $*"
  else
    "$@"
  fi
}


# ADR-049: the installed unit names come from the instance prefix
# (NUCLEUS_LAUNCHD_PREFIX): `nucleus-<job>` for the live instance (prefix
# unset or dev.nucleus), `<prefix with . as ->-<job>` for a test instance, so
# the two never share a unit (core/src/instance.rs systemd_unit_prefix).
# Job names come from the same prefix
# (tools/deploy/instance-names.sh); the default prefix changes nothing.
# shellcheck source=tools/deploy/instance-names.sh
. "$WORKSPACE_ROOT/tools/deploy/instance-names.sh"
instance_names "$WORKSPACE_ROOT" linux || { echo "error: the instance's names (see above); nothing changed" >&2; exit 2; }
unit_of_template() { local n="$1"; echo "$UNIT_PREFIX-${n#nucleus-}"; }
template_of_unit() { local u="$1"; echo "nucleus-${u#"$UNIT_PREFIX"-}"; }

is_generated() { grep -q "$GENERATED_TAG" "$1" 2>/dev/null; }

# The units this machine should have: "<unit> <timer:0|1>" per job.
wanted() {
  local t name
  for t in "$SCRIPT_DIR"/nucleus-*.service.example; do
    [ -f "$t" ] || continue
    is_generated "$t" || continue
    name="$(basename "$t" .service.example)"
    wanted_job "${name#nucleus-}" || continue;
    if [ -f "$SCRIPT_DIR/$name.timer.example" ]; then echo "$name 1"; else echo "$name 0"; fi
  done
}

render() {
  sed -e "s|__WORKSPACE_ROOT__|$WORKSPACE_ROOT|g" -e "s|__USER_HOME__|$HOME|g" -e "s|__TZ__|$NUCLEUS_TZ|g" "$1" | render_instance_job systemd > "$2"
}

check_unit_fragment() {
  local path="$1" fragment
  fragment="$("$SYSTEMCTL" --user show "${path##*/}" -p FragmentPath --value)" ||
    job_selection_error "could not inspect the unit ${path##*/}"
  [ -z "$fragment" ] || { [ "$fragment" = "$path" ] && [ -f "$path" ]; } ||
    job_selection_error "loaded unit ${path##*/} uses a different file: $fragment"
}

# For a unit whose file is absent: the manager may still report that file's
# own path as FragmentPath (the file was deleted without a reload). That
# stale path counts as absent; any other path is refused as above.
check_absent_unit_fragment() {
  local path="$1" fragment
  fragment="$("$SYSTEMCTL" --user show "${path##*/}" -p FragmentPath --value)" ||
    job_selection_error "could not inspect the unit ${path##*/}"
  [ -z "$fragment" ] || [ "$fragment" = "$path" ] ||
    job_selection_error "loaded unit ${path##*/} uses a different file: $fragment"
}

remove_unit_file() {
  local path="$1" active unit="${1##*/}"
  check_unit_fragment "$path"
  if [ "$DRY_RUN" = 1 ]; then
    echo "would run: $SYSTEMCTL --user disable --now $unit"
    echo "remove $path"
  else
    "$SYSTEMCTL" --user disable --now "$unit"
    active="$("$SYSTEMCTL" --user show "$unit" -p ActiveState --value)"
    case "$active" in
      inactive|failed) ;;
      *) echo "unit $unit did not stop ($active)" >&2; return 1 ;;
    esac
    rm -f "$path"
  fi
}

check_job_directory "$DEST"
for job in $JOBS $ADOPT_JOBS; do
  is_generated "$SCRIPT_DIR/nucleus-$job.service.example" || job_selection_error "unknown job: $job"
done
for job in $REMOVE_JOBS; do
  service="$DEST/$UNIT_PREFIX-$job.service"
  timer="$DEST/$UNIT_PREFIX-$job.timer"
  # A file present must carry this instance's marker. A unit whose file is
  # absent (both absent: a repeated cleanup, or a machine that never had
  # the job) has nothing to remove, unless the manager still has a unit of
  # that name loaded from another file, or still running after its file was
  # deleted (with or without a reload since). Such a unit is not stopped:
  # without a file its owner cannot be checked. Each absent unit is checked
  # whether or not the other file of the pair exists, before anything is
  # stopped, disabled or deleted.
  absent=()
  for path in "$service" "$timer"; do
    if [ -e "$path" ] || [ -L "$path" ]; then
      owned_job_file "$path" || job_selection_error "cannot remove unowned unit: $path"
      check_unit_fragment "$path"
    else
      absent+=("$path")
    fi
  done
  for path in ${absent[@]+"${absent[@]}"}; do
    check_absent_unit_fragment "$path"
  done
  for path in ${absent[@]+"${absent[@]}"}; do
    unit="${path##*/}"
    active="$("$SYSTEMCTL" --user show "$unit" -p ActiveState --value)" ||
      job_selection_error "could not inspect the unit $unit"
    case "$active" in
      ""|inactive|failed) ;;
      *) job_selection_error "unit $unit is still $active but has no unit file; stop it by hand" ;;
    esac
  done
  [ "${#absent[@]}" != 2 ] || echo "already removed: $UNIT_PREFIX-$job"
done
PLAN="$(mktemp -d)"
trap 'rm -rf "$PLAN"' EXIT
WANTED=""
if [ "$UNINSTALL" = 0 ]; then
  for job in $JOBS $ADOPT_JOBS; do
    wanted_job "$job" || job_selection_error "job $job is disabled or excluded"
  done
  WANTED="$(wanted)"
  while read -r tmpl timer; do
    [ -n "$tmpl" ] || continue
    unit="$(unit_of_template "$tmpl")"
    for kind in service timer; do
      path="$DEST/$unit.$kind"
      if [ "$kind:$timer" = timer:0 ]; then
        if [ -e "$path" ] || [ -L "$path" ]; then
          owned_job_file "$path" || job_selection_error "unowned timer could activate $unit: $path"
        fi
        check_unit_fragment "$path"
        continue
      fi
      render "$SCRIPT_DIR/$tmpl.$kind.example" "$PLAN/$unit.$kind"
      sed '$d' "$PLAN/$unit.$kind" > "$PLAN/$unit.$kind.legacy"
      approve_job_destination "$path" "${tmpl#nucleus-}" "$PLAN/$unit.$kind.legacy"
      check_unit_fragment "$path"
    done
  done <<< "$WANTED"
  verify_units=()
  for path in "$PLAN"/*.service "$PLAN"/*.timer; do
    [ ! -f "$path" ] || verify_units+=("$path")
  done
  if [ "${#verify_units[@]}" -gt 0 ]; then
    SYSTEMD_UNIT_PATH="$PLAN:" systemd-analyze --user --man=no verify "${verify_units[@]}" ||
      job_selection_error "rendered systemd units did not verify"
  fi
fi

REMOVAL_PATHS=()
for f in "$DEST"/"$UNIT_PREFIX"-*.timer "$DEST"/"$UNIT_PREFIX"-*.service; do
  [ -e "$f" ] || [ -L "$f" ] || continue
  u="${f##*/}"; u="${u%.*}"
  job="${u#"$UNIT_PREFIX"-}"
  tmpl="$SCRIPT_DIR/$(template_of_unit "$u").service.example"
  if owned_job_file "$f" && {
    explicit_removal "$job" || [ "$UNINSTALL" = 1 ] ||
      { full_job_run && ! is_generated "$tmpl"; }
  }; then
    check_unit_fragment "$f"
    REMOVAL_PATHS+=("$f")
  elif [ "$UNINSTALL" = 1 ] || ! is_generated "$tmpl"; then
    echo "keep $f (review legacy or excluded job)"
  fi
done
for f in ${REMOVAL_PATHS[@]+"${REMOVAL_PATHS[@]}"}; do
  owned_job_file "$f" || job_selection_error "ownership changed for $f"
  remove_unit_file "$f"
done
if [ "$UNINSTALL" = 1 ]; then
  [ "$DRY_RUN" = 1 ] || "$SYSTEMCTL" --user daemon-reload
  exit 0
fi

[ "$DRY_RUN" = 1 ] || mkdir -p "$DEST"
if [ -z "$JOBS" ]; then echo "every job; timezone: $NUCLEUS_TZ; workspace: $WORKSPACE_ROOT; units: $DEST"; fi
while read -r tmpl timer; do
  [ -n "$tmpl" ] || continue
  unit="$(unit_of_template "$tmpl")"
  for kind in service timer; do
    path="$DEST/$unit.$kind"
    if [ "$kind:$timer" = timer:0 ]; then
      if owned_job_file "$path"; then remove_unit_file "$path"; fi
    elif [ "$DRY_RUN" = 1 ]; then
      plan_job_file "$path"
    else
      replace_job_file "$PLAN/$unit.$kind" "$path" "${tmpl#nucleus-}" "$PLAN/$unit.$kind.legacy"
    fi
  done
  [ "$DRY_RUN" = 1 ] || echo "installed $unit"
done <<< "$WANTED"

run "$SYSTEMCTL" --user daemon-reload
while read -r tmpl timer; do
  [ -n "$tmpl" ] || continue
  unit="$(unit_of_template "$tmpl")"
  if [ "$timer" = 1 ]; then target="$unit.timer"; else target="$unit.service"; fi
  if [ "$START" = 1 ]; then
    # A resident job is restarted so a changed unit takes effect.
    run "$SYSTEMCTL" --user enable "$target"
    if [ "$timer" = 1 ]; then run "$SYSTEMCTL" --user start "$target"; else run "$SYSTEMCTL" --user restart "$target"; fi
  else
    run "$SYSTEMCTL" --user enable "$target"
  fi
done <<< "$WANTED"

linger="$("$LOGINCTL" show-user "$(id -un)" -p Linger --value 2>/dev/null || echo unknown)"
if [ "$linger" != yes ]; then
  echo "warning: linger is '$linger' for $(id -un): the jobs stop when the last session ends. Run as root:"
  echo "  loginctl enable-linger $(id -un)"
fi
[ "$DRY_RUN" = 1 ] && echo "dry run: nothing changed"
exit 0
