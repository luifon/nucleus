#!/usr/bin/env bash
# Remove Nucleus ADR-040 hook entries. Run from the Git checkout whose
# pre-push hook should be checked. The Claude settings default is user-wide.
set -euo pipefail

settings="$HOME/.claude/settings.json"
dry=0
die() { printf 'uninstall-approvals: %s\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) dry=1; shift ;;
    --settings) [ $# -ge 2 ] || die "--settings requires a file"; settings="$2"; shift 2 ;;
    --help|-h) echo "Usage: tools/hooks/uninstall-approvals.sh [--dry-run] [--settings FILE]"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

resolve_link() {
  local file="$1" target n=0
  while [ -L "$file" ]; do
    n=$((n + 1))
    [ "$n" -lt 20 ] || return 1
    target="$(readlink "$file")" || return 1
    case "$target" in
      /*) file="$target" ;;
      *) file="$(dirname "$file")/$target" ;;
    esac
  done
  printf '%s\n' "$file"
}

replace_file() {
  local file="$1" current="$2" updated="$3" tmp
  [ "$current" != "$updated" ] || return 0
  if [ "$dry" -eq 1 ]; then
    echo "Would remove ADR-040 hook entries from $file"
    return 0
  fi
  tmp="$(mktemp "$(dirname "$file")/.uninstall-approvals.XXXXXX")"
  if ! printf '%s\n' "$updated" > "$tmp" ||
     ! chmod "$(stat -c '%a' "$file" 2>/dev/null || stat -f '%Lp' "$file")" "$tmp" ||
     [ "$(cat "$file")" != "$current" ] ||
     ! mv -f "$tmp" "$file"; then
    rm -f "$tmp"
    die "could not replace $file safely"
  fi
  echo "Removed ADR-040 hook entries from $file"
}

strip_settings() (
  local file="$1" before after script_dir
  [ -f "$file" ] || return 0
  command -v jq >/dev/null || die "jq is required"
  if [ "$dry" -eq 0 ]; then
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    . "$script_dir/../lib/settings-lock.sh"
    settings_lock "$file"
  fi
  before="$(cat "$file")"
  after="$(printf '%s\n' "$before" | jq -e '
    def strip($event):
      if (.hooks[$event] | type) == "array" then
        .hooks[$event] |= map(
          if (.hooks | type) == "array" then
            (.hooks | length) as $length
            | .hooks |= map(select((.command // "") | test("/approvals-hook[.]sh([[:space:]\u0027\u0022]|$)") | not))
            | select($length == 0 or (.hooks | length) > 0)
          else . end)
      else . end;
    if type == "object" then strip("PreToolUse") | strip("UserPromptSubmit")
    else error("expected a Claude settings JSON object") end
  ')" || die "could not read $file"
  if [ "$(printf '%s\n' "$before" | jq -S .)" != "$(printf '%s\n' "$after" | jq -S .)" ]; then
    replace_file "$file" "$before" "$after"
  fi
)

strip_pre_push() {
  local file="$1" before after
  [ -f "$file" ] || return 0
  before="$(cat "$file")"
  # The installer printed a standalone invocation with "$@" and an exit
  # on failure. Limit removal to that form so adjacent hooks stay intact.
  after="$(printf '%s\n' "$before" | awk '
    /^[[:blank:]]*("[^"]*\/approvals-pre-push"|\047[^\047]*\/approvals-pre-push\047|[^[:blank:];&|]+\/approvals-pre-push)[[:blank:]]+"\$@"[[:blank:]]*\|\|[[:blank:]]*exit[[:blank:]]+1[[:blank:]]*(#.*)?$/ {next}
    {print}
  ')"
  replace_file "$file" "$before" "$after"
  if printf '%s\n' "$after" | grep -Eq '^[[:blank:]]*[^#].*/approvals-pre-push'; then
    die "review the remaining custom approvals-pre-push reference in $file"
  fi
}

settings="$(resolve_link "$settings")" || die "too many settings symlinks"
strip_settings "$settings"

# Include the global hook even if the checkout overrides core.hooksPath.
global_hooks="$(git config --global --path --get core.hooksPath || true)"
active_hooks="$(git config --path --get core.hooksPath || true)"
if [ -z "$active_hooks" ]; then
  active_hooks="$(git rev-parse --git-path hooks 2>/dev/null || true)"
fi
seen=""
for dir in "$active_hooks" "$global_hooks"; do
  [ -n "$dir" ] || continue
  hook="$(resolve_link "$dir/pre-push")" || die "too many pre-push symlinks"
  [ "$hook" != "$seen" ] || continue
  strip_pre_push "$hook"
  seen="$hook"
done

