#!/usr/bin/env bash
# Install the homelab network watchdog as a systemd system service. Run it
# as root on the Linux host, from a copy of tools/netwatch (nothing else of
# the repository is needed). It is a DRY RUN unless
# --apply is given: it prints every command it would run.
#
# What it installs:
#   /usr/local/lib/nucleus-netwatch/netwatch.py     root-owned copy of the script
#   /etc/nucleus-netwatch/netwatch.toml             from netwatch.toml.example,
#                                                   only when missing (kept otherwise)
#   /var/log/nucleus-netwatch/                      root:<reader group> 2750; the
#                                                   events log inside is 0640
#   /etc/systemd/system/nucleus-netwatch.service    the unit; enabled and started
#                                                   (restarted when it was running,
#                                                   so an upgrade takes effect)
#   /var/lib/nucleus-netwatch/state.json            created by the service itself
#                                                   (StateDirectory)
#
# Overwrites: an existing script or unit is replaced; the plan says so for
# each, with the SHA-256 of the installed and the new file and a diff. The
# sources are copied first to a private temporary directory, hashed there and
# installed from there, so what is installed is what the plan shows. If
# the source directory is writable by a user other than root, read the
# diff before --apply. The config is checked in the dry run too.
#
# The service runs as root: NetworkManager authorizes root's nmcli calls
# without a polkit rule, and no other user needs sudo for anything. Members
# of the reader group (any existing group except root, for example the
# primary group of the user who reads the log) read the log; they cannot
# write it.
#
# Usage (as root):
#   tools/netwatch/install.sh --reader-group <group>            # dry run
#   tools/netwatch/install.sh --reader-group <group> --apply
#
# After --apply: `systemctl status nucleus-netwatch` and
#   python3 -I /usr/local/lib/nucleus-netwatch/netwatch.py \
#     --config /etc/nucleus-netwatch/netwatch.toml --status
# (read-only) shows the candidate connections in switch order.
#
# Rollback: systemctl disable --now nucleus-netwatch.service; remove the unit
# file, /usr/local/lib/nucleus-netwatch and /etc/nucleus-netwatch;
# systemctl daemon-reload. The log directory may stay.
#
# NUCLEUS_FAKE_UID and NUCLEUS_NETWATCH_DESTDIR are for the tests only.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APPLY=0
GROUP=""

while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --reader-group) GROUP="${2:?}"; shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

[ "$(uname -s)" = Linux ] || { echo "the network watchdog is for the Linux homelab only" >&2; exit 2; }
[ -n "$GROUP" ] || { echo "name the group that may read the log: --reader-group <group>" >&2; exit 2; }
[ "$GROUP" != root ] || { echo "the reader group cannot be root" >&2; exit 2; }
getent group "$GROUP" >/dev/null 2>&1 || { echo "no group $GROUP on this machine" >&2; exit 2; }
RUN_UID="${NUCLEUS_FAKE_UID:-$(id -u)}"
if [ "$APPLY" = 1 ] && [ "$RUN_UID" != 0 ]; then
  echo "--apply needs root (a system service); run it from a root shell" >&2; exit 2
fi

D="${NUCLEUS_NETWATCH_DESTDIR:-}"
PY=/usr/bin/python3
LIB="$D/usr/local/lib/nucleus-netwatch"
ETC="$D/etc/nucleus-netwatch"
LOGDIR="$D/var/log/nucleus-netwatch"
UNIT="$D/etc/systemd/system/nucleus-netwatch.service"

"$PY" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' \
  || { echo "$PY is older than 3.11 (tomllib is needed)" >&2; exit 2; }
[ -x /usr/bin/nmcli ] || echo "note: /usr/bin/nmcli is missing; set nmcli in $ETC/netwatch.toml"

step() {
  printf '+ %s\n' "$*"
  if [ "$APPLY" = 1 ]; then "$@"; fi
}

sha() { sha256sum "$1" | cut -d' ' -f1; }

# Private copy of the sources: hashed and installed from here.
STAGE="$(mktemp -d "${TMPDIR:-/tmp}/nucleus-netwatch-install.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT
chmod 0700 "$STAGE"
for f in netwatch.py netwatch.toml.example nucleus-netwatch.service.example; do
  cp -- "$SCRIPT_DIR/$f" "$STAGE/$f"
done

