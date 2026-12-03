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
  JOBS='' REMOVE_JOBS='' ADOPT_JOBS='' ADOPT_DIGESTS='' DRY_RUN=0 START=1 UNINSTALL=0
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --jobs)
        [ "$#" -ge 2 ] || job_selection_error "--jobs requires a comma-separated list"
        add_job_names "$2"; shift ;;
      --adopt-job)
        [ "$#" -ge 2 ] || job_selection_error "--adopt-job requires one template name"
        local name="${2%%=*}" digest
        case "$name" in
          ''|*[!a-z0-9-]*) job_selection_error "invalid adoption name: $name" ;;
        esac
        if [ "$name" != "$2" ]; then
          digest="${2#*=}"
          [[ "$digest" =~ ^[0-9a-f]{64}$ ]] || job_selection_error "invalid SHA-256 for legacy job $name"
          [ "$JOB_PLATFORM" = launchd ] || job_selection_error "SHA-256 adoption requires a single plist destination"
          ADOPT_DIGESTS="$ADOPT_DIGESTS $name=$digest"
        fi
        ADOPT_JOBS="$ADOPT_JOBS $name"; shift ;;
      --remove-job)
        [ "$#" -ge 2 ] || job_selection_error "--remove-job requires one name"
        case "$2" in
          ''|*[!a-z0-9.-]*|.*) job_selection_error "invalid removal name: $2" ;;
        esac
        REMOVE_JOBS="$REMOVE_JOBS $2"; shift ;;
      -h|--help)
        echo "Usage: $0 [--dry-run] [--jobs name,name] [--adopt-job name[=sha256]] [--remove-job name] [--uninstall]"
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
  if [ "$UNINSTALL" = 1 ] && [ -n "$JOBS$ADOPT_JOBS" ]; then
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

job_enabled() {
  case "$1" in
    swarm-report|swarm-clone) [ "$SWARM_JOBS" = true ] ;;
    node|vault-sync) [ "$NODE_JOBS" = true ] ;;
    discord) [ -n "${DISCORD_BOT_TOKEN:-}" ] ;;
    *) return 0 ;;
  esac
}

wanted_job() {
  selected_job "$1" && ! explicit_removal "$1" && job_enabled "$1"
}

full_job_run() { [ -z "$JOBS$REMOVE_JOBS" ]; }
adopt_job() { [[ "$ADOPT_JOBS " == *" $1 "* ]]; }

owned_job_file() {
  [ -f "$1" ] && [ ! -L "$1" ] && [ "$(grep -cF "nucleus-instance:" "$1")" = 1 ] &&
    grep -qxF -e "# nucleus-instance: $INSTANCE_PREFIX" -e "<!-- nucleus-instance: $INSTANCE_PREFIX -->" "$1"
}

plan_job_file() {
  if [ -e "$1" ] || [ -L "$1" ]; then echo "replace $1"; else echo "add $1"; fi
}


# Reject redirected destination directories as well as redirected files.
check_job_directory() {
  local path="$1"
  while [ "$path" != / ] && [ "$path" != . ]; do
    [ ! -L "$path" ] || job_selection_error "job directory component is a symbolic link: $path"
    [ ! -e "$path" ] || [ -d "$path" ] || job_selection_error "job directory component is not a directory: $path"
    path="$(dirname "$path")"
  done
}

# Only explicit names with known templates reach this function. A marker
# for any instance makes this a managed file, never a legacy candidate.
approve_job_destination() {
  local path="$1" job="$2" legacy="$3" readable="${4:-$1}"
  [ ! -L "$path" ] || job_selection_error "job destination is a symbolic link: $path"
  [ -e "$path" ] || return 0
  [ -f "$path" ] || job_selection_error "job destination is not a regular file: $path"
  owned_job_file "$readable" && return 0
  if grep -q 'nucleus-instance:' "$readable"; then
    job_selection_error "foreign ownership marker in $path"
  fi
  if adopt_job "$job"; then
    if cmp -s "$legacy" "$readable"; then
      echo "adopt legacy job $job at $path (matches template)"
      return 0
    fi
    local digest
    digest="$(sha256_of "$readable")"
    if [[ "$ADOPT_DIGESTS " == *" $job=$digest "* ]]; then
      echo "adopt legacy job $job at $path (verified SHA-256 $digest)"
      return 0
    fi
  fi
  job_selection_error "unowned job file $path (legacy adoption requires --adopt-job $job and a matching rendered template or approved SHA-256)"
}

replace_job_file() {
  local rendered="$1" dest="$2" job="$3" legacy="$4" tmp
  approve_job_destination "$dest" "$job" "$legacy" >/dev/null
  tmp="$(mktemp "${dest%/*}/.nucleus-job.XXXXXX")"
  if ! cat "$rendered" > "$tmp" || ! chmod 644 "$tmp" || ! mv -f "$tmp" "$dest"; then
    rm -f "$tmp"
    return 1
  fi
}
