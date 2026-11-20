#!/usr/bin/env bash
# Install Nucleus launchd plists.
#
# Each plist template at tools/launchd/<service>.plist.example is rendered
# by substituting __USER_HOME__ → $HOME, __WORKSPACE_ROOT__ → the checkout
# this script runs from, and __LAUNCHD_PREFIX__ → the value of
# NUCLEUS_LAUNCHD_PREFIX (default: dev.nucleus). The output is written
# to ~/Library/LaunchAgents/<prefix>.<service>.plist and loaded via
# `launchctl bootout` + `bootstrap` (the modern API; `load`/`unload` are
# deprecated).
#
# Orphan pruning (ADR-020, hard-cut policy): on every full run, any
# installed ${PREFIX}.*.plist with no matching .plist.example template is
# booted out and deleted — a service removed from tools/launchd/ dies on
# the next install run instead of lingering loaded forever (the fate of
# distiller-hourly/-weekly and preference-learner after ADR-016/017).
#
# Log rotation (ADR-020): a newsyslog policy for memory/*.log is rendered
# from tools/newsyslog/nucleus.conf.example and installed to
# /etc/newsyslog.d/nucleus.conf (sudo, only when the content changed).
#
# The Caddy perimeter (ADR-011) is also (re)installed when configured — it's
# a root LaunchDaemon, not a user agent, so that step uses sudo (it prompts).
# It's skipped unless the perimeter is set up (CF_API_TOKEN in .env +
# ~/.local/bin/caddy present), so installs on non-perimeter hosts are
# unaffected.
#
# Machine role (ADR-047): every template is generated from tools/jobs.toml
# and names its roles on a `nucleus-roles:` line. With NUCLEUS_MACHINE_ROLE
# set in .env (control or node), only the jobs of that role are installed,
# and an installed job of another role is booted out and removed like an
# orphan: on the Mac in the final layout (role node) the next full install
# removes the bots, the ticks and the dashboard that moved to the homelab.
# Unset: every template is installed (the single-machine layout).
#
# Standby (ADR-047 review H4, M-B): whenever the control-only jobs are
# installed (role control, or no role set), they are written but disabled
# (`launchctl disable`, not bootstrapped) until this machine holds the
# control plane by its move records (`nucleus deploy move live`); `nucleus
# deploy move live --move-id <id> --start` enables them. A login or a reboot then loads
# none of them. The machine that runs the control plane and never moved it
# records that once with `nucleus deploy move init --first-control-plane`
# (the genesis record), and reads live from then on. The state is read
# through tools/deploy/control-state.sh, as by every ADR-047 script (review
# N-M2): in standby, a control job that is loaded makes the script refuse
# before any change (it never boots out a running control plane), and so
# does a state it cannot read. With role node it refuses to remove control
# jobs from a machine that is live.
#
# Usage:
#   ./tools/launchd/install.sh                   # install all (+ prune orphans, newsyslog, caddy)
#   ./tools/launchd/install.sh --dry-run         # print what a full install would do
#   ./tools/launchd/install.sh discord           # install one (substring match)
#   ./tools/launchd/install.sh caddy             # just the caddy perimeter daemon
#   ./tools/launchd/install.sh newsyslog         # just the log-rotation config
#   ./tools/launchd/install.sh --uninstall       # boot out + remove all (incl. caddy, newsyslog)
#   NUCLEUS_LAUNCHD_PREFIX=tech.mycompany ./tools/launchd/install.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
DEST="$HOME/Library/LaunchAgents"
DOMAIN="gui/$(id -u)"
NUCLEUS_BIN="${NUCLEUS_BIN:-$WORKSPACE_ROOT/target/release/nucleus}"

