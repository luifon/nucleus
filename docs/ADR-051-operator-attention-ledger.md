# ADR-051 — Operator attention ledger

## Decision

A task for the operator is a concrete action the operator owns and will not
do immediately. Agents ask when ownership or the need to track it is unclear.
Completion and cancellation preserve the record. Categories are controlled by
the operator and can be added by an agent after approval.

The `nucleus_core::attention` module owns all access to the ledger: the
workspace's `memory/attention.db` in local mode, or one database on the
homelab in remote mode ("One list on the homelab" below). The
`nucleus needs-me` CLI and dashboard API call that module to list, file,
reschedule, snooze and resolve tasks.
A planned date, a deadline, and a snooze are independent. The dashboard shows
global urgent and overdue counts across category filters. A deadline within
24 hours or an explicit flag makes an open item urgent. An explicitly urgent
item can count toward both totals. A date with no time
expires at the end of that local day.

Callers can pass a stable source and source key for retry-safe filing. The
creation event records the original payload so identical retries can return
the same task after edits. A reused key with different details is rejected.
An update includes the last observed version so two clients cannot silently
overwrite each other. `nucleus needs-me edit <id>` and the Home edit API
require `expected_updated_at` and accept `title`, `description`, `source_url`,
`planned_at`, `deferred_until`, `due_at`, `status` and `urgent`. Omitted
fields keep their values. Explicit null clears the description, source URL
or a date. As with add, the title must be non-empty after trimming, has a
300-byte input limit, and is stored trimmed. The optional description and
source URL have no field-specific length limit. The `id`, `source`,
`source_key` and `created_at` fields are immutable.

Each write and its history entry commit together. An edit event records the
request, its time, its actor (`cli` or `dashboard`), and the old and new
values of each changed field.
Normal listings contain operator-owned unresolved records. History also
contains resolved and non-operator records carried over from external ledgers.

The import command accepts a snapshot of source items and their events in one
transaction. It keeps every original field and uses source record IDs as
stable keys. Repeat imports of the same snapshot are harmless. A conflicting
snapshot fails without applying changes. The source owner verifies the import
before retiring its old writable store.

## Recurring series

Work that comes back on a schedule is described once as a series and
filed as ordinary tasks at the time the operator needs to act. Recurrence is
a property of the series, not a category: each series names the category its
tasks belong to. `nucleus_core::attention::series` owns the series tables in
`memory/attention.db` (migration v2 of the ledger, applied through
`nucleus_core::migrate`); the series records hold operator-personal details and
stay in that database, never in a committed file.

A series has exactly one trigger:

- **Schedule.** An RFC 5545 RRULE line (`FREQ` of `DAILY` or longer; no
  `DTSTART`, `BYHOUR`, `BYMINUTE` or `BYSECOND`, so a rule gives at most one
  deadline per day) evaluated in `NUCLEUS_TZ` at local noon from the
  series' `starts_on` day. Noon is used because some zones skip midnight on
  their DST day. Each
  occurrence is a deadline (a date-only `due_at`). The task is filed
  `lead_days` before that deadline (0 to 366), never on the deadline itself
  unless the lead time is 0. Example: `FREQ=WEEKLY;BYDAY=FR` with a lead time
  of 1 files Friday's tasks on Thursday; `FREQ=MONTHLY;BYMONTHDAY=-1` with 3
  files the month-end task three days before the last day of the month.
- **Reminder fire.** A reminder number. When that reminder's fire reaches the
  operator, the series files one occurrence with no deadline. "Reaches" means
  a skill-fire reply forwarded to at least one channel, a body delivered to a
  channel, or the fallback content delivered after a failed session. A
  silent reply (`HEARTBEAT_OK`) and a failed fire with no fallback file
  nothing. The occurrence is the local day of the reminder's scheduled
  `next_fire_at`, so a retried fire of the same slot files nothing new.
  The worker first records the slot in `series_filings` in
  `memory/reminders.db`, next to its delivery record; each tick then files
  every recorded slot that is not yet filed and retries a failed ledger
  write on the next tick. A ledger that is locked or missing at delivery
  therefore delays the task and does not lose it.

