# Shared selection and ownership rules for the user job installers.

job_selection_error() {
  echo "error: $*; nothing changed" >&2
  exit 2
}

add_job_names() {
  local names="$1" name
  while :; do
    name="${names%%,*}"
    case "$name" in
      ''|*[!a-z0-9-]*) job_selection_error "invalid job name: $name" ;;
    esac
    JOBS="$JOBS $name"
    [ "$name" != "$names" ] || break
    names="${names#*,}"
  done
}

parse_job_selection() {
  JOBS='' REMOVE_JOBS='' DRY_RUN=0 START=1 UNINSTALL=0
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --jobs)
        [ "$#" -ge 2 ] || job_selection_error "--jobs requires a comma-separated list"
        add_job_names "$2"; shift ;;
      --remove-job)
        [ "$#" -ge 2 ] || job_selection_error "--remove-job requires one name"
        case "$2" in
          ''|*[!a-z0-9.-]*|.*) job_selection_error "invalid removal name: $2" ;;
        esac
        REMOVE_JOBS="$REMOVE_JOBS $2"; shift ;;
      -h|--help)
        echo "Usage: $0 [--dry-run] [--jobs name,name] [--remove-job name] [--uninstall]"
        [ "$JOB_PLATFORM" != systemd ] || echo "       --no-start installs and enables units without starting them."
        exit 0 ;;
      --dry-run) DRY_RUN=1 ;;
      --uninstall) UNINSTALL=1 ;;
      --no-start) [ "$1:$JOB_PLATFORM" = --no-start:systemd ] || job_selection_error "unknown option: $1"; START=0 ;;
      -*) job_selection_error "unknown option: $1" ;;
      *) add_job_names "$1" ;;
    esac
    shift
  done
  if [ "$UNINSTALL" = 1 ] && [ -n "$JOBS" ]; then
    job_selection_error "--uninstall cannot be combined with job selection"
  fi
}

explicit_job() { [[ "$JOBS " == *" $1 "* ]]; }
selected_job() { { [ -z "$JOBS" ] && [ -z "$REMOVE_JOBS" ]; } || explicit_job "$1"; }
explicit_removal() { [[ "$REMOVE_JOBS " == *" $1 "* ]]; }

load_job_switches() {
  local switches
  SWARM_JOBS=false NODE_JOBS=false
  [ -f "$WORKSPACE_ROOT/nucleus.toml" ] || return 0
  switches="$("$NUCLEUS_BIN" instance job-switches --workspace-root "$WORKSPACE_ROOT")" ||
    job_selection_error "could not read job settings"
  case "$switches" in
    'true true'|'true false'|'false true'|'false false')
      read -r SWARM_JOBS NODE_JOBS <<< "$switches" ;;
    *) job_selection_error "invalid job settings response" ;;
  esac
}

wanted_job() {
  selected_job "$1" && ! explicit_removal "$1" || return 1
  case "$1" in
    swarm-report|swarm-clone) [ "$SWARM_JOBS" = true ] ;;
    node|vault-sync) [ "$NODE_JOBS" = true ] ;;
    discord) explicit_job "$1" || [ -n "${DISCORD_BOT_TOKEN:-}" ] ;;
  esac
}

owned_job_file() {
  [ -f "$1" ] && [ ! -L "$1" ] &&
    grep -qxF -e "# nucleus-instance: $INSTANCE_PREFIX" -e "<!-- nucleus-instance: $INSTANCE_PREFIX -->" "$1"
}

plan_job_file() {
  if [ -e "$1" ] || [ -L "$1" ]; then echo "replace $1"; else echo "add $1"; fi
}
