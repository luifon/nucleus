#!/usr/bin/env bash
# Install the approval hook (ADR-040): copy the hook wrapper, the git
# pre-push check and a copy of the workspace's nucleus binary to a per-user
# folder that does not depend on a checkout, and add the hook to the
# user-level Claude Code settings file, as a PreToolUse hook for every tool
# (matcher "*": any tool that runs a command or writes a file is read; the
# hook passes the others at once) and a UserPromptSubmit hook. Global hooks
# run in every session on the machine, bot sessions included.
#
# The hook runs the copied binary, not <workspace>/target/release/nucleus,
# which any build rewrites. Run the installer again after building Nucleus to
# update the copy. The git pre-push check is installed next to it; chain it
# from the machine-wide pre-push hook (see the message this script prints).
#
# Usage:
#   tools/hooks/install-approvals-hook.sh [--settings FILE] [--dest DIR] [--workspace DIR]
#   tools/hooks/install-approvals-hook.sh --uninstall [--settings FILE]
#
#   --settings FILE   the settings file (default ~/.claude/settings.json). A
#                     symlink is followed: the file it points to is changed.
#   --dest DIR        where the wrapper is copied (default
#                     ~/.local/share/nucleus/hooks)
#   --workspace DIR   the Nucleus workspace whose binary and memory/ the hook
#                     uses (default $NUCLEUS_WORKSPACE_ROOT, else the main
#                     checkout of this repository, never a worktree)
#   --uninstall       remove both hook entries; the copied wrapper stays.
#
# The PreToolUse entry fails closed ("onFailure": "block", and the wrapper
# exits 2 on any failure); the UserPromptSubmit entry fails open. Running the
# installer again replaces the earlier entries instead of adding more. The
# settings file is changed under a lock, through a temporary file and a
# rename, only if nobody changed it since it was read; a file that is not
# valid JSON is not changed.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd "$here/../.." && pwd -P)"
wrapper_src="$here/approvals-hook.sh"

settings="$HOME/.claude/settings.json"
dest="$HOME/.local/share/nucleus/hooks"
workspace=""
uninstall=0
settings_set=""
dest_set=""

die() { echo "install-approvals-hook: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --settings) [ $# -ge 2 ] || die "--settings needs a file"; settings="$2"; settings_set=1; shift 2 ;;
    --dest) [ $# -ge 2 ] || die "--dest needs a folder"; dest="$2"; dest_set=1; shift 2 ;;
    --workspace) [ $# -ge 2 ] || die "--workspace needs a folder"; workspace="$2"; shift 2 ;;
    --uninstall) uninstall=1; shift ;;
    -h|--help) sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

