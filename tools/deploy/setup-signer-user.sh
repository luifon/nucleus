#!/usr/bin/env bash
# Set up the ADR-047 signer broker's own OS user and service (the control
# plane's signing key holder, `nucleus node signer`).
#
# The broker must not run as the workspace user: every session of that user
# could read its key (ADR-047 implementation notes, "Signing"). This script
# creates a dedicated system user without a login, a root-owned copy of the
# binary, a root-owned configuration directory, the key directory (owned by
# the signer user, 0700), the service, and read access for the signer user
# to the workspace's memory/tasks.db (the broker reads it read-only to sign
# only for a task's own worker).
#
# Run it on the machine that is the control plane: the homelab in the final
# layout (Linux), or the Mac while it still is (macOS). It is a DRY RUN unless
# --apply is given: it prints every command it would run.
#
# Two ways to run it:
#   - as the workspace user, who has sudo: every root step runs under sudo;
#   - as root, naming the workspace user (--workspace-user), for a workspace
#     user without sudo (the homelab's worker user, ADR-047 §6): every root
#     step runs directly, and the step that runs as the signer user (keygen)
#     goes through runuser. As root without --workspace-user it refuses. No
#     step needs the workspace user's own identity: its files are only read.
#
# Usage:
#   ./tools/deploy/setup-signer-user.sh [--apply] [--workspace-root <root>] [--binary <path>]
#   ./tools/deploy/setup-signer-user.sh --workspace-user <name> --workspace-root <root> [--apply]   # as root
#
#   --workspace-root  the workspace root (default: this checkout; --workspace
#                     is the same option)
#   --workspace-user  the workspace user (required as root; as that user it
#                     may only name itself)
#   --binary          the nucleus binary to install (default: <root>/target/release/nucleus)
#   --user            the signer user name (default: nucleus-signer on Linux,
#                     _nucleussigner on macOS)
#
# NUCLEUS_FAKE_OS and NUCLEUS_FAKE_UID are for the tests only.
#
# After --apply, as the operator in a terminal:
#   1. sudo -u <signer user> ... nucleus node keygen   (printed at the end;
#      runuser -u <signer user> ... when run as root on Linux)
#   2. put the printed public key in each node's [[nodes.callers]]
#   3. set [nodes] signer_socket / signer_client_uid / signer_tasks_db /
#      key_file in the workspace's nucleus.toml as printed, then copy it to the
#      configuration directory again (rerun this script with --apply).
#
# After this machine’s signer configuration changes, run it again with
# --apply. The modes of memory/'s databases are one policy in Nucleus
# (core/src/memory_files.rs): tasks.db and its -wal/-shm/-journal 0640 with
# memory/'s group once this script gave memory/ the signer's group (and on
# Linux the set-group-ID bit, see signer_group_access); every other
# database 0600. Nucleus applies it wherever it creates or replaces a
# database there (a clone install, a promotion, a restore of a generation
# snapshot or a backup, a database's open), so a replaced tasks.db stays
# readable by the signer's group by cause. The ACL entry this script adds is
# per file and is lost with a replaced file; the group read is what keeps
# the access. A restore that recreates memory/ itself loses its group and
# set-group-ID bit: run this script again then.
#
# Rollback: stop and remove the service, then `userdel <user>` (Linux) or
# `dscl . -delete /Users/<user>` (macOS); remove the directories listed in the
# plan. Nothing in the workspace is changed except ACL entries on the path to
# memory/tasks.db (removed with `setfacl -x u:<user>` / `chmod -a`), the group
# of memory/ and of tasks.db and its -wal/-shm (set back with `chgrp`), the
# set-group-ID bit of memory/ on Linux (`chmod g-s`) and group read on
# tasks.db (`chmod g-r`).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"
APPLY=0
BINARY=""
USER_NAME=""
WS_USER_ARG=""
PRINT_MANIFEST=0

while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --workspace|--workspace-root) ROOT="${2:?}"; shift ;;
    --workspace-user) WS_USER_ARG="${2:?}"; shift ;;
    --binary) BINARY="${2:?}"; shift ;;
    --user) USER_NAME="${2:?}"; shift ;;
    --print-manifest) PRINT_MANIFEST=1 ;;
    -h|--help) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done