# Load .env if present so NUCLEUS_LAUNCHD_PREFIX is visible without manual export.
if [ -f "$WORKSPACE_ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$WORKSPACE_ROOT/.env"
  set +a
fi

# shellcheck source=tools/deploy/workspace-root.sh
. "$WORKSPACE_ROOT/tools/deploy/workspace-root.sh"
check_workspace_root "$WORKSPACE_ROOT" || exit 2

PREFIX="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
# ADR-049: the node job's install paths come from the same prefix
# (tools/deploy/instance-names.sh); the default prefix changes nothing.
# shellcheck source=tools/deploy/instance-names.sh
. "$WORKSPACE_ROOT/tools/deploy/instance-names.sh"
instance_names "$WORKSPACE_ROOT" macos || { echo "error: the instance's names (see above); nothing changed" >&2; exit 2; }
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

# Does the template at $1 belong on this machine? Templates name their roles
# on a `nucleus-roles:` line (tools/jobs.toml); one without the line, or no
# role set, belongs everywhere.
for_this_role() {
  [ "$SWARM_ON" = 1 ] && return 0
  [ -z "$ROLE" ] && return 0
  local roles
  roles="$(sed -n 's/.*nucleus-roles:[[:space:]]*//p' "$1" | head -1)"
  [ -z "$roles" ] && return 0
  case " $roles " in *" $ROLE "*) return 0 ;; esac
  return 1
}

# Resolve the timezone for plists' StartCalendarInterval scheduling.
# launchd locks in the timezone when it loads a plist — if you change
# /etc/localtime later, scheduled jobs keep firing on the OLD timezone
# until you reload them. To make this less of a footgun:
#  1. We inject TZ into each plist's EnvironmentVariables, so the spawned
#     process always has the right TZ for any time formatting it does.
#  2. install.sh always boots out + re-bootstraps on every run, so even if
#     the system TZ has changed, re-running install.sh re-binds the schedule.
# Auto-detect from /etc/localtime if NUCLEUS_TZ isn't set.
if [ -z "${NUCLEUS_TZ:-}" ]; then
  NUCLEUS_TZ="$(readlink /etc/localtime 2>/dev/null | sed 's|.*zoneinfo/||')"
  NUCLEUS_TZ="${NUCLEUS_TZ:-UTC}"
fi
echo "using timezone: $NUCLEUS_TZ"

# Caddy is a root LaunchDaemon (binds :443), so it's managed separately from
# the user LaunchAgents above: rendered via tools/caddy/install.sh and
# bootstrapped into the system domain with sudo. Only touched when the
# perimeter is actually set up.
CADDY_SYS="/Library/LaunchDaemons/${PREFIX}.caddy.plist"

# Log-rotation policy for memory/*.log (ADR-020). newsyslog runs as root
# hourly at :30 via com.apple.newsyslog and reads /etc/newsyslog.d/*.conf.
NEWSYSLOG_SYS="/etc/newsyslog.d/nucleus.conf"

caddy_configured() {
  [ -n "${CF_API_TOKEN:-}" ] && [ -x "$HOME/.local/bin/caddy" ] \
    && [ -f "$WORKSPACE_ROOT/tools/caddy/caddy.plist.example" ]
}

install_caddy() {
  if ! caddy_configured; then
    echo "skipping caddy — perimeter not configured (need CF_API_TOKEN + ~/.local/bin/caddy)"
    return 0
  fi
  echo "installing caddy perimeter (root LaunchDaemon on :443 — sudo required)"
  # Re-render Caddyfile + plist from current .env + live tailnet IP.
  local rc=0
  "$WORKSPACE_ROOT/tools/caddy/install.sh" >/dev/null || rc=$?
  if [ "$rc" = 3 ]; then
    # ADR-047: a node with no site to serve (the dashboard moved to the
    # control plane and no logins site is configured here). tools/caddy/
    # install.sh removed the Caddyfile; the loaded Caddy (KeepAlive) goes too.
    if [ -f "$CADDY_SYS" ]; then
      echo "removing ${PREFIX}.caddy: this node serves no Caddy site (NUCLEUS_MACHINE_ROLE=node) — sudo required"
      sudo launchctl bootout system "$CADDY_SYS" 2>/dev/null || true
      sudo rm -f "$CADDY_SYS"
    fi
    return 0
  elif [ "$rc" != 0 ]; then
    echo "  caddy config generation failed (exit $rc; is tailscale up?) — perimeter not reloaded, the old files are unchanged"
    return 1
  fi
  local plist="$WORKSPACE_ROOT/tools/caddy/${PREFIX}.caddy.plist"
  sudo cp "$plist" "$CADDY_SYS" \
    && sudo chown root:wheel "$CADDY_SYS" \
    && { sudo launchctl bootout system "$CADDY_SYS" 2>/dev/null || true; } \
    && sudo launchctl bootstrap system "$CADDY_SYS" \
    && echo "installed ${PREFIX}.caddy" \
    || { echo "  caddy load failed"; return 1; }
}

