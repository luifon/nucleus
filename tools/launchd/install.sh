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
# Full installs prune only obsolete plists bearing this instance's marker.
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
#   ./tools/launchd/install.sh --jobs whatsapp,vault-check # exact job names
#   ./tools/launchd/install.sh --remove-job old-job # explicitly remove one job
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

PREFIX="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
# ADR-049: job names come from the same prefix
# (tools/deploy/instance-names.sh); the default prefix changes nothing.
# shellcheck source=tools/deploy/instance-names.sh
. "$WORKSPACE_ROOT/tools/deploy/instance-names.sh"
instance_names "$WORKSPACE_ROOT" macos --skip-user-launch-agents || { echo "error: the instance's names (see above); nothing changed" >&2; exit 2; }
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
  NUCLEUS_TZ="$(readlink /etc/localtime 2>/dev/null | sed 's|.*zoneinfo/||' || true)"
  NUCLEUS_TZ="${NUCLEUS_TZ:-UTC}"
fi
echo "using timezone: $NUCLEUS_TZ"

# Caddy is a root LaunchDaemon (binds :443), so it's managed separately from
# the user LaunchAgents above: rendered via tools/caddy/install.sh and
# bootstrapped into the system domain with sudo. Only touched when the
# perimeter is actually set up.
CADDY_SYS="$(sys_path "/Library/LaunchDaemons/${PREFIX}.caddy.plist")"

# Log-rotation policy for memory/*.log (ADR-020). newsyslog runs as root
# hourly at :30 via com.apple.newsyslog and reads /etc/newsyslog.d/*.conf.
NEWSYSLOG_SYS="$(sys_path "/private/etc/newsyslog.d/nucleus.conf")"

caddy_configured() {
  [ -n "${CF_API_TOKEN:-}" ] && [ -x "$HOME/.local/bin/caddy" ] \
    && [ -f "$WORKSPACE_ROOT/tools/caddy/caddy.plist.example" ]
}

render_newsyslog() {
  sed -e "s|__WORKSPACE_ROOT__|$WORKSPACE_ROOT|g" \
      -e "s|__USER__|$(id -un)|g" "$WORKSPACE_ROOT/tools/newsyslog/nucleus.conf.example"
}

stage_root_helper() {
  local path="$1" copy="$2"
  [ ! -L "$path" ] || job_selection_error "root helper destination is a symbolic link: $path"
  [ -e "$path" ] || return 0
  [ -f "$path" ] || job_selection_error "root helper destination is not a regular file: $path"
  if [ -r "$path" ]; then
    cat "$path" > "$copy"
  elif [ "$DRY_RUN" = 1 ]; then
    sudo -n cat "$path" > "$copy" ||
      job_selection_error "the plan requires read access to the root helper $path"
  else
    sudo cat "$path" > "$copy"
  fi
  chmod 600 "$copy"
}

prepare_helpers() {
  [ -n "$INSTANCE_DEFAULT" ] || return 0
  if selected_job newsyslog && [ -f "$WORKSPACE_ROOT/tools/newsyslog/nucleus.conf.example" ]; then
    check_job_directory "${NEWSYSLOG_SYS%/*}"
    render_newsyslog > "$PLAN/newsyslog.legacy"
    { cat "$PLAN/newsyslog.legacy"; echo "# nucleus-instance: $INSTANCE_PREFIX"; } > "$PLAN/newsyslog"
    approve_job_destination "$NEWSYSLOG_SYS" newsyslog "$PLAN/newsyslog.legacy"
  fi
  if selected_job caddy && caddy_configured; then
    local rc=0 plist="$PLAN/$PREFIX.caddy.plist"
    mkdir "$PLAN/caddy"
    "$WORKSPACE_ROOT/tools/caddy/install.sh" --render-macos "$PLAN/caddy" >/dev/null || rc=$?
    if [ "$rc" = 3 ]; then
      echo "no site settings: existing Caddy configuration and service kept"
      return 0
    fi
    [ "$rc" = 0 ] || job_selection_error "Caddy configuration could not be rendered (exit $rc)"
    mv "$PLAN/caddy/$PREFIX.caddy.plist" "$PLAN/caddy.legacy"
    { cat "$PLAN/caddy.legacy"; echo "<!-- nucleus-instance: $INSTANCE_PREFIX -->"; } > "$plist"
    chmod 600 "$plist"
    # Caddy's workspace configuration is what the root daemon reads.
    local config="$WORKSPACE_ROOT/tools/caddy/Caddyfile"
    check_job_directory "${CADDY_SYS%/*}"
    stage_root_helper "$CADDY_SYS" "$PLAN/caddy.previous"
    approve_job_destination "$CADDY_SYS" caddy "$PLAN/caddy.legacy" "$PLAN/caddy.previous"
    approve_job_destination "$config" caddy "$PLAN/caddy/Caddyfile"
    { cat "$PLAN/caddy/Caddyfile"; echo "# nucleus-instance: $INSTANCE_PREFIX"; } > "$PLAN/Caddyfile"
    if [ "$(uname -s)" = Darwin ]; then
      plutil -lint "$plist" >/dev/null
      XDG_DATA_HOME="$PLAN/caddy-data" XDG_CONFIG_HOME="$PLAN/caddy-config" \
        "$HOME/.local/bin/caddy" validate --config "$PLAN/Caddyfile" --adapter caddyfile >/dev/null ||
        job_selection_error "rendered Caddy configuration did not verify"
    fi
    check_loaded_job "system/${PREFIX}.caddy" "$CADDY_SYS"
  fi
}

