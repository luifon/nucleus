#!/usr/bin/env bash
set -euo pipefail

script="$(cd "$(dirname "$0")/../hooks" && pwd)/uninstall-approvals.sh"
scratch="$(mktemp -d "$(pwd)/target/uninstall-approvals-test.XXXXXX")"
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/home/.claude" "$scratch/hooks with spaces"
settings="$scratch/home/.claude/settings.json"
prepush="$scratch/hooks with spaces/pre-push"
cat > "$scratch/settings.json" <<'JSON'
{
  "hooks": {
    "PreToolUse": [
      {"matcher":"*","hooks":[
        {"type":"command","command":"[ -x '/fixture/approvals-hook.sh' ] && exec '/fixture/approvals-hook.sh' tool; exit 2"},
        {"type":"command","command":"/fixture/delete-guard.sh"}
      ]}
    ],
    "UserPromptSubmit":[
      {"hooks":[{"type":"command","command":"exec '/fixture/approvals-hook.sh' prompt"}]},
      {"hooks":[{"type":"command","command":"/fixture/orca-hook"}]}
    ]
  }
}
JSON
ln -s "$scratch/settings.json" "$settings"
cat > "$prepush" <<'SH'
#!/bin/sh
'/fixture/hooks with spaces/approvals-pre-push' "$@" || exit 1
'/fixture/commit-guard' "$@" || exit 1
'/fixture/orca' "$@" || exit 1
SH
chmod 755 "$prepush"
env HOME="$scratch/home" git config --global core.hooksPath "$scratch/hooks with spaces"
env HOME="$scratch/home" GIT_CONFIG_NOSYSTEM=1 "$script" --dry-run > "$scratch/dry-run"
grep -Fq 'settings.json' "$scratch/dry-run"
grep -Fq '/pre-push' "$scratch/dry-run"
grep -Fq 'approvals-hook.sh' "$settings"
grep -Fq 'approvals-pre-push' "$prepush"
env HOME="$scratch/home" GIT_CONFIG_NOSYSTEM=1 "$script"
[ -L "$settings" ]
[ -x "$prepush" ]
jq -e '
  [.hooks.PreToolUse[].hooks[].command] == ["/fixture/delete-guard.sh"]
  and [.hooks.UserPromptSubmit[].hooks[].command] == ["/fixture/orca-hook"]
' "$settings" > /dev/null
grep -Fq '/fixture/commit-guard' "$prepush"
grep -Fq '/fixture/orca' "$prepush"
! grep -Fq 'approvals-pre-push' "$prepush"
env HOME="$scratch/home" GIT_CONFIG_NOSYSTEM=1 "$script" > "$scratch/repeat"
[ ! -s "$scratch/repeat" ]
echo "Approval hook uninstall checks passed"

