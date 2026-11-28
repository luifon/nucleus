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

PREFIX="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
# ADR-049: the node job's install paths come from the same prefix
# (tools/deploy/instance-names.sh); the default prefix changes nothing.
# shellcheck source=tools/deploy/instance-names.sh
. "$WORKSPACE_ROOT/tools/deploy/instance-names.sh"
instance_names "$WORKSPACE_ROOT" macos || { echo "error: the instance's names (see above); nothing changed" >&2; exit 2; }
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
    echo "no site settings: existing Caddy configuration and service kept"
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

[ -z "$FILTER" ] && prune_orphans

for template in "$SCRIPT_DIR"/*.plist.example; do
  service="$(basename "$template" .plist.example)"
  if [ -n "$FILTER" ] && [[ "$service" != *"$FILTER"* ]]; then
    continue
  fi
  dest="$DEST/${PREFIX}.${service}.plist"
  if [ "$DRY_RUN" = 1 ]; then
    echo "would install ${PREFIX}.${service}"
    [ -f "$dest" ] && echo "  would overwrite $dest"
    continue
  fi
  sed \
    -e "s|__WORKSPACE_ROOT__|$WORKSPACE_ROOT|g" \
    -e "s|__USER_HOME__|$HOME|g" \
    -e "s|__LAUNCHD_PREFIX__|$PREFIX|g" \
    -e "s|__TZ__|$NUCLEUS_TZ|g" \
    "$template" | render_instance_job plist > "$dest"
  # `launchctl disable` is sticky: it lives in launchd's override database,
  # survives bootout and outlives the plist itself. A label disabled months
  # ago refuses every later bootstrap with a bare "Input/output error" (EIO,
  # errno 5) that names nothing. Clear it first — a template existing in this
  # directory is the statement that the service should run, the same
  # assertion prune_orphans makes in reverse. Pause a job by removing its
  # template or by `launchctl bootout`, not by disabling the label.
  launchctl enable "$DOMAIN/${PREFIX}.${service}" 2>/dev/null || true
  # Boot out the loaded job and wait for launchd to forget it before
  # bootstrapping the new plist and its current executable signature.
  label="$DOMAIN/${PREFIX}.${service}"
  if launchctl print "$label" >/dev/null 2>&1; then
    launchctl bootout "$label" || { echo "failed to boot out $label" >&2; exit 1; }
    for ((attempt=0; attempt<10; attempt++)); do
      launchctl print "$label" >/dev/null 2>&1 || break
      sleep 1
    done
    if launchctl print "$label" >/dev/null 2>&1; then
      echo "$label is still loaded after bootout" >&2
      exit 1
    fi
  fi
  launchctl bootstrap "$DOMAIN" "$dest" || { echo "failed to bootstrap $label" >&2; exit 1; }
  echo "installed ${PREFIX}.${service}"
done

if [ "$DRY_RUN" = 1 ]; then
  # ADR-041: what the sudo steps would change, listed before they run (review L6).
  if [ -n "$INSTANCE_DEFAULT" ] && { [ -z "$FILTER" ] || [[ "newsyslog" == *"$FILTER"* ]]; }; then
    echo "would install the log-rotation policy $NEWSYSLOG_SYS (sudo, overwrites it when its content differs)"
  fi
  if [ -n "$INSTANCE_DEFAULT" ] && { [ -z "$FILTER" ] || [[ "caddy" == *"$FILTER"* ]]; } && caddy_configured; then
    if [ -z "${NUCLEUS_PUBLIC_URL:-}${NUCLEUS_LOGINS_PUBLIC_URL:-}${NUCLEUS_EXTRA_TAILNET_SERVICES:-}" ]; then
      echo "no site settings: existing Caddy configuration and service kept"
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