# Render + install the newsyslog rotation config. Content-diff guard so the
# sudo prompt only appears when something actually changed.
install_newsyslog() {
  local tmpl="$WORKSPACE_ROOT/tools/newsyslog/nucleus.conf.example" rendered
  [ -f "$tmpl" ] || return 0
  rendered="$(sed -e "s|__WORKSPACE_ROOT__|$WORKSPACE_ROOT|g" \
                  -e "s|__USER__|$(id -un)|g" "$tmpl")"
  if [ -f "$NEWSYSLOG_SYS" ] && [ "$rendered" = "$(cat "$NEWSYSLOG_SYS")" ]; then
    echo "newsyslog rotation config up to date"
    return 0
  fi
  echo "installing log rotation → $NEWSYSLOG_SYS (sudo required)"
  printf '%s\n' "$rendered" | sudo tee "$NEWSYSLOG_SYS" >/dev/null \
    && sudo chown root:wheel "$NEWSYSLOG_SYS" \
    && sudo chmod 644 "$NEWSYSLOG_SYS" \
    && echo "installed newsyslog policy"
}

# Remove installed ${PREFIX}.* agents that no longer have a template —
# hard-cut policy (ADR-020): a service deleted from tools/launchd/ is
# unloaded and its plist removed on the next full install run. Caddy is
# exempt (root LaunchDaemon in /Library/LaunchDaemons, never under $DEST,
# but guard anyway).
prune_orphans() {
  local removed=0 plist base service
  for plist in "$DEST/${PREFIX}".*.plist; do
    [ -f "$plist" ] || continue
    base="$(basename "$plist" .plist)"          # e.g. dev.nucleus.distiller-hourly
    service="${base#"${PREFIX}".}"              # e.g. distiller-hourly
    [ "$service" = "caddy" ] && continue
    # A non-default prefix touches only its own marked plists, never one
    # whose name merely starts with the prefix (dev.nucleus.* for `dev`).
    if [ -z "$INSTANCE_DEFAULT" ]; then
      case "$service" in *.*) continue ;; esac
      installed_for_this_instance "$plist" || continue
    fi
    if [ ! -f "$SCRIPT_DIR/$service.plist.example" ]; then
      echo "pruning orphan $base (no template — removed service)"
    elif ! for_this_role "$SCRIPT_DIR/$service.plist.example"; then
      echo "removing $base (not a job of role $ROLE on this machine — ADR-047)"
    else
      continue
    fi
    if [ "$DRY_RUN" = 1 ]; then
      echo "  (dry run: not removed)"
      continue
    fi
    launchctl bootout "$DOMAIN" "$plist" 2>/dev/null || true
    rm -f "$plist"
    removed=$((removed + 1))
  done
  [ "$removed" -gt 0 ] && echo "pruned $removed orphan plist(s)"
  return 0
}

uninstall() {
  for plist in "$DEST"/"${PREFIX}".*.plist; do
    [ -f "$plist" ] || continue
    if [ -z "$INSTANCE_DEFAULT" ]; then
      case "$(basename "$plist" .plist)" in "${PREFIX}".*.*) continue ;; esac
      installed_for_this_instance "$plist" || continue
    fi
    echo "booting out $(basename "$plist")"
    launchctl bootout "$DOMAIN" "$plist" 2>/dev/null || true
    rm "$plist"
  done
  # The Caddy perimeter and the newsyslog policy belong to the live
  # instance; a test instance never removes them (P2-03).
  [ -n "$INSTANCE_DEFAULT" ] || return 0
  if [ -f "$CADDY_SYS" ]; then
    echo "booting out ${PREFIX}.caddy (sudo)"
    sudo launchctl bootout system "$CADDY_SYS" 2>/dev/null || true
    sudo rm -f "$CADDY_SYS"
  fi
  if [ -f "$NEWSYSLOG_SYS" ]; then
    echo "removing $NEWSYSLOG_SYS (sudo)"
    sudo rm -f "$NEWSYSLOG_SYS"
  fi
}

