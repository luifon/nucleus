#!/usr/bin/env bash
# Install the Nucleus systemd *user* units on a Linux machine (ADR-047): the
# counterpart of tools/launchd/install.sh.
#
# Every tools/systemd/nucleus-*.service.example (and .timer.example) that is
# generated from tools/jobs.toml is rendered (__USER_HOME__ → $HOME, __TZ__ →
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
# XDG_CONFIG_HOME (default ~/.config) — the tests point these at fakes.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
SYSTEMCTL="${SYSTEMCTL:-systemctl}"
LOGINCTL="${LOGINCTL:-loginctl}"
DEST="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
GENERATED_TAG="GENERATED from tools/jobs.toml"

if [ -f "$WORKSPACE_ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$WORKSPACE_ROOT/.env"
  set +a
fi

ROLE="${NUCLEUS_MACHINE_ROLE:-}"
case "$ROLE" in
  ""|control|node) ;;
  *) echo "NUCLEUS_MACHINE_ROLE must be control or node, got '$ROLE'" >&2; exit 2 ;;
esac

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

run() {
  if [ "$DRY_RUN" = 1 ]; then
    echo "would run: $*"
  else
    "$@"
  fi
}

roles_of() { sed -n 's/.*nucleus-roles:[[:space:]]*//p' "$1" | head -1; }

for_this_role() {
  [ -z "$ROLE" ] && return 0
  case " $(roles_of "$1") " in *" $ROLE "*) return 0 ;; esac
  return 1
}

is_generated() { grep -q "$GENERATED_TAG" "$1" 2>/dev/null; }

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
  sed -e "s|__USER_HOME__|$HOME|g" -e "s|__TZ__|$NUCLEUS_TZ|g" "$1" > "$2"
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
  for f in "$DEST"/nucleus-*.service; do
    [ -f "$f" ] || continue
    is_generated "$f" || continue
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

mkdir -p "$DEST"
echo "role: ${ROLE:-(all jobs)}; timezone: $NUCLEUS_TZ; units: $DEST"

# Prune (full runs only): a unit of another role, or whose template is gone.
if [ -z "$FILTER" ]; then
  for u in $(installed); do
    t="$SCRIPT_DIR/$u.service.example"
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
while read -r unit timer; do
  [ -n "$unit" ] || continue
  if [ "$DRY_RUN" = 1 ]; then
    if [ "$timer" = 1 ]; then echo "would install $unit (timer)"; else echo "would install $unit"; fi
    continue
  fi
  render "$SCRIPT_DIR/$unit.service.example" "$DEST/$unit.service"
  if [ "$timer" = 1 ]; then
    render "$SCRIPT_DIR/$unit.timer.example" "$DEST/$unit.timer"
  else
    rm -f "$DEST/$unit.timer"
  fi
  echo "installed $unit"
done <<< "$WANTED"

run "$SYSTEMCTL" --user daemon-reload
while read -r unit timer; do
  [ -n "$unit" ] || continue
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
