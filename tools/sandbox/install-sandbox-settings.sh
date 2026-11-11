#!/usr/bin/env bash
# Install the write sandbox (ADR-041 layer 2) for the operator's interactive
# Claude Code sessions: write the `sandbox` settings of the `interactive`
# profile into the user-level Claude Code settings file. This is rollout
# stage 1 (ADR-041 §3): the sandbox is on for every session that reads the
# user settings file.
#
# Bot sessions read the user settings file too. Nucleus sessions are started
# with `--settings` (ADR-041 implementation notes, "Session spawning"): while
# `[sandbox] enabled` is false in nucleus.toml it holds
# {"sandbox":{"enabled":false}}, which takes precedence over the user
# settings. Install only after the bots run a build that passes it (Rust
# services and the WhatsApp bot restarted), or the bots become sandboxed
# with the interactive lists.
#
# The lists come from `nucleus sandbox settings --profile interactive`
# (nucleus.toml `[sandbox]`, `[obsidian] vault_path`, NUCLEUS_TIER2_DIR).
# Add entries in nucleus.toml (`[sandbox.extra_write] interactive = […]`,
# `nucleus sandbox collect` proposes them) and run this again; entries
# added to the settings file by hand are replaced, and the installer lists
# them.
#
# Usage:
#   tools/sandbox/install-sandbox-settings.sh [--settings FILE] [--workspace DIR] [--binary FILE]
#   tools/sandbox/install-sandbox-settings.sh --uninstall [--settings FILE]
#
#   --settings FILE   the settings file (default ~/.claude/settings.json). A
#                     symlink is followed: the file it points to is changed.
#   --workspace DIR   the Nucleus workspace (default $NUCLEUS_WORKSPACE_ROOT,
#                     else the main checkout of this repository)
#   --binary FILE     the nucleus binary (default <workspace>/target/release/nucleus)
#   --uninstall       remove the keys this installer writes; other sandbox
#                     keys (network, denyRead, excludedCommands …) stay.
#
# The keys it owns: sandbox.enabled, sandbox.failIfUnavailable,
# sandbox.allowUnsandboxedCommands, sandbox.filesystem.allowWrite and
# sandbox.filesystem.denyWrite. The settings file is changed under a lock,
# through a temporary file and a rename, only if nobody changed it since it
# was read; a file that is not a JSON object is not changed.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd "$here/../.." && pwd -P)"

settings="$HOME/.claude/settings.json"
workspace=""
binary=""
uninstall=0

die() { echo "install-sandbox-settings: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --settings) [ $# -ge 2 ] || die "--settings needs a file"; settings="$2"; shift 2 ;;
    --workspace) [ $# -ge 2 ] || die "--workspace needs a folder"; workspace="$2"; shift 2 ;;
    --binary) [ $# -ge 2 ] || die "--binary needs a file"; binary="$2"; shift 2 ;;
    --uninstall) uninstall=1; shift ;;
    -h|--help) sed -n '2,38p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

command -v jq >/dev/null || die "jq is required"

new_sandbox='{}'
if [ "$uninstall" -eq 0 ]; then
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
  [ -n "$binary" ] || binary="$workspace/target/release/nucleus"
  [ -x "$binary" ] || die "$binary is missing or not executable; build nucleus first"
  generated="$("$binary" sandbox settings --profile interactive --workspace "$workspace")" \
    || die "\`nucleus sandbox settings --profile interactive\` failed; nothing changed"
  printf '%s' "$generated" | jq -e '.sandbox.enabled == true and (.sandbox.filesystem.allowWrite | type == "array") and (.sandbox.filesystem.denyWrite | type == "array")' >/dev/null 2>&1 \
    || die "the generated settings do not turn the sandbox on with both lists; nothing changed"
  new_sandbox="$(printf '%s' "$generated" | jq -c '.sandbox')"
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

sum256() { if command -v shasum >/dev/null 2>&1; then shasum -a 256; else sha256sum; fi; }

lock="$settings.sandbox-settings.lock"
tries=0
until mkdir "$lock" 2>/dev/null; do
  tries=$((tries + 1))
  [ "$tries" -lt 50 ] || die "$lock exists; another installer runs, or remove it"
  sleep 0.1
done
trap 'rmdir "$lock" 2>/dev/null || true' EXIT

if [ -e "$settings" ]; then
  before_sum="$(sum256 < "$settings")"
  current="$(cat "$settings")"
else
  before_sum=""
  current='{}'
fi

# Remove the owned keys, then drop a filesystem or sandbox object left empty.
strip='
  if (.sandbox | type) == "object" then
    .sandbox |= (del(.enabled, .failIfUnavailable, .allowUnsandboxedCommands)
      | if (.filesystem | type) == "object" then
          .filesystem |= del(.allowWrite, .denyWrite)
          | if .filesystem == {} then del(.filesystem) else . end
        else . end)
    | if .sandbox == {} then del(.sandbox) else . end
  else . end'
if [ "$uninstall" -eq 1 ]; then
  updated="$(printf '%s' "$current" | jq "$strip")"
else
  updated="$(printf '%s' "$current" | jq --argjson new "$new_sandbox" '
    (if (.sandbox | type) == "object" then .sandbox else {} end) as $old
    | .sandbox = ($old
        + {enabled: $new.enabled, failIfUnavailable: $new.failIfUnavailable, allowUnsandboxedCommands: $new.allowUnsandboxedCommands}
        + {filesystem: ((if ($old.filesystem | type) == "object" then $old.filesystem else {} end)
            + {allowWrite: $new.filesystem.allowWrite, denyWrite: $new.filesystem.denyWrite})})')"
  # Entries the file had that the generated lists do not: hand-added ones.
  for list in allowWrite denyWrite; do
    printf '%s' "$current" | jq -r --argjson new "$new_sandbox" --arg l "$list" '
      ((.sandbox.filesystem[$l]? // []) - ($new.filesystem[$l])) | .[]' 2>/dev/null \
      | while IFS= read -r e; do echo "replaced: $list entry $e is not in nucleus.toml; add it to [sandbox] to keep it"; done
  done
fi

if [ "$(printf '%s' "$current" | jq -S .)" = "$(printf '%s' "$updated" | jq -S .)" ]; then
  echo "settings: $settings already up to date"
  exit 0
fi
tmp="$(mktemp "$(dirname "$settings")/.settings.sandbox-settings.XXXXXX")"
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
  echo "settings: removed the sandbox keys from $settings"
else
  n_allow="$(printf '%s' "$new_sandbox" | jq '.filesystem.allowWrite | length')"
  n_deny="$(printf '%s' "$new_sandbox" | jq '.filesystem.denyWrite | length')"
  echo "settings: sandbox on in $settings ($n_allow allowWrite, $n_deny denyWrite entries; workspace $workspace)"
  echo "note: start a new session for the change to apply, and check it there with /sandbox (Config tab)"
fi