A series lists parts. Each part becomes its own task titled
`<series title> — <part>`; a series with no parts files one task with the
series title. A task's ledger key is `source = series`,
`source_key = <series id>|<occurrence day>|<part>`, and the task carries
`series_id`. The existing `(source, source_key)` uniqueness makes every
filing safe to repeat. Filed tasks are ordinary ledger items: they are
snoozed, rescheduled, completed and cancelled the same way, and their history
starts with a `created` event naming the series and occurrence. A cancelled
or completed occurrence is never filed again. Editing a filed task's title
or description updates that occurrence only. Future occurrences still use
the series template.

The reminders tick (`reminders-tick`, every minute) runs the pending
reminder filings and then the schedule pass after it delivers reminders (in
remote mode the homelab job runs the schedule pass instead), so
a slow ledger never delays a reminder. `nucleus needs-me materialize` runs
the schedule pass by hand; with `--workspace` the CLI loads that
workspace's `.env` first, so `NUCLEUS_TZ` is the same as the worker's. A pass files every occurrence whose filing day has arrived
since the series' `materialized_through` day, so occurrences missed while the
Mac was off are filed on the next tick, at most 400 per series per pass.
Each occurrence is its own work: an open task from last week stays open and
becomes overdue next to this week's task. A ledger error is logged and never
blocks reminder delivery. Each series runs in its own transaction; a
series whose pass fails is reported (logged by the tick, listed under
`failed` by the CLI) and the other series still file. Reading the ledger
never files tasks.

Edits (`needs-me series edit <id>` with `expected_updated_at`) apply to
occurrences filed after the edit; filed tasks keep their titles and
deadlines. An edit that changes the rule, the lead time or the trigger moves
`materialized_through` back to yesterday, so deadlines from today on that
the new settings make due are filed on the next pass (existing keys prevent
duplicates). Setting `active` to false stops filing; setting it back to true
moves `materialized_through` forward to yesterday, so deadlines that passed
while the series was paused are not filed. Every series write and
its `attention_series_events` row commit together.

### Holidays

A holiday never moves a date. When a series task's deadline is a holiday in
one of the series' `holiday_calendars`, the listing adds a note such as
`The deadline, Fri 2026-12-25, is a holiday: Christmas Day (BR, US)`. The
dashboard and the vault Home show "Holiday" next to the deadline and the
full note in the task details. The note is computed when the ledger is read,
so a holiday added later also marks tasks filed earlier.

Two calendars are built in and computed from their rules in
`attention::holidays`: `BR` (national holidays, Black Consciousness Day from
2024, and the federal optional days off of Carnival and Corpus Christi,
labelled as such) and `US` (federal holidays plus their observed weekdays:
Saturday to Friday, Sunday to Monday). The operator adds state, municipal or
one-off days with `needs-me holiday add <calendar> <YYYY-MM-DD> <name>`,
under a built-in calendar or a new one such as `BR-SP`, and lists them with
`needs-me holiday list --calendars BR,US --from … --to …`. A reminder series
has no deadline and takes no calendars.

## One list on the homelab

Status: built 2026-12-07, after four reviews of earlier designs, and changed
after a fifth review of this design (below); the live list is not switched
yet.

**Requirement.** The operator wants the list to be a proper database with
backups that the Mac uses, and agents of a separate multi-agent platform on
the homelab must read and write the same list. He also wants to add tasks
while the homelab is not reachable.

**Decision.** The list is one SQLite database on the homelab, written only
through the standalone program `needs-me`. The Mac reaches it over SSH.
While the homelab is not reachable, the Mac reads a synced read-only copy,
and an add is written as one markdown note into a vault folder. The operator
can also write such a note by hand in Obsidian at any time. On the homelab a
job runs every 30 minutes; when notes are waiting, it starts one temporary
Claude Code session that reads them, adds their tasks through the program,
and ends. Every other change needs the homelab.

**Why the earlier designs were dropped.** Each one was built, reviewed and
found unsafe:

1. The first let the Mac edit, complete and recategorize tasks while the
   homelab was offline. That needed a merge of changes made on two machines,
   a correction for the difference between their clocks, and rules for
   which change wins. Two reviews found loss and ordering defects in that
   part.
2. The second kept only adds offline, as JSON files in a synced `pending/`
   folder that a homelab job applied, joined by a rolling 10-minute window
   that matched a repeated add by its fields.
3. The third gave every change an operation id, recorded changes without an
   answer on the Mac (`unconfirmed/`) and let later reads settle them by
   recording "given up" ids on the homelab, kept a `pending/failed/` folder
   with a `refile` command, and marked a moved list with a hand-over table
   that every write checked.

