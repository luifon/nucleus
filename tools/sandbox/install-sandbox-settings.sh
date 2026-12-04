#!/usr/bin/env bash
# Install the write sandbox (ADR-041 layer 2) for the operator's interactive
# Claude Code sessions (rollout stage 1, ADR-041 §3).
#
# What it does:
#
# 1. Removes the sandbox keys a Nucleus installer owns from the user-level
#    settings file (sandbox.enabled, sandbox.failIfUnavailable,
#    sandbox.allowUnsandboxedCommands, sandbox.filesystem.allowWrite,
#    sandbox.filesystem.denyWrite) and names every list entry it removes.
#    Claude Code merges array settings across every settings scope a session
#    loads, so a write list in the user file would reach every session,
#    including the bots' narrow profiles. The global hooks and every other
#    key stay.
#    Then, unless nucleus.toml sets `[sandbox] user_fallback = false`, it
#    merges the user-level fallback into the file (ADR-041 open question 6;
#    `nucleus sandbox settings --user-fallback`): sandbox.enabled = true,
#    failIfUnavailable = true, allowUnsandboxedCommands = false (review L4)
#    and the denyWrite list every profile already has. No allowWrite. A
#    session started without --settings (a deep link, the desktop app, an IDE
#    extension, bash, an absolute path) then runs sandboxed to its working
#    folder and the temp folder; every --settings (the bots, the `claude`
#    function) is above the user file and keeps its own values. A missing
#    settings file is created for it.
# 2. Writes the output of `nucleus sandbox settings --profile interactive`
#    to ~/.config/nucleus/sandbox/interactive.json (mode 0600). The `claude`
#    function of tools/claude-wrapper.zsh passes that object as `--settings`
#    when a session starts. Every profile's denyWrite holds ~/.config/nucleus,
#    so a sandboxed command cannot change the file.
#
# Sessions that do not start through the zsh function (deep links, the
# desktop app, IDE extensions, bash, an absolute path) do not get the
# interactive settings, only the fallback; `nucleus sandbox doctor` lists
# them. Nucleus sessions
# pass their own profile's `--settings` (ADR-041 implementation notes,
# "Launchers").
#
# The lists come from nucleus.toml `[sandbox]`, `[obsidian] vault_path`,
# NUCLEUS_TIER2_DIR and the build tool variables of this shell
# (CARGO_TARGET_DIR …). Add entries in nucleus.toml (`[sandbox.extra_write]
# interactive = […]`, `nucleus sandbox collect` proposes them) and run this
# again.
#
# Usage:
#   tools/sandbox/install-sandbox-settings.sh [--settings FILE] [--workspace DIR] [--binary FILE]
#   tools/sandbox/install-sandbox-settings.sh --uninstall [--settings FILE] [--workspace DIR] [--binary FILE]
#
#   --settings FILE   the user settings file (default ~/.claude/settings.json).
#                     A symlink is followed: the file it points to is changed.
#   --workspace DIR   the Nucleus workspace (default $NUCLEUS_WORKSPACE_ROOT,
#                     else the main checkout of this repository)
#   --binary FILE     the nucleus binary (default <workspace>/target/release/nucleus)
#   --uninstall       remove the interactive settings file and the owned keys
#                     (the fallback included).
#
# Concurrent changes. The installer holds the lock shared by the Nucleus
# settings installers (tools/lib/settings-lock.sh). Other programs (Claude
# Code, an editor) do not take it; for them the user settings file is
# replaced with `nucleus sandbox replace-file`, which exchanges the files in
# one system call and checks that what it displaced is what was read. An
# edit made since the read is put back and the installer stops without a
# change. The replaced file is kept at FILE.sandbox-installer.bak.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd "$here/../.." && pwd -P)"

settings="$HOME/.claude/settings.json"
interactive="$HOME/.config/nucleus/sandbox/interactive.json"
workspace=""
binary=""
uninstall=0
settings_set=""

die() { echo "install-sandbox-settings: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --settings) [ $# -ge 2 ] || die "--settings needs a file"; settings="$2"; settings_set=1; shift 2 ;;
    --workspace) [ $# -ge 2 ] || die "--workspace needs a folder"; workspace="$2"; shift 2 ;;
    --binary) [ $# -ge 2 ] || die "--binary needs a file"; binary="$2"; shift 2 ;;
    --uninstall) uninstall=1; shift ;;
    -h|--help) sed -n '2,64p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

