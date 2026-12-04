# Machine-wide names of an instance (ADR-049 §6 step 2), for the install
# scripts. Source it; do not run it.
#
# The names and the rule for a test instance's prefix live in one place, the
# Rust code (core/src/instance_names.rs), reached through
# `nucleus instance names`. This file only asks it and checks the answer.
#
# instance_names <workspace root> [linux|macos] sets
#   INSTANCE_KIND     test or live
#   INSTANCE_PREFIX   NUCLEUS_LAUNCHD_PREFIX, dev.nucleus for the live default
#   INSTANCE_DEFAULT  1 for the default prefix, else empty
#   NAME_BASE UNIT_PREFIX NODE_LIB NODE_ETC NODE_USER_UNIT NODE_LABEL
#   SIGNER_USER SIGNER_LIB SIGNER_ETC SIGNER_STATE SIGNER_SOCKET SIGNER_KEY
#   SIGNER_UNIT SIGNER_LABEL DECIDER_BASE DECIDER_UNIT DECIDER_CERT_STATUS
# and returns 1, with the reason on stderr, when the names are refused (a
# test instance with a missing or invalid prefix, or names that exist on the
# machine without its install marker). It never falls back to the live names
# for a test instance.
#
# The binary is $NUCLEUS_BIN, else <root>/target/release/nucleus. Only when it
# gives no answer (not built yet, or older than this file), and the
# workspace's nucleus.toml cannot mark a test instance (it does not contain
# the word `instance`) and the prefix is unset or the default, are the live
# names used without it.

# The file an install script writes into each folder it creates for a
# non-default prefix (instance_names::MARKER_FILE).
INSTANCE_MARKER=.nucleus-instance

_instance_live_defaults() {  # <os>
  INSTANCE_KIND=live INSTANCE_PREFIX=dev.nucleus INSTANCE_DEFAULT=1 NAME_BASE=nucleus UNIT_PREFIX=nucleus
  NODE_LIB=/usr/local/lib/nucleus-node NODE_ETC=/etc/nucleus-node NODE_USER_UNIT=nucleus-node.service NODE_LABEL=dev.nucleus.node
  SIGNER_LIB=/usr/local/lib/nucleus-signer SIGNER_LABEL=dev.nucleus.signer
  if [ "$1" = macos ]; then
    SIGNER_USER=_nucleussigner SIGNER_ETC=/usr/local/etc/nucleus-signer SIGNER_STATE=/var/db/nucleus-signer
    SIGNER_SOCKET=/var/db/nucleus-signer-run/signer.sock SIGNER_UNIT=/Library/LaunchDaemons/dev.nucleus.signer.plist
  else
    SIGNER_USER=nucleus-signer SIGNER_ETC=/etc/nucleus-signer SIGNER_STATE=/var/lib/nucleus-signer
    SIGNER_SOCKET=/run/nucleus-signer/signer.sock SIGNER_UNIT=/etc/systemd/system/nucleus-signer.service
  fi
  SIGNER_KEY="$SIGNER_STATE/node-key.pk8"
  DECIDER_BASE=nucleus-decider DECIDER_UNIT=nucleus-decider
  DECIDER_CERT_STATUS=/var/lib/nucleus-decider-cert/status/status.json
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
    if { [ -z "$prefix" ] || [ "$prefix" = dev.nucleus ]; } && ! { [ -e "$root/nucleus.toml" ] && grep -q instance "$root/nucleus.toml" 2>/dev/null; }; then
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
      NODE_LIB) NODE_LIB="$v" ;; NODE_ETC) NODE_ETC="$v" ;; NODE_USER_UNIT) NODE_USER_UNIT="$v" ;; NODE_LABEL) NODE_LABEL="$v" ;;
      SIGNER_USER) SIGNER_USER="$v" ;; SIGNER_LIB) SIGNER_LIB="$v" ;; SIGNER_ETC) SIGNER_ETC="$v" ;; SIGNER_STATE) SIGNER_STATE="$v" ;;
      SIGNER_SOCKET) SIGNER_SOCKET="$v" ;; SIGNER_KEY) SIGNER_KEY="$v" ;; SIGNER_UNIT) SIGNER_UNIT="$v" ;; SIGNER_LABEL) SIGNER_LABEL="$v" ;;
      DECIDER_BASE) DECIDER_BASE="$v" ;; DECIDER_UNIT) DECIDER_UNIT="$v" ;; DECIDER_CERT_STATUS) DECIDER_CERT_STATUS="$v" ;;
      *) echo "instance names: unknown key $k" >&2; return 1 ;;
    esac
    keys=$((keys + 1))
  done <<< "$out"
  [ "$keys" = 19 ] || { echo "instance names: incomplete answer ($keys of 19 names)" >&2; return 1; }
  case "$INSTANCE_KIND" in test|live) ;; *) echo "instance names: unknown kind" >&2; return 1 ;; esac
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

