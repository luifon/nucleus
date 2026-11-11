#!/usr/bin/env bash
# Add the delete guard (ADR-041 layer 1) to the user-level Claude Code
# settings file, and write the machine's guard configuration if it has none.
#
# Usage:
#   tools/hooks/install-delete-guard.sh [--settings FILE] [--config FILE]
#                                       [--protect DIR]... [--allow DIR]...
#   tools/hooks/install-delete-guard.sh --uninstall [--settings FILE]
#
#   --settings FILE  the settings file (default ~/.claude/settings.json)
#   --config FILE    the guard configuration (default
#                    ~/.config/nucleus/delete-guard.toml); written only when
#                    it does not exist
#   --protect DIR    a top-level folder no delete may remove without the
#                    operator (the vault root, the repositories folder). The
#                    home folder is always protected. Repeatable.
#   --allow DIR      a folder where deletes need no operator, besides the
#                    working folder and /tmp. This checkout's memory/ folder
#                    is always added. Repeatable.
#   --uninstall      remove the hook entry; the configuration stays.
#
# Running it again does not add a second entry. The settings file is written
# through a temporary file and a rename; a file that is not valid JSON is not
# changed. The hook entry points at tools/hooks/delete-guard.sh of this
# checkout, which runs target/release/nucleus of the same checkout.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd "$here/../.." && pwd -P)"
hook="$here/delete-guard.sh"

settings="$HOME/.claude/settings.json"
config="$HOME/.config/nucleus/delete-guard.toml"
protect=()
allow=("$repo/memory")
uninstall=0

die() { echo "install-delete-guard: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --settings) [ $# -ge 2 ] || die "--settings needs a file"; settings="$2"; shift 2 ;;
    --config) [ $# -ge 2 ] || die "--config needs a file"; config="$2"; shift 2 ;;
    --protect) [ $# -ge 2 ] || die "--protect needs a folder"; protect+=("$2"); shift 2 ;;
    --allow) [ $# -ge 2 ] || die "--allow needs a folder"; allow+=("$2"); shift 2 ;;
    --uninstall) uninstall=1; shift ;;
    -h|--help) sed -n '2,27p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

command -v jq >/dev/null || die "jq is required"
[ -x "$hook" ] || die "$hook is missing or not executable"

for d in "${protect[@]+"${protect[@]}"}" "${allow[@]}"; do
  case "$d" in /*) ;; *) die "folders must be absolute paths: $d" ;; esac
done

# --- settings file ---------------------------------------------------------

if [ -e "$settings" ]; then
  jq -e 'type == "object"' "$settings" >/dev/null 2>&1 \
    || die "$settings is not a JSON object; not changed"
  current="$(cat "$settings")"
else
  [ "$uninstall" -eq 1 ] && { echo "no settings file at $settings; nothing to remove"; exit 0; }
  mkdir -p "$(dirname "$settings")"
  current='{}'
fi

if [ "$uninstall" -eq 1 ]; then
  updated="$(printf '%s' "$current" | jq --arg cmd "$hook" '
    if .hooks.PreToolUse then
      .hooks.PreToolUse |= (map(.hooks |= map(select(.command != $cmd)))
                            | map(select((.hooks | length) > 0)))
    else . end')"
else
  updated="$(printf '%s' "$current" | jq --arg cmd "$hook" '
    .hooks //= {} |
    .hooks.PreToolUse //= [] |
    if any(.hooks.PreToolUse[]; any(.hooks[]?; .command == $cmd)) then .
    else .hooks.PreToolUse += [{
      "matcher": "Bash",
      "hooks": [{"type": "command", "command": $cmd, "timeout": 60}]
    }] end')"
fi

if [ "$(printf '%s' "$current" | jq -S .)" = "$(printf '%s' "$updated" | jq -S .)" ]; then
  echo "settings: $settings already up to date"
else
  tmp="$(mktemp "$(dirname "$settings")/.settings.delete-guard.XXXXXX")"
  printf '%s\n' "$updated" > "$tmp"
  if [ -e "$settings" ]; then
    chmod "$(stat -f '%Lp' "$settings" 2>/dev/null || stat -c '%a' "$settings")" "$tmp"
  fi
  mv "$tmp" "$settings"
  if [ "$uninstall" -eq 1 ]; then
    echo "settings: removed the delete guard from $settings"
  else
    echo "settings: added the delete guard to $settings ($hook)"
  fi
fi

[ "$uninstall" -eq 1 ] && exit 0

# --- guard configuration ---------------------------------------------------

if [ -e "$config" ]; then
  echo "config: $config exists; not changed"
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
  } > "$config"
  echo "config: wrote $config"
fi
