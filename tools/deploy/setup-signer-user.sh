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
# After a control-plane move (nucleus deploy move import) run it again with
# --apply: the import installs tasks.db as a new file (the import keeps the
# ACL of the file it replaced on Linux, but not on its -wal/-shm).
#
# Rollback: stop and remove the service, then `userdel <user>` (Linux) or
# `dscl . -delete /Users/<user>` (macOS); remove the directories listed in the
# plan. Nothing in the workspace is changed except ACL entries on the path to
# memory/tasks.db (removed with `setfacl -x u:<user>` / `chmod -a`).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OS="${NUCLEUS_FAKE_OS:-$(uname -s)}"
APPLY=0
BINARY=""
USER_NAME=""
WS_USER_ARG=""

while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --workspace|--workspace-root) ROOT="${2:?}"; shift ;;
    --workspace-user) WS_USER_ARG="${2:?}"; shift ;;
    --binary) BINARY="${2:?}"; shift ;;
    --user) USER_NAME="${2:?}"; shift ;;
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

# ADR-049: every machine-wide name comes from the instance prefix
# (NUCLEUS_LAUNCHD_PREFIX, tools/deploy/instance-names.sh). The default
# prefix gives the names below unchanged; another prefix replaces
# `nucleus-signer` with `<prefix>-signer` and `dev.nucleus.signer` with
# `<prefix>.signer`, in this script and in the rendered unit.
# shellcheck source=tools/deploy/instance-names.sh
. "$SCRIPT_DIR/instance-names.sh"
instance_names "$ROOT"
case "$OS" in
  Linux)
    USER_NAME="${USER_NAME:-$(echo nucleus-signer | sed "s|^nucleus|$UNIT_PREFIX|")}"
    LIBDIR="$(echo /usr/local/lib/nucleus-signer | rename_signer_names)"
    ETC="$(echo /etc/nucleus-signer | rename_signer_names)"
    STATE="$(echo /var/lib/nucleus-signer | rename_signer_names)"
    SOCKET="$(echo /run/nucleus-signer/signer.sock | rename_signer_names)"
    ;;
  Darwin)
    USER_NAME="${USER_NAME:-_$(echo "$UNIT_PREFIX" | tr -d -)signer}"
    LIBDIR="$(echo /usr/local/lib/nucleus-signer | rename_signer_names)"
    ETC="$(echo /usr/local/etc/nucleus-signer | rename_signer_names)"
    STATE="$(echo /var/db/nucleus-signer | rename_signer_names)"
    # Not inside STATE (0700): the workspace user must reach the socket.
    SOCKET="$(echo /var/db/nucleus-signer-run/signer.sock | rename_signer_names)"
    ;;
  *) echo "unsupported system: $OS" >&2; exit 2 ;;
esac
KEY="$STATE/node-key.pk8"
TASKS_DB="$ROOT/memory/tasks.db"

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

# The signer's .env holds only what `nucleus node signer` needs to load its
# settings (review M7), never a copy of the workspace's .env with every
# token in it. Written from stdin, so no copy lands anywhere else.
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
  printf '+ %sinstall -o root -g %s -m 0640 /dev/stdin %s   (only: %s)\n' "${SUDO:+sudo }" "$1" "$ETC/.env" "$SIGNER_ENV_KEYS"
  if [ "$APPLY" = 1 ]; then signer_env | ${SUDO:+sudo} install -o root -g "$1" -m 0640 /dev/stdin "$ETC/.env"; fi
}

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

