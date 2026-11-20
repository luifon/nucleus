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
# Machine role: NUCLEUS_MACHINE_ROLE in .env (control or node). Only the jobs
# of that role are installed; an installed Nucleus unit of another role, or
# whose template is gone, is stopped, disabled and removed. Unset: every job.
#
# Standby (ADR-047 review H4, N-M2, M-B): whenever the control-only jobs
# (the bots, ticks, dashboard and chores) are installed — role control, or
# no role set (every job) — they are installed but NOT enabled or started
# until this machine holds the control plane by its move records (`nucleus
# deploy move live`, read through tools/deploy/control-state.sh: an import
# that went live here, an export reopened, or the genesis record of the first
# control plane, and no fence). A reboot, a user-manager restart or an
# update window's restart then starts none of them; `nucleus deploy move
# live --move-id <id> --start` enables them. The jobs of both roles (backup, vault sync,
# the update supervisor) are enabled as usual. The machine that runs the
# control plane and never moved it records that once with `nucleus deploy
# move init --first-control-plane`.
#
# The script never stops a control plane: in standby, a control-only unit
# that is enabled or running makes it refuse (exit 1) before any change, and
# so does a state it cannot read (binary missing, a restore or move holding
# the gate). With role node it refuses to remove control units from a
# machine that is live.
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
#   ./tools/systemd/install.sh                 # install all of this role (+ prune)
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

if [ -f "$WORKSPACE_ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$WORKSPACE_ROOT/.env"
  set +a
fi

# shellcheck source=tools/deploy/workspace-root.sh
. "$WORKSPACE_ROOT/tools/deploy/workspace-root.sh"
check_workspace_root "$WORKSPACE_ROOT" || exit 2

ROLE="${NUCLEUS_MACHINE_ROLE:-}"
case "$ROLE" in
  ""|control|node) ;;
  *) echo "NUCLEUS_MACHINE_ROLE must be control or node, got '$ROLE'" >&2; exit 2 ;;
esac

# ADR-049 S6 (ruling D-S6.1): with [swarm] enabled every job of
# tools/jobs.toml is installed and started on every node of the list,
# whatever NUCLEUS_MACHINE_ROLE says; a control job acts only on the primary
# (the role gate at the start of its command), and the move records' standby
# path is not read. Off, or settings that cannot be read: as before.
SWARM_ON=0
if [ -x "$NUCLEUS_BIN" ] && NUCLEUS_WORKSPACE_ROOT="$WORKSPACE_ROOT" "$NUCLEUS_BIN" swarm enabled >/dev/null 2>&1; then
  SWARM_ON=1
fi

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

roles_of() { sed -n 's/.*nucleus-roles:[[:space:]]*//p' "$1" | head -1; }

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

for_this_role() {
  [ "$SWARM_ON" = 1 ] && return 0
  [ -z "$ROLE" ] && return 0
  case " $(roles_of "$1") " in *" $ROLE "*) return 0 ;; esac
  return 1
}

is_generated() { grep -q "$GENERATED_TAG" "$1" 2>/dev/null; }

# A job of role control only (not one that also runs on a node).
control_only() {
  case " $(roles_of "$1") " in *" node "*) return 1 ;; *" control "*) return 0 ;; esac
  return 1
}

# The units this machine should have: "<unit> <timer:0|1>" per job.
wanted() {
  local t name
  for t in "$SCRIPT_DIR"/nucleus-*.service.example; do
    [ -f "$t" ] || continue
    is_generated "$t" || continue
    for_this_role "$t" || continue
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

# shellcheck source=tools/deploy/control-state.sh
. "$WORKSPACE_ROOT/tools/deploy/control-state.sh"

unit_state() {  # <unit file name>: "<UnitFileState> <ActiveState>"
  printf '%s %s' "$("$SYSTEMCTL" --user show "$1" -p UnitFileState --value 2>/dev/null)" \
    "$("$SYSTEMCTL" --user show "$1" -p ActiveState --value 2>/dev/null)"
}

# Installed control-only units that are enabled or running.
running_control_units() {
  local u f st out=""
  for u in $(installed); do
    f="$DEST/$u.service"
    control_only_file "$f" || continue
    for unitf in "$u.service" "$u.timer"; do
      [ -f "$DEST/$unitf" ] || continue
      st="$(unit_state "$unitf")"
      case " $st " in
        *" enabled "*|*" enabled-runtime "*|*" linked "*|*" active "*|*" activating "*|*" reloading "*) out="$out $unitf"; break ;;
      esac
    done
  done
  printf '%s' "${out# }"
}