DRY_RUN=0 UNINSTALL=0 FILTER=""
for a in "$@"; do
  case "$a" in
    --uninstall) UNINSTALL=1 ;;
    --dry-run) DRY_RUN=1 ;;
    -*) echo "unknown option: $a" >&2; exit 2 ;;
    *) FILTER="$a" ;;
  esac
done

if [ "$UNINSTALL" = 1 ]; then
  uninstall
  exit 0
fi
[ "$DRY_RUN" = 1 ] || mkdir -p "$DEST"

# A job of role control only (not one that also runs on a node).
control_only() {
  local roles
  roles="$(sed -n 's/.*nucleus-roles:[[:space:]]*//p' "$1" | head -1)"
  case " $roles " in *" node "*) return 1 ;; *" control "*) return 0 ;; esac
  return 1
}

# shellcheck source=tools/deploy/control-state.sh
. "$WORKSPACE_ROOT/tools/deploy/control-state.sh"

refuse() {
  if [ "$DRY_RUN" = 1 ]; then echo "would refuse: $*"; echo "dry run: nothing changed"; else echo "refused: $*; nothing changed" >&2; fi
  exit 1
}

# Installed control-only jobs whose plist is present and which are loaded.
loaded_control_jobs() {
  local plist service out=""
  for plist in "$DEST/${PREFIX}".*.plist; do
    [ -f "$plist" ] || continue
    service="$(basename "$plist" .plist)"; service="${service#"${PREFIX}".}"
    [ -f "$SCRIPT_DIR/$service.plist.example" ] || continue
    control_only "$SCRIPT_DIR/$service.plist.example" || continue
    if launchctl print "$DOMAIN/${PREFIX}.${service}" >/dev/null 2>&1; then out="$out ${PREFIX}.${service}"; fi
  done
  printf '%s' "${out# }"
}

# Control-only jobs are installed with role control and with no role set
# (every job, review M-B): both read the live state.
STANDBY=0
if [ "$SWARM_ON" = 1 ]; then
  echo "swarm: on; every job is installed and started on this node (a control job acts only on the primary)"
elif [ "$ROLE" != node ]; then
  control_state "$NUCLEUS_BIN" "$WORKSPACE_ROOT" >/dev/null
  case "$CONTROL_STATE" in
    live) ;;
    standby)
      STANDBY=1
      busy_jobs="$(loaded_control_jobs)"
      if [ -n "$busy_jobs" ]; then
        refuse "this machine does not hold the control plane by its move records ($CONTROL_REASON), but $busy_jobs is loaded. If this is the control plane and it never moved, record that once (nucleus deploy move init --first-control-plane) and run again; on a standby machine boot it out by hand"
      fi
      echo "standby: this machine does not hold the control plane ($CONTROL_REASON); the control jobs are written but disabled until \`nucleus deploy move live --move-id <id> --start\`"
      ;;
    *) refuse "cannot tell whether this machine holds the control plane ($CONTROL_REASON). Build the binary or wait for the restore or move to end" ;;
  esac
elif [ "$ROLE" = node ] && [ -z "$FILTER" ]; then
  has_control=""
  for plist in "$DEST/${PREFIX}".*.plist; do
    [ -f "$plist" ] || continue
    service="$(basename "$plist" .plist)"; service="${service#"${PREFIX}".}"
    [ -f "$SCRIPT_DIR/$service.plist.example" ] && control_only "$SCRIPT_DIR/$service.plist.example" && has_control="$has_control ${PREFIX}.${service}"
  done
  if [ -n "$has_control" ]; then
    control_state "$NUCLEUS_BIN" "$WORKSPACE_ROOT" >/dev/null
    case "$CONTROL_STATE" in
      standby) ;;
      live) refuse "role node would remove${has_control}, but this machine holds the control plane ($CONTROL_REASON); move it first (nucleus deploy move export/import, then retire here)" ;;
      *) refuse "role node would remove${has_control}, and it cannot be told whether this machine holds the control plane ($CONTROL_REASON)" ;;
    esac
  fi
fi

[ -z "$FILTER" ] && prune_orphans