if [ "$OS" = Linux ]; then
  if getent passwd "$USER_NAME" >/dev/null 2>&1; then
    echo "user $USER_NAME exists"
  else
    root_step useradd --system --user-group --no-create-home --home-dir "$STATE" --shell /usr/sbin/nologin "$USER_NAME"
  fi
  # ADR-047 §6: a uid that a container on the host runs as would share this
  # user's file access; show the uid so it can be checked against them.
  echo "  check: the uid of $USER_NAME must not be one a container on this host runs as (getent passwd $USER_NAME)"
  root_step install -d -o root -g root -m 0755 "$LIBDIR"
  root_step install -o root -g root -m 0755 "$BINARY" "$LIBDIR/nucleus"
  root_step install -d -o root -g "$USER_NAME" -m 0750 "$ETC"
  root_step install -o root -g "$USER_NAME" -m 0640 "$ROOT/nucleus.toml" "$ETC/nucleus.toml"
  install_signer_env "$USER_NAME"
  root_step install -d -o "$USER_NAME" -g "$USER_NAME" -m 0700 "$STATE"
  for d in $(acl_dirs); do root_step setfacl -m "u:$USER_NAME:x" "$d"; done
  for f in "$TASKS_DB" "$TASKS_DB-wal" "$TASKS_DB-shm"; do
    if [ -e "$f" ] || [ "$APPLY" = 0 ]; then root_step setfacl -m "u:$USER_NAME:r" "$f"; fi
  done
  UNIT="$(echo nucleus-signer | sed "s|^nucleus|$UNIT_PREFIX|").service"
  if [ -n "$INSTANCE_DEFAULT" ]; then
    root_step install -o root -g root -m 0644 "$SCRIPT_DIR/nucleus-signer.service.example" "/etc/systemd/system/$UNIT"
  else
    root_step sh -c "sed -e 's|nucleus-signer|$NAME_BASE-signer|g' '$SCRIPT_DIR/nucleus-signer.service.example' > '/etc/systemd/system/$UNIT' && chmod 0644 '/etc/systemd/system/$UNIT'"
  fi
  root_step sed -i "s|__SIGNER_USER__|$USER_NAME|g" "/etc/systemd/system/$UNIT"
  root_step systemctl daemon-reload
  if [ -n "$SUDO" ]; then
    KEYGEN="sudo -u $USER_NAME sh -c 'cd $ETC && exec $LIBDIR/nucleus node keygen'"
  else
    KEYGEN="runuser -u $USER_NAME -- sh -c 'cd $ETC && exec $LIBDIR/nucleus node keygen'"
  fi
  START="${SUDO:+sudo }systemctl enable --now $UNIT"
else
  if dscl . -read "/Users/$USER_NAME" >/dev/null 2>&1; then
    echo "user $USER_NAME exists"
  else
    # The first free id in the system range 200–400, used for the user and its group.
    id_free=""
    for i in $(seq 250 400); do
      if ! dscl . -search /Users UniqueID "$i" 2>/dev/null | grep -q . && ! dscl . -search /Groups PrimaryGroupID "$i" 2>/dev/null | grep -q .; then
        id_free="$i"; break
      fi
    done
    [ -n "$id_free" ] || { echo "no free system id in 250–400" >&2; exit 1; }
    root_step dscl . -create "/Groups/$USER_NAME" PrimaryGroupID "$id_free"
    root_step dscl . -create "/Users/$USER_NAME" UniqueID "$id_free"
    root_step dscl . -create "/Users/$USER_NAME" PrimaryGroupID "$id_free"
    root_step dscl . -create "/Users/$USER_NAME" UserShell /usr/bin/false
    root_step dscl . -create "/Users/$USER_NAME" NFSHomeDirectory /var/empty
    root_step dscl . -create "/Users/$USER_NAME" IsHidden 1
  fi
  root_step install -d -o root -g wheel -m 0755 "$LIBDIR"
  root_step install -o root -g wheel -m 0755 "$BINARY" "$LIBDIR/nucleus"
  root_step install -d -o root -g "$USER_NAME" -m 0750 "$ETC"
  root_step install -o root -g "$USER_NAME" -m 0640 "$ROOT/nucleus.toml" "$ETC/nucleus.toml"
  install_signer_env "$USER_NAME"
  root_step install -d -o "$USER_NAME" -g "$USER_NAME" -m 0700 "$STATE"
  root_step install -d -o "$USER_NAME" -g "$USER_NAME" -m 0755 "$(dirname "$SOCKET")"
  for d in $(acl_dirs); do root_step chmod +a "user:$USER_NAME allow search" "$d"; done
  for f in "$TASKS_DB" "$TASKS_DB-wal" "$TASKS_DB-shm"; do
    if [ -e "$f" ] || [ "$APPLY" = 0 ]; then root_step chmod +a "user:$USER_NAME allow read" "$f"; fi
  done
  LABEL="$(echo dev.nucleus.signer | rename_signer_names)"
  if [ -n "$INSTANCE_DEFAULT" ]; then
    root_step sh -c "sed 's|__SIGNER_USER__|$USER_NAME|g' '$SCRIPT_DIR/signer.plist.example' > /Library/LaunchDaemons/dev.nucleus.signer.plist"
  else
    root_step sh -c "sed -e 's|dev\.nucleus\.signer|$LABEL|g' -e 's|nucleus-signer|$NAME_BASE-signer|g' -e 's|__SIGNER_USER__|$USER_NAME|g' '$SCRIPT_DIR/signer.plist.example' > /Library/LaunchDaemons/$LABEL.plist"
  fi
  root_step chown root:wheel "/Library/LaunchDaemons/$LABEL.plist"
  KEYGEN="sudo -u $USER_NAME sh -c 'cd $ETC && exec $LIBDIR/nucleus node keygen'"
  START="${SUDO:+sudo }launchctl bootstrap system /Library/LaunchDaemons/$LABEL.plist"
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
