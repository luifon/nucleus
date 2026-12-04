#!/usr/bin/env bash
# Tests for tools/sandbox/install-sandbox-settings.sh (ADR-041 layer 2).
# Every run uses a scratch folder as HOME and passes --settings, --workspace
# and --binary inside it; the real user settings are never read or written,
# and the sandbox is never turned on for a real session. The "binary" is a
# small script that stands in for `nucleus sandbox settings`; it hands
# `sandbox replace-file` to a built nucleus binary: NUCLEUS_TEST_BIN, else
# $CARGO_TARGET_DIR/debug/nucleus, else target/debug/nucleus (build it with
# `cargo build -p nucleus`). One case also renders the settings with that
# binary.
# Usage: ./tools/tests/test-install-sandbox-settings.sh

set -uo pipefail

REAL_REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
INSTALL="$REAL_REPO/tools/sandbox/install-sandbox-settings.sh"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/sandbox-install-test.XXXXXX")"
SCRATCH="$(cd "$SCRATCH" && pwd -P)"
trap 'rm -rf "${SCRATCH:?}"' EXIT
FAILED=0
RUN=0

fail() { echo "  FAIL: $*"; FAILED=$((FAILED + 1)); }
case_() { RUN=$((RUN + 1)); echo "test: $*"; }

NUCLEUS_BIN="${NUCLEUS_TEST_BIN:-${CARGO_TARGET_DIR:-$REAL_REPO/target}/debug/nucleus}"
[ -x "$NUCLEUS_BIN" ] || { echo "no built nucleus binary at $NUCLEUS_BIN (cargo build -p nucleus, or set NUCLEUS_TEST_BIN)"; exit 1; }

WS="$SCRATCH/nucleus"
mkdir -p "$WS/memory"
FAKE="$SCRATCH/fake-nucleus"
GOOD='{"sandbox":{"enabled":true,"failIfUnavailable":true,"allowUnsandboxedCommands":true,"filesystem":{"allowWrite":["/v","~/.cargo"],"denyWrite":["/h/.claude/settings.json"]}}}'
export GOOD
FB='{"sandbox":{"enabled":true,"failIfUnavailable":true,"allowUnsandboxedCommands":false,"filesystem":{"denyWrite":["/h/.claude/settings.json","/h/.config/nucleus"]}}}'
export FB
# A stand-in `nucleus`: `sandbox settings --user-fallback` prints
# $FAKE_FALLBACK (default {}: the fallback off, as in the cases written
# before it existed); `sandbox settings` records its arguments and prints
# $FAKE_OUT (default $GOOD); `sandbox replace-file` runs the real binary,
# after writing $RACE_EDIT into the target when it is set (an editor that
# changed the file after the installer read it).
cat > "$FAKE" <<EOF
#!/bin/sh
if [ "\$1 \$2" = "sandbox replace-file" ]; then
  if [ -n "\${RACE_EDIT:-}" ]; then printf '%s' "\$RACE_EDIT" > "\$6"; fi
  exec "$NUCLEUS_BIN" "\$@"
fi
[ "\${FAKE_MODE:-}" = fail ] && exit 3
case " \$* " in *" --user-fallback "*) fb="\${FAKE_FALLBACK:-}"; [ -n "\$fb" ] || fb='{}'; printf '%s\n' "\$fb"; exit 0 ;; esac
echo "\$*" > "$SCRATCH/args"
if [ -n "\${FAKE_OUT:-}" ]; then printf '%s\n' "\$FAKE_OUT"; exit 0; fi
printf '%s\n' "\$GOOD"
EOF
chmod 755 "$FAKE"

SETTINGS="$SCRATCH/home/.claude/settings.json"
INTERACTIVE="$SCRATCH/home/.config/nucleus/sandbox/interactive.json"

