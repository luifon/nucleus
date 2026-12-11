#!/usr/bin/env bash
# The homelab's filing job of offline notes (ADR-051, "Offline notes and the
# filing job").
#
# Run by a systemd user timer every 30 minutes (and by a path unit when the
# notes folder changes). One run:
#   1. takes the filing lock (`needs-me note paths`, next to the database),
#      so one run at a time and never during a restore or `note file`;
#   2. `needs-me note take`: the program continues the notes an earlier run
#      took, then takes every waiting note (markdown notes in the notes
#      folder, not the folder's own note (`Needs me index.md`, or an older
#      README.md / index.md), not Syncthing temporary files or conflict
#      copies, not changed in the last 2 minutes, not larger than 64 KiB) out
#      of the vault into its own folder under notes-taken/ (one rename), and
#      copies each taken note to read into <work>/session/notes/note-<n>.md
#      with <work>/manifest.json. None: it exits and no session starts. Only
#      notes still settling: it waits for them once (a run started by the
#      path unit);
#   3. starts ONE temporary interactive Claude Code session in tmux (never
#      `claude -p`) in <work>/session. The session has only the Read and
#      Write tools and no command tool (`--restricted --tools Read,Write`),
#      no MCP server, no slash commands, and a settings file that allows
#      only reading the copies and writing <work>/session/answer.json. It
#      reads the copies and writes one JSON answer; it files nothing;
#   4. waits for the Stop hook's mark or the time limit, closes the tmux
#      session (also when the script is stopped) and writes one log line;
#   5. `needs-me note apply`: the program checks the answer against a strict
#      schema, files each taken note and writes its archive into the vault's
#      filed/<YYYY-MM>/ folder. A session that did not end, ended without an
#      answer file, or wrote an answer that fails the checks is a failed run:
#      a problem record, the taken notes stay for the next run, exit 1.
#
# Settings, from the environment (the unit sets them):
#   NEEDS_ME_PROGRAM          absolute path of the needs-me program
#   NEEDS_ME_FILING_DIR       working folder of this job (made if missing)
#   NEEDS_ME_FILING_PROMPT    the prompt template (default: next to this
#                             script, needs-me-file-notes-prompt.md)
#   NEEDS_ME_CLAUDE_BIN       the claude program (default: claude)
#   NEEDS_ME_FILING_MODEL     default: sonnet
#   NEEDS_ME_FILING_LIMIT_SECS  time limit of the session (default: 900)
#   NEEDS_ME_TMUX_SOCKET      tmux socket name (default: needs-me-file-notes)
set -euo pipefail
# `&` in a replacement below is a literal character.
shopt -u patsub_replacement 2> /dev/null || true

program="${NEEDS_ME_PROGRAM:?set NEEDS_ME_PROGRAM}"
work="${NEEDS_ME_FILING_DIR:?set NEEDS_ME_FILING_DIR}"
here="$(cd "$(dirname "$0")" && pwd)"
template="${NEEDS_ME_FILING_PROMPT:-$here/needs-me-file-notes-prompt.md}"
claude="${NEEDS_ME_CLAUDE_BIN:-claude}"
model="${NEEDS_ME_FILING_MODEL:-sonnet}"
limit="${NEEDS_ME_FILING_LIMIT_SECS:-900}"
socket="${NEEDS_ME_TMUX_SOCKET:-needs-me-file-notes}"
session="file-notes"