BINARY="${BINARY:-$ROOT/target/release/nucleus}"
RUN_UID="${NUCLEUS_FAKE_UID:-$(id -u)}"

if [ "$RUN_UID" = 0 ]; then
  # Root, for a workspace user without sudo: name that user.
  [ -n "$WS_USER_ARG" ] || { echo "run as root, name the workspace user: --workspace-user <name> --workspace-root <checkout> (or run this as the workspace user, with sudo)" >&2; exit 2; }
  [ "$WS_USER_ARG" != root ] || { echo "the workspace user cannot be root" >&2; exit 2; }
  WS_USER="$WS_USER_ARG"
  WS_UID="$(id -u "$WS_USER" 2>/dev/null)" || { echo "no user $WS_USER on this machine" >&2; exit 2; }
  SUDO=""
else
  if [ -n "$WS_USER_ARG" ] && [ "$WS_USER_ARG" != "$(id -un)" ]; then
    echo "--workspace-user $WS_USER_ARG: run as root for another workspace user; as $(id -un) the workspace user is $(id -un)" >&2; exit 2
  fi
  WS_USER="$(id -un)"
  WS_UID="$(id -u)"
  SUDO=sudo
fi
[ -d "$ROOT" ] || { echo "the workspace root $ROOT does not exist" >&2; exit 2; }
ROOT="$(cd "$ROOT" && pwd)"
# The workspace user's home: where the ACL walk up from memory/ stops.
WS_HOME="$( (getent passwd "$WS_USER" 2>/dev/null || true) | cut -d: -f6)"
if [ -z "$WS_HOME" ] && command -v dscl >/dev/null 2>&1; then
  WS_HOME="$(dscl . -read "/Users/$WS_USER" NFSHomeDirectory 2>/dev/null | sed 's/^NFSHomeDirectory: //' || true)"
fi
if [ -z "$WS_HOME" ] && [ "$WS_USER" = "$(id -un)" ]; then WS_HOME="$HOME"; fi

# ADR-049: every machine-wide name comes from one place, the Rust code
# behind `nucleus instance names` (tools/deploy/instance-names.sh). The live
# instance gets the names below as before; a test instance gets its own, and
# is refused when its prefix is missing or invalid or its names already exist
# on the machine without its install marker (package 2 fix round, P2-01/03).
# shellcheck source=tools/deploy/instance-names.sh
. "$SCRIPT_DIR/instance-names.sh"
case "$OS" in
  Linux) NAMES_OS=linux ;;
  Darwin) NAMES_OS=macos ;;
  *) echo "unsupported system: $OS" >&2; exit 2 ;;
esac
instance_names "$ROOT" "$NAMES_OS" || { echo "refused: the signer's names (see above)" >&2; exit 2; }
if [ -z "$INSTANCE_DEFAULT" ] && [ -n "$USER_NAME" ] && [ "$USER_NAME" != "$SIGNER_USER" ]; then
  echo "refused: --user $USER_NAME; the prefix $INSTANCE_PREFIX's signer user is $SIGNER_USER" >&2; exit 2
fi
USER_NAME="${USER_NAME:-$SIGNER_USER}"
if [ "$NAMES_OS" = macos ]; then
  for name in "$USER_NAME" "$WS_USER"; do
    case "$name" in ''|*[!a-zA-Z0-9._-]*) echo "invalid macOS account name for the signer plist" >&2; exit 2 ;; esac
  done
fi
LIBDIR="$SIGNER_LIB"
ETC="$SIGNER_ETC"
STATE="$SIGNER_STATE"
# Not inside STATE (0700) on macOS: the workspace user must reach the socket.
SOCKET="$SIGNER_SOCKET"
KEY="$SIGNER_KEY"
TASKS_DB="$ROOT/memory/tasks.db"

