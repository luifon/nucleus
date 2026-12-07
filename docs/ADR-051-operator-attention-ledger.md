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

Status: built 2026-12-07; the live list is not switched yet.

**Requirement.** The operator wants the list to be a proper database with
backups that the Mac uses, and agents of a separate multi-agent platform on
the homelab must read and write the same list.

**Decision.** The list is one SQLite database on the homelab. While the
homelab cannot be reached, the Mac only reads a copy and adds new tasks.
Every other change waits until the homelab is back.

A first design also let the Mac edit, complete and recategorize tasks while
the homelab was offline. That needed a merge of changes made on two
machines, a correction for the difference between their clocks, and rules
for which change wins. It was built once, reviewed twice, and both reviews
found loss and ordering defects in that part. It was dropped as more
machinery than a personal list needs. On 2026-12-06 the operator accepted
"add only while the homelab is offline".

### The program on the homelab

`needs-me` (crate `needs-me/`) is a standalone program that links the
attention module and needs no Nucleus workspace. The database comes from
`--db`, `NEEDS_ME_DB`, or `database` in `needs-me.toml` next to the program;
relative paths are relative to that file, so the same file works on the host
and in a container that mounts the program folder read-only and the data
folder writable. The path is a literal file name. Every command except
`init` refuses a missing database, and an existing database file gets mode
0600. It has the same commands and JSON output as `nucleus needs-me`, plus
`init`, `sync apply|snapshot|backup|run`, `problems list|ack`,
`restore --from <copy> [--dry-run] [--while-job-runs]`, and
`digest [--file <db>]` (a SHA-256 of every table's columns and rows, read in
one transaction, for comparing two copies). The template files are in
`needs-me/deploy/`; the skill text for the platform's agents is
`needs-me/agent-skill/needs-me/SKILL.md`.

The program is built as a static Linux binary (musl).

### The Mac in remote mode

`[needs_me] mode = "remote"` in `nucleus.toml` (`nucleus.toml.example` shows
the keys) sends every reader and writer of the list on the Mac to the
program over SSH: `nucleus needs-me`, `nucleus home attention` (which
FreeDesk's producer reads), the dashboard Home handlers, the Obsidian Home
plugin (through the CLI), and the reminders tick's filings. The local file
is not opened in this mode. The settings are read on every call, so a mode
switch needs no restart.

Each call has one deadline for the whole SSH exchange, connection included
(`call_timeout_secs`, 6 s by default, at most 7 s: FreeDesk stops a read
after 8 s and a write after 10 s, and the Obsidian plugin after 10 s). A
read makes one call; the pending change ids travel in the same call.

The homelab "does not answer" when SSH cannot start or connect, the deadline
passes, the program exits non-zero, its output is not its reply format, or
it reports an error that is not a refusal of the input (a missing database,
a busy database, a file error). Then:

- **Reads** come from the snapshot (below), opened read-only and immutable,
  so a read writes nothing into the synced folder. The answer carries
  `origin: {source: "snapshot", taken_at, note}`; online it is
  `{source: "homelab"}`. An array answer (`series list`, `holiday list`)
  prints the note on standard error.
- **`add`** is checked on the Mac with the ledger's own rules (all but the
  category), then written to `<vault>/.needs-me/pending/` before the SSH
  call (temporary file, synced to disk, renamed, folder synced). The file is
  deleted only when the homelab answered for that same change id, or
  refused the input. Every other outcome keeps it, also when the caller
  stops the command during the call. The output says the task is kept.
- **Every other write** (edit, done, category changes, series, holidays,
  import, materialize) is refused with one line: "The homelab is not
  reachable (…). The change was not made. Do it again when the homelab is
  back." Nothing is kept. The dashboard answers 503 with that text; FreeDesk
  shows it as the failure of its button.

An online `add` whose category the homelab does not have is refused at
once, and its file deleted: categories change only online, so the homelab's
answer is final. An offline `add` cannot know the categories added since the
copy, so it is kept and waits on the homelab (below).

Every read shows the pending adds in a separate block,
`pending: {label: "pending, not yet on the list", adds, failed}`, never
merged into the list. Adds whose change id the answering list (the homelab,
or the copy) has applied are left out. `failed` lists the files in
`pending/failed/` with their reasons.

The reminders tick sends each fire's filing as one call. After the first
call that gets no answer it makes no more calls in that tick; the filings
stay in `memory/reminders.db` and are sent on a later tick. In remote mode
the tick does not run the schedule pass; the homelab job does.

### The sync folder