log() { printf '%s needs-me-file-notes: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"; }

# A problem for the agents to report, once per kind of failure and day.
problem() {
  if ! "$program" problems add --kind filing-job --subject "$1 $(date -u +%Y-%m-%d)" --detail "$2" > /dev/null; then
    log "recording the problem failed: $1: $2"
  fi
}

# Log, record a problem, stop with exit 1.
fail() {
  log "$2"
  problem "$1" "$3"
  exit 1
}

install -d -m 700 "$work"
if ! lock="$("$program" note paths 2> "$work/paths.err" | jq -er '.lock')"; then
  fail paths "note paths failed: $(tail -n 1 "$work/paths.err")" \
    "The filing job could not find its lock file ($(tail -n 1 "$work/paths.err")). Nothing was taken."
fi
exec 9> "$lock"
if ! flock -n 9; then
  log "skipped: another run, a restore or a filing by hand holds $lock"
  exit 0
fi

# The tmux session never outlives the script, also when the script stops on
# an error or a signal.
close_session() { tmux -L "$socket" kill-session -t "$session" 2> /dev/null || true; }
trap close_session EXIT
trap 'log "stopped by a signal"; exit 1' INT TERM HUP

take() {
  if ! taken="$("$program" note take --work "$work" 2> "$work/take.err")"; then
    fail take "note take failed: $(tail -n 1 "$work/take.err")" \
      "The filing job could not copy the waiting notes ($(tail -n 1 "$work/take.err")). The notes stay for the next run."
  fi
  if ! count="$(jq -e '.notes | length' <<< "$taken")" || ! settling="$(jq -e '.settling' <<< "$taken")"; then
    fail take "note take printed no usable answer" "The filing job could not read the answer of note take. The notes stay for the next run."
  fi
}

take
if [ "$count" -eq 0 ] && [ "$settling" -gt 0 ]; then
  # Started by the path unit while a note is being written or synced.
  sleep 125
  take
fi
if [ "$count" -eq 0 ]; then
  log "no notes to file"
  exit 0
fi
files="$(jq -r '[.notes[] | .copy + " = " + .file] | join(", ")' <<< "$taken")"
session_dir="$work/session"
copies="$session_dir/notes"
answer="$session_dir/answer.json"

# The session's settings: the copies can be read and the answer file
# written (Claude Code checks a Write against `Edit(...)` rules), nothing
# else: `dontAsk` refuses every use these rules do not allow, `--restricted`
# refuses every path outside the session folder, and the tools that run
# commands or reach the network are denied by name (a denied tool is not
# loaded at all). The Stop hook marks the end of the turn.
jq -n --arg copies "$copies" --arg answer "$answer" --arg mark "$work/stopped" '{
  permissions: {
    defaultMode: "dontAsk",
    allow: [("Read(/" + $copies + "/**)"), ("Edit(/" + $answer + ")")],
    deny: ["Bash", "NotebookEdit", "WebFetch", "WebSearch", "Task", "Agent", "Glob", "Grep"]
  },
  hooks: { Stop: [ { hooks: [ { type: "command", command: ("touch " + ($mark | @sh)) } ] } ] }
}' > "$work/settings.json"

prompt="$(< "$template")"
prompt="${prompt//__COPIES_DIR__/$copies}"
prompt="${prompt//__ANSWER_FILE__/$answer}"
prompt="${prompt//__NOTES__/$(jq -r '[.notes[].copy] | join(", ")' <<< "$taken")}"
prompt="${prompt//__CATEGORIES__/$(jq -r '[.categories[] | tojson] | join(", ")' <<< "$taken")}"
prompt="${prompt//__TODAY__/$(jq -r '.today' <<< "$taken")}"
printf '%s\n' "$prompt" > "$work/prompt.md"
rm -f "$work/stopped"

close_session
if ! tmux -L "$socket" new-session -d -s "$session" -c "$session_dir" -x 200 -y 50 -- \
  "$claude" --restricted --tools Read,Write --strict-mcp-config --disable-slash-commands \
  --permission-mode dontAsk --model "$model" --settings "$work/settings.json" -- "$prompt"; then
  fail no-session "the session did not start; notes left: $files" \
    "The filing job could not start its Claude session; the notes stay in the folder for the next run ($files)."
fi
log "session started for $count note(s): $files"

started=$(date +%s)
outcome="time-limit"
while [ $(( $(date +%s) - started )) -lt "$limit" ]; do
  if [ -e "$work/stopped" ]; then
    outcome="ended"
    break
  fi
  if ! tmux -L "$socket" has-session -t "$session" 2> /dev/null; then
    outcome="no-session"
    break
  fi
  # Claude Code asks whether the session folder is trusted; the install
  # answers it once (by starting claude there). Unanswered, the session
  # would wait until the time limit.
  if tmux -L "$socket" capture-pane -p -t "$session" 2> /dev/null | grep -Eq "Is this a (project|directory) you created or one you trust"; then
    outcome="untrusted"
    break
  fi
  sleep 1
done
tmux -L "$socket" capture-pane -p -t "$session" -S -200 > "$work/last-screen.txt" 2> /dev/null || true
close_session

case "$outcome" in
  ended) ;;
  time-limit)
    fail time-limit "session did not end within $limit s; closed; notes left: $files" \
      "The filing job's Claude session did not end within $limit seconds and was closed; nothing was filed and the notes stay for the next run ($files). Its last screen is in $work/last-screen.txt."
    ;;
  untrusted)
    fail untrusted "Claude Code asked whether $session_dir is trusted; closed; notes left: $files" \
      "The filing job's Claude session asked whether its folder $session_dir is trusted. Start claude once in that folder as this account and answer yes; the notes stay for the next run ($files)."
    ;;
  no-session)
    fail no-session "session ended without finishing its turn; notes left: $files" \
      "The filing job's Claude session ended before it finished; nothing was filed and the notes stay for the next run ($files). Its last screen is in $work/last-screen.txt."
    ;;
esac

# The program checks the answer and files; it records its own problem when
# the answer cannot be used or a note could not be filed.
if ! applied="$("$program" note apply --work "$work" 2> "$work/apply.err")"; then
  log "note apply failed after $(( $(date +%s) - started )) s: $(tail -n 1 "$work/apply.err"); result: ${applied:-none}"
  exit 1
fi
log "session ended after $(( $(date +%s) - started )) s; $(jq -c '[.notes[] | {file, outcome}]' <<< "$applied")"
