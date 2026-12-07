#!/usr/bin/env bash
# The homelab's filing job of offline notes (ADR-051, "Offline notes and the
# filing job").
#
# Run by a systemd user timer every 30 minutes (and by a path unit when the
# notes folder changes). One run:
#   1. takes a lock, so one run at a time;
#   2. asks `needs-me note waiting` for the notes to file (markdown notes in
#      the notes folder, not the README, not Syncthing temporary files or
#      conflict copies, not changed in the last 2 minutes). None: it exits
#      and no session starts. Only notes still settling: it waits for them
#      once (a run started by the path unit);
#   3. starts ONE temporary interactive Claude Code session in tmux (never
#      `claude -p`), in a working folder made for this job, with a settings
#      file that allows only reading the notes folder and the note commands
#      of the program, and a Stop hook that marks the end of its turn;
#   4. waits for the mark or the time limit, closes the tmux session and
#      writes one log line;
#   5. records a problem through the program when the session could not
#      start or did not end in time; the notes stay for the next run.
#
# Settings, from the environment (the unit sets them):
#   NEEDS_ME_PROGRAM          absolute path of the needs-me program
#   NEEDS_ME_FILING_DIR       working folder of this job (made if missing)
#   NEEDS_ME_FILING_PROMPT    the prompt template (default: next to this
#                             script, needs-me-file-notes-prompt.md)
#   NEEDS_ME_CLAUDE_BIN       the claude program (default: claude)
#   NEEDS_ME_FILING_MODEL     default: sonnet
#   NEEDS_ME_FILING_LIMIT_SECS  time limit of the session (default: 900)
set -euo pipefail

program="${NEEDS_ME_PROGRAM:?set NEEDS_ME_PROGRAM}"
work="${NEEDS_ME_FILING_DIR:?set NEEDS_ME_FILING_DIR}"
here="$(cd "$(dirname "$0")" && pwd)"
template="${NEEDS_ME_FILING_PROMPT:-$here/needs-me-file-notes-prompt.md}"
claude="${NEEDS_ME_CLAUDE_BIN:-claude}"
model="${NEEDS_ME_FILING_MODEL:-sonnet}"
limit="${NEEDS_ME_FILING_LIMIT_SECS:-900}"
socket="needs-me-file-notes"
session="file-notes"

log() { printf '%s needs-me-file-notes: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"; }

# A problem for the agents to report, once per kind of failure and day.
problem() {
  if ! "$program" problems add --kind filing-job --subject "$1 $(date -u +%Y-%m-%d)" --detail "$2" > /dev/null; then
    log "recording the problem failed: $1: $2"
  fi
}

install -d -m 700 "$work"
exec 9> "$work/lock"
if ! flock -n 9; then
  log "skipped: another run holds $work/lock"
  exit 0
fi

waiting="$("$program" note waiting)"
count="$(jq '.notes | length' <<< "$waiting")"
settling="$(jq '.settling' <<< "$waiting")"
if [ "$count" -eq 0 ] && [ "$settling" -gt 0 ]; then
  # Started by the path unit while a note is being written or synced.
  sleep 125
  waiting="$("$program" note waiting)"
  count="$(jq '.notes | length' <<< "$waiting")"
fi
if [ "$count" -eq 0 ]; then
  log "no notes to file"
  exit 0
fi
folder="$(jq -r '.folder' <<< "$waiting")"
files="$(jq -r '[.notes[].file] | join(", ")' <<< "$waiting")"

# The session's settings: the notes folder can be read, the program's note
# commands can run, nothing else; the Stop hook marks the end of the turn.
jq -n --arg folder "$folder" --arg program "$program" --arg mark "$work/stopped" '{
  permissions: {
    defaultMode: "dontAsk",
    allow: [
      ("Read(/" + $folder + "/**)"),
      ("Bash(" + $program + " note waiting)"),
      ("Bash(" + $program + " note file *)"),
      ("Bash(" + $program + " note problem *)")
    ],
    deny: ["Edit", "Write", "NotebookEdit", "WebFetch", "WebSearch"]
  },
  hooks: { Stop: [ { hooks: [ { type: "command", command: ("touch " + ($mark | @sh)) } ] } ] }
}' > "$work/settings.json"
sed -e "s|__PROGRAM__|$program|g" -e "s|__NOTES_DIR__|$folder|g" "$template" > "$work/prompt.md"
rm -f "$work/stopped"

tmux -L "$socket" kill-session -t "$session" 2> /dev/null || true
if ! tmux -L "$socket" new-session -d -s "$session" -c "$work" -x 200 -y 50 -- \
  "$claude" --restricted --tools Read,Bash --strict-mcp-config --permission-mode dontAsk \
  --model "$model" --settings "$work/settings.json" --add-dir "$folder" -- "$(cat "$work/prompt.md")"; then
  log "the session did not start; notes left: $files"
  problem no-session "The filing job could not start its Claude session; the notes stay in the folder for the next run ($files)."
  exit 1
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
  # Claude Code asks whether the working folder, and the notes folder it
  # adds, are trusted; the install answers both once (by starting claude in
  # each). Unanswered, the session would wait until the time limit.
  if tmux -L "$socket" capture-pane -p -t "$session" 2> /dev/null | grep -Eq "Is this a (project|directory) you created or one you trust"; then
    outcome="untrusted"
    break
  fi
  sleep 5
done
tmux -L "$socket" capture-pane -p -t "$session" -S -200 > "$work/last-screen.txt" 2> /dev/null || true
tmux -L "$socket" kill-session -t "$session" 2> /dev/null || true

left="$("$program" note waiting --settle-secs 0 | jq -r '[.notes[].file] | join(", ")')"
case "$outcome" in
  ended)
    log "session ended after $(( $(date +%s) - started )) s; notes left: ${left:-none}"
    ;;
  time-limit)
    log "session did not end within $limit s; closed; notes left: ${left:-none}"
    problem time-limit "The filing job's Claude session did not end within $limit seconds and was closed; the notes left stay for the next run (${left:-none}). Its last screen is in $work/last-screen.txt."
    exit 1
    ;;
  untrusted)
    log "Claude Code asked whether $work or $folder is trusted; closed; notes left: ${left:-none}"
    problem untrusted "The filing job's Claude session asked whether its working folder $work or the notes folder $folder is trusted. Start claude once in each of the two folders as this account and answer yes; the notes stay for the next run (${left:-none})."
    exit 1
    ;;
  no-session)
    log "session ended without finishing its turn; notes left: ${left:-none}"
    problem no-session "The filing job's Claude session ended before it finished; the notes left stay for the next run (${left:-none}). Its last screen is in $work/last-screen.txt."
    exit 1
    ;;
esac