install_root_file() {
  local source="$1" dest="$2" mode="$3" tmp
  tmp="$(sudo mktemp "${dest%/*}/.nucleus-helper.XXXXXX")"
  if ! sudo install -m "$mode" -o root -g wheel "$source" "$tmp" || ! sudo mv -f "$tmp" "$dest"; then
    sudo rm -f "$tmp"
    return 1
  fi
}

stop_job() {
  local label="$1" attempt rc=0
  launchctl print "$label" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 113 ] || return 0
  [ "$rc" -eq 0 ] || return "$rc"
  launchctl bootout "$label" || { job_unloaded "$label" && return 0; return 1; }
  for ((attempt=0; attempt<10; attempt++)); do
    rc=0
    launchctl print "$label" >/dev/null 2>&1 || rc=$?
    [ "$rc" -ne 113 ] || return 0
    [ "$rc" -eq 0 ] || return "$rc"
    sleep 1
  done
  echo "$label is still loaded after bootout" >&2
  return 1
}

job_unloaded() {
  local rc=0
  launchctl print "$1" >/dev/null 2>&1 || rc=$?
  [ "$rc" -eq 113 ]
}

check_loaded_job() {
  local label="$1" path="$2" info rc=0
  info="$(launchctl print "$label" 2>&1)" || rc=$?
  case "$rc" in
  0)
    [ -f "$path" ] && printf '%s\n' "$info" | sed 's/^[[:space:]]*//' | grep -Fx "path = $path" >/dev/null ||
      job_selection_error "loaded job $label does not identify $path"
    if [ "$(uname -s)" = Darwin ] && [[ "$label" == "$DOMAIN/"* ]]; then
      printf '%s\n' "$info" | /usr/bin/python3 "$SCRIPT_DIR/compare-loaded.py" "$label" "$path" ||
        job_selection_error "could not verify effective definition for $label"
    fi ;;
  113) ;;
  *) job_selection_error "could not inspect $label (launchctl status $rc): $info" ;;
  esac
}

xml_replacement() {
  printf '%s' "$1" |
    sed -e 's/\&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' -e 's/[\&|\\]/\\&/g'
}

plan_removals() {
  local plist service label
  REMOVAL_PATHS=()
  for plist in "$DEST/${PREFIX}".*.plist; do
    [ -e "$plist" ] || [ -L "$plist" ] || continue
    service="${plist##*/}"
    service="${service#"${PREFIX}".}"
    service="${service%.plist}"
    label="$DOMAIN/${PREFIX}.$service"
    if owned_job_file "$plist" && {
      explicit_removal "$service" || [ "$UNINSTALL" = 1 ] ||
        { full_job_run && [ ! -f "$SCRIPT_DIR/$service.plist.example" ]; }
    }; then
      check_loaded_job "$label" "$plist"
      REMOVAL_PATHS+=("$plist")
    elif [ "$UNINSTALL" = 1 ] || [ ! -f "$SCRIPT_DIR/$service.plist.example" ]; then
      echo "keep $plist (review legacy or excluded job)"
    fi
  done
}

remove_jobs() {
  local path label
  for path in ${REMOVAL_PATHS[@]+"${REMOVAL_PATHS[@]}"}; do
    label="${path##*/}"
    label="$DOMAIN/${label%.plist}"
    if [ "$DRY_RUN" = 1 ]; then
      echo "would run: launchctl bootout $label (if loaded)"
      echo "remove $path"
    else
      owned_job_file "$path" || job_selection_error "ownership changed for $path"
      stop_job "$label"
      rm -f "$path"
    fi
  done
}

