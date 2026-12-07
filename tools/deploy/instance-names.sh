# Resolve a deployment prefix and system paths through
# `nucleus instance names`. Source this file from install scripts.
#
# instance_names <workspace root> [linux|macos] sets INSTANCE_PREFIX,
# INSTANCE_DEFAULT (1 for dev.nucleus), and the unit name prefix.

# The file an install script writes into each folder it creates for a
# non-default prefix (instance_names::MARKER_FILE).
INSTANCE_MARKER=.nucleus-instance

_instance_live_defaults() {  # <os>
  INSTANCE_KIND=live INSTANCE_PREFIX=dev.nucleus INSTANCE_DEFAULT=1 NAME_BASE=nucleus UNIT_PREFIX=nucleus

}

instance_names() {  # <root> [os] [--skip-user-launch-agents]
  local root="$1" os="${2:-}" scope="${3:-}" bin out rc line k v prefix keys=0 errf
  if [ -z "$os" ]; then
    case "$(uname -s)" in Darwin) os=macos ;; *) os=linux ;; esac
  fi
  bin="${NUCLEUS_BIN:-$root/target/release/nucleus}"
  out="" rc=1
  errf="$(mktemp)" || return 1
  if [ -x "$bin" ]; then
    out="$("$bin" instance names --workspace-root "$root" --os "$os" --sysroot "${NUCLEUS_FAKE_SYSROOT:-/}" --home "$HOME" ${scope:+"$scope"} 2>"$errf" </dev/null)"
    rc=$?
  fi
  if [ "$rc" = 2 ]; then
    cat "$errf" >&2; rm -f "$errf"
    return 1
  fi
  rm -f "$errf"
  # An answer starts with KIND=; anything else (an older binary, or a
  # stand-in) is no answer.
  case "$out" in KIND=*) ;; *) out="" ;; esac
  if [ "$rc" != 0 ] || [ -z "$out" ]; then
    prefix="${NUCLEUS_LAUNCHD_PREFIX:-}"
    if [ -z "$prefix" ] && [ -f "$root/.env" ]; then
      prefix="$(sed -n 's/^\(export \)\{0,1\}NUCLEUS_LAUNCHD_PREFIX=//p' "$root/.env" | tail -1 | tr -d "\"'" | tr -d '[:space:]')"
    fi
    if { [ -z "$prefix" ] || [ "$prefix" = dev.nucleus ]; }; then
      _instance_live_defaults "$os"
      return 0
    fi
    echo "the instance's names come from the nucleus binary ($bin), which gave no answer; build it first (cargo build --release -p nucleus)" >&2
    return 1
  fi
  while IFS= read -r line; do
    k="${line%%=*}" v="${line#*=}"
    case "$v" in ""|*[!A-Za-z0-9._/-]*) echo "instance names: unexpected value for $k" >&2; return 1 ;; esac
    case "$k" in
      KIND) INSTANCE_KIND="$v" ;; PREFIX) INSTANCE_PREFIX="$v" ;; NAME_BASE) NAME_BASE="$v" ;; UNIT_PREFIX) UNIT_PREFIX="$v" ;;
      NODE_*|SIGNER_*|DECIDER_*) continue ;; # output from older binaries
      *) echo "instance names: unknown key $k" >&2; return 1 ;;
    esac
    keys=$((keys + 1))
  done <<< "$out"
  [ "$keys" = 4 ] || { echo "instance names: incomplete answer ($keys of 4 names)" >&2; return 1; }
  case "$INSTANCE_KIND" in live) ;; *) echo "instance names: unknown kind" >&2; return 1 ;; esac
  if [ "$INSTANCE_PREFIX" = dev.nucleus ]; then INSTANCE_DEFAULT=1; else INSTANCE_DEFAULT=""; fi
  return 0
}

# A file or folder under the machine's root (the tests use a scratch root,
# NUCLEUS_FAKE_SYSROOT; the printed steps always name the real path).
sys_path() { printf '%s%s' "${NUCLEUS_FAKE_SYSROOT:-}" "$1"; }

# GNU stat first: BSD stat refuses -c (the same helpers as
# tools/broker/deploy-logins-dashboard.sh).
owner_of() { stat -c '%u' "$1" 2>/dev/null || stat -f '%u' "$1"; }