# The service manifest (systemd unit or LaunchDaemon plist) as installed.
# Rendered by this script, never by a shell program built from the names:
# sed with fixed patterns and values that `instance names` checked (letters,
# digits, `.`, `-`, `_`, `/`). A non-default prefix gets its names and the
# install marker line.
render_manifest() {
  local tmpl
  if [ "$NAMES_OS" = linux ]; then tmpl="$SCRIPT_DIR/nucleus-signer.service.example"; else tmpl="$SCRIPT_DIR/signer.plist.example"; fi
  if [ -n "$INSTANCE_DEFAULT" ]; then
    sed -e "s|__SIGNER_USER__|$USER_NAME|g" -e "s|__WORKSPACE_USER__|$WS_USER|g" "$tmpl"
    return
  fi
  sed -e "s|dev\.nucleus\.signer|$SIGNER_LABEL|g" -e "s|nucleus-signer|$NAME_BASE-signer|g" -e "s|__SIGNER_USER__|$USER_NAME|g" -e "s|__WORKSPACE_USER__|$WS_USER|g" "$tmpl"
  if [ "$NAMES_OS" = linux ]; then echo "# nucleus-instance: $INSTANCE_PREFIX"; else echo "<!-- nucleus-instance: $INSTANCE_PREFIX -->"; fi
}
if [ "$PRINT_MANIFEST" = 1 ]; then render_manifest; exit 0; fi

if [ "$WS_USER" = "$USER_NAME" ]; then
  echo "run this as the workspace user, not as $USER_NAME" >&2; exit 2
fi
step() {
  printf '+ %s\n' "$*"
  if [ "$APPLY" = 1 ]; then "$@"; fi
}
# A step that needs root: under sudo as the workspace user, directly as root.
root_step() {
  if [ -n "$SUDO" ]; then step sudo "$@"; else step "$@"; fi
}

reload_signer() {
  local service="system/$SIGNER_LABEL" attempt state pid previous=""
  if ${SUDO:+sudo} launchctl print "$service" >/dev/null 2>&1; then
    root_step launchctl bootout "$service" || { echo "failed to boot out $service" >&2; return 1; }
    for ((attempt=0; attempt<10; attempt++)); do
      ${SUDO:+sudo} launchctl print "$service" >/dev/null 2>&1 || break
      sleep 1
    done
    if ${SUDO:+sudo} launchctl print "$service" >/dev/null 2>&1; then
      echo "$service is still loaded after bootout" >&2
      return 1
    fi
  fi
  root_step launchctl bootstrap system "$SIGNER_UNIT" || { echo "failed to bootstrap $service" >&2; return 1; }
  for ((attempt=0; attempt<10; attempt++)); do
    state="$(${SUDO:+sudo} launchctl print "$service" 2>&1 || true)"
    pid="$(printf '%s\n' "$state" | awk '$1 == "state" && $3 == "running" { running=1 } $1 == "pid" && $3 ~ /^[1-9][0-9]*$/ { pid=$3 } END { if (running && pid) print pid }')"
    if [ -n "$pid" ] && [ "$pid" = "$previous" ]; then
      echo "$service is running (pid $pid)"
      return 0
    fi
    previous="$pid"
    sleep 1
  done
  printf '%s failed to stay running after bootstrap\n%s\n' "$service" "$state" >&2
  return 1
}

# The signer's .env holds only what `nucleus node signer` needs to load its
# settings (review M7), never a copy of the workspace's .env with every
# token in it. Written through a pipe, so no copy lands anywhere else.
SIGNER_ENV_KEYS="NUCLEUS_USER_NAME NUCLEUS_WORKSPACE_ROOT NUCLEUS_TIER2_DIR NUCLEUS_TZ"
# A test instance's signer checks its own prefix (ADR-049).
[ -n "$INSTANCE_DEFAULT" ] || SIGNER_ENV_KEYS="$SIGNER_ENV_KEYS NUCLEUS_LAUNCHD_PREFIX"
signer_env() {
  local k line
  for k in $SIGNER_ENV_KEYS; do
    line="$(grep -E "^(export )?$k=" "$ROOT/.env" 2>/dev/null | tail -1 || true)"
    [ -n "$line" ] && printf '%s\n' "${line#export }"
  done
  return 0
}
install_signer_env() {  # <group>
  # BSD install (macOS) refuses /dev/stdin as a source ("Inappropriate file
  # type or format"), so the file is created empty with its owner and mode and
  # then filled through tee: still no copy anywhere else, on both systems.
  printf '+ %sinstall -o root -g %s -m 0640 /dev/null %s && … | %stee %s   (only: %s)\n' "${SUDO:+sudo }" "$1" "$ETC/.env" "${SUDO:+sudo }" "$ETC/.env" "$SIGNER_ENV_KEYS"
  if [ "$APPLY" = 1 ]; then
    ${SUDO:+sudo} install -o root -g "$1" -m 0640 /dev/null "$ETC/.env"
    signer_env | ${SUDO:+sudo} tee "$ETC/.env" >/dev/null
  fi
}