run() {
  OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --workspace "$WS" --binary "$FAKE" "$@" 2>&1)"
  RC=$?
}
run_uninstall() { run --uninstall; }
fresh() {
  rm -rf "${SCRATCH:?}/home"
  mkdir -p "$SCRATCH/home/.claude"
}
sum() { cksum < "$1"; }
mode_of() { stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"; }

case_ "install writes the interactive file and puts no sandbox key in the user file"
fresh
echo '{"model":"m"}' > "$SETTINGS"
before="$(sum "$SETTINGS")"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -c . "$INTERACTIVE")" = "$(printf '%s' "$GOOD" | jq -c .)" ] || fail "interactive file: $(cat "$INTERACTIVE")"
[ "$(mode_of "$INTERACTIVE")" = 600 ] || fail "file mode $(mode_of "$INTERACTIVE")"
[ "$(mode_of "$(dirname "$INTERACTIVE")")" = 700 ] || fail "folder mode"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "user file changed"
[ "$(cat "$SCRATCH/args")" = "sandbox settings --profile interactive --workspace $WS" ] || fail "binary args: $(cat "$SCRATCH/args")"

case_ "no user settings file: none is created"
fresh
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ ! -e "$SETTINGS" ] || fail "a user settings file was created"
[ -f "$INTERACTIVE" ] || fail "no interactive file"

case_ "a second run changes nothing"
before="$(sum "$INTERACTIVE")"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -q "already up to date" || fail "output: $OUT"
[ "$(sum "$INTERACTIVE")" = "$before" ] || fail "file changed"

case_ "lists from an earlier install leave the user file; hooks and other keys stay"
fresh
cat > "$SETTINGS" <<'EOF'
{"model": "x", "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard"}]}]},
 "sandbox": {"enabled": true, "failIfUnavailable": true, "allowUnsandboxedCommands": true, "excludedCommands": ["docker *"],
             "network": {"allowedDomains": ["example.com"]},
             "filesystem": {"allowWrite": ["/v", "/hand/added"], "denyWrite": ["/d"], "denyRead": ["~/.aws"]}}}
EOF
chmod 600 "$SETTINGS"
cp "$SETTINGS" "$SCRATCH/original.json"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -c '.sandbox' "$SETTINGS")" = '{"excludedCommands":["docker *"],"network":{"allowedDomains":["example.com"]},"filesystem":{"denyRead":["~/.aws"]}}' ] \
  || fail "sandbox left: $(jq -c '.sandbox' "$SETTINGS")"
[ "$(jq -r '.hooks.PreToolUse[0].hooks[0].command' "$SETTINGS")" = guard ] || fail "hooks changed"
[ "$(jq -r '.model' "$SETTINGS")" = x ] || fail "model changed"
echo "$OUT" | grep -q "allowWrite entry /hand/added" || fail "removed entry not named: $OUT"
[ "$(mode_of "$SETTINGS")" = 600 ] || fail "mode $(mode_of "$SETTINGS")"
cmp -s "$SETTINGS.sandbox-installer.bak" "$SCRATCH/original.json" || fail "the previous file is not kept"

case_ "an edit made after the read is kept and nothing is replaced"
fresh
echo '{"sandbox":{"filesystem":{"allowWrite":["/old"]}}}' > "$SETTINGS"
RACE_EDIT='{"sandbox":{"filesystem":{"allowWrite":["/old"]}},"hooks":{"Stop":[]}}' run
[ "$RC" -ne 0 ] || fail "exit 0: $OUT"
echo "$OUT" | grep -q "changed while the installer ran" || fail "output: $OUT"
[ "$(jq -c '.hooks' "$SETTINGS")" = '{"Stop":[]}' ] || fail "the concurrent edit was lost: $(cat "$SETTINGS")"
[ ! -e "$INTERACTIVE" ] || fail "the interactive file was written after a refused change"
if ls -A "$SCRATCH/home/.claude/" | grep -q '^\.settings\.sandbox-installer'; then fail "temporary file left"; fi

case_ "uninstall removes the interactive file and the owned keys only"
fresh
echo '{"model":"y","sandbox":{"enabled":true,"network":{"allowedDomains":["a"]}}}' > "$SETTINGS"
run
run_uninstall
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ ! -e "$INTERACTIVE" ] || fail "interactive file left"
[ "$(jq -c . "$SETTINGS")" = '{"model":"y","sandbox":{"network":{"allowedDomains":["a"]}}}' ] || fail "left: $(jq -c . "$SETTINGS")"

