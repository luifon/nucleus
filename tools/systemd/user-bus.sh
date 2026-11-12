# shellcheck shell=bash
# Sourced by tools/systemd/install.sh and check.sh: reach the user's systemd
# manager from a shell that has no user bus.
#
# `su - <user>` (or sudo -iu, or a cron/script environment) does not set
# XDG_RUNTIME_DIR or DBUS_SESSION_BUS_ADDRESS, so every `systemctl --user`
# call fails with "Failed to connect to bus". The user manager still runs
# (linger on, or another session open) and listens in /run/user/<uid>:
# ensure_user_bus points both variables there when they are unset and the
# folder exists. user_bus_ok tells whether `systemctl --user` answers.
#
# Environment: NUCLEUS_USER_RUNTIME_BASE (default /run/user; the tests point
# it at a temporary folder), SYSTEMCTL.

ensure_user_bus() {
  local dir
  if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
    dir="${NUCLEUS_USER_RUNTIME_BASE:-/run/user}/$(id -u)"
    if [ -d "$dir" ]; then
      XDG_RUNTIME_DIR="$dir"
      export XDG_RUNTIME_DIR
    fi
  fi
  if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && [ -n "${XDG_RUNTIME_DIR:-}" ] && [ -e "$XDG_RUNTIME_DIR/bus" ]; then
    DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
    export DBUS_SESSION_BUS_ADDRESS
  fi
}

user_bus_ok() {
  "${SYSTEMCTL:-systemctl}" --user show-environment >/dev/null 2>&1
}

# One line on why the user bus is not there and what to do.
user_bus_hint() {
  local uid user
  uid="$(id -u)" user="$(id -un)"
  if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
    printf '%s' "no user bus: XDG_RUNTIME_DIR is unset and ${NUCLEUS_USER_RUNTIME_BASE:-/run/user}/$uid does not exist (no user manager for $user: turn linger on as root, loginctl enable-linger $user, or log in as $user over ssh)"
  else
    printf '%s' "no user bus: systemctl --user cannot reach the user manager at XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR (is linger on for $user? loginctl enable-linger $user, as root)"
  fi
}