# P2-02: every destination, before any root step: no symbolic link on the
# way, no folder or file of another owner adopted, and (non-default prefix)
# an existing folder must carry this prefix's marker. P2-08: no signer of
# the other kind for this workspace user.
SIGNER_UID="$(id -u "$USER_NAME" 2>/dev/null || echo 0)"
check_dest "$LIBDIR" dir || exit 2
# The workspace user cannot traverse the signer's private directories.
# On apply the marker check reads them as root, using only the fixed path.
SIGNER_MARKER_SUDO=""
if [ "$APPLY" = 1 ]; then SIGNER_MARKER_SUDO="$SUDO"; fi
check_dest "$ETC" dir 0 "$SIGNER_MARKER_SUDO" || exit 2
check_dest "$STATE" dir "$SIGNER_UID" "$SIGNER_MARKER_SUDO" || exit 2
# The socket's folder: systemd's RuntimeDirectory (Linux) or created by this
# script (macOS); owned by the signer user, no marker.
check_dest "$(dirname "$SOCKET")" runtime "$SIGNER_UID" || exit 2
for f in "$LIBDIR/nucleus" "$ETC/nucleus.toml" "$ETC/.env" "$SIGNER_UNIT"; do check_dest "$f" file || exit 2; done
check_other_kind_signer "$WS_UID" "$NAMES_OS" || exit 2

echo "signer broker setup ($OS) — $( [ "$APPLY" = 1 ] && echo APPLY || echo 'dry run: nothing is changed' )"
echo "  signer user:      $USER_NAME"
echo "  workspace user:   $WS_USER (uid $WS_UID)"
echo "  workspace root:   $ROOT"
echo "  run as:           $( [ -n "$SUDO" ] && echo "$WS_USER, root steps under sudo" || echo "root (root steps run directly)" )"
echo "  binary:           $LIBDIR/nucleus (root-owned copy of $BINARY)"
echo "  configuration:    $ETC (root-owned; nucleus.toml and .env)"
echo "  key:              $KEY (owned by $USER_NAME, 0600)"
echo "  socket:           $SOCKET"
echo

[ -x "$BINARY" ] || { [ "$APPLY" = 1 ] && { echo "$BINARY is missing; build it first" >&2; exit 1; }; echo "note: $BINARY does not exist yet"; }

TMPFILES=()
trap 'rm -f "${TMPFILES[@]+"${TMPFILES[@]}"}"' EXIT