command -v jq >/dev/null || die "jq is required"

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
# ADR-049 package 2 fix round, P2-04: a test instance's settings go only
# into its own Claude folder; the interactive settings of the OS user's
# shell wrapper are not written for it.
# shellcheck source=tools/deploy/instance-names.sh
. "$repo/tools/deploy/instance-names.sh"
instance_claude_home "$workspace" "$repo" || die "the workspace's instance is refused (see above); nothing changed"
if [ -n "$INSTANCE_CLAUDE_HOME" ]; then
  [ -n "$settings_set" ] || settings="$INSTANCE_CLAUDE_HOME/settings.json"
  interactive="$INSTANCE_CLAUDE_HOME/sandbox-interactive.json"
  mkdir -p "$INSTANCE_CLAUDE_HOME"
  for path in "$settings" "$interactive"; do
    path_inside "$path" "$INSTANCE_CLAUDE_HOME" || die "a test instance installs the sandbox settings only into $INSTANCE_CLAUDE_HOME; $path is outside it (or a symbolic link); nothing changed"
  done
fi
[ -n "$binary" ] || binary="$workspace/target/release/nucleus"
[ -x "$binary" ] || die "$binary is missing or not executable; build nucleus first"

# The complete form of the interactive settings: exactly these keys, the
# sandbox on, failIfUnavailable on, both lists arrays of strings and a
# non-empty denyWrite; optionally the read denials of the secret folders
# (ADR-049 S3 fix round, DA-1 (b): `permissions.deny`, only `Read(...)`
# entries). Anything else is refused.
valid='
  . == {} or ((keys == ["sandbox"] or keys == ["permissions", "sandbox"])
  and ((has("permissions") | not) or ((.permissions | keys == ["deny"])
    and (.permissions.deny | type == "array" and all(type == "string" and startswith("Read(")))))
  and (.sandbox | keys == ["allowUnsandboxedCommands", "enabled", "failIfUnavailable", "filesystem"])
  and .sandbox.enabled == true and .sandbox.failIfUnavailable == true
  and (.sandbox.allowUnsandboxedCommands | type == "boolean")
  and (.sandbox.filesystem | keys == ["allowWrite", "denyWrite"])
  and (.sandbox.filesystem.allowWrite | type == "array" and all(type == "string"))
  and (.sandbox.filesystem.denyWrite | type == "array" and length > 0 and all(type == "string")))'

# The fallback: {} (off) or exactly these keys, the sandbox on,
# failIfUnavailable on, allowUnsandboxedCommands off (review L4) and a
# non-empty denyWrite list, no allowWrite.
valid_fallback='
  . == {} or (
    (keys == ["sandbox"])
    and (.sandbox | keys == ["allowUnsandboxedCommands", "enabled", "failIfUnavailable", "filesystem"])
    and .sandbox.enabled == true and .sandbox.failIfUnavailable == true
    and .sandbox.allowUnsandboxedCommands == false
    and (.sandbox.filesystem | keys == ["denyWrite"])
    and (.sandbox.filesystem.denyWrite | type == "array" and length > 0 and all(type == "string")))'

generated=""
fallback="{}"
if [ "$uninstall" -eq 0 ]; then
  generated="$("$binary" sandbox settings --profile interactive --workspace "$workspace")" \
    || die "\`nucleus sandbox settings --profile interactive\` failed; nothing changed"
  printf '%s' "$generated" | jq -e "$valid" >/dev/null 2>&1 \
    || die "the generated settings are not a complete interactive sandbox object; nothing changed"
  generated="$(printf '%s' "$generated" | jq -c .)"
  fallback="$("$binary" sandbox settings --user-fallback --workspace "$workspace")" \
    || die "\`nucleus sandbox settings --user-fallback\` failed; nothing changed"
  printf '%s' "$fallback" | jq -e "$valid_fallback" >/dev/null 2>&1 \
    || die "the generated user-level fallback is not a complete fallback object; nothing changed"
  fallback="$(printf '%s' "$fallback" | jq -c .)"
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
fi
mkdir -p "$(dirname "$settings")"

. "$repo/tools/lib/settings-lock.sh"
settings_lock "$settings" || exit 1

sum256() { if command -v shasum >/dev/null 2>&1; then shasum -a 256 | cut -d' ' -f1; else sha256sum | cut -d' ' -f1; fi; }

# Review L3: the first backup (the file before any install) is kept; a later
# run backs up to a name with the time.
backup="$settings.sandbox-installer.bak"
[ ! -e "$backup" ] || backup="$settings.sandbox-installer.$(date -u +%Y%m%dT%H%M%SZ).bak"

# 1. The user settings file: remove the owned keys, then merge the fallback.
if [ ! -e "$settings" ] && [ "$fallback" != "{}" ]; then
  tmp="$(mktemp "$(dirname "$settings")/.settings.sandbox-installer.XXXXXX")"
  printf '%s' "$fallback" | jq . > "$tmp"
  chmod 600 "$tmp"
  rc=0
  "$binary" sandbox replace-file --expect-absent "$tmp" "$settings" "$backup" || rc=$?
  if [ "$rc" -ne 0 ]; then
    rm -f "$tmp"
    [ "$rc" -eq 3 ] && die "$settings appeared while the installer ran; not changed. Run it again."
    die "creating $settings failed (exit $rc)"
  fi
  echo "settings: created $settings with the user-level fallback ($(printf '%s' "$fallback" | jq '.sandbox.filesystem.denyWrite | length') denyWrite entries)"
