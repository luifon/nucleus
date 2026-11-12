# Sourced, not run. The one reading of "does this machine hold the control
# plane" that every ADR-047 script uses (review N-M1–N-M3):
# tools/systemd/install.sh, tools/launchd/install.sh, tools/systemd/check.sh
# and tools/restart-bots.sh.
#
#   control_state <nucleus binary> <workspace root>
#
# prints one word and a reason, from `nucleus deploy move live`:
#   live      exit 0 and "live: …" (an import here, or a reopened export)
#   standby   exit 3 and "standby: …" (fenced, retired, or no import yet)
#   unknown   anything else: a missing binary, a closed restore gate, an
#             unreadable marker, an error. The callers change nothing then.
#
# CONTROL_STATE and CONTROL_REASON are set as well.

control_state() {
  local bin="$1" root="$2" out rc=0
  CONTROL_STATE=unknown
  CONTROL_REASON=""
  if [ ! -x "$bin" ]; then
    CONTROL_REASON="$bin is not built"
  else
    out="$("$bin" deploy move live --root "$root" 2>&1)" || rc=$?
    out="$(printf '%s' "$out" | head -1)"
    case "$rc:$out" in
      0:live:*) CONTROL_STATE=live ;;
      3:standby:*) CONTROL_STATE=standby ;;
      *) CONTROL_REASON="deploy move live: exit $rc" ;;
    esac
    CONTROL_REASON="${CONTROL_REASON:+$CONTROL_REASON: }${out#*: }"
  fi
  printf '%s %s\n' "$CONTROL_STATE" "$CONTROL_REASON"
}

# Whether a template or unit file is of role control only (not a job that
# also runs on a node): its "nucleus-roles:" comment.
control_only_file() {
  local roles
  roles="$(sed -n 's/.*nucleus-roles:[[:space:]]*//p' "$1" 2>/dev/null | head -1)"
  case " $roles " in *" node "*) return 1 ;; *" control "*) return 0 ;; esac
  return 1
}