# P2-08: one signer per workspace OS user and kind. Refused when a signer of
# the other kind (live default names, or a folder with another prefix's
# marker) is installed whose configuration names the same workspace uid, or
# whose configuration cannot be read.
#   check_other_kind_signer <workspace uid> <os>
check_other_kind_signer() {
  local uid="$1" os="$2" base d f marker c
  case "$os" in macos) base=/usr/local/etc ;; *) base=/etc ;; esac
  for d in "$(sys_path "$base")"/*-signer; do
    [ -d "$d" ] || continue
    f="$d/nucleus.toml"
    marker=""
    [ -f "$d/$INSTANCE_MARKER" ] && marker="$(cat "$d/$INSTANCE_MARKER" 2>/dev/null)"
    if [ -n "$INSTANCE_DEFAULT" ]; then
      [ -n "$marker" ] || continue                 # the live signer itself
    else
      [ "$(basename "$d")" = nucleus-signer ] || [ -n "$marker" ] || continue
      [ "$marker" = "$INSTANCE_PREFIX" ] && continue
    fi
    if [ -r "$f" ]; then
      c="$(sed -n 's/^[[:space:]]*signer_client_uid[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$f" | tail -1)"
      [ -n "$c" ] && [ "$c" != "$uid" ] && continue
    fi
    local what="the live instance's signer"
    [ -n "$marker" ] && what="the signer of the test instance $marker"
    [ -r "$f" ] || what="$what (its configuration cannot be read)"
    echo "refused: one signer per workspace OS user (P2-08): $what is installed at $d for this workspace user. Each instance, live or test, needs its own OS user: use a separate OS user for this instance, or remove that signer first." >&2
    return 1
  done
  return 0
}

# stdin → stdout: a job template rendered with this instance's node paths
# and, for a non-default prefix, its install marker line (`#` for a systemd
# unit, an XML comment for a plist). The default prefix changes nothing.
#   render_instance_job <systemd|plist>
render_instance_job() {
  if [ -n "$INSTANCE_DEFAULT" ]; then
    cat
  else
    sed -e "s|/usr/local/lib/nucleus-node|$NODE_LIB|g" -e "s|/etc/nucleus-node|$NODE_ETC|g"
  fi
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
path_inside() {  # <path> <folder>
  local p="$1" f="$2" up rest="" real
  [ -L "$p" ] && return 1
  f="$(cd "$f" 2>/dev/null && pwd -P)" || return 1
  up="$p"
  while [ ! -d "$up" ]; do rest="/$(basename "$up")$rest"; up="$(dirname "$up")"; done
  real="$(cd "$up" && pwd -P)$rest"
  case "$real" in "$f"|"$f"/*) return 0 ;; *) return 1 ;; esac
}

# P2-04: the installers that write a Claude settings file, a hook or a hook
# configuration. In a test instance they write only into the instance's own
# Claude folder, <workspace>/claude-config (the CLAUDE_CONFIG_DIR of its
# sessions), and refuse any other destination; a script run from a checkout
# of the other kind than the workspace it resolves is refused. Sets
# INSTANCE_CLAUDE_HOME to that folder in a test instance, to "" otherwise.
#   instance_claude_home <workspace> <checkout of the script>
instance_claude_home() {
  local ws="$1" checkout="$2" ws_kind
  INSTANCE_CLAUDE_HOME=""
  instance_names "$ws" "" --skip-user-launch-agents || return 1
  ws_kind="$INSTANCE_KIND"
  if [ -e "$checkout/nucleus.toml" ] && [ "$checkout" != "$ws" ]; then
    instance_names "$checkout" "" --skip-user-launch-agents || return 1
    if [ "$INSTANCE_KIND" != "$ws_kind" ]; then
      echo "refused: this script's checkout $checkout is a $INSTANCE_KIND instance and the workspace $ws a $ws_kind one" >&2
      return 1
    fi
    instance_names "$ws" "" --skip-user-launch-agents || return 1
  fi
  if [ "$ws_kind" = test ]; then
    INSTANCE_CLAUDE_HOME="$ws/claude-config"
    if [ -L "$INSTANCE_CLAUDE_HOME" ]; then
      echo "refused: $INSTANCE_CLAUDE_HOME is a symbolic link" >&2
      return 1
    fi
  fi
  return 0
}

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
      echo "refused: $what $p: $d is owned by uid $o, not by root. Root runs it: use a root-owned copy (tools/deploy/README.md, The decider)" >&2
      return 1
    fi
    if [ $((8#$m & 022)) != 0 ] && ! { [ "$d" != "$real" ] && [ $((8#$m & 01000)) != 0 ]; }; then
      echo "refused: $what $p: $d is writable by its group or by others (mode $m). Root runs it: use a root-owned copy (tools/deploy/README.md, The decider)" >&2
      return 1
    fi
    [ "$d" != / ] || break
    d="$(dirname "$d")"
  done
  printf '%s' "$real"
}

# The SHA-256 of a file, for a pinned binary (--caddy-sha256).
sha256_of() { sha256sum -- "$1" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 -- "$1" | cut -d' ' -f1; }