# Publish an already-marked root-owned directory by rename. A failing
# command leaves the final name absent or complete, including the state
# directory used by the names check to recognize the dedicated account.
prepare_signer_dir() {
  [ -z "$INSTANCE_DEFAULT" ] || return 0
  [ ! -d "$(sys_path "$1")" ] || return 0
  root_step sh -eu -c '
    dest=$1
    marker=$2
    prefix=$3
    parent=${dest%/*}
    mkdir -p "$parent"
    stage=$(mktemp -d "$parent/.nucleus-signer.XXXXXXXX")
    cleanup() { rm -rf "$stage"; }; trap cleanup EXIT
    printf "%s\n" "$prefix" > "$stage/$marker"
    chmod 0644 "$stage/$marker"
    chmod 0755 "$stage"
    [ ! -e "$dest" ]
    mv "$stage" "$dest"
  ' prepare-signer-dir "$1" "$INSTANCE_MARKER" "$INSTANCE_PREFIX"
}

# The ACL steps give the signer user what it needs to open tasks.db read-only:
# search (x) on each directory down to memory/, read on the database files.
acl_dirs() {
  local d="$ROOT/memory"
  while [ "$d" != "/" ] && [ -n "$d" ]; do
    echo "$d"
    [ -n "$WS_HOME" ] && [ "$d" = "$WS_HOME" ] && break
    d="$(dirname "$d")"
  done
}

# F-C: tasks.db-wal and -shm are created again by SQLite whenever a writer
# opens the database after the last one closed, so an ACL entry on them is
# lost. SQLite creates them with the database file's mode (verified on
# Linux with SQLite 3.53: a 0640 database gives 0640 -wal/-shm), and a new
# file takes the group of its folder when the folder is set-group-ID (Linux)
# or always (macOS). So memory/ gets the signer's group (and on Linux the
# set-group-ID bit) and tasks.db group read: the -wal and -shm made later
# are readable by the signer's group, and nothing else changes. Other new
# files in memory/ get the signer's group too, but keep the mode their
# creator asks for under its umask (no default ACL, which would replace the
# umask of every new file). After a restore of tasks.db (a new file) run
# this script again with --apply.
#   signer_group_access <"g+s" on Linux, "" on macOS>
signer_group_access() {
  local f
  root_step chgrp "$USER_NAME" "$ROOT/memory"
  [ -z "$1" ] || root_step chmod "$1" "$ROOT/memory"
  for f in "$TASKS_DB" "$TASKS_DB-wal" "$TASKS_DB-shm"; do
    if [ -e "$f" ] || [ "$APPLY" = 0 ]; then root_step chgrp "$USER_NAME" "$f"; fi
  done
  if [ -e "$TASKS_DB" ] || [ "$APPLY" = 0 ]; then root_step chmod g+r "$TASKS_DB"; fi
}

prepare_signer_dir "$STATE"

if [ "$OS" = Linux ]; then
  if getent passwd "$USER_NAME" >/dev/null 2>&1; then
    echo "user $USER_NAME exists"
  else
    root_step useradd --system --user-group --no-create-home --home-dir "$STATE" --shell /usr/sbin/nologin "$USER_NAME"
  fi
  # ADR-047 §6: a uid that a container on the host runs as would share this
  # user's file access; show the uid so it can be checked against them.
  echo "  check: the uid of $USER_NAME must not be one a container on this host runs as (getent passwd $USER_NAME)"
  prepare_signer_dir "$LIBDIR"
  root_step install -d -o root -g root -m 0755 "$LIBDIR"
  root_step install -o root -g root -m 0755 "$BINARY" "$LIBDIR/nucleus"
  prepare_signer_dir "$ETC"
  root_step install -d -o root -g "$USER_NAME" -m 0750 "$ETC"
  root_step install -o root -g "$USER_NAME" -m 0640 "$ROOT/nucleus.toml" "$ETC/nucleus.toml"
  install_signer_env "$USER_NAME"
  root_step install -d -o "$USER_NAME" -g "$USER_NAME" -m 0700 "$STATE"
  for d in $(acl_dirs); do root_step setfacl -m "u:$USER_NAME:x" "$d"; done
  for f in "$TASKS_DB" "$TASKS_DB-wal" "$TASKS_DB-shm"; do
    if [ -e "$f" ] || [ "$APPLY" = 0 ]; then root_step setfacl -m "u:$USER_NAME:r" "$f"; fi
  done
  signer_group_access "g+s"
  UNIT="$(basename "$SIGNER_UNIT")"
  if [ -n "$INSTANCE_DEFAULT" ]; then
    root_step install -o root -g root -m 0644 "$SCRIPT_DIR/nucleus-signer.service.example" "/etc/systemd/system/$UNIT"
    root_step sed -i "s|__SIGNER_USER__|$USER_NAME|g" "/etc/systemd/system/$UNIT"
  else
    MANIFEST="$(mktemp)"; TMPFILES+=("$MANIFEST"); render_manifest > "$MANIFEST"
    root_step install -o root -g root -m 0644 "$MANIFEST" "$SIGNER_UNIT"
  fi
  root_step systemctl daemon-reload
  if [ -n "$SUDO" ]; then
    KEYGEN="sudo -u $USER_NAME sh -c 'cd $ETC && exec $LIBDIR/nucleus node keygen'"
  else
    KEYGEN="runuser -u $USER_NAME -- sh -c 'cd $ETC && exec $LIBDIR/nucleus node keygen'"
  fi
  START="${SUDO:+sudo }systemctl enable --now $UNIT"
else
  # Reuse the reserved group ID if apply stopped between directory
  # service writes. Every user attribute is idempotent on retry.
  id_free="$(dscl . -read "/Groups/$USER_NAME" PrimaryGroupID 2>/dev/null | awk '$1 == "PrimaryGroupID:" { print $2 }' || true)"
  existing_uid="$(dscl . -read "/Users/$USER_NAME" UniqueID 2>/dev/null | awk '$1 == "UniqueID:" { print $2 }' || true)"
  if [ -n "$existing_uid" ] && [ "$existing_uid" != "$id_free" ]; then
    echo "refused: existing signer user $USER_NAME has UniqueID $existing_uid, but its group has PrimaryGroupID ${id_free:-missing}; repair the group to match the existing user before retrying" >&2
    exit 2
  fi
  if [ -z "$id_free" ]; then
    for i in $(seq 250 400); do
      if ! dscl . -search /Users UniqueID "$i" 2>/dev/null | grep -q . && ! dscl . -search /Groups PrimaryGroupID "$i" 2>/dev/null | grep -q .; then
        id_free="$i"; break
      fi
    done
    [ -n "$id_free" ] || { echo "no free system id in 250–400" >&2; exit 1; }
    root_step dscl . -create "/Groups/$USER_NAME" PrimaryGroupID "$id_free"
  fi
  root_step dscl . -create "/Users/$USER_NAME" UniqueID "$id_free"
  root_step dscl . -create "/Users/$USER_NAME" PrimaryGroupID "$id_free"
  root_step dscl . -create "/Users/$USER_NAME" UserShell /usr/bin/false
  root_step dscl . -create "/Users/$USER_NAME" NFSHomeDirectory /var/empty
  root_step dscl . -create "/Users/$USER_NAME" IsHidden 1
  prepare_signer_dir "$LIBDIR"
  root_step install -d -o root -g wheel -m 0755 "$LIBDIR"
  root_step install -o root -g wheel -m 0755 "$BINARY" "$LIBDIR/.nucleus.new"
  root_step mv -f "$LIBDIR/.nucleus.new" "$LIBDIR/nucleus"
  prepare_signer_dir "$ETC"
  root_step install -d -o root -g "$USER_NAME" -m 0750 "$ETC"
  root_step install -o root -g "$USER_NAME" -m 0640 "$ROOT/nucleus.toml" "$ETC/nucleus.toml"
  install_signer_env "$USER_NAME"
  root_step install -d -o "$USER_NAME" -g "$USER_NAME" -m 0700 "$STATE"
  root_step install -d -o "$USER_NAME" -g "$USER_NAME" -m 0755 "$(dirname "$SOCKET")"
  for d in $(acl_dirs); do root_step chmod +a "user:$USER_NAME allow search" "$d"; done
  for f in "$TASKS_DB" "$TASKS_DB-wal" "$TASKS_DB-shm"; do
    if [ -e "$f" ] || [ "$APPLY" = 0 ]; then root_step chmod +a "user:$USER_NAME allow read" "$f"; fi
  done
  signer_group_access ""
  MANIFEST="$(mktemp)"; TMPFILES+=("$MANIFEST"); render_manifest > "$MANIFEST"
  if [ "$APPLY" = 0 ]; then
    echo "would install $SIGNER_UNIT and, once it has a signing key, boot out any loaded system/$SIGNER_LABEL, wait for it to unload, bootstrap and verify it runs"
  else
    root_step install -o root -g wheel -m 0644 "$MANIFEST" "$SIGNER_UNIT"
    if ${SUDO:+sudo} test -f "$(sys_path "$KEY")" || ${SUDO:+sudo} launchctl print "system/$SIGNER_LABEL" >/dev/null 2>&1; then
      reload_signer
    else
      echo "signer not started yet: create its key and apply again with the settings below"
    fi
  fi
  KEYGEN="sudo -u $USER_NAME sh -c 'cd $ETC && exec $LIBDIR/nucleus node keygen'"
  START="# A subsequent --apply bootstraps the signer after key generation."
fi

cat <<EOF

Set in the workspace's nucleus.toml ([nodes]), then run this script again
with --apply so the signer's copy matches:
  signer_socket = "$SOCKET"
  signer_client_uid = $WS_UID
  signer_tasks_db = "$TASKS_DB"
  key_file = "$KEY"

Then, from your terminal$( [ -n "$SUDO" ] || echo " (as root)"):
  $KEYGEN        # prints the public key for each node's [[nodes.callers]]
  $START
EOF
[ "$APPLY" = 1 ] || echo "dry run: nothing changed"
