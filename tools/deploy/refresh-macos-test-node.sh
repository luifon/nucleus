#!/bin/bash
set -euo pipefail
usage() {
    echo "usage: refresh-macos-test-node.sh WORKSPACE USER PREFIX BINARY_SHA256 ARCHIVE ARCHIVE_SHA256"
}
if [ "${1:-}" = --help ]; then usage; exit 0; fi
[ "$#" = 6 ] || { usage >&2; exit 2; }
phase='run this script as root'
trap 'rc=$?; if [ "$rc" -ne 0 ]; then printf "REFRESH-FAILED: %s (exit %s)\n" "$phase" "$rc"; else printf "REFRESH-DONE\n"; fi' EXIT
[ "$(/usr/bin/id -u)" = 0 ]
[ "$(/usr/bin/uname -s)" = Darwin ]
case "$(/usr/bin/stat -f %N "${BASH_SOURCE[0]}")" in /private/var/root/*) ;; *) echo "use a checked copy under /private/var/root" >&2; exit 2 ;; esac
[ ! -L "${BASH_SOURCE[0]}" ]
[ "$(/usr/bin/stat -f %u:%OLp "${BASH_SOURCE[0]}")" = 0:500 ]

umask 077
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
export BASH_ENV=/dev/null
unset NUCLEUS_FAKE_UID NUCLEUS_FAKE_OS NUCLEUS_FAKE_SYSROOT NUCLEUS_FAKE_ROOT_UID
workspace=$1
workspace_user=$2
prefix=$3
binary_hash=$4
archive=$5
archive_hash=$6
[[ "$workspace" = /* && "$archive" = /* && "$prefix" != dev.nucleus ]]
for digest in "$binary_hash" "$archive_hash"; do [[ "$digest" =~ ^[a-f0-9]{64}$ ]]; done
sha256() { /usr/bin/shasum -a 256 "$1" | /usr/bin/awk '{print $1}'; }

phase='create the root-owned deployment directory'
deploy=$(/usr/bin/mktemp -d /private/var/root/nucleus-test-deploy.XXXXXXXX)
[ "$(/usr/bin/stat -f '%u:%OLp' "$deploy")" = 0:700 ]

phase='copy and verify the new generation binary'
/usr/bin/install -o root -g wheel -m 0755 "$workspace/target/release/nucleus" "$deploy/nucleus"
[ "$(sha256 "$deploy/nucleus")" = "$binary_hash" ]
/usr/bin/codesign --verify --strict "$deploy/nucleus"
identity=$(/usr/bin/codesign -d --verbose=4 "$deploy/nucleus" 2>&1)
printf '%s\n' "$identity" | /usr/bin/grep 'flags=.*(runtime)' >/dev/null
/usr/bin/codesign -d --entitlements :- "$deploy/nucleus" >"$deploy/entitlements" 2>/dev/null
if /usr/bin/grep -q com.apple.security.get-task-allow "$deploy/entitlements"; then
    echo "the staged binary permits debugger attachment" >&2
    exit 2
fi

phase='copy, verify and extract the new commit deploy scripts'
/usr/bin/install -o root -g wheel -m 0600 "$archive" "$deploy/deploy.tar"
[ "$(sha256 "$deploy/deploy.tar")" = "$archive_hash" ]
/usr/bin/tar -xof "$deploy/deploy.tar" -C "$deploy"
/bin/chmod -R go-w "$deploy/tools"
[ "$(/usr/bin/stat -f %u "$deploy/tools/deploy/install-node-binary.sh")" = 0 ]
[ "$(/usr/bin/stat -f %u "$deploy/tools/deploy/setup-signer-user.sh")" = 0 ]
printf 'Using root-owned deployment files in %s\n' "$deploy"

export TMPDIR="$deploy"
mktemp() {
    if [ "$#" -eq 0 ]; then
        /usr/bin/mktemp "$TMPDIR/installer.XXXXXXXX"
    else
        /usr/bin/mktemp "$@"
    fi
}
export -f mktemp
export NUCLEUS_WORKSPACE_ROOT="$workspace" NUCLEUS_LAUNCHD_PREFIX="$prefix" NUCLEUS_BIN="$deploy/nucleus"
. "$deploy/tools/deploy/instance-names.sh"
instance_names "$workspace" macos
[ "$INSTANCE_KIND" = test ] && [ "$INSTANCE_PREFIX" = "$prefix" ]

phase='install the root-owned test node binary and settings'
/bin/bash "$deploy/tools/deploy/install-node-binary.sh" --workspace-user "$workspace_user" --workspace-root "$workspace" --binary "$NUCLEUS_BIN" --apply

# The installer uses launchctl bootout, waits for the job to unload,
# then uses launchctl bootstrap with the newly installed plist.
phase='install and reload the root-owned test signer'
/bin/bash "$deploy/tools/deploy/setup-signer-user.sh" --workspace-user "$workspace_user" --workspace-root "$workspace" --binary "$NUCLEUS_BIN" --apply

phase='verify the two installed test binaries'
[ "$(sha256 "$NODE_LIB/nucleus")" = "$binary_hash" ]
[ "$(sha256 "$SIGNER_LIB/nucleus")" = "$binary_hash" ]

phase='verify that the test signer is running under its dedicated account'
state=$(/bin/launchctl print "system/$SIGNER_LABEL")
pid=$(printf '%s\n' "$state" | /usr/bin/awk '
    /^[[:space:]]*state = running$/ { running = 1 }
    /^[[:space:]]*pid = [1-9][0-9]*$/ { pid = $3 }
    END { if (!running || !pid) exit 1; print pid }
')
[ "$(/bin/ps -p "$pid" -o uid= | /usr/bin/awk '{print $1}')" = "$(/usr/bin/id -u "$SIGNER_USER")" ]
/bin/ps -p "$pid" -o user=,pid=,command=
inspector=$(/usr/bin/pgrep -P "$pid" -U "$(/usr/bin/id -u "$workspace_user")" -f "node-signer-inspect$")
[ "$(/bin/ps -p "$inspector" -o command=)" = "$SIGNER_LIB/nucleus node-signer-inspect" ]