uninstall_helpers() {
  [ -n "$INSTANCE_DEFAULT" ] || return 0
  local file
  for file in "$CADDY_SYS" "$NEWSYSLOG_SYS"; do
    stage_root_helper "$file" "$PLAN/uninstall-helper"
    if [ -f "$file" ] && owned_job_file "$PLAN/uninstall-helper"; then
      if [ "$file" = "$CADDY_SYS" ]; then
        check_loaded_job "system/${PREFIX}.caddy" "$file"
      fi
      if [ "$DRY_RUN" = 1 ]; then
        [ "$file" != "$CADDY_SYS" ] || echo "would run: sudo launchctl bootout system/${PREFIX}.caddy"
        echo "remove $file"
      else
        [ "$file" != "$CADDY_SYS" ] || stop_root_caddy
        sudo rm -f "$file"
      fi
    elif [ -e "$file" ] || [ -L "$file" ]; then
      echo "keep $file (unowned helper)"
    fi
  done
}

stop_root_caddy() {
  local label="system/${PREFIX}.caddy"
  if launchctl print "$label" >/dev/null 2>&1; then
    sudo launchctl bootout "$label"
    if launchctl print "$label" >/dev/null 2>&1; then
      echo "$label is still loaded after bootout" >&2
      return 1
    fi
  fi
}

. "$WORKSPACE_ROOT/tools/deploy/job-selection.sh"
JOB_PLATFORM=launchd
parse_job_selection "$@"
check_job_directory "$DEST"
if [ "$(uname -s)" = Darwin ] && ! launchctl print "$DOMAIN" >/dev/null 2>&1; then
  job_selection_error "cannot reach the launchd GUI domain $DOMAIN"
fi
for service in $JOBS $ADOPT_JOBS; do
  case "$service" in caddy|newsyslog)
    [ -n "$INSTANCE_DEFAULT" ] || job_selection_error "helper $service belongs to the default instance"
    continue ;;
  esac
  [ -f "$SCRIPT_DIR/$service.plist.example" ] || job_selection_error "unknown job: $service"
done
for service in $REMOVE_JOBS; do
  dest="$DEST/${PREFIX}.${service}.plist"
  # No plist and no loaded job (a repeated cleanup, or a machine that never
  # had the job): nothing to remove. A job still loaded without its plist
  # is refused below.
  if [ ! -e "$dest" ] && [ ! -L "$dest" ] && job_unloaded "$DOMAIN/${PREFIX}.${service}"; then
    echo "already removed: ${PREFIX}.${service}"
    continue
  fi
  owned_job_file "$dest" || job_selection_error "cannot remove unowned or missing job: $dest"
  check_loaded_job "$DOMAIN/${PREFIX}.${service}" "$dest"
