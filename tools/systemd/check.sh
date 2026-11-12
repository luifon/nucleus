#!/usr/bin/env bash
# Check the Nucleus services on a Linux machine (ADR-047): the counterpart
# of tools/launchd/check.sh, and the homelab's service check for the update
# window ([generations] service_check) and the heartbeat (ADR-026).
#
# Checked:
#   - every installed Nucleus user unit generated from tools/jobs.toml: a
#     resident job is active; a scheduled job's timer is active and its last
#     run did not fail; a unit in the `failed` state fails. A control-only
#     unit that is installed but disabled is a WARN only while this machine
#     is in standby by `nucleus deploy move live` (before the move's import,
#     fenced, retired); on the live control plane it is a FAIL, and so is any
#     state the script cannot read (review N-M3). A control-only unit that is
#     enabled or running on a standby machine is a FAIL (two control planes);
#   - the system units the control plane depends on (default:
#     tailscaled.service caddy.service; plus NUCLEUS_SYSTEM_UNITS
#     from .env), and syncthing.service as a user unit when vault sync is
#     set up (NUCLEUS_SYNCTHING_API_KEY in .env): each must be active;
#   - linger for this user.
#
# From `su - <user>` the user bus is found in /run/user/<uid>
# (tools/systemd/user-bus.sh); when `systemctl --user` still cannot reach the
# user manager, the user units are one FAIL ("cannot read the user units")
# instead of a guess per unit.
#
# Output: one PASS / WARN / FAIL line per check, then a summary line; exit 1
# when a check fails.
#
# --alert: for an ADR-024 condition watcher. Prints nothing and exits 1 when
# everything passes; when something fails, prints {"context":"<the FAIL
# lines>"} and exits 0, so the reminder fires with that evidence.
#
# --since EPOCH is accepted (and ignored) so the same argument list works as
# the launchd check's in [generations] service_check.
#
# Environment: SYSTEMCTL, LOGINCTL, XDG_CONFIG_HOME, NUCLEUS_USER_RUNTIME_BASE
# (fakes in the tests).

set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
SYSTEMCTL="${SYSTEMCTL:-systemctl}"
LOGINCTL="${LOGINCTL:-loginctl}"
NUCLEUS_BIN="${NUCLEUS_BIN:-$WORKSPACE_ROOT/target/release/nucleus}"
# shellcheck source=tools/deploy/control-state.sh
. "$WORKSPACE_ROOT/tools/deploy/control-state.sh"
UNITS_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"

if [ -f "$WORKSPACE_ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$WORKSPACE_ROOT/.env"
  set +a
fi

ALERT=0
while [ $# -gt 0 ]; do
  case "$1" in
    --alert) ALERT=1 ;;
    --since) shift ;;
    --since=*) ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

pass=0 warn=0 fail=0 FAILS=""
PASS() { [ "$ALERT" = 1 ] || printf '  PASS  %s\n' "$1"; pass=$((pass + 1)); }
WARN() { [ "$ALERT" = 1 ] || printf '  WARN  %s\n' "$1"; warn=$((warn + 1)); }
FAIL() { [ "$ALERT" = 1 ] || printf '  FAIL  %s\n' "$1"; fail=$((fail + 1)); FAILS="${FAILS}${FAILS:+; }$1"; }

prop() {  # <user|system> <unit> <property>
  local scope=()
  [ "$1" = user ] && scope=(--user)
  # ${a[@]+...}: bash 3.2 (macOS) treats an empty array as unset under -u.
  "$SYSTEMCTL" ${scope[@]+"${scope[@]}"} show "$2" -p "$3" --value 2>/dev/null
}

if ! command -v "$SYSTEMCTL" >/dev/null 2>&1; then
  # Not a systemd machine: nothing to check (a watcher must not fire).
  [ "$ALERT" = 1 ] && exit 1
  echo "no systemctl here — nothing to check"; exit 0
fi

# shellcheck source=tools/systemd/user-bus.sh
. "$SCRIPT_DIR/user-bus.sh"
ensure_user_bus
USER_BUS=1
user_bus_ok || USER_BUS=0

# --- Nucleus user units ---------------------------------------------------
found=0
STATE_READ=0
state_of_machine() {  # once: CONTROL_STATE / CONTROL_REASON, and its own line
  [ "$STATE_READ" = 1 ] && return 0
  STATE_READ=1
  control_state "$NUCLEUS_BIN" "$WORKSPACE_ROOT" >/dev/null
  case "$CONTROL_STATE" in
    live) PASS "control plane: live here ($CONTROL_REASON)" ;;
    standby) WARN "control plane: standby here ($CONTROL_REASON)" ;;
    *) FAIL "control plane: cannot tell whether this machine holds it ($CONTROL_REASON)" ;;
  esac
}
if [ "$USER_BUS" = 0 ]; then
  # Every state read would come back empty: report that once, guess nothing.
  FAIL "cannot read the user units ($(user_bus_hint))"
  found=1