`<vault>/.needs-me/` is a hidden folder of the vault. Syncthing carries it
between the Mac and the homelab; Obsidian does not show it. Folders get mode
0700 and files 0600, also when they existed before.

- `pending/add-<UTC time with microseconds>Z-<change id>.json`: one kept
  add (`needs_me_pending`, `change_id`, `made_at`, `input`). Only names of
  exactly this form, whose content repeats the same change id and time, are
  applied. A name with `.sync-conflict-` (a Syncthing conflict copy) is
  moved to `failed/` with a reason. Temporary names, other names and names
  that are not UTF-8 are left alone and do not stop the pass.
- `pending/failed/<name>` and `<name>.reason.txt`: files the homelab could
  not apply. A file is moved there by a hard link to a free name and then
  deleted from `pending/`; an existing file is never replaced (a second
  file with the same name gets `<stem>.<n>.json`).
- `snapshot/attention.db`: the homelab's published copy.

### Applying kept adds

`applied_changes` (migration v6) records the change id of every add that came
with one, in the add's own transaction, so the same change applied twice (an
SSH call whose answer was lost and the file, or a file delivered twice) files
one task. An add without a `source_key` also joins an open task with the
same source and details whose add was requested within 10 minutes before
or after it (`attention_items.requested_at`, the requesting machine's time;
a rolling window, so 09:59:59 and 10:00:01 match). This catches an add
repeated by hand after its answer was lost. Two intended identical tasks
within 10 minutes need different text or a source key.

The homelab job applies the files in name order. An add refused by the
ledger's rules moves to `failed/` with the reason. An add whose category
the homelab does not have waits; it moves to `failed/` only
`category_wait_hours` (24) after the homelab first saw the file
(`pending_seen`, stored in the database, so a restart keeps it). Any other
error (a busy database, an unreadable file) leaves the file for the next
pass. A file still waiting 10 minutes after the homelab first saw it is
recorded once as a problem.

### Problems

`problems` (migration v6) holds one row per kind and subject:
`failed-file` (a file in `failed/`; every pass records one for any file
there without a row, so a pass stopped between the move and the record is
completed) and `pending-waiting`. The platform's agents read them with
`needs-me problems list` and mark each one reported with `problems ack
<id>` after telling the operator.

### The snapshot

The job publishes `snapshot/attention.db` when the ledger's content differs
from the published copy's, when the copy is older than
`snapshot_max_age_minutes` (60), or when the published file cannot be read
or its ledger tables do not match the digest stored in it. The copy is made
with `VACUUM INTO` a temporary file in the same folder, switched to a
rollback journal, given a `snapshot_info` row (time of the copy and the
digest of its ledger tables computed on the copy itself), synced to disk and
renamed. The Mac checks the same digest before it uses a copy, so a damaged
or incomplete copy is reported, not read.

### The homelab job

One long-running process, `needs-me sync run`, as a system unit that runs
as the vault's owner (`needs-me/deploy/needs-me-sync.service.example`). It
applies pending files every 10 seconds, runs the recurring-series pass every
minute (moved off the Mac), checks the snapshot every 30 seconds, and writes
a backup copy every hour. One process instead of timers, because the
pending files should be applied within seconds of arriving (timers step in
minutes), and because the process holds a lock file next to the database
while it runs, which stops a second job and lets `restore` see that the job
runs. A system unit with `User=` does not depend on a login session.

### Backups and restore

The job writes `backups/attention-<UTC time>.db` next to the database every
`backup_every_minutes` (60) with `VACUUM INTO`, mode 0600, synced before it
is named, and keeps the newest `backup_hourly_keep` (48) copies and the
newest copy of each of the newest `backup_daily_keep` (30) days. A copy
dated in the future (the clock was set back) does not delay new copies. The
homelab's own backup must cover the `backups/` folder; the copies there are
the consistent ones.

`needs-me restore --from <copy>` copies the named file to a private file
first and uses only that file. It checks SQLite's integrity and foreign
keys, and that the copy has the same tables, columns, foreign keys and
migration versions as the ledger. `--dry-run` stops there and prints the row
counts of both. A restore is refused while the job holds its lock, unless
`--while-job-runs` is given, and holds the lock itself. It takes the
ledger's write lock, saves the current state as
`backups/attention-pre-restore-<time>.db` from another connection, replaces
every table's rows, and commits; another writer waits and writes after the
restore. A restore does not bring back pending files the homelab deleted
after the copy was made.

### What stays local

The install migration (`nucleus/src/stores.rs`) still migrates
`memory/attention.db` if it exists. That file is not read in remote mode; it
is the way back to local mode.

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
