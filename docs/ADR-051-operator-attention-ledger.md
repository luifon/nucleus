# ADR-051 — Operator attention ledger

**2026-12-07:** ADR-052's fourth round removed the reminders and their tick. A series whose trigger is a reminder files nothing any more. In remote mode the home server's sync job runs the schedule pass, as before; in local mode the pass now runs only with `nucleus needs-me materialize`. The `reminder-fired` commands are unchanged.

**2026-12-09:** ADR-054 gives the `calendars` widget a second source: with `NUCLEUS_HOME_CALENDAR_FILE` set, `GET /api/home/calendar` reads a delivered calendar file instead of running the reader app, and the tile shows the file's state, its time and the days it does not cover. With only `NUCLEUS_HOME_CALENDAR_APP` set the tile reads the app as described below.

**2026-12-10:** ADR-052's eleventh round removed `needs-me reminder-fired` and `reminder-fired-batch`, which nothing had called since the fourth round, and the Mac's path that sent them to the homelab program. `materialize` is now the only change without an operation id. The text below about the reminders tick's filings describes the removed parts. A series whose trigger is a reminder is still stored, listed and edited, and files nothing. The ledger's tables are unchanged. Those two commands never carried an operation id, so the `operations` table holds no record of them.

**2026-12-10:** The same round removed `nucleus home calendar`, `nucleus home study` and `nucleus home vault`, which nothing called; the dashboard's `/api/home` routes serve those feeds, and "Home surfaces" below names only them. `nucleus home attention` stays unchanged.

**2026-12-21:** [[ADR-055]] moved the folder of the offline notes from `0-Inbox/Needs-me/` to `2-Daily-Notes/_needs-me/`, with `filed/` below it, and the `projects` widget reads `3-Projects/<group>/<project>`. The text below is updated.

**2026-12-30:** `needs-me category-remove` was added ("Removing a category" below). Before, a category could only be added.

## Decision

A task for the operator is a concrete action the operator owns and will not
do immediately. Agents ask when ownership or the need to track it is unclear.
Completion and cancellation preserve the record. Categories are controlled by
the operator and can be added or removed by an agent after approval
("Removing a category" below).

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

An edit can also set `category` to an existing category. As with add, the
ledger matches the name without regard to ASCII case and stores its original
spelling. An unknown name returns the available categories. In remote mode
the CLI sends the full JSON over SSH. Older homelab programs reject the
unknown field before applying any part of the edit.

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

### Removing a category

`needs-me category-remove <name> --move-to <category>` moves every item of
the category, open and closed, and every recurring series to an existing
category, and deletes the category, in one transaction. The answer gives the
number of items and series moved. Both names are matched without regard to
ASCII case. An unknown name, an unknown target and a target equal to the name
are refused, and nothing changes. Like the other changes it has an operation
id in remote mode, so a request sent again after a lost answer returns the
stored result. In local mode a second request is refused, because the name no
longer exists.

- **History.** Each moved item gets an `updated` event with the old and new
  category under `changes`, as an edit of the category does, and the removed
  name under `category_removed`. Its `updated_at` changes, so an editor opened
  before the removal is told to reload. The items keep their order among
  themselves in a list sorted by the last change, and are above items that
  changed earlier. Only an imported time without a zone can get another
  place: the removal reads it as UTC, the dashboard in its own zone. Each moved series gets an `updated` event in
  `attention_series_events` with the same two names. No other field changes.
- **A repeated add.** The original filing in the `created` event is not
  changed. An add with a source key that names the removed category still
  returns its item when the other details are the same; the item is returned
  with its present category. An add from the Mac has an operation id derived
  from its key: while the record of that operation is kept (30 days), a
  repeat returns the stored answer of the first add, which shows the item as
  it was filed, with the removed category. For an older item without a stored
  filing, the program finds the removed name in the item's events. A new add
  that names the removed category is refused.
- **A repeated import** of an old snapshot must name an existing category; the
  target works, because the category is not part of the compared source data.