command -v jq >/dev/null || die "jq is required"
case "$dest" in /*) ;; *) die "--dest must be an absolute path: $dest" ;; esac

if [ -z "$workspace" ]; then
  if [ -n "${NUCLEUS_WORKSPACE_ROOT:-}" ]; then
    workspace="$NUCLEUS_WORKSPACE_ROOT"
  elif common="$(git -C "$repo" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)"; then
    workspace="$(dirname "$common")"
  else
    workspace="$repo"
  fi
fi
case "$workspace" in /*) ;; *) die "--workspace must be an absolute path: $workspace" ;; esac

# ADR-049 package 2 fix round, P2-04: a test instance's hook goes only into
# its own Claude folder (the CLAUDE_CONFIG_DIR of its sessions), never into
# the OS user's ~/.claude or the shared hook folder.
# shellcheck source=tools/deploy/instance-names.sh
. "$repo/tools/deploy/instance-names.sh"
instance_claude_home "$workspace" "$repo" || die "the workspace's instance is refused (see above); nothing changed"
if [ -n "$INSTANCE_CLAUDE_HOME" ]; then
  [ -n "$settings_set" ] || settings="$INSTANCE_CLAUDE_HOME/settings.json"
  [ -n "$dest_set" ] || dest="$INSTANCE_CLAUDE_HOME/hooks"
  mkdir -p "$INSTANCE_CLAUDE_HOME"
  for p in "$settings" "$dest"; do
    path_inside "$p" "$INSTANCE_CLAUDE_HOME" || die "a test instance installs the hook only into $INSTANCE_CLAUDE_HOME; $p is outside it (or a symbolic link); nothing changed"
  done
fi

sum256() { if command -v shasum >/dev/null 2>&1; then shasum -a 256; else sha256sum; fi; }
sq() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

wrapper="$dest/approvals-hook.sh"
prepush="$dest/approvals-pre-push"
bin_copy="$dest/nucleus-approvals"
if [ -n "$INSTANCE_CLAUDE_HOME" ]; then
  for file in "$wrapper" "$prepush" "$bin_copy" "$dest/instance-root"; do
    [ ! -L "$file" ] || die "the test hook destination is a symbolic link: $file"
  done
fi
missing="Approvals (ADR-040): $wrapper is missing, so the tool call cannot be checked and has not run. Run tools/hooks/install-approvals-hook.sh again."
tool_cmd="[ -x $(sq "$wrapper") ] && NUCLEUS_APPROVALS_WORKSPACE=$(sq "$workspace") exec $(sq "$wrapper") tool; echo $(sq "$missing") >&2; exit 2"
prompt_cmd="[ -x $(sq "$wrapper") ] && NUCLEUS_APPROVALS_WORKSPACE=$(sq "$workspace") exec $(sq "$wrapper") prompt; exit 0"

if [ "$uninstall" -eq 0 ]; then
  [ -x "$wrapper_src" ] || die "$wrapper_src is missing or not executable"
  mkdir -p "$dest"
  tmp="$(mktemp "$dest/.approvals-hook.sh.XXXXXX")"
  cp "$wrapper_src" "$tmp"
  chmod 755 "$tmp"
  mv -f "$tmp" "$wrapper"
  echo "files: copied the wrapper to $wrapper"
  if [ -x "$workspace/target/release/nucleus" ]; then
    tmp="$(mktemp "$dest/.nucleus-approvals.XXXXXX")"
    cp "$workspace/target/release/nucleus" "$tmp"
    chmod 755 "$tmp"
    pending_bin="$tmp"
    # The copied executable binds the send gate to its own installer, with
    # no command-line or workspace environment redirect.
    tmp="$(mktemp "$dest/.instance-root.XXXXXX")"
    printf '%s\n' "$workspace" > "$tmp"
    chmod 600 "$tmp"
    mv -f "$tmp" "$dest/instance-root"
    mv -f "$pending_bin" "$bin_copy"
    echo "files: copied the nucleus binary to $bin_copy"
  else
    echo "note: $workspace/target/release/nucleus does not exist yet; build it and run this again. Until then every tool call the hook reads is refused"
  fi
  esc() { printf '%s' "$1" | sed -e 's/[\\&|]/\\&/g' -e "s/'/'\\\\''/g"; }
  tmp="$(mktemp "$dest/.approvals-pre-push.XXXXXX")"
  sed -e "s|__WORKSPACE__|$(esc "$workspace")|" -e "s|__BIN__|$(esc "$bin_copy")|" "$here/approvals-pre-push.sh" > "$tmp"
  chmod 755 "$tmp"
  mv -f "$tmp" "$prepush"
  echo "files: copied the git pre-push check to $prepush"
  echo "git: chain it from the machine-wide pre-push hook (git config --global core.hooksPath), before the repository's own:"
  echo "       $(sq "$prepush") \"\$@\" || exit 1"
fi

hops=0
while [ -L "$settings" ]; do
  target="$(readlink "$settings")"
  case "$target" in /*) ;; *) target="$(cd "$(dirname "$settings")" && pwd -P)/$target" ;; esac
  settings="$target"
  hops=$((hops + 1))
  [ "$hops" -lt 20 ] || die "too many symlinks at the settings file"
done

if [ -e "$settings" ]; then
  jq -e 'type == "object"' "$settings" >/dev/null 2>&1 || die "$settings is not a JSON object; not changed"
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

# Every earlier approvals entry is removed from both events; the new ones
# are added unless uninstalling.
strip='
  def drop($ev): if .hooks[$ev] then
      .hooks[$ev] |= (map(.hooks |= map(select((.command // "") | contains("approvals-hook.sh") | not)))
                      | map(select((.hooks | length) > 0)))
    else . end;
  drop("PreToolUse") | drop("UserPromptSubmit")'
if [ "$uninstall" -eq 1 ]; then
  updated="$(printf '%s' "$current" | jq "$strip")"
else
  updated="$(printf '%s' "$current" | jq --arg tool "$tool_cmd" --arg prompt "$prompt_cmd" "$strip"' |
    .hooks //= {} |
    .hooks.PreToolUse //= [] |
    .hooks.PreToolUse += [{
      "matcher": "*",
      "hooks": [{"type": "command", "command": $tool, "timeout": 60, "onFailure": "block"}]
    }] |
    .hooks.UserPromptSubmit //= [] |
    .hooks.UserPromptSubmit += [{
      "hooks": [{"type": "command", "command": $prompt, "timeout": 30}]
    }]')"
fi

if [ "$(printf '%s' "$current" | jq -S .)" = "$(printf '%s' "$updated" | jq -S .)" ]; then
  echo "settings: $settings already up to date"
  exit 0
fi
tmp="$(mktemp "$(dirname "$settings")/.settings.approvals-hook.XXXXXX")"
printf '%s\n' "$updated" > "$tmp"
if [ -e "$settings" ]; then
  chmod "$(stat -c '%a' "$settings" 2>/dev/null || stat -f '%Lp' "$settings")" "$tmp"
  now_sum="$(sum256 < "$settings")"
  if [ "$now_sum" != "$before_sum" ]; then
    rm -f "$tmp"
    die "$settings changed while the installer ran; not changed. Run it again."
  fi
fi
mv "$tmp" "$settings"
if [ "$uninstall" -eq 1 ]; then
  echo "settings: removed the approval hook from $settings"
else
  echo "settings: added the approval hook to $settings ($wrapper, workspace $workspace)"
fi
