# ADR-051 — Operator attention ledger

## Decision

A task for the operator is a concrete action the operator owns and will not
do immediately. Agents ask when ownership or the need to track it is unclear.
Completion and cancellation preserve the record. Categories are controlled by
the operator and can be added by an agent after approval.

The `nucleus_core::attention` module owns all access to `memory/attention.db`.
The `nucleus needs-me` CLI and dashboard API call that module to list, file,
reschedule, snooze and resolve tasks.
On a swarm worker, `needs-me add` forwards filings from the operator's
terminal, operator-started sessions and detached jobs. The broker checks
the caller independently. Nucleus-started chat sessions and task workers
keep the general forwarding restrictions. A session filing keeps its
agent-message hop, so filing gives it no additional permission to send
messages or start work. The primary prepares the ledger for replication.
`needs-me list` on a worker awaiting its first clone reports the unavailable
ledger and exits 75.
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
reminder filings and then the schedule pass after it delivers reminders, so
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