case_ "a symlinked settings file: the target changes, the link stays"
fresh
mkdir -p "$SCRATCH/home/.dotfiles"
echo '{"sandbox":{"enabled":true}}' > "$SCRATCH/home/.dotfiles/settings.json"
ln -s "$SCRATCH/home/.dotfiles/settings.json" "$SETTINGS"
run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ -L "$SETTINGS" ] || fail "the link was replaced"
[ "$(jq -c . "$SCRATCH/home/.dotfiles/settings.json")" = '{}' ] || fail "target: $(cat "$SCRATCH/home/.dotfiles/settings.json")"

case_ "invalid JSON is not changed"
fresh
printf '{ not json' > "$SETTINGS"
before="$(sum "$SETTINGS")"
run
[ "$RC" -ne 0 ] || fail "exit 0"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"
[ ! -e "$INTERACTIVE" ] || fail "interactive file written"

case_ "generated settings that are off, weakened, widened or incomplete are refused"
fresh
echo '{"model":"z"}' > "$SETTINGS"
before="$(sum "$SETTINGS")"
for out in '{"sandbox":{"enabled":false}}' 'not json' \
  "$(printf '%s' "$GOOD" | jq -c '.sandbox.failIfUnavailable = false')" \
  "$(printf '%s' "$GOOD" | jq -c '.sandbox.excludedCommands = ["sh"]')" \
  "$(printf '%s' "$GOOD" | jq -c '.permissions = {}')" \
  "$(printf '%s' "$GOOD" | jq -c '.sandbox.filesystem.denyWrite = []')" \
  "$(printf '%s' "$GOOD" | jq -c 'del(.sandbox.filesystem.allowWrite)')" \
  "$(printf '%s' "$GOOD" | jq -c '.sandbox.filesystem.allowWrite = [1]')"; do
  FAKE_OUT="$out" run
  [ "$RC" -ne 0 ] || fail "accepted: $out"
  [ ! -e "$INTERACTIVE" ] || fail "interactive file written for $out"
done
echo "$OUT" | grep -q "not a complete interactive sandbox object" || fail "output: $OUT"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "a failing binary changes nothing"
FAKE_MODE=fail run
[ "$RC" -ne 0 ] || fail "exit 0"
{ [ "$(sum "$SETTINGS")" = "$before" ] && [ ! -e "$INTERACTIVE" ]; } || fail "file changed"

case_ "a missing binary changes nothing"
OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --workspace "$WS" --binary "$SCRATCH/none" 2>&1)"; RC=$?
[ "$RC" -ne 0 ] || fail "exit 0"
echo "$OUT" | grep -q "missing or not executable" || fail "output: $OUT"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "the lock shared with the other settings installers refuses"
mkdir "$SETTINGS.nucleus-settings.lock"
run
[ "$RC" -ne 0 ] || fail "exit 0"
echo "$OUT" | grep -q "another Nucleus installer runs" || fail "output: $OUT"
rmdir "$SETTINGS.nucleus-settings.lock"
{ [ "$(sum "$SETTINGS")" = "$before" ] && [ ! -e "$INTERACTIVE" ]; } || fail "file changed"
for other in tools/hooks/install-approvals-hook.sh tools/hooks/install-delete-guard.sh; do
  grep -q 'settings_lock "\$settings"' "$REAL_REPO/$other" || fail "$other does not take the shared lock"
done

case_ "the fallback is merged into the user file; lists of an earlier install leave it"
fresh
cat > "$SETTINGS" <<'EOF'
{"model": "x", "hooks": {"Stop": []},
 "sandbox": {"enabled": false, "network": {"allowedDomains": ["example.com"]},
             "filesystem": {"allowWrite": ["/hand/added"], "denyWrite": ["/old-deny", "/h/.config/nucleus"]}}}