refuse() {
  if [ "$DRY_RUN" = 1 ]; then echo "would refuse: $*"; echo "dry run: nothing changed"; else echo "refused: $*; nothing changed" >&2; fi
  exit 1
}

# Standby: control-only units are to be installed (role control, or no
# role: every job, review M-B), and this machine does not hold the control
# plane by its move records. A state that cannot be read changes nothing.
STANDBY=0
if [ "$SWARM_ON" = 1 ]; then
  echo "swarm: on; every job is installed and started on this node (a control job acts only on the primary)"
elif [ "$ROLE" != node ]; then
  control_state "$NUCLEUS_BIN" "$WORKSPACE_ROOT" >/dev/null
  case "$CONTROL_STATE" in
    live) ;;
    standby)
      STANDBY=1
      busy_units="$(running_control_units)"
      if [ -n "$busy_units" ]; then
        refuse "this machine does not hold the control plane by its move records ($CONTROL_REASON), but $busy_units is enabled or running. If this is the control plane and it never moved, record that once (nucleus deploy move init --first-control-plane) and run again; if it is a standby machine, stop it by hand (systemctl --user disable --now <unit>)"
      fi
      ;;
    *) refuse "cannot tell whether this machine holds the control plane ($CONTROL_REASON). Build the binary or wait for the restore or move to end" ;;
  esac
elif [ "$ROLE" = node ] && [ "$UNINSTALL" = 0 ]; then
  # Removing control units from the live control plane would stop it.
  has_control=""
  for u in $(installed); do control_only_file "$DEST/$u.service" && has_control="$has_control $u"; done
  if [ -n "$has_control" ]; then
    control_state "$NUCLEUS_BIN" "$WORKSPACE_ROOT" >/dev/null
    case "$CONTROL_STATE" in
      standby) ;;
      live) refuse "role node would remove${has_control}, but this machine holds the control plane ($CONTROL_REASON); move it first (nucleus deploy move export/import, then retire here)" ;;
      *) refuse "role node would remove${has_control}, and it cannot be told whether this machine holds the control plane ($CONTROL_REASON)" ;;
    esac
  fi
fi

run mkdir -p "$DEST"
echo "role: ${ROLE:-(all jobs)}; timezone: $NUCLEUS_TZ; workspace: $WORKSPACE_ROOT; units: $DEST"
if [ "$STANDBY" = 1 ]; then
  echo "standby: this machine does not hold the control plane yet (no import live here: none yet, one in standby, or fenced); the control jobs are installed but not enabled — \`nucleus deploy move live --move-id <id> --start\` enables them"
fi

# Prune (full runs only): a unit of another role, or whose template is gone.
if [ -z "$FILTER" ]; then
  for u in $(installed); do
    t="$SCRIPT_DIR/$(template_of_unit "$u").service.example"
    if [ ! -f "$t" ]; then
      echo "pruning $u (no template — removed job)"
    elif ! for_this_role "$t"; then
      echo "removing $u (not a job of role $ROLE on this machine — ADR-047)"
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
    hold=""
    if [ "$STANDBY" = 1 ] && control_only "$SCRIPT_DIR/$tmpl.service.example"; then hold=" (standby: not enabled)"; fi
    if [ "$timer" = 1 ]; then echo "would install $unit (timer)$hold"; else echo "would install $unit$hold"; fi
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
  if [ "$STANDBY" = 1 ] && control_only "$SCRIPT_DIR/$tmpl.service.example"; then
    # Installed, never enabled or started before the import (review H4); it
    # was checked above to be neither enabled nor running (N-M2).
    echo "standby $unit (not enabled until the import)"
    continue
  fi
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
