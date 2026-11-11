# settings-lock.sh — the lock every Nucleus installer holds while it changes
# a Claude Code settings file. Source it; do not run it.
#
#   settings_lock FILE    take the lock for FILE (the resolved file, after
#                         symlinks); returns 1 after ~5 s if another
#                         installer holds it. Releases it on exit.
#
# The lock is the folder FILE.nucleus-settings.lock (mkdir is atomic). The
# installers that use it (tools/hooks/install-approvals-hook.sh,
# tools/hooks/install-delete-guard.sh, tools/sandbox/install-sandbox-settings.sh)
# therefore never change the same file at the same time. It does not stop
# other programs (Claude Code itself, an editor): the sandbox installer
# detects their edits with `nucleus sandbox replace-file`.

settings_lock() {
  _nucleus_settings_lock="$1.nucleus-settings.lock"
  local tries=0
  until mkdir "$_nucleus_settings_lock" 2>/dev/null; do
    tries=$((tries + 1))
    if [ "$tries" -ge 50 ]; then
      echo "$_nucleus_settings_lock exists; another Nucleus installer runs, or remove it" >&2
      return 1
    fi
    sleep 0.1
  done
  trap 'rmdir "$_nucleus_settings_lock" 2>/dev/null || true' EXIT
}