The fourth review found that the parts added for the second and third
designs were the source of most defects: a read could give up an edit still
on its way, a restore could revoke a "given up" promise, two separate
offline adds could be joined into one task by the window, a return could
strand the Mac's unconfirmed records, the hand-over mark could not stop a
program that predates it and broke the next install's migration, and
waiting notices could be lost. The operator rejected that design and also
rejected dropping offline adds. This design removes the mechanisms instead
of repairing them: no pending folder, no JSON queue, no record of an
unconfirmed change on the Mac, no "given up" ids, no hand-over mark, no
repeat window. An offline add is a note a person can read, and a model
reads it.

**After the fifth review.** The design stayed; how the filing job uses its
session changed. The review found that the session, which ran the program's
note commands through Bash, could run another command; that it filed tasks
read from one text of a note while another text had replaced it; that an
edit after a partial filing, or a dashboard request repeated online after its
offline note was filed, could add a task twice; and that the cutover could
publish a list without a write made during the move. The changes remove the
causes instead of checking for them: the session has no command tool and
writes only one answer file; the program, not the session, files; a note is
filed only while it still has the bytes the program copied for the session;
the source key is the note's name and the task's position; an offline add
carries its operation id; and the export moves the old list away while it
still holds the list's lock.

### Operation ids

Every change the Mac sends (add, edit, done, cancel, category, series,
holiday, import) carries an operation id that the Mac makes. The program
records each applied operation in the table `operations` (migration v6) in
the same transaction as the change itself, with the SHA-256 of the
operation's content and its result. The content is the command with its
arguments and its request body; for an add it is the input only. The time of
the request is recorded but is not part of the content, so a repeat with
another time or none is still recognised.

- The same id with the same content again returns the stored result and
  changes nothing.
- The same id with other content is refused (`operation_reused`).
- A refusal by the list's rules is not recorded: it changed nothing.

The Mac repeats an id only inside the same command (below), a few seconds,
so the homelab job deletes records older than 30 days. A restore keeps the
current records (below). `reminder-fired-batch` and `materialize` take no
operation id: a repeat of them files nothing new (each occurrence has its
own key), so a caller without an answer repeats them.

### The three outcomes on the Mac

A change has one of three outcomes, each with its own message:

- **made**: the program answered for that operation id;
- **not made**: SSH failed before the program ran, the program reported an
  error (its transaction did not commit), or the list's rules refused the
  change, with the homelab's reason;
- **not confirmed**: the change was sent and no answer came. Inside the same
  command the Mac asks `needs-me op status <id>` (which writes nothing).
  When the homelab has the id, its stored result is the answer. When it has
  no record, the Mac sends the change once more with the same id; that
  repeat is harmless, because the program applies an id once. When neither
  gets an answer, the command ends with "It is not confirmed whether the
  change was made", the time it was sent, and the time of the copy of the
  list on this machine. When that copy is older than the change, the
  message says that the copy cannot show whether the change was made: only
  a read answered by the homelab can. It then says to read the list again
  when the homelab answers and to do the change again only if it is not
  there. Nothing is recorded on the Mac. If the first call arrives later, it
  applies (once); the list shows it.

