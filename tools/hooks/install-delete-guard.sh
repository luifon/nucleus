#!/usr/bin/env bash
# Install the delete guard (ADR-041 layer 1): copy the hook wrapper and the
# guard binary to a per-user folder that does not depend on a checkout, add
# the hook to the user-level Claude Code settings file, and write the
# machine's guard configuration if it has none.
#
# Usage:
#   tools/hooks/install-delete-guard.sh [--settings FILE] [--config FILE]
#        [--dest DIR] [--binary FILE] [--nucleus-root DIR]
#        [--protect DIR]... [--allow DIR]...
#   tools/hooks/install-delete-guard.sh --uninstall [--settings FILE]
#
#   --settings FILE  the settings file (default ~/.claude/settings.json). A
#                    symlink is followed: the file it points to is changed.
#   --config FILE    the guard configuration (default
#                    ~/.config/nucleus/delete-guard.toml); written only when
#                    it does not exist
#   --dest DIR       where the wrapper and the binary are copied (default
#                    ~/.local/share/nucleus/hooks)
#   --binary FILE    the guard binary to copy (default
#                    target/release/delete-guard of this checkout; build it
#                    with `cargo build --release -p delete-guard`)
#   --nucleus-root DIR  the Nucleus checkout whose memory/ folder is allowed
#                    (default $NUCLEUS_WORKSPACE_ROOT, else the main checkout
#                    of this repository, never a worktree)
#   --protect DIR    a top-level folder no delete may remove without the
#                    operator (the vault root, the repositories folder). The
#                    home folder is always protected. Repeatable.
#   --allow DIR      a folder where deletes need no operator, besides the
#                    working folder and /tmp. Repeatable.
#   --approvals-program FILE  the nucleus binary the guard runs as
#                    `approvals request --kind delete` for a delete that
#                    needs the operator (ADR-040; default
#                    DEST/nucleus-approvals, the copy
#                    tools/hooks/install-approvals-hook.sh installs). The
#                    workspace it runs in is the --nucleus-root folder.
#   --uninstall      remove the hook entry; the copied files and the
#                    configuration stay.
#
# The settings entry runs the copied wrapper through a guard that refuses
# every Bash command (exit 2) when the wrapper is missing, has
# "onFailure": "block" (a hook that fails or times out blocks the command;
# Claude Code 2.1.295 or later) and a 60-second timeout. Running the
# installer again replaces an earlier delete-guard entry instead of adding a
# second one. The settings file is changed under a lock, through a temporary
# file and a rename, only if nobody changed it since it was read; a file that
# is not valid JSON is not changed.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd "$here/../.." && pwd -P)"
wrapper_src="$here/delete-guard.sh"

settings="$HOME/.claude/settings.json"
config="$HOME/.config/nucleus/delete-guard.toml"
dest="$HOME/.local/share/nucleus/hooks"
binary="$repo/target/release/delete-guard"
nucleus_root=""
approvals_program=""
protect=()
allow=()
uninstall=0
settings_set="" config_set="" dest_set=""

die() { echo "install-delete-guard: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --settings) [ $# -ge 2 ] || die "--settings needs a file"; settings="$2"; settings_set=1; shift 2 ;;
    --config) [ $# -ge 2 ] || die "--config needs a file"; config="$2"; config_set=1; shift 2 ;;
    --dest) [ $# -ge 2 ] || die "--dest needs a folder"; dest="$2"; dest_set=1; shift 2 ;;
    --binary) [ $# -ge 2 ] || die "--binary needs a file"; binary="$2"; shift 2 ;;
    --nucleus-root) [ $# -ge 2 ] || die "--nucleus-root needs a folder"; nucleus_root="$2"; shift 2 ;;
    --approvals-program) [ $# -ge 2 ] || die "--approvals-program needs a file"; approvals_program="$2"; shift 2 ;;
    --protect) [ $# -ge 2 ] || die "--protect needs a folder"; protect+=("$2"); shift 2 ;;
    --allow) [ $# -ge 2 ] || die "--allow needs a folder"; allow+=("$2"); shift 2 ;;
    --uninstall) uninstall=1; shift ;;
    -h|--help) sed -n '2,41p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

command -v jq >/dev/null || die "jq is required"