EOF
chmod 600 "$SETTINGS"
FAKE_FALLBACK="$FB" run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
want='{"enabled":true,"failIfUnavailable":true,"allowUnsandboxedCommands":false,"network":{"allowedDomains":["example.com"]},"filesystem":{"denyWrite":["/h/.claude/settings.json","/h/.config/nucleus"]}}'
[ "$(jq -cS '.sandbox' "$SETTINGS")" = "$(printf '%s' "$want" | jq -cS .)" ] || fail "sandbox: $(jq -c '.sandbox' "$SETTINGS")"
# Review L3: the operator's own `enabled: false` is named with its old value.
echo "$OUT" | grep -qF "changed in $SETTINGS: sandbox.enabled false -> true" || fail "changed scalar not named: $OUT"
echo "$OUT" | grep -qF "changed in $SETTINGS: sandbox.allowUnsandboxedCommands absent -> false" || fail "added scalar not named: $OUT"
cp "$SETTINGS.sandbox-installer.bak" "$SCRATCH/first-backup.json"
[ "$(jq -c '.hooks' "$SETTINGS")" = '{"Stop":[]}' ] || fail "hooks changed"
echo "$OUT" | grep -q "allowWrite entry /hand/added" || fail "removed allowWrite entry not named: $OUT"
echo "$OUT" | grep -q "denyWrite entry /old-deny" || fail "removed denyWrite entry not named: $OUT"
if echo "$OUT" | grep -q "denyWrite entry /h/.config/nucleus"; then fail "an entry the fallback keeps was named as removed"; fi
echo "$OUT" | grep -q "wrote the user-level fallback" || fail "output: $OUT"
[ "$(mode_of "$SETTINGS")" = 600 ] || fail "mode $(mode_of "$SETTINGS")"
before="$(sum "$SETTINGS")"
FAKE_FALLBACK="$FB" run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
echo "$OUT" | grep -q "already holds the user-level fallback" || fail "second run: $OUT"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "second run changed the file"
# Review L3: a later run that changes the file keeps the first backup.
jq '.sandbox.enabled = false' "$SETTINGS" > "$SCRATCH/edited.json" && cat "$SCRATCH/edited.json" > "$SETTINGS"
FAKE_FALLBACK="$FB" run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
cmp -s "$SETTINGS.sandbox-installer.bak" "$SCRATCH/first-backup.json" || fail "the first backup was overwritten"
ls "$SETTINGS".sandbox-installer.*T*Z.bak >/dev/null 2>&1 || fail "no backup with the time: $(ls "$(dirname "$SETTINGS")" -a)"

case_ "the fallback creates a missing user file; uninstall removes it again"
fresh
FAKE_FALLBACK="$FB" run
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -cS . "$SETTINGS")" = "$(printf '%s' "$FB" | jq -cS .)" ] || fail "created: $(cat "$SETTINGS")"
[ "$(mode_of "$SETTINGS")" = 600 ] || fail "mode $(mode_of "$SETTINGS")"
run_uninstall
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -c . "$SETTINGS")" = '{}' ] || fail "left after uninstall: $(cat "$SETTINGS")"

case_ "a fallback that is off, widened, weakened or incomplete is refused"
fresh
echo '{"model":"z"}' > "$SETTINGS"
before="$(sum "$SETTINGS")"
for out in 'not json' '{"sandbox":{"enabled":false}}' \
  "$(printf '%s' "$FB" | jq -c '.sandbox.filesystem.allowWrite = ["/x"]')" \
  "$(printf '%s' "$FB" | jq -c '.sandbox.failIfUnavailable = false')" \
  "$(printf '%s' "$FB" | jq -c '.sandbox.filesystem.denyWrite = []')" \
  "$(printf '%s' "$FB" | jq -c '.sandbox.excludedCommands = ["sh"]')" \
  "$(printf '%s' "$FB" | jq -c '.permissions = {}')" \
  "$(printf '%s' "$FB" | jq -c '.sandbox.allowUnsandboxedCommands = true')"; do
  FAKE_FALLBACK="$out" run
  [ "$RC" -ne 0 ] || fail "accepted: $out"
  [ ! -e "$INTERACTIVE" ] || fail "interactive file written for $out"