done
PLAN="$(mktemp -d)"
trap 'rm -rf "$PLAN"' EXIT
if [ "$UNINSTALL" = 0 ]; then
  for service in $JOBS $ADOPT_JOBS; do
    wanted_job "$service" || job_selection_error "job $service is disabled or excluded"
  done
  xml_workspace="$(xml_replacement "$WORKSPACE_ROOT")"
  xml_home="$(xml_replacement "$HOME")"
  xml_tz="$(xml_replacement "$NUCLEUS_TZ")"
  for template in "$SCRIPT_DIR"/*.plist.example; do
    service="$(basename "$template" .plist.example)"
    wanted_job "$service" || continue
    dest="$DEST/${PREFIX}.${service}.plist"
    sed \
      -e "s|__WORKSPACE_ROOT__|$xml_workspace|g" \
      -e "s|__USER_HOME__|$xml_home|g" \
      -e "s|__LAUNCHD_PREFIX__|$PREFIX|g" \
      -e "s|__TZ__|$xml_tz|g" "$template" > "$PLAN/$service.template"
    render_instance_job plist < "$PLAN/$service.template" > "$PLAN/$service.plist"
    sed '$d' "$PLAN/$service.plist" > "$PLAN/$service.legacy"
    if [ "$(uname -s)" = Darwin ]; then
      plutil -lint "$PLAN/$service.plist" >/dev/null
      if adopt_job "$service" && [ -f "$dest" ] && [ ! -L "$dest" ] &&
         existing_label="$(/usr/libexec/PlistBuddy -c 'Print Label' "$dest" 2>/dev/null)"; then
        [ "$existing_label" = "${PREFIX}.$service" ] ||
          job_selection_error "legacy plist $dest declares a different label"
      fi
    fi
    approve_job_destination "$dest" "$service" "$PLAN/$service.legacy"
    check_loaded_job "$DOMAIN/${PREFIX}.${service}" "$dest"
  done
  prepare_helpers
fi
plan_removals
if [ "$UNINSTALL" = 1 ]; then
  remove_jobs
  uninstall_helpers
  exit 0
fi
[ "$DRY_RUN" = 1 ] || mkdir -p "$DEST"

record_job() {
  local label="$1" dest="$2" service="$3" rc=0
  check_loaded_job "$label" "$dest"
  launchctl print "$label" >/dev/null 2>&1 || rc=$?
  case "$rc" in
    0) touch "$PLAN/$service.was-loaded" ;;
    113) ;;
    *) job_selection_error "cannot record loaded status for $label" ;;
  esac
  if [ -f "$dest" ]; then cp -p "$dest" "$PLAN/$service.previous"; fi
}

check_start_override() {
  local label="$1" overrides="$2"
  if awk -F'"' -v label="$label" '$2==label && $3 ~ /=>[[:space:]]*(disabled|true)[[:space:]]*$/ {found=1} END {exit !found}' "$overrides"; then
    echo "$label has a launchd disabled override; review it before installing" >&2
    return 1
  fi
}

bootstrap_job() {
  local label="$1" dest="$2"
  launchctl print-disabled "$DOMAIN" > "$PLAN/disabled.current" &&
    check_start_override "$label" "$PLAN/disabled.current" &&
    launchctl bootstrap "$DOMAIN" "$dest"
}

rollback_job_plan() {
  local failure=0 index service dest label saved
  trap 'rm -rf "$PLAN"' EXIT
  trap '' INT TERM HUP
  echo "job plan failed; restoring every changed job" >&2
  for ((index=${#applied[@]}-1; index>=0; index--)); do
    service="${applied[index]}"
    dest="$DEST/$PREFIX.$service.plist"
    label="$DOMAIN/$PREFIX.$service"
    if ! stop_job "$label"; then failure=1; continue; fi
    if [ -f "$PLAN/$service.previous" ]; then
      saved="$(mktemp "$DEST/.nucleus-previous.XXXXXX")" || { failure=1; continue; }
      if ! cp -p "$PLAN/$service.previous" "$saved" || ! mv -f "$saved" "$dest"; then
        failure=1
        continue
      fi
      if [ -f "$PLAN/$service.was-loaded" ]; then
        bootstrap_job "$PREFIX.$service" "$dest" || failure=1
      fi
    else
      rm -f "$dest" || failure=1
    fi
  done
  if [ "$failure" -eq 0 ]; then
    echo "previous job files and loaded states restored; disabled overrides were preserved" >&2
  else
    trap - EXIT
    echo "rollback needs attention; previous files and loaded states retained in $PLAN" >&2
  fi
  exit 1
}

applied=()
if [ "$DRY_RUN" = 0 ]; then
  launchctl print-disabled "$DOMAIN" > "$PLAN/disabled.before"
  for rendered in "$PLAN"/*.plist; do
    [ -f "$rendered" ] || continue
    service="$(basename "$rendered" .plist)"
    [ -f "$PLAN/$service.template" ] || continue
    label="$PREFIX.$service"
    check_start_override "$label" "$PLAN/disabled.before"
    record_job "$DOMAIN/$label" "$DEST/$label.plist" "$service"
  done
  for dest in ${REMOVAL_PATHS[@]+"${REMOVAL_PATHS[@]}"}; do
    service="${dest##*/}"
    service="${service#"$PREFIX".}"
    service="${service%.plist}"
    record_job "$DOMAIN/$PREFIX.$service" "$dest" "$service"
  done
  trap rollback_job_plan INT TERM HUP
  trap rollback_job_plan EXIT
fi

for dest in ${REMOVAL_PATHS[@]+"${REMOVAL_PATHS[@]}"}; do
  service="${dest##*/}"
  service="${service#"$PREFIX".}"
  service="${service%.plist}"
  label="$DOMAIN/$PREFIX.$service"
  if [ "$DRY_RUN" = 1 ]; then
    echo "would run: launchctl bootout $label (if loaded)"
    echo "remove $dest"
  else
    applied+=("$service")
    owned_job_file "$dest" && stop_job "$label" && rm -f "$dest" || rollback_job_plan
  fi