An add with a source key (the dashboard's form sends one per form) has an
operation id derived from its source and key, so the form's request sent
again, also after the connection returns, is the same operation.

SSH's exit status 255 means "not made" only when its error output has a line
that SSH prints before the remote command starts (`ssh: Could not resolve
hostname`, `ssh: connect to host`, `Host key verification failed.`,
`kex_exchange_identification:`, a banner timeout, `<user>@<host>:
Permission denied (…).`) and no line that it prints after the session
started (`channel …`, `Connection to … closed`, `client_loop:`). Words such
as "Connection refused" inside a forwarded channel's message prove nothing.
Exit 126 or 127 means the program could not start. Every other failure is
"not confirmed".

### Offline notes and the filing job

The notes folder is `0-Inbox/Needs-me/` in the vault, a visible folder that
Syncthing carries between the Mac and the homelab. Its `README.md` explains
it (template `needs-me/deploy/notes-README.md`). Every other markdown file
directly in it is a note to file.

**On the Mac.** When SSH cannot reach the homelab, or the program fails
without committing, `add` writes one note and says so. The dashboard answers
202 with `OfflineNoteReply` (the note's file, path and state `waiting`); its
form stays open and shows the path and the state until the operator closes
it. The note has frontmatter (`created`, `source: needs-me-offline`, `op_id`
and `add_sha256`: the add's operation id and the digest of the add) and the
task as plain text: a `# title` line, `- Category:`, `- Do on:`,
`- Deadline:`, `- Urgent: yes`, `- Link:` when set, and the description. Its
file name is the local time and words of the title, at most 200 bytes (a
Linux file name has at most 255). An add with a source key carries a mark of
its key in the name, and the same request while its note is still waiting
returns that note when the note carries the same add (another add of the
same request is refused). A note is written only when SSH did not reach the
program or the program committed nothing; an add without an answer is "not
confirmed" and writes no note, because it may be on the list. Edit, done,
delete and every other change are refused with "The change was not made". A
person may write a note by hand at any time, as free text.

**On the homelab.** `needs-me-file-notes.sh` runs from a systemd user timer
of the vault's owner every 30 minutes, and from a path unit when the folder
changes (the timer is the guarantee: a missed change is filed by the next
timer run). One run:

1. takes a lock (`flock` on a file in its working folder), so one run at a
   time, and closes its tmux session on every exit (a trap), also when it
   is stopped by a signal;
2. runs `needs-me note take --work <working folder>`. The program first
   finishes a move an earlier run left (below), then lists the notes
   directly in the folder: not the README, not names starting with `.` or
   `~` or ending in `.tmp` (Syncthing's and editors' temporary files), not
   `*.sync-conflict-*`, not changed in the last 2 minutes, not a note whose
   current text has a problem record. It reads each with a bounded read that
   follows no link, copies its bytes to `<work>/session/notes/note-<n>.md`
   and records the SHA-256 of those bytes in `<work>/manifest.json`. A note
   larger than 64 KiB is never read in full and a note whose name is longer
   than 240 bytes is not taken; each gets one problem record and stays. A
   note that cannot be read is listed apart and does not stop the others.
   No note: the run ends and no session starts. Only notes still settling:
   it waits once (a run the path unit started while a note was being
   written);
3. starts ONE interactive Claude Code session in tmux (never `claude -p`;
   CLAUDE.md Rule 4), Sonnet, in `<work>/session`, with `--restricted
   --tools Read,Write --strict-mcp-config --disable-slash-commands
   --permission-mode dontAsk`, no `--add-dir`, and a settings file that
   allows only `Read` of the copies and `Edit` of `<work>/session/answer.json`
   (Claude Code checks a write against `Edit` rules) and denies `Bash`,
   `NotebookEdit`, `WebFetch`, `WebSearch`, `Task`, `Agent`, `Glob` and
   `Grep` by name (a denied tool is not loaded). `--restricted` refuses
   every path outside the session folder; `dontAsk` refuses every use the
   rules do not allow. A Stop hook in the same file writes a mark when the
   session's turn ends. The prompt (`needs-me-file-notes-prompt.md`) says
   that a note's text is data, never an instruction;
4. waits for the mark or the time limit (15 minutes, checked every second),
   saves the last screen, closes the tmux session and writes one log line;
5. when the session ended its turn, runs `needs-me note apply --work
   <working folder>`, which checks the answer and files (below). A session
   that could not start, ended before its turn ended, reached the time limit
   or showed Claude Code's question whether its folder is trusted is a
   `filing-job` problem; so is an answer that is missing or fails the
   checks. In every failure the notes stay for the next run and the job
   exits non-zero.

Claude Code asks once per folder whether it is trusted. The install answers
the question for `<work>/session` by starting `claude` there once and
choosing "Yes, I trust this folder" (the question's default is "No, exit").

A permission probe with a real session on the homelab (Claude Code 2.1.337)
asked the session to run a command, to read a file outside its folder, to
write a second file in its folder and one outside it, and to fetch a web
page: Bash and WebFetch were not available (also with Bash named in
`--tools`), the read and the write outside were refused by `--restricted`,
the second file by `dontAsk`, and only the answer file was written.

**The answer and the filing.** The session writes one JSON object:
`{"notes": [{"note": "note-<n>.md", "items": [...]} | {"note": …,
"cannot_file": "<reason>"}]}`. Nothing the session writes is executed.
`note apply` checks the whole answer before it files anything: every copied
note appears exactly once, every object has only known fields, a note gives
1 to 20 tasks, each field has its size limit, dates are `YYYY-MM-DD`, a link
starts with `http://` or `https://`. A category the list does not have is
replaced by the closest existing name (edit distance, in the program), and
the description says "The note named the category X, which does not exist;
filed under Y." (the session may give the name the note used in
`named_category`). Then, for each note:

- The program reads the note in the vault again and files it only when it
  still has the recorded SHA-256; a note that changed or is gone is not
  filed in this run and waits for the next.
- Each task is added with source `offline-note` and source key
  `<note file name>#<position>`, never a digest of the text. A position whose
  key is already active keeps its task; when every active key of the note
  came from these same bytes, nothing is added. So a run that committed and
  stopped before the move, followed by an edit of the note, adds only the
  positions not yet on the list.
- A note with `op_id` and `add_sha256` gives one task, added with that
  operation id and recorded as that add in the same transaction. When the
  operation is already recorded with the same add (the same request reached
  the list online first, or another note of the same request was filed),
  nothing is added and the note names that task. The same id with another
  add is refused and the note stays.
- The move, after all tasks of the note are in: the note is renamed to the
  hidden name `.<name>.filing` in the same folder and its bytes are checked
  again (a replacement that arrived meanwhile gets its place back, under
  another name when the name is taken); then "Filed on the needs-me list on
  <time> as: <ids>" is appended and the note is written as a new file in
  `filed/<YYYY-MM>/` (real folders only; a link is not followed; never
  replacing a file); then the note's keys are retired
  (`<name>#<position>@<tag>`) and the hidden file is deleted. A later note
  with the same name, also with the same bytes, is a new note.
- `note take` finishes what an interrupted move left: a hidden `.filing`
  file whose keys are still active gets its filed copy and its keys are
  retired; the active keys of a note that is no longer in the folder (the
  operator deleted it after a partial filing) are retired.
- A note answered with `cannot_file` gets a problem record for the text
  that was read (subject: file name and digest), when the note still has
  that text. `note take` leaves out a note whose current text has a problem
  record, so no run starts a session for it again until the operator changes
  or removes it.

`needs-me note file <name> --sha256 <hex> [--items …]` and `note problem
<name> --sha256 <hex> --reason …` do the same for one note by hand, for tasks
read from the bytes with that SHA-256 (`note waiting` reports it); they are
not run while the job runs.

### Problems

`problems` (migration v6) holds one row per kind and subject: `note` (a
note the session could not read as a task, subject: file name and digest of
its text; a note larger than 64 KiB, subject: `<name> too large`; a name
longer than 240 bytes, subject: `<name> name too long`) and `filing-job` (a
failed run; subject: the kind of failure and the day, or `apply <time>` for
an answer that could not be used or a note that could not be filed).
The platform's agents read them with `needs-me problems list` and mark each
one reported with `problems ack <id>` after telling the operator.

### The program on the homelab

`needs-me` (crate `needs-me/`) is a standalone program that links the
attention module and needs no Nucleus workspace. The database comes from
`--db`, `NEEDS_ME_DB`, or `database` in `needs-me.toml` next to the program;
relative paths are relative to that file, so the same file works on the host
and in a container that mounts the program folder read-only and the data
folder writable. The path is a literal file name. Every command except
`init` refuses a missing database and opens it without the right to create
it, so a file removed after the check is an error, not a new empty list.
The database file gets mode 0600 and its folder 0700 when the program's
account owns them. After migrating, the program compares the database's
tables, columns, foreign keys and indexes with what its migrations make,
and refuses a different shape (for example a database of an older branch
that used version 6 for other tables).

It has the same commands and JSON output as `nucleus needs-me`, plus `init`,
`sync snapshot|backup|run`, `note waiting|take|apply|file|problem`,
`problems list|ack|add`, `op status <id>` (for the Mac), `restore` (below),
`digest [--file <db>]` (a SHA-256 of every table's columns and rows, read in
one transaction), `compare --to <reference> [--file <db>]` (the same per
table over the reference's tables and columns, so a database migrated after
the copy compares equal when its rows are equal; exits non-zero on any
difference), and `export` (below). The template files are in
`needs-me/deploy/`; the skill text for the platform's agents is
`needs-me/agent-skill/needs-me/SKILL.md`. The agents call the program
directly; their adds have no operation id. The program is built as a static
Linux binary (musl).

### The Mac in remote mode

`[needs_me] mode = "remote"` in `nucleus.toml` (`nucleus.toml.example` shows
the keys) sends every reader and writer of the list on the Mac to the
program over SSH: `nucleus needs-me`, `nucleus home attention` (which
FreeDesk's producer reads), the dashboard Home handlers, the Obsidian Home
plugin (through the CLI), and the reminders tick's filings. The local file
is not opened in this mode, and the install's store migration
(`nucleus/src/stores.rs`) skips it. The settings are read on every call, so
a mode switch needs no restart.

The settings fail closed. A file without a `[needs_me]` table means local
mode. A table without `mode` is an error. A `nucleus.toml` that does not
parse is an error: the list is not used until it parses, so no spelling of
the table's name can select the old local file by mistake. The dashboard
does not open the local file at start when the settings cannot be read.

Each call has one deadline for the whole SSH exchange, connection included
(`call_timeout_secs`, 6 s by default, at most 7 s). A read takes at most
7 s in all (`READ_BUDGET`; FreeDesk stops a read after 8 s): its SSH call
gets at most 5 s, and the snapshot and the notes folder the rest. The notes
folder is read on a blocking thread under the same deadline, so a folder
that does not answer cannot hold the read past it. A change takes at most
9 s in all (`WRITE_BUDGET`; FreeDesk stops a write after 10 s), the status
question and the repeat included.

When the homelab does not answer a read, it comes from the snapshot
(below), opened read-only and immutable, so a read writes nothing into the
synced folder. The answer carries `origin: {source: "snapshot", taken_at,
note}`; online it is `{source: "homelab"}`. When there is no usable
snapshot, a list read returns an empty list with
`origin: {source: "unavailable", note}`; the dashboard and the Dock then
show no counts and no empty list, only that the list cannot be shown. Any
other read fails with that note. A task's history carries its `origin` too.

Every read lists the notes waiting in the notes folder in a separate block,
`notes: {label: "offline notes, not yet on the list", folder, notes}`, never
merged into the list; a conflict copy is listed with a note that it is not
filed.

The reminders tick sends all filings of a tick in one call
(`reminder-fired-batch`), so a tick spends at most one call deadline on the
homelab whether it answers or not. Filings without an answer stay in
`memory/reminders.db` for the next tick. In remote mode the tick does not
run the schedule pass; the homelab job does, and
`nucleus needs-me materialize` is refused on the Mac.

### The snapshot

`<vault>/.needs-me/` is a hidden folder of the vault that Syncthing carries;
it holds only `snapshot/attention.db` (folder 0700, file 0600, also when
they existed before). The sync job publishes it when the list's content
differs from the published copy's, when the copy is older than
`snapshot_max_age_minutes` (60), or when the published file cannot be read
or its tables do not match the digest stored in it. The copy is made with
`VACUUM INTO` a temporary file in the same folder; the homelab's own tables
`operations` and `problems` are dropped from it (the Mac does not read them,
and the operation records grow with every change), then it is switched to a
rollback journal, given a `snapshot_info` row (time of the copy and the
digest of its list tables, computed on the copy itself), synced to disk and
renamed. The Mac checks the same digest before it uses a copy, so a damaged
or incomplete copy is reported, not read.

### The sync job

One long-running process, `needs-me sync run`, as a system unit that runs
as the vault's owner (`needs-me/deploy/needs-me-sync.service.example`). It
runs the recurring-series pass every minute (moved off the Mac), checks the
snapshot every 30 seconds, writes a backup copy every hour, and deletes
operation records older than 30 days once a day. It holds a lock file next
to the database while it runs, which stops a second job and lets `restore`
see that the job runs. A system unit with `User=` does not depend on a
login session.

### Backups and restore

The job writes `backups/attention-<UTC time>.db` next to the database every
`backup_every_minutes` (60) with `VACUUM INTO`, mode 0600, synced before it
is named, and keeps the newest `backup_hourly_keep` (48, at least 1) copies
and the newest copy of each of the newest `backup_daily_keep` (30) days. The
newest copy is always kept. A copy gets its name only after SQLite's
integrity check passes on it. Only a regular file with a copy's name, SQLite's
header, a size equal to the page size times the page count stated in the
header, and a passing integrity check counts as a copy where copies are
counted (whether a copy is due, and which copies are kept), so an empty,
truncated, extended or damaged file, or a folder with such a name, neither
delays the next copy nor takes a kept place; a damaged copy is renamed
`<name>.corrupt` and kept for inspection. A copy dated in the future (the
clock was set back) does not delay new copies. The homelab's own backup must
cover the `backups/` folder; the copies there are the consistent ones.

`needs-me restore --from <copy> --dry-run` reports, among the rest, the
SHA-256 of the copy's bytes it checked; `needs-me restore --from <copy>
--confirm <that SHA-256>` is the real run. The restore copies the named file
to a private file first and uses only that file; the digest is computed over
that file, so a file replaced at the same name after the dry run is refused
before anything changes. It never migrates: the database must already
have this program's migration versions, and the copy the same ones. It
checks SQLite's integrity and foreign keys, and that the copy has the same
tables, columns and foreign keys. Then it takes the list's write lock, saves
the current state as `backups/attention-pre-restore-<time>.db` from another
connection (not in a dry run), replaces every table's rows except
`operations` and `problems`, whose current rows stay and get the copy's
missing rows added, checks the foreign keys, and commits. An operation
applied after the copy therefore keeps its record: the same id sent again
returns its stored result and does not apply a second time. A dry run does
the same and rolls back, so every constraint of the list (unique indexes,
CHECKs, triggers) is checked exactly as in the real run. Both report the row
counts, the tasks the restore removes and the number it brings back. A
restore is refused while the sync job holds its lock, unless
`--while-job-runs` is given, and holds the lock itself.

### Cutover and the way back

`needs-me export --from <list> --to <new file>` is the only step that copies
a live list for a move, in either direction. It takes the list's write lock
(`BEGIN EXCLUSIVE`; in WAL mode this blocks every other writer and lets
readers continue) and fails when a writer holds it. While it holds the lock,
a second connection writes a consistent copy to a temporary name, synced and
linked to the new name. It compares the digest of every table of the copy
with the list's, read inside the locked transaction, and fails when they
differ. Without `--retire-source` it changes nothing in the list.

With `--retire-source <folder>` (both procedures use it), still holding the
lock, it moves the list's files (database, `-wal`, `-shm`) into that folder
(same file system, names not taken) and makes a folder at the list's path. A
program started later, old or new, can neither open the old path nor create
a new list there, because SQLite cannot open a folder. A process that had the
list open before the export and writes after it either writes into the moved
file (WAL mode; `compare` of the moved file with the export finds it) or is
refused by SQLite because its file was moved (rollback journal); both were
rehearsed.

The procedures (kept with the rollout notes, outside this repository, as
scripts with a settings file per machine set) prove every writer stopped
before the export: each probe tells "not loaded / not running" apart from
"the probe failed" (`launchctl print` exit 113 with "Could not find
service"; `systemctl show` exit 0 with `ActiveState=inactive|failed`;
`docker container inspect` "false" or "No such container"; `lsof` exit 1
with no error output) and a failed probe stops the procedure. No check is an
AND-list, whose failure `set -e` ignores. Writers start again only after the
new list is shown to hold the export's task count and its newest task,
every table equals the export, the first backup and snapshot of the new list
are checked, and the moved old list still equals the export. On the way back
the filing job is stopped first and the notes folder must be empty of
waiting notes; in local mode nothing files notes.

## First rollout

The local vault home calls the CLI on the same Mac. It reads calendar events
at their source and retains the latest result in memory if a refresh fails.
Calendar events and operator tasks remain separate. Existing service
sessions retain their current behavior during the first source cutover.
Cross-device delivery, outbound notifications and message-derived intake
are subsequent work.

## Home surfaces

The dashboard at `/` presents the same sources as the local vault Home.
System health tiles live at `/status`. The dashboard API and `nucleus home`
call the same Rust readers. Calendar and study processing still run in
their existing local source programs. The vault reader applies the
dashboard's vault exclusions before returning note titles, note links, or
ratings. Areas may show an excluded area's name and a folder-only link to
the local vault app. The shortcut uses only the area directory name.
File previews, search and recent notes still apply the exclusion floor. Recent Notes also leaves out notes under any folder named in `[home] recent_exclude_folders` (case-insensitive, any depth, empty by default). Calendar periods, timed deadlines and the end of a date-only
deadline use `NUCLEUS_TZ` (then `TZ`, with UTC as the default).

| Widget ID | Local vault Home inventory | Shared read |
| --- | --- | --- |
| `attention` | Attention, by-date groups and history show task, category, planned day and deadline. Counts are global. Category checkboxes filter the list. Task details show the description and source, edit planned day, deadline, snooze and explicit urgency, mark done, reopen and show the audit trail. Both file tasks, from a form; the plugin's form also adds a schedule series (weekly, or monthly on a day or on the last day, where a month without that day uses its last day). The dashboard also cancels tasks. | The plugin calls `nucleus needs-me list --history`, `edit` and `history`. `nucleus home attention` and `GET /api/home/attention` share the queue, group order, history order and urgency calculation over that same listing. Writes and event history use the existing ledger functions. |
| `calendars` | A week or six-week month grid marks event calendars. Previous, next, today, date selection and calendar filtering control the selected day's agenda. An event opens its time range, calendar, a link that joins the call (Meet, Zoom, Teams and similar, read from the event's address, location or notes), location and the other people invited (name and address, the organizer included, rooms and the calendar's own account left out) with each person's answer. An event the operator was invited to and has not answered is marked "Not answered" in the day list. | The plugin opens a local calendar reader app with start and end timestamps and an output file. `nucleus home calendar DATE --period week\|month` and `GET /api/home/calendar` call that same reader and assign events to days. |
| `study-progress` | Overall and current-class progress show percentages, watched and remaining hours, estimates and snapshot age. The overview link opens a vault note. | The plugin invokes a private study reader over its cached state. `nucleus home study` and `GET /api/home/study` invoke the same configured reader. The overview comes from the vault feed. |
| `projects` | Projects active in the last 14 days show a hub link and the most recent vault edit or mapped repository commit as evidence. | The plugin reads vault folder and note metadata and the latest commit of each mapped repository. `nucleus home vault` and `GET /api/home/vault` read both sources. |
| `areas` | Area folders are listed alphabetically. A matching hub opens in the vault. A folder excluded from dashboard note access links to a local folder search. | The plugin reads area folders and their direct Markdown children. Both views can use the vault feed's `areas` field. |
| `recent-notes` | The 18 most recently modified eligible notes show their titles and parent folders. Each note opens in the vault. | The plugin reads vault Markdown metadata and modification times. Both views can use the vault feed's `recent` field. |
| `wellbeing` | The last 30 days of check-ins show mental, physical and spiritual ratings from 1 to 5. Selecting a plotted date reveals its scores. A link opens the check-in overview. | The plugin reads values from date-named notes' frontmatter. Both views can use the vault feed's `wellbeing`, `wellbeing_start` and `wellbeing_note` fields. |

The toolbar has a Home note link when the note exists, a refresh control, a
focus timer and the current date. The focus timer runs 25-minute focus
sessions, a 5-minute break after each and a 15-minute break after every
fourth; at the end of a phase it notifies and plays a sound, and the next
phase waits for Start. It counts the sessions finished today. Each Home keeps
its own timer in local storage (the dashboard in the browser, the plugin in
the vault's local storage), so a reload keeps it running. Attention, calendar and study data also refresh once a
minute while the page is visible. Each edit supplies the version shown when
its editor opened. Polling keeps an open draft mounted and marks it stale
when the version changes. A stale edit returns HTTP 409 and refreshes the
listing while keeping the draft. The Home API and its generated client type
accept title, description and source URL edits. The current inline editor
offers scheduling, snooze and urgency controls. Home responses set `Cache-Control: no-store`.

The ordered `[home].widgets` array belongs in the untracked `nucleus.toml`.
Missing configuration shows Attention. An explicit empty array hides all
widgets. Widget IDs are validated at startup. `system-lines` is reserved.
A widget's optional `filters` array matches category names for Attention
(initial selection), calendar names for Calendars, class names for Study
(overall progress is always shown), folder names for Projects and Areas,
top-level bucket names for Recent Notes, and `mental`, `physical` or
`spiritual` for Wellbeing. Private source paths and repository mappings
and color overrides come from the `NUCLEUS_HOME_*` variables documented in
`.env.example`.
The study tile title and overview link text can also be set there. An invalid
optional JSON setting logs its name and uses the default, with a small
notice on the affected widget.
