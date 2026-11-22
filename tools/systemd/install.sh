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
#   ./tools/systemd/install.sh <filter>        # only jobs whose name contains <filter>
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
GENERATED_TAG="GENERATED from tools/jobs.toml"

refuse_legacy_role() {
  if [ "${NUCLEUS_MACHINE_ROLE+x}" = x ]; then
    echo "LegacyMachineRole: NUCLEUS_MACHINE_ROLE is no longer used; remove it from .env and the process environment after checking the actual writer; with swarm off every control job would run here" >&2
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

DRY_RUN=0 START=1 UNINSTALL=0 FILTER=""
for a in "$@"; do
  case "$a" in
    --dry-run) DRY_RUN=1 ;;
    --no-start) START=0 ;;
    --uninstall) UNINSTALL=1 ;;
    -h|--help) sed -n '2,/^$/p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "unknown option: $a" >&2; exit 2 ;;
    *) FILTER="$a" ;;
  esac
done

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
# The node job's install paths come from the same prefix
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
    if [ -n "$FILTER" ] && [[ "$name" != *"$FILTER"* ]]; then continue; fi
    if [ -f "$SCRIPT_DIR/$name.timer.example" ]; then echo "$name 1"; else echo "$name 0"; fi
  done
}

render() {  # <template> <dest>
  sed -e "s|__WORKSPACE_ROOT__|$WORKSPACE_ROOT|g" -e "s|__USER_HOME__|$HOME|g" -e "s|__TZ__|$NUCLEUS_TZ|g" "$1" | render_instance_job systemd > "$2"
}

remove_unit() {  # <unit name without suffix>
  local u="$1"
  run "$SYSTEMCTL" --user disable --now "$u.timer" 2>/dev/null || true
  run "$SYSTEMCTL" --user disable --now "$u.service" 2>/dev/null || true
  run rm -f "$DEST/$u.service" "$DEST/$u.timer"
}

# Installed Nucleus units that are ours (they carry the generated tag).
installed() {
  local f
  for f in "$DEST"/"$UNIT_PREFIX"-*.service; do
    [ -f "$f" ] || continue
    is_generated "$f" || continue
    # A non-default prefix touches only its own marked units (P2-03).
    installed_for_this_instance "$f" || continue
    basename "$f" .service
  done
}

if [ "$UNINSTALL" = 1 ]; then
  for u in $(installed); do
    echo "removing $u"
    remove_unit "$u"
  done
  run "$SYSTEMCTL" --user daemon-reload
  exit 0
fi

run mkdir -p "$DEST"
echo "every job; timezone: $NUCLEUS_TZ; workspace: $WORKSPACE_ROOT; units: $DEST"
# Prune (full runs only): units whose templates are gone.
if [ -z "$FILTER" ]; then
  for u in $(installed); do
    t="$SCRIPT_DIR/$(template_of_unit "$u").service.example"
    if [ ! -f "$t" ]; then
      echo "pruning $u (no template — removed job)"
    else
      continue
    fi
    remove_unit "$u"
  done
fi

WANTED="$(wanted)"
while read -r tmpl timer; do
  [ -n "$tmpl" ] || continue
  unit="$(unit_of_template "$tmpl")"
  if [ "$DRY_RUN" = 1 ]; then
    if [ "$timer" = 1 ]; then echo "would install $unit (timer)"; else echo "would install $unit"; fi
    if [ -f "$DEST/$unit.service" ]; then echo "  would overwrite $DEST/$unit.service"; fi
    continue
  fi
  render "$SCRIPT_DIR/$tmpl.service.example" "$DEST/$unit.service"
  if [ "$timer" = 1 ]; then
    render "$SCRIPT_DIR/$tmpl.timer.example" "$DEST/$unit.timer"
  else
    rm -f "$DEST/$unit.timer"
  fi
  echo "installed $unit"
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