done

for rendered in "$PLAN"/*.plist; do
  [ -f "$rendered" ] || continue
  service="$(basename "$rendered" .plist)"
  [ -f "$PLAN/$service.template" ] || continue
  dest="$DEST/${PREFIX}.${service}.plist"
  label="$DOMAIN/${PREFIX}.${service}"
  if [ "$DRY_RUN" = 1 ]; then
    plan_job_file "$dest"
    echo "would run: launchctl bootout $label (if loaded)"
    echo "would run: launchctl bootstrap $DOMAIN $dest"
    continue
  fi
  applied+=("$service")
  stop_job "$label" &&
    replace_job_file "$rendered" "$dest" "$service" "$PLAN/$service.legacy" &&
    bootstrap_job "$PREFIX.$service" "$dest" || rollback_job_plan
  echo "installed ${PREFIX}.${service}"
done
if [ "$DRY_RUN" = 0 ]; then
  launchctl print-disabled "$DOMAIN" > "$PLAN/disabled.after" || rollback_job_plan
  for service in ${applied[@]+"${applied[@]}"}; do
    label="$PREFIX.$service"
    before="$(awk -v label="\"$label\"" '$1 == label { print $NF }' "$PLAN/disabled.before")"
    after="$(awk -v label="\"$label\"" '$1 == label { print $NF }' "$PLAN/disabled.after")"
    [ "$before" = "$after" ] || rollback_job_plan
  done
  trap - INT TERM HUP
  trap 'rm -rf "$PLAN"' EXIT
fi

if [ -f "$PLAN/newsyslog" ]; then
  if cmp -s "$PLAN/newsyslog" "$NEWSYSLOG_SYS"; then
    echo "keep $NEWSYSLOG_SYS"
  elif [ "$DRY_RUN" = 1 ]; then
    plan_job_file "$NEWSYSLOG_SYS"
    echo "would install $NEWSYSLOG_SYS as root"
  else
    approve_job_destination "$NEWSYSLOG_SYS" newsyslog "$PLAN/newsyslog.legacy" >/dev/null
    install_root_file "$PLAN/newsyslog" "$NEWSYSLOG_SYS" 644
    echo "installed newsyslog policy"
  fi
fi
if [ -f "$PLAN/$PREFIX.caddy.plist" ]; then
  config="$WORKSPACE_ROOT/tools/caddy/Caddyfile"
  if [ "$DRY_RUN" = 1 ]; then
    plan_job_file "$config"
    plan_job_file "$CADDY_SYS"
    echo "would run: sudo launchctl bootout system/${PREFIX}.caddy (if loaded)"
    echo "would run: sudo launchctl bootstrap system $CADDY_SYS"
  else
    stage_root_helper "$CADDY_SYS" "$PLAN/caddy.previous"
    approve_job_destination "$CADDY_SYS" caddy "$PLAN/caddy.legacy" "$PLAN/caddy.previous" >/dev/null
    check_loaded_job "system/${PREFIX}.caddy" "$CADDY_SYS"
    caddy_loaded=0
    if launchctl print "system/${PREFIX}.caddy" >/dev/null 2>&1; then caddy_loaded=1; fi
    if [ -f "$config" ]; then cp -p "$config" "$PLAN/Caddyfile.previous"; fi
    stop_root_caddy
    if ! replace_job_file "$PLAN/Caddyfile" "$config" caddy "$PLAN/caddy/Caddyfile" ||
       ! install_root_file "$PLAN/$PREFIX.caddy.plist" "$CADDY_SYS" 600 ||
       ! sudo launchctl bootstrap system "$CADDY_SYS"; then
      echo "Caddy install failed; restoring the previous files" >&2
      stop_root_caddy
      if [ -f "$PLAN/Caddyfile.previous" ]; then
        replace_job_file "$PLAN/Caddyfile.previous" "$config" caddy "$PLAN/caddy/Caddyfile"
      elif owned_job_file "$config"; then
        rm -f "$config"
      fi
      if [ -f "$PLAN/caddy.previous" ]; then
        install_root_file "$PLAN/caddy.previous" "$CADDY_SYS" 600
      else
        sudo rm -f "$CADDY_SYS"
      fi
      if [ "$caddy_loaded" = 1 ]; then sudo launchctl bootstrap system "$CADDY_SYS"; fi
      exit 1
    fi
    echo "installed ${PREFIX}.caddy"
  fi
fi
if [ "$DRY_RUN" = 1 ]; then echo "dry run: nothing changed"; fi