# The config that will be used: the existing one, else the example. Checked
# with the new script before anything is changed, in the dry run as well.
if [ -e "$ETC/netwatch.toml" ]; then CFG="$ETC/netwatch.toml"; else CFG="$STAGE/netwatch.toml.example"; fi
if ! "$PY" -I "$STAGE/netwatch.py" --config "$CFG" --check-config; then
  echo "the config $CFG is not valid for the new script; fix it first" >&2; exit 2
fi

# plan_file <source in STAGE> <dest>: say whether dest is new, unchanged or replaced.
plan_file() {
  local src="$1" dest="$2"
  if [ -L "$dest" ] || { [ -e "$dest" ] && [ ! -f "$dest" ]; }; then
    echo "$dest exists and is not a regular file; remove it first" >&2; exit 2
  fi
  if [ ! -e "$dest" ]; then
    echo "  $dest: new (sha256 $(sha "$src"))"
  elif cmp -s "$src" "$dest"; then
    echo "  $dest: exists, unchanged (sha256 $(sha "$src"))"
  else
    echo "  $dest: exists: REPLACED"
    echo "    installed sha256 $(sha "$dest")"
    echo "    new       sha256 $(sha "$src")"
    diff -u "$dest" "$src" | sed -n '1,200s/^/    /p' || true
  fi
}

echo "network watchdog install — $( [ "$APPLY" = 1 ] && echo APPLY || echo 'dry run: nothing is changed' )"
echo "  script:  $LIB/netwatch.py"
echo "  config:  $ETC/netwatch.toml"
echo "  log:     $LOGDIR/events.jsonl (readable by group $GROUP)"
echo "  unit:    $UNIT"
echo
echo "files:"
plan_file "$STAGE/netwatch.py" "$LIB/netwatch.py"
plan_file "$STAGE/nucleus-netwatch.service.example" "$UNIT"
if [ -e "$ETC/netwatch.toml" ]; then
  echo "  $ETC/netwatch.toml: exists: kept (checked: config ok)"
else
  echo "  $ETC/netwatch.toml: new, from the example (sha256 $(sha "$STAGE/netwatch.toml.example"))"
fi
if systemctl is-active --quiet nucleus-netwatch.service 2>/dev/null; then RUNNING=1; else RUNNING=0; fi
[ "$RUNNING" = 1 ] && echo "  nucleus-netwatch.service is running: it is restarted to load the new files"
echo

step install -d -o root -g root -m 0755 "$LIB"
step install -o root -g root -m 0644 "$STAGE/netwatch.py" "$LIB/netwatch.py"
step install -d -o root -g root -m 0755 "$ETC"
if [ ! -e "$ETC/netwatch.toml" ]; then
  step install -o root -g root -m 0644 "$STAGE/netwatch.toml.example" "$ETC/netwatch.toml"
fi
step "$PY" -I "$LIB/netwatch.py" --config "$ETC/netwatch.toml" --check-config
if [ -L "$LOGDIR" ] || { [ -e "$LOGDIR" ] && [ ! -d "$LOGDIR" ]; }; then
  echo "$LOGDIR is not a directory; remove it first" >&2; exit 2
fi
step install -d -o root -g "$GROUP" -m 2750 "$LOGDIR"
if [ -L "$LOGDIR/events.jsonl" ] || { [ -e "$LOGDIR/events.jsonl" ] && [ ! -f "$LOGDIR/events.jsonl" ]; }; then
  echo "$LOGDIR/events.jsonl is not a regular file (a symlink?); remove it first" >&2; exit 2
fi
if [ -e "$LOGDIR/events.jsonl" ]; then
  step chown -h root:"$GROUP" "$LOGDIR/events.jsonl"
  step chmod 0640 "$LOGDIR/events.jsonl"
fi
step install -d -o root -g root -m 0755 "$(dirname "$UNIT")"
step install -o root -g root -m 0644 "$STAGE/nucleus-netwatch.service.example" "$UNIT"
step systemctl daemon-reload
step systemctl enable nucleus-netwatch.service
if [ "$RUNNING" = 1 ]; then
  step systemctl restart nucleus-netwatch.service
else
  step systemctl start nucleus-netwatch.service
fi

echo
if [ "$APPLY" = 1 ]; then
  echo "installed; check: systemctl status nucleus-netwatch.service"
else
  echo "dry run only; rerun with --apply as root"
fi