for template in "$SCRIPT_DIR"/*.plist.example; do
  service="$(basename "$template" .plist.example)"
  if [ -n "$FILTER" ] && [[ "$service" != *"$FILTER"* ]]; then
    continue
  fi
  if ! for_this_role "$template"; then
    continue
  fi
  dest="$DEST/${PREFIX}.${service}.plist"
  hold=0
  if [ "$STANDBY" = 1 ] && control_only "$template"; then hold=1; fi
  if [ "$DRY_RUN" = 1 ]; then
    if [ "$hold" = 1 ]; then echo "would install ${PREFIX}.${service} (standby: disabled)"; else echo "would install ${PREFIX}.${service}"; fi
    [ -f "$dest" ] && echo "  would overwrite $dest"
    continue
  fi
  sed \
    -e "s|__WORKSPACE_ROOT__|$WORKSPACE_ROOT|g" \
    -e "s|__USER_HOME__|$HOME|g" \
    -e "s|__LAUNCHD_PREFIX__|$PREFIX|g" \
    -e "s|__TZ__|$NUCLEUS_TZ|g" \
    "$template" | render_instance_job plist > "$dest"
  if [ "$hold" = 1 ]; then
    # Written, disabled, not loaded (review H4); checked above not to be
    # loaded (N-M2), so nothing running is booted out here.
    launchctl disable "$DOMAIN/${PREFIX}.${service}" 2>/dev/null || true
    echo "standby ${PREFIX}.${service} (disabled until the import)"
    continue
  fi
  # `launchctl disable` is sticky: it lives in launchd's override database,
  # survives bootout and outlives the plist itself. A label disabled months
  # ago refuses every later bootstrap with a bare "Input/output error" (EIO,
  # errno 5) that names nothing. Clear it first — a template existing in this
  # directory is the statement that the service should run, the same
  # assertion prune_orphans makes in reverse. Pause a job by removing its
  # template or by `launchctl bootout`, not by disabling the label.
  launchctl enable "$DOMAIN/${PREFIX}.${service}" 2>/dev/null || true
  # bootout first — bootstrap fails (EEXIST) if the service is already
  # loaded; bootout of a not-loaded service exits nonzero (tolerated). The
  # one-retry covers the rare race where a KeepAlive daemon hasn't fully
  # reaped before the re-bootstrap.
  launchctl bootout "$DOMAIN" "$dest" 2>/dev/null || true
  launchctl bootstrap "$DOMAIN" "$dest" \
    || { sleep 1; launchctl bootstrap "$DOMAIN" "$dest"; }
  echo "installed ${PREFIX}.${service}"
done

if [ "$DRY_RUN" = 1 ]; then
  # ADR-041: what the sudo steps would change, listed before they run (review L6).
  if [ -n "$INSTANCE_DEFAULT" ] && { [ -z "$FILTER" ] || [[ "newsyslog" == *"$FILTER"* ]]; }; then
    echo "would install the log-rotation policy $NEWSYSLOG_SYS (sudo, overwrites it when its content differs)"
  fi
  if [ -n "$INSTANCE_DEFAULT" ] && { [ -z "$FILTER" ] || [[ "caddy" == *"$FILTER"* ]]; } && caddy_configured; then
    if [ "$ROLE" = node ] && [ -z "${NUCLEUS_EXTRA_TAILNET_SERVICES:-}" ]; then
      [ -f "$CADDY_SYS" ] && echo "would remove $CADDY_SYS (sudo launchctl bootout + rm: the dashboard is served by the control plane)"
      [ -f "$WORKSPACE_ROOT/tools/caddy/Caddyfile" ] && echo "would delete $WORKSPACE_ROOT/tools/caddy/Caddyfile"
    else
      echo "would re-render the Caddy perimeter (tools/caddy/install.sh) and overwrite $CADDY_SYS (sudo)"
    fi
  fi
  echo "dry run: nothing changed"
  exit 0
fi

# Log rotation (ADR-020) — when no filter, or when the filter matches.
if [ -n "$INSTANCE_DEFAULT" ] && { [ -z "$FILTER" ] || [[ "newsyslog" == *"$FILTER"* ]]; }; then
  install_newsyslog || echo "warning: newsyslog policy not installed — see above"
fi

# Caddy perimeter (ADR-011) — when no filter, or when the filter matches "caddy".
if [ -n "$INSTANCE_DEFAULT" ] && { [ -z "$FILTER" ] || [[ "caddy" == *"$FILTER"* ]]; }; then
  install_caddy || echo "warning: caddy perimeter not (re)installed — see above"
fi