# A destination a root step writes to (P2-02): refused when it, or a folder
# above it up to the system folder it is created in, is a symbolic link, when
# it exists and is owned by neither root nor <owner uid>, and (for a
# non-default prefix) when an existing folder lacks this prefix's marker.
#   check_dest <path> <dir|file> [owner uid]
check_dest() {
  local p="$1" kind="$2" owner="${3:-0}" marker_sudo="${4:-}" real up marker
  real="$(sys_path "$p")"
  # Every component below the top-level system folder (/etc, /var, /usr …,
  # which are links on macOS: /etc → private/etc) must not be a link.
  up="$p"
  while [ "$(dirname "$up")" != / ] && [ -n "$up" ] && [ "$up" != / ]; do
    if [ -L "$(sys_path "$up")" ]; then echo "refused: $(sys_path "$up") is a symbolic link; not followed (remove it, then run this again)" >&2; return 1; fi
    up="$(dirname "$up")"
  done
  [ -e "$real" ] || return 0
  case "$kind" in
    dir|runtime) [ -d "$real" ] || { echo "refused: $real exists and is not a folder" >&2; return 1; } ;;
    file) [ -f "$real" ] || { echo "refused: $real exists and is not a regular file" >&2; return 1; } ;;
  esac
  local o; o="$(owner_of "$real")"
  if [ "$o" != 0 ] && [ "$o" != "$owner" ] && [ -z "${NUCLEUS_FAKE_SYSROOT:-}" ]; then
    echo "refused: $real is owned by uid $o, not by root; not adopted" >&2; return 1
  fi
  if [ "$kind" = dir ] && [ -z "$INSTANCE_DEFAULT" ]; then
    marker="$($marker_sudo sh -c '[ -f "$1" ] && [ ! -L "$1" ] && cat "$1"' marker "$real/$INSTANCE_MARKER")"
    [ "$marker" = "$INSTANCE_PREFIX" ] \
      || { echo "refused: $real exists and was not created for the prefix $INSTANCE_PREFIX (no $INSTANCE_MARKER)" >&2; return 1; }
  fi
  return 0
}

# Copy a job template and append its instance marker.
render_instance_job() {
  cat
  if [ "$1" = plist ]; then echo "<!-- nucleus-instance: $INSTANCE_PREFIX -->"; else echo "# nucleus-instance: $INSTANCE_PREFIX"; fi
}

# True when an installed unit or plist was installed for this instance's
# prefix: the default prefix accepts the file as before; any other prefix
# needs exactly its marker line (pruning never matches across prefixes).
installed_for_this_instance() {
  [ -n "$INSTANCE_DEFAULT" ] && return 0
  [ -f "$1" ] && [ ! -L "$1" ] && grep -qxF -e "# nucleus-instance: $INSTANCE_PREFIX" -e "<!-- nucleus-instance: $INSTANCE_PREFIX -->" "$1"
}

# True when <path> is <folder> or inside it, after the deepest existing
# ancestor of <path> is resolved (pwd -P); false for a <path> that is a
# symbolic link itself.
# A file root runs, copies or trusts (review H3, M7): prints its resolved
# path (use that path, not the given one), or refuses with the reason. The
# file and every folder above it up to / must be owned by root and not
# writable by group or others; a world-writable folder above is accepted
# only with the sticky bit (/tmp: nobody can replace another user's entry).
# With an ACL the group bits are its mask, which bounds every named entry.
# The tests (NUCLEUS_FAKE_SYSROOT) name the uid that stands for root in
# NUCLEUS_FAKE_ROOT_UID; root itself is always accepted.
#   trusted_path <path> <what it is>
trusted_path() {
  local p="$1" what="$2" real d o m fake=""
  [ -z "${NUCLEUS_FAKE_SYSROOT:-}" ] || fake="${NUCLEUS_FAKE_ROOT_UID:-}"
  real="$(readlink -f -- "$p" 2>/dev/null)" && [ -e "$real" ] \
    || { echo "refused: $what $p does not exist" >&2; return 1; }
  d="$real"
  while :; do
    o="$(stat -c %u -- "$d")" m="$(stat -c %a -- "$d")"
    if [ "$o" != 0 ] && [ "$o" != "$fake" ]; then
      echo "refused: $what $p: $d is owned by uid $o, not by root. Root runs it: use a root-owned copy (tools/deploy/README.md)" >&2
      return 1
    fi
    if [ $((8#$m & 022)) != 0 ] && ! { [ "$d" != "$real" ] && [ $((8#$m & 01000)) != 0 ]; }; then
      echo "refused: $what $p: $d is writable by its group or by others (mode $m). Root runs it: use a root-owned copy (tools/deploy/README.md)" >&2
      return 1
    fi
    [ "$d" != / ] || break
    d="$(dirname "$d")"
  done
  printf '%s' "$real"
}

# The SHA-256 of a file, for a pinned binary (--caddy-sha256).
sha256_of() { sha256sum -- "$1" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 -- "$1" | cut -d' ' -f1; }