fi
for f in "$UNITS_DIR"/nucleus-*.service; do
  [ "$USER_BUS" = 1 ] || break
  [ -f "$f" ] || continue
  grep -q "GENERATED from tools/jobs.toml" "$f" || continue
  found=1
  u="$(basename "$f" .service)"
  # Installed but not enabled on purpose: a control job on a machine the
  # control plane has not moved to yet (ADR-047 review H4). Only there.
  if [ -f "$UNITS_DIR/$u.timer" ]; then ufs="$(prop user "$u.timer" UnitFileState)"; else ufs="$(prop user "$u.service" UnitFileState)"; fi
  control=0
  if control_only_file "$f"; then control=1; state_of_machine; fi
  if [ "$ufs" = disabled ]; then
    if [ "$control" = 1 ] && [ "$CONTROL_STATE" = standby ]; then
      WARN "$u — installed, not enabled (standby until \`nucleus deploy move live --move-id <id> --start\`)"
    elif [ "$control" = 1 ] && [ "$CONTROL_STATE" = live ]; then
      FAIL "$u — disabled on the live control plane (fix: systemctl --user enable --now $u.$( [ -f "$UNITS_DIR/$u.timer" ] && echo timer || echo service))"
    else
      FAIL "$u — installed but disabled"
    fi
    continue
  fi
  if [ "$control" = 1 ] && [ "$CONTROL_STATE" = standby ]; then
    FAIL "$u — enabled on a machine that does not hold the control plane (two control planes; fix: systemctl --user disable --now $u)"
    continue
  fi
  state="$(prop user "$u.service" ActiveState)"
  result="$(prop user "$u.service" Result)"
  if [ -f "$UNITS_DIR/$u.timer" ]; then
    tstate="$(prop user "$u.timer" ActiveState)"
    if [ "$tstate" != active ]; then
      FAIL "$u — its timer is $tstate (fix: systemctl --user enable --now $u.timer)"
    elif [ "$state" = failed ] || { [ -n "$result" ] && [ "$result" != success ]; }; then
      FAIL "$u — last run failed (Result=$result; journalctl --user -u $u.service)"
    else
      PASS "$u — timer active"
    fi
  else
    if [ "$state" = active ]; then
      PASS "$u — running"
    elif [ "$state" = activating ]; then
      WARN "$u — starting (activating)"
    else
      FAIL "$u — $state (fix: systemctl --user restart $u.service; journalctl --user -u $u.service)"
    fi
  fi
done
[ "$found" = 1 ] || WARN "no Nucleus user unit installed in $UNITS_DIR (tools/systemd/install.sh)"

# --- what the control plane depends on -------------------------------------
for u in tailscaled.service caddy.service ${NUCLEUS_SYSTEM_UNITS:-}; do
  load="$(prop system "$u" LoadState)"
  if [ "$load" = not-found ] || [ -z "$load" ]; then
    WARN "$u — not installed"
    continue
  fi
  state="$(prop system "$u" ActiveState)"
  if [ "$state" = active ]; then PASS "$u — running"; else FAIL "$u — $state"; fi
done
if [ -n "${NUCLEUS_SYNCTHING_API_KEY:-}" ] && [ "$USER_BUS" = 1 ]; then
  state="$(prop user syncthing.service ActiveState)"
  if [ "$state" = active ]; then PASS "syncthing (user) — running"; else FAIL "syncthing (user) — ${state:-unknown} (vault sync stops)"; fi
fi

# --- linger ----------------------------------------------------------------
linger="$("$LOGINCTL" show-user "$(id -un)" -p Linger --value 2>/dev/null || echo unknown)"
if [ "$linger" = yes ]; then PASS "linger on for $(id -un)"; else FAIL "linger is '$linger' for $(id -un): the jobs stop at logout (loginctl enable-linger $(id -un), as root)"; fi

if [ "$ALERT" = 1 ]; then
  [ "$fail" -gt 0 ] || exit 1
  esc="$(printf '%s' "homelab services: $FAILS" | sed 's/\\/\\\\/g; s/"/\\"/g')"
  printf '{"context":"%s"}\n' "$esc"
  exit 0
fi
printf 'service check: %d pass / %d warn / %d fail\n' "$pass" "$warn" "$fail"
[ "$fail" -eq 0 ]