done
echo "$OUT" | grep -q "not a complete fallback object" || fail "output: $OUT"
[ "$(sum "$SETTINGS")" = "$before" ] || fail "file changed"

case_ "a relative workspace is refused"
OUT="$(HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --workspace rel --binary "$FAKE" 2>&1)"; RC=$?
[ "$RC" -ne 0 ] || fail "exit 0"
echo "$OUT" | grep -q "absolute" || fail "output: $OUT"

case_ "the built nucleus binary produces settings the installer accepts"
fresh
cat > "$WS/nucleus.toml" <<'EOF'
[obsidian]
vault_path = "~/Vault"

[sandbox.extra_write]
interactive = ["~/extra-target"]
EOF
OUT="$(env -u NUCLEUS_WORKSPACE_ROOT -u CARGO_HOME -u RUSTUP_HOME -u SCCACHE_DIR -u npm_config_cache -u NPM_CONFIG_CACHE \
  HOME="$SCRATCH/home" NUCLEUS_TIER2_DIR="$SCRATCH/home/.claude/projects/x/memory" CARGO_TARGET_DIR="$SCRATCH/home/.wt-target" \
  "$INSTALL" --settings "$SETTINGS" --workspace "$WS" --binary "$NUCLEUS_BIN" 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
jq -e --arg v "$SCRATCH/home/Vault" --arg m "$WS/memory" --arg t "$SCRATCH/home/.wt-target" '.sandbox.enabled == true
    and (.sandbox.filesystem.allowWrite | index($v)) != null
    and (.sandbox.filesystem.allowWrite | index($m)) != null
    and (.sandbox.filesystem.allowWrite | index($t)) != null
    and (.sandbox.filesystem.allowWrite | index("~/extra-target")) != null
    and (.sandbox.filesystem.denyWrite | index($m + "/approvals.db")) != null' "$INTERACTIVE" >/dev/null \
  || fail "settings: $(cat "$INTERACTIVE" 2>/dev/null)"
# The fallback is on by default: the user file is created with it, without
# an allowWrite list, with the deny list every profile has.
jq -e --arg m "$WS/memory" '.sandbox.enabled == true and .sandbox.failIfUnavailable == true
    and (.sandbox.filesystem | has("allowWrite") | not)
    and (.sandbox.filesystem.denyWrite | index($m + "/approvals.db")) != null' "$SETTINGS" >/dev/null \
  || fail "user file: $(cat "$SETTINGS" 2>/dev/null)"
printf '[sandbox]\nuser_fallback = false\n' >> "$WS/nucleus.toml"
OUT="$(env -u NUCLEUS_WORKSPACE_ROOT HOME="$SCRATCH/home" "$INSTALL" --settings "$SETTINGS" --workspace "$WS" --binary "$NUCLEUS_BIN" 2>&1)"; RC=$?
[ "$RC" -eq 0 ] || fail "exit $RC: $OUT"
[ "$(jq -c . "$SETTINGS")" = '{}' ] || fail "user_fallback = false left: $(cat "$SETTINGS")"

case_ "test instance refuses an interactive sandbox path linked to the user file"
printf '[instance]\ntest = true\n' > "$WS/nucleus.toml"
printf 'NUCLEUS_LAUNCHD_PREFIX=sandbox.fixture\n' > "$WS/.env"
mkdir -p "$WS/claude-config"
ln -s "$INTERACTIVE" "$WS/claude-config/sandbox-interactive.json"
OUT="$(env -u NUCLEUS_WORKSPACE_ROOT HOME="$SCRATCH/home" NUCLEUS_BIN="$NUCLEUS_BIN" \
  "$INSTALL" --workspace "$WS" --binary "$FAKE" 2>&1)"; RC=$?
[ "$RC" -eq 1 ] && [[ "$OUT" == *"outside it (or a symbolic link)"* ]] || fail "$RC: $OUT"

echo
echo "$RUN cases, $FAILED failure(s)"
[ "$FAILED" -eq 0 ]
