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
overwrite each other. Each write and its history entry commit together.
Normal listings contain operator-owned unresolved records. History also
contains resolved and non-operator records carried over from external ledgers.

The import command accepts a snapshot of source items and their events in one
transaction. It keeps every original field and uses source record IDs as
stable keys. Repeat imports of the same snapshot are harmless. A conflicting
snapshot fails without applying changes. The source owner verifies the import
before retiring its old writable store.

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
File previews, search and recent notes still apply the exclusion floor. Calendar periods, timed deadlines and the end of a date-only
deadline use `NUCLEUS_TZ` (then `TZ`, with UTC as the default).

| Widget ID | Local vault Home inventory | Shared read |
| --- | --- | --- |
| `attention` | Attention, by-date groups and history show task, category, planned day and deadline. Counts are global. Category checkboxes filter the list. Task details show the description and source, edit planned day, deadline, snooze and explicit urgency, mark done, reopen and show the audit trail. The dashboard also files and cancels tasks. | The plugin calls `nucleus needs-me list --history`, `edit` and `history`. `nucleus home attention` and `GET /api/home/attention` share the queue, group order, history order and urgency calculation over that same listing. Writes and event history use the existing ledger functions. |
| `calendars` | A week or six-week month grid marks event calendars. Previous, next, today, date selection and calendar filtering control the selected day's agenda. An event opens its time range, calendar and location. | The plugin opens a local calendar reader app with start and end timestamps and an output file. `nucleus home calendar DATE --period week\|month` and `GET /api/home/calendar` call that same reader and assign events to days. |
| `study-progress` | Overall and current-class progress show percentages, watched and remaining hours, estimates and snapshot age. The overview link opens a vault note. | The plugin invokes a private study reader over its cached state. `nucleus home study` and `GET /api/home/study` invoke the same configured reader. The overview comes from the vault feed. |
| `projects` | Projects active in the last 14 days show a hub link and the most recent vault edit or mapped repository commit as evidence. | The plugin reads vault folder and note metadata and the latest commit of each mapped repository. `nucleus home vault` and `GET /api/home/vault` read both sources. |
| `areas` | Area folders are listed alphabetically. A matching hub opens in the vault. A folder excluded from dashboard note access links to a local folder search. | The plugin reads area folders and their direct Markdown children. Both views can use the vault feed's `areas` field. |
| `recent-notes` | The 18 most recently modified eligible notes show their titles and parent folders. Each note opens in the vault. | The plugin reads vault Markdown metadata and modification times. Both views can use the vault feed's `recent` field. |
| `wellbeing` | The last 30 days of check-ins show mental, physical and spiritual ratings from 1 to 5. Selecting a plotted date reveals its scores. A link opens the check-in overview. | The plugin reads values from date-named notes' frontmatter. Both views can use the vault feed's `wellbeing`, `wellbeing_start` and `wellbeing_note` fields. |

The toolbar has a Home note link when the note exists, a refresh control and
the current date. Attention, calendar and study data also refresh once a
minute while the page is visible. Each edit supplies the version shown when
its editor opened. Polling keeps an open draft mounted and marks it stale
when the version changes. A stale edit returns HTTP 409 and refreshes the
listing while keeping the draft. Home responses set `Cache-Control: no-store`.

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