elif [ -e "$settings" ]; then
  # One read: the content and its hash come from the same snapshot.
  snap="$(mktemp "${TMPDIR:-/tmp}/sandbox-installer.XXXXXX")"
  cat "$settings" > "$snap"
  before_sum="$(sum256 < "$snap")"
  current="$(cat "$snap")"
  rm -f "$snap"
  strip='
    if (.sandbox | type) == "object" then
      .sandbox |= (del(.enabled, .failIfUnavailable, .allowUnsandboxedCommands)
        | if (.filesystem | type) == "object" then
            .filesystem |= del(.allowWrite, .denyWrite)
            | if .filesystem == {} then del(.filesystem) else . end
          else . end)
      | if .sandbox == {} then del(.sandbox) else . end
    else . end'
  stripped="$(printf '%s' "$current" | jq "$strip")"
  updated="$(printf '%s' "$stripped" | jq --argjson fb "$fallback" '. * $fb')"
  if [ "$(printf '%s' "$current" | jq -S .)" != "$(printf '%s' "$updated" | jq -S .)" ]; then
    # Name every list entry removed (an entry the fallback puts back is not
    # named).
    for list in allowWrite denyWrite; do
      printf '%s' "$current" | jq -r --arg l "$list" --argjson fb "$fallback" \
        '(.sandbox.filesystem[$l]? // []) - ($fb.sandbox.filesystem[$l]? // []) | .[] | tostring' 2>/dev/null \
        | while IFS= read -r e; do echo "removed from $settings: sandbox.filesystem.$list entry $e"; done
    done
    # Review L3: name every changed scalar with its old value (an operator's
    # own `sandbox.enabled: false` turned on, for example).
    for k in enabled failIfUnavailable allowUnsandboxedCommands; do
      scalar='if (.sandbox | type) == "object" and (.sandbox | has($k)) then .sandbox[$k] | tojson else "absent" end'
      old_v="$(printf '%s' "$current" | jq -r --arg k "$k" "$scalar")"
      new_v="$(printf '%s' "$updated" | jq -r --arg k "$k" "$scalar")"
      [ "$old_v" = "$new_v" ] || echo "changed in $settings: sandbox.$k $old_v -> $new_v"
    done
    tmp="$(mktemp "$(dirname "$settings")/.settings.sandbox-installer.XXXXXX")"
    printf '%s\n' "$updated" > "$tmp"
    chmod "$(stat -c '%a' "$settings" 2>/dev/null || stat -f '%Lp' "$settings")" "$tmp"
    rc=0
    "$binary" sandbox replace-file --expect-sha256 "$before_sum" "$tmp" "$settings" "$backup" || rc=$?
    if [ "$rc" -ne 0 ]; then
      rm -f "$tmp"
      [ "$rc" -eq 3 ] && die "$settings changed while the installer ran; not changed. Run it again."
      die "replacing $settings failed (exit $rc); not changed"
    fi
    if [ "$fallback" = "{}" ]; then
      echo "settings: removed the sandbox keys from $settings (previous file: $backup)"
    else
      echo "settings: wrote the user-level fallback into $settings (previous file: $backup)"
    fi
  elif [ "$fallback" = "{}" ]; then
    echo "settings: $settings holds no sandbox key of the installer"
  else
    echo "settings: $settings already holds the user-level fallback"
  fi
fi

# 2. The interactive settings file (only this installer writes it, under the
# same lock).
if [ "$uninstall" -eq 1 ] || [ "$generated" = "{}" ]; then
  if [ -e "$interactive" ]; then
    rm -f "$interactive"
    echo "interactive: removed $interactive; new sessions start without the sandbox"
  else
    echo "interactive: no $interactive"
  fi
  exit 0
fi
dir="$(dirname "$interactive")"
mkdir -p "$dir"
chmod 700 "$dir"
if [ -e "$interactive" ] && [ "$(jq -c . "$interactive" 2>/dev/null || true)" = "$generated" ]; then
  echo "interactive: $interactive already up to date"
else
  tmp="$(mktemp "$dir/.interactive.XXXXXX")"
  chmod 600 "$tmp"
  printf '%s\n' "$generated" > "$tmp"
  mv -f "$tmp" "$interactive"
  n_allow="$(printf '%s' "$generated" | jq '.sandbox.filesystem.allowWrite | length')"
  n_deny="$(printf '%s' "$generated" | jq '.sandbox.filesystem.denyWrite | length')"
  echo "interactive: wrote $interactive ($n_allow allowWrite, $n_deny denyWrite entries; workspace $workspace)"
fi
echo "note: sessions get it through the zsh \`claude\` function (source tools/claude-wrapper.zsh from ~/.zshenv);"
echo "      start a new session and check it with /sandbox; \`nucleus sandbox doctor\` lists the launchers it does not reach"