- **A note** that names the removed category is filed like a note with any
  other unknown category ("Offline notes and the filing job"): under the
  existing name with the smallest edit distance, which can be another one than
  the target, and the description says so. When the removal commits in the
  moment between the filing job's check of the answer and its write, that
  note is reported as failed, stays taken, and the next run files it.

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
after a fifth and a sixth review of this design (below); the live list is
not switched yet.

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

**After the sixth review.** The review broke the checks the fifth round had
added around a note that could still change while it was filed: a
replacement that arrived during the move could be archived with the old
note's task ids, a partial filing followed by a rename or reorder could add
a task twice, a copied or invented operation id in a note's frontmatter
could create or reuse an add's receipt, and the move procedures could miss a
write by a connection opened before the export, accepted failed probes and
could not be run again after a partial success. The changes remove the
conditions those findings need. The filing job takes a note out of the vault
(one rename into a folder outside the vault) before anything reads it, so a
taken note cannot change and every later step works on the same bytes; the
SHA-256 checks of the job, the hidden-name move, its put-back and recovery,
and the retirement of keys are gone. A note carries no operation id in its
text; the Mac names the note by the add's operation id and creates it only
under that name. The export no longer moves the old list; instead both
procedures refuse to continue while any process has the list's files open,
compare the old and the new list by content, and rename the old list to a
dated name only at the end. Restore refuses while the filing job runs.

Anyone who can write into the vault's notes folder can add tasks to the
list: the folder is the offline input, and the program does not decide who
wrote a note. The worst case is an unwanted task, which the operator
deletes. A note's name cannot make the program attach the note to an
existing task or record an operation (below).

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
again, also after the connection returns, is the same operation. When a
note of that operation id exists in the notes folder or in its `filed/`
folders (below), the request was written as that note already: the Mac
does not send it and returns the note.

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

The notes folder is `2-Daily-Notes/_needs-me/` in the vault, a visible folder that
Syncthing carries between the Mac and the homelab. Its own note, `Needs me
index.md` (CLAUDE.md Rule 9.9; template `needs-me/deploy/notes-folder-index.md`),
explains it. That note is never filed, moved or deleted, under that name or
under the older names `README.md` and `index.md` (any letter case), or under
any name whose last word is `index` and that holds the words `needs` and `me`
(`notes::classify`, `core::vault::list_note::is_list_note_of`). `Stock
index.md` is a task note and is filed. When the folder holds more than one
such note, none of them is filed: the filing job records a problem and the
Mac's block shows each with the reason. Every other markdown
file directly in the folder is a note to file.