case "$dest" in /*) ;; *) die "--dest must be an absolute path: $dest" ;; esac
for d in "${protect[@]+"${protect[@]}"}" "${allow[@]+"${allow[@]}"}" ${nucleus_root:+"$nucleus_root"}; do
  case "$d" in /*) ;; *) die "folders must be absolute paths: $d" ;; esac
done

if [ "$uninstall" -eq 0 ]; then
  [ -x "$wrapper_src" ] || die "$wrapper_src is missing or not executable"
  [ -x "$binary" ] || die "the guard binary $binary is missing; build it with: cargo build --release -p delete-guard"
fi

# The main checkout, never a worktree: its memory/ folder is the one the bots
# write.
if [ -z "$nucleus_root" ]; then
  if [ -n "${NUCLEUS_WORKSPACE_ROOT:-}" ]; then
    nucleus_root="$NUCLEUS_WORKSPACE_ROOT"
  elif common="$(git -C "$repo" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)"; then
    nucleus_root="$(dirname "$common")"
  else
    nucleus_root="$repo"
  fi
fi
allow=("$nucleus_root/memory" "${allow[@]+"${allow[@]}"}")

# ADR-049 package 2 fix round, P2-04: a test instance's guard goes only into
# its own Claude folder, never into ~/.claude or the shared hook folder.
# shellcheck source=tools/deploy/instance-names.sh
. "$repo/tools/deploy/instance-names.sh"
instance_claude_home "$nucleus_root" "$repo" || die "the workspace's instance is refused (see above); nothing changed"
if [ -n "$INSTANCE_CLAUDE_HOME" ]; then
  [ -n "$settings_set" ] || settings="$INSTANCE_CLAUDE_HOME/settings.json"
  [ -n "$config_set" ] || config="$INSTANCE_CLAUDE_HOME/delete-guard.toml"
  [ -n "$dest_set" ] || dest="$INSTANCE_CLAUDE_HOME/hooks"
  mkdir -p "$INSTANCE_CLAUDE_HOME"
  for p in "$settings" "$config" "$dest"; do
    path_inside "$p" "$INSTANCE_CLAUDE_HOME" || die "a test instance installs the guard only into $INSTANCE_CLAUDE_HOME; $p is outside it (or a symbolic link); nothing changed"
  done
  if [ -n "$approvals_program" ]; then
    path_inside "$approvals_program" "$nucleus_root" || die "the test guard's approval binary must stay in $nucleus_root"
  fi
fi

# SHA-256 of standard input: shasum (macOS, Perl on Linux) or GNU sha256sum.
sum256() { if command -v shasum >/dev/null 2>&1; then shasum -a 256; else sha256sum; fi; }

sq() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

wrapper="$dest/delete-guard.sh"
guard_state=""
if [ -n "$INSTANCE_CLAUDE_HOME" ]; then
  guard_state="$INSTANCE_CLAUDE_HOME/delete-guard-state"
  path_inside "$guard_state" "$INSTANCE_CLAUDE_HOME" || die "the test guard state points outside the instance"
  for file in "$wrapper" "$dest/delete-guard"; do
    [ ! -L "$file" ] || die "the test guard destination is a symbolic link: $file"
  done
fi
# The command Claude Code runs. When the wrapper is missing it refuses.
hook_cmd="[ -x $(sq "$wrapper") ] && exec $(sq "$wrapper"); echo $(sq "Delete guard (ADR-041): $wrapper is missing, so no Bash command can be checked; the command has not run. Run tools/hooks/install-delete-guard.sh again.") >&2; exit 2"

# --- copied files ------------------------------------------------------------

if [ "$uninstall" -eq 0 ]; then
  mkdir -p "$dest"
  for pair in "$binary:delete-guard" "$wrapper_src:delete-guard.sh"; do
    src="${pair%:*}"; name="${pair##*:}"
    tmp="$(mktemp "$dest/.$name.XXXXXX")"
    if [ "$name" = delete-guard.sh ] && [ -n "$guard_state" ]; then
      {
        IFS= read -r shebang
        printf '%s\n' "$shebang"
        printf 'export NUCLEUS_DELETE_GUARD_CONFIG=%s\n' "$(sq "$config")"
        printf 'export NUCLEUS_DELETE_GUARD_STATE=%s\n' "$(sq "$guard_state")"
        cat
      } < "$src" > "$tmp"
    else
      cp "$src" "$tmp"
    fi
    chmod 755 "$tmp"
    mv -f "$tmp" "$dest/$name"
  done
  echo "files: copied the wrapper and the binary to $dest"
fi

# --- settings file ---------------------------------------------------------

# A symlinked settings file (dotfiles setups): change the file it points to.
hops=0
while [ -L "$settings" ]; do
  target="$(readlink "$settings")"
  case "$target" in /*) ;; *) target="$(cd "$(dirname "$settings")" && pwd -P)/$target" ;; esac
  settings="$target"
  hops=$((hops + 1))
  [ "$hops" -lt 20 ] || die "too many symlinks at the settings file"
done

if [ -e "$settings" ]; then
  jq -e 'type == "object"' "$settings" >/dev/null 2>&1 \
    || die "$settings is not a JSON object; not changed"
else
  [ "$uninstall" -eq 1 ] && { echo "no settings file at $settings; nothing to remove"; exit 0; }
  mkdir -p "$(dirname "$settings")"
fi

# The lock shared by every Nucleus installer of this settings file.
. "$here/../lib/settings-lock.sh"
settings_lock "$settings" || exit 1

if [ -e "$settings" ]; then
  before_sum="$(sum256 < "$settings")"
  current="$(cat "$settings")"
else
  before_sum=""
  current='{}'
fi

# Every earlier delete-guard entry is removed (also one that points into a
# checkout); the new one is added unless uninstalling.
strip='
  if .hooks.PreToolUse then
    .hooks.PreToolUse |= (map(.hooks |= map(select((.command // "") | contains("delete-guard.sh") | not)))
                          | map(select((.hooks | length) > 0)))
  else . end'
if [ "$uninstall" -eq 1 ]; then
  updated="$(printf '%s' "$current" | jq "$strip")"
else
  updated="$(printf '%s' "$current" | jq --arg cmd "$hook_cmd" "$strip"' |
    .hooks //= {} |
    .hooks.PreToolUse //= [] |
    .hooks.PreToolUse += [{
      "matcher": "Bash",
      "hooks": [{"type": "command", "command": $cmd, "timeout": 60, "onFailure": "block"}]
    }]')"
fi

if [ "$(printf '%s' "$current" | jq -S .)" = "$(printf '%s' "$updated" | jq -S .)" ]; then
  echo "settings: $settings already up to date"
else
  tmp="$(mktemp "$(dirname "$settings")/.settings.delete-guard.XXXXXX")"
  printf '%s\n' "$updated" > "$tmp"
  if [ -e "$settings" ]; then
    # GNU stat first: on Linux `stat -f` is file-system status and succeeds
    # with other output; BSD stat (macOS) has no -c and falls through.
    chmod "$(stat -c '%a' "$settings" 2>/dev/null || stat -f '%Lp' "$settings")" "$tmp"
    now_sum="$(sum256 < "$settings")"
    if [ "$now_sum" != "$before_sum" ]; then
      rm -f "$tmp"
      die "$settings changed while the installer ran; not changed. Run it again."
    fi
  fi
  mv "$tmp" "$settings"
  if [ "$uninstall" -eq 1 ]; then
    echo "settings: removed the delete guard from $settings"
  else
    echo "settings: added the delete guard to $settings ($wrapper)"
  fi
fi

[ "$uninstall" -eq 1 ] && exit 0

# --- guard configuration ---------------------------------------------------

[ -n "$approvals_program" ] || approvals_program="$dest/nucleus-approvals"

if [ -e "$config" ]; then
  echo "config: $config exists; not changed"
  if ! grep -q '^\[approvals\]' "$config"; then
    echo "config: it has no [approvals] table, so every delete that needs the operator is refused. Add:"
    echo "  [approvals]"
    echo "  program = $(jq -nc --arg d "$approvals_program" '$d')"
    echo "  workspace = $(jq -nc --arg d "$nucleus_root" '$d')"
  fi
else
  mkdir -p "$(dirname "$config")"
  toml_list() {
    local first=1
    printf '['
    for d in "$@"; do
      [ $first -eq 1 ] || printf ', '
      first=0
      printf '%s' "$(jq -nc --arg d "$d" '$d')"
    done
    printf ']'
  }
  umask 077
  {
    echo "# Delete guard (ADR-041) configuration for this machine. Not committed."
    echo "# Top-level folders no delete may remove without the operator; the"
    echo "# home folder is always one of them."
    echo "protected = $(toml_list "${protect[@]+"${protect[@]}"}")"
    echo "# Folders where deletes need no operator, besides the session's"
    echo "# working folder and /tmp."
    echo "allowed = $(toml_list "${allow[@]}")"
    echo ""
    echo "# Where a delete that needs the operator is asked (ADR-040): this"
    echo "# nucleus binary runs \`approvals request --kind delete\` in the workspace."
    echo "[approvals]"
    echo "program = $(jq -nc --arg d "$approvals_program" '$d')"
    echo "workspace = $(jq -nc --arg d "$nucleus_root" '$d')"
  } > "$config"
  echo "config: wrote $config"
fi