**On the Mac.** When SSH cannot reach the homelab, or the program fails
without committing, `add` writes one note and says so. The dashboard answers
202 with `OfflineNoteReply` (the note's file, path and state `waiting`); its
form stays open and shows the path and the state until the operator closes
it. The note has frontmatter (`created`, `source: needs-me-offline`) and the
task as plain text: a `# title` line, `- Category:`, `- Do on:`,
`- Deadline:`, `- Urgent: yes|no`, `- Link:` when set, `- Source:`,
`- Source key:` when set, and the description as given. Its
file name is words of the title followed by ` (op <operation id>).md`, the
id of the add the command sent, at most 200 bytes (a Linux file name has at
most 255). Words of the title that match the exclusion floor of ADR-035
(`password`, `secret`, …) are left out of the name, because Syncthing does
not copy a file with such a name; the text keeps the whole title (2026-12-21).
The note is created only under that name and never replaces a
file, so the same add written twice (a repeat inside the command, or the
dashboard's request sent again while offline) is one note. When a note of
that operation id exists, in the folder or filed, under the same name it is
returned; under another name (the same request with another title) the add
is refused. A note is written only when SSH did not reach the
program or the program committed nothing; an add without an answer is "not
confirmed" and writes no note, because it may be on the list. Edit, done,
delete and every other change are refused with "The change was not made". A
person may write a note by hand at any time, as free text.

**On the homelab.** `needs-me-file-notes.sh` runs from a systemd user timer
of the vault's owner every 30 minutes, and from a path unit when the folder
changes (the timer is the guarantee: a missed change is filed by the next
timer run). One run:

1. takes the filing lock (`flock` on `notes-taken.lock` next to the
   database; `needs-me note paths` names it), so one run at a time and never
   during a restore or a filing by hand, and closes its tmux session on every
   exit (a trap), also when it is stopped by a signal;
2. runs `needs-me note take --work <working folder>`. The program first
   continues the notes an earlier run took (below), then lists the notes
   directly in the folder: not the folder's own note, not names starting with `.` or
   `~` or ending in `.tmp` (Syncthing's and editors' temporary files), not
   `*.sync-conflict-*`, not changed in the last 2 minutes. It **takes** each
   one before it reads it: it makes the folder `notes-taken/<take id>/` next
   to the database (outside the vault, not synced; the take id is the UTC
   time and 8 random hex digits) and renames the note into it. A take is
   always this one rename: at its start the program compares the device ids
   of the notes folder and `notes-taken/`, and when they differ (the
   database is on another file system than the vault) it takes nothing and
   exits with an error that says so (`note file` checks the same). From
   then on nothing else writes the taken note. It copies each taken note to
   `<work>/session/notes/note-<n>.md` (a bounded read that follows no link)
   and names the take of each copy in `<work>/manifest.json`. A note larger
   than 64 KiB and a note whose name is longer than 227 bytes are not taken;
   each gets one problem record and stays. A note that cannot be read is
   listed apart, is not taken and does not stop the others. No note: the
   run ends and no session starts. Only notes still settling: it waits once
   (a run the path unit started while a note was being written);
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
   checks. In every failure the taken notes stay for the next run and the
   job exits non-zero.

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
`named_category`). Then, for each taken note:

- Its tasks are added in one transaction, each with source `offline-note`
  and source key `<take id>#<position>`. When the take id has tasks already
  (an earlier run committed them), nothing is added.
- When the note's original file name carries an operation id
  (` (op <id>).md`) that the operations table holds as an applied add (the
  same request reached the list online before its note was filed), and the
  add read back from the note's text has the digest stored for that
  operation, nothing is added for the note, and a problem record and the
  archive say why. The program reads the add back only from the exact form
  the Mac writes (`notes::parse_written`); a note in any other form, or with
  any field changed, gives no add or another digest and is filed as a new
  note, so a name cannot hide a hand-written note. The name is used for
  this skip only: it never records an operation, never makes the program
  return an existing task for the note, and a name with an id the table
  does not hold files the note as a new note.
- The archive, after the transaction: the taken note's bytes, then "Taken on
  <time> and filed on the needs-me list as: <ids>" and the line
  `needs-me-take: <take id>`, written into the vault's `filed/<YYYY-MM>/`
  (the month of the take; real folders only; a link is not followed) as a
  new file named `<name without .md> [<take id>].md`, so the name depends
  only on the take. It is created only when no file has that name and
  never replaces a file. When that file exists and ends with the take's
  `needs-me-take:` line, it is the archive; when it exists without that
  line, nothing is written and the taken note stays for the operator (the
  run reports the note as failed). Then the taken note and its folder are
  deleted.
- A note answered with `cannot_file`, and a taken note larger than 64 KiB,
  are archived the same way with "Not filed on the needs-me list: <reason>"
  and get one problem record that names the archive. A taken note that
  cannot be read stays taken, with one problem record, for the operator.

A run can stop at any point; the next `note take` continues from the taken
note with the same take id. Stopped before the note was moved into its
folder: the empty folder is deleted and the note, still in the vault, is
taken again. Stopped after the take: the taken note goes to the session
again. Stopped after the transaction: the archive is written without a
session and nothing is added. Stopped after the archive: the file of the
archive's name ends with the take's `needs-me-take:` line, so it is the
archive, no second one is written, and the taken note is deleted. A note
written again in the vault after it was taken (an edit that Syncthing brings
back, a copy of a filed note) is a new note for a later run: its tasks are
added again, and the operator deletes the second task.

`needs-me note file <name> --sha256 <hex> [--items …]` files one note by
hand: it refuses while the filing lock is held, checks the tasks, checks
that the note has the bytes with that SHA-256 (`note waiting` reports it),
takes it and files it as above. When the taken bytes differ (a replacement
arrived between the check and the take), nothing is filed and the job files
the taken note in its next run.

**Known limits.** These cases are accepted and not handled:

- A program that keeps a note open for writing on the homelab across the
  take and writes to it afterwards writes into the taken note after the
  session read it; nothing in this setup does that, because Syncthing
  writes a temporary file and renames it over the note.
- A person who deletes an archive file between a stopped run and the next
  run makes that run write the archive again under the same name, while
  the tasks are not added again.
- A keyed add repeated online in the short time after its note was taken
  on the homelab and before the Mac sees the archive can give a second
  task, which the operator deletes.

### Problems

`problems` (migration v6) holds one row per kind and subject: `note` (a
taken note that was not filed, subject: `<take id> not-filed`,
`<take id> skipped` or `<take id> unreadable`, with the file name, the
reason and the archive's path; a note larger than 64 KiB in the folder,
subject: `<name> too large`; a name longer than 227 bytes, subject:
`<name> name too long`) and `filing-job` (a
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
`sync snapshot|backup|run`, `note waiting|paths|take|apply|file`,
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

The Mac's SSH key can be limited on the homelab to a forced command that
allows only the commands of `nucleus needs-me`, each in one fixed form, and
`op status`. That script is part of the operator's setup, outside this
repository. A new command, for example `category-remove <name> --move-to
<category>`, must be added to its list. The script refuses with exit 126, so
the Mac reports a command that is not on the list as not made.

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
`--while-job-runs` is given, and holds the lock itself. It is always refused
while the filing job of offline notes holds the filing lock
(`--while-job-runs` does not change this), and it holds that lock for its
whole run, so a run that the filing timer or path unit starts meanwhile
finds the lock held and does nothing. The restore procedure stops the
filing timer and path units first and starts them again after the restore.

A restore to a copy made before notes were filed removes those notes' tasks
(the dry run lists them among the removed tasks); the archived notes stay in
`filed/<YYYY-MM>/`, and the pre-restore copy keeps the rows. The operator
adds those tasks again by hand or writes their notes again into the folder.
A note taken but not yet archived when the restore runs has no tasks after
it, so the next run gives it to the session again and files it.

### Cutover and the way back

`needs-me export --from <list> --to <new file>` is the only step that copies
a list for a move, in either direction. It moves the log into the database
file (`wal_checkpoint(TRUNCATE)`, best effort), takes the list's write lock
(`BEGIN EXCLUSIVE` in WAL mode, `BEGIN IMMEDIATE` with a rollback journal)
and fails when a writer holds it. While it holds the lock, a second
connection writes a consistent copy to a temporary name, synced and linked
to the new name. It compares the digest of every table of the copy with the
list's, read inside the locked transaction, and fails when they differ. It
changes nothing in the list.

The switch and the way back are attended, one-time procedures that the
operator runs from the Mac and watches; they are scripts with a settings
file per machine set, kept with the rollout notes outside this repository.
Each one:

1. stops every writer and proves each stopped: `launchctl print` exit 113
   with "Could not find service"; `systemctl show` with
   `ActiveState=inactive|failed`; `docker container inspect` "false" or "No
   such container";
2. refuses to continue while any process has the list's database, `-wal` or
   `-shm` file open (`lsof` on those paths, as root on the homelab). Any
   process id printed is a refusal whatever lsof's exit code (lsof exits 1
   when one of several named files is not open, also when it printed a
   holder of another); with nothing printed, only exit 1 with no error
   output proves that nothing has them open. A failed `lsof` is a refusal.
   This replaces the fence of the fifth round: a writer that has the list
   open cannot be missed, because the procedure does not start while one
   exists;
3. exports the list;
4. imports the export on the other machine, without opening it with any
   writer;
5. compares the old list and the new list by content: the row count and a
   SHA-256 over every row read in a fixed order, for every table, computed
   by `needs-me digest` on each machine (the same build on both); the
   tables, their columns, their row counts and their digests must be equal;
6. points the Mac at the new list (`[needs_me]` added or removed), checks
   `lsof` again, renames the old list to a dated name (kept), compares the
   renamed file with the new list again, and only then starts the writers.

Every probe that fails, times out (each has a limit) or prints nothing stops
the procedure and names the step. Each script is run again from the start
after any refusal; every step checks the state an earlier run left (an
import that equals the export is kept, a different one is renamed and
replaced; a renamed old list skips the steps before the rename; after the
rename a recorded state skips the comparison, because the writers may have
started) and says what a second run does. On the way back the filing job is
stopped first, and no note may wait, settle or be taken on the homelab, and
no note may wait on the Mac; the operator confirms that Syncthing shows both
vaults up to date. In local mode nothing files notes.

## First rollout

The local vault home calls the CLI on the same Mac. It reads calendar events
at their source and retains the latest result in memory if a refresh fails.
Calendar events and operator tasks remain separate. Existing service
sessions retain their current behavior during the first source cutover.
Cross-device delivery, outbound notifications and message-derived intake
are subsequent work.

## Home surfaces

The dashboard at `/` presents the same sources as the local vault Home.
System health tiles live at `/status` (2026-12-10, ADR-052 fourteenth
round, second part: the status page and its tiles were removed). The dashboard API calls the Rust
readers; `nucleus home attention` calls the attention reader. Calendar and study processing still run in
their existing local source programs. The vault reader applies the
dashboard's vault exclusions before returning note titles, note links, or
ratings. Areas may show an excluded area's name and a folder-only link to
the local vault app. The shortcut uses only the area directory name.
File previews, search and recent notes still apply the exclusion floor. Recent Notes also leaves out notes under any folder named in `[home] recent_exclude_folders` (case-insensitive, any depth, empty by default). Calendar periods, timed deadlines and the end of a date-only
deadline use `NUCLEUS_TZ` (then `TZ`, with UTC as the default).

| Widget ID | Local vault Home inventory | Shared read |
| --- | --- | --- |
| `attention` | Attention, by-date groups and history show task, category, planned day and deadline. Counts are global. Category checkboxes filter the list. In the dashboard each one shows the category's number of open tasks that the list can show, 0 included, whatever is selected. Task details show the description and source, edit planned day, deadline, snooze and explicit urgency, mark done, reopen and show the audit trail. Both file tasks, from a form; the plugin's form also adds a schedule series (weekly, or monthly on a day or on the last day, where a month without that day uses its last day). The dashboard also cancels tasks. | The plugin calls `nucleus needs-me list --history`, `edit` and `history`. `nucleus home attention` and `GET /api/home/attention` share the queue, group order, history order and urgency calculation over that same listing. Writes and event history use the existing ledger functions. |
| `calendars` | A week or six-week month grid marks event calendars. Previous, next, today, date selection and calendar filtering control the selected day's agenda. An event opens its time range, calendar, a link that joins the call (Meet, Zoom, Teams and similar, read from the event's address, location or notes), location and the other people invited (name and address, the organizer included, rooms and the calendar's own account left out) with each person's answer. An event the operator was invited to and has not answered is marked "Not answered" in the day list. | The plugin opens a local calendar reader app with start and end timestamps and an output file. `GET /api/home/calendar` calls that same reader and assign events to days. |
| `study-progress` | Overall and current-class progress show percentages, watched and remaining hours, estimates and snapshot age. The overview link opens a vault note. | The plugin invokes a private study reader over its cached state. `GET /api/home/study` invokes the same configured reader. The overview comes from the vault feed. |
| `projects` | Projects (`3-Projects/<group>/<project>`) active in the last 14 days show a hub link and the most recent vault edit or mapped repository commit as evidence. | The plugin reads vault folder and note metadata and the latest commit of each mapped repository. `GET /api/home/vault` reads both sources. |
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
(2026-12-09, ADR-052 tenth round: the reserved `system-lines` id was
removed; a settings file that names it is refused as an unknown widget id.)
A widget's optional `filters` array matches category names for Attention
(initial selection), calendar names for Calendars, class names for Study
(overall progress is always shown), folder names for Projects (without the group) and Areas,
top-level bucket names for Recent Notes, and `mental`, `physical` or
`spiritual` for Wellbeing. Private source paths and repository mappings
and color overrides come from the `NUCLEUS_HOME_*` variables documented in
`.env.example`.
The study tile title and overview link text can also be set there. An invalid
optional JSON setting logs its name and uses the default, with a small
notice on the affected widget.
