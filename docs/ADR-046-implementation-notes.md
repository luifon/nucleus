# ADR-046 — implementation notes

**2026-12-05 update.** ADR-040 was withdrawn. References below to tool
approval requests, delete escalations, reminder-command authorization, and
the session write sandbox describe the earlier implementation. Dashboard
operator authentication uses `[operator_auth]` and `nucleus operator-auth`.
2026-12-09 (ADR-052, ninth round): the dashboard's operator authentication
was removed; `[operator_auth]` is retired and `nucleus operator-auth` is gone.
The ADR-040 §6 confirmation below describes the removed implementation.


Notes on how the "Blocked" view was built (2026-11-11), the
decisions ADR-046 left to build time, and how a source is added.

## Where the code is

| Part | Place |
|---|---|
| Item kinds, lines, recommendations, the builder | `core/src/needs_you/mod.rs` |
| Sources whose stores core reads (work items, logins, skill and knowledge suggestions, agent reviews, automatic edits, vault conflicts, the off-site backup) | `core/src/needs_you/sources.rs` |
| Daily message: schedule, split, queue | `core/src/needs_you/daily.rs` |
| Failed-fire source, the full source set, the tick step, the CLI | `chores/reminders/src/needs_you.rs` |
| Dashboard route `GET /needs-you/api/list` | `nucleus-dashboard/api/src/handlers/needs_you.rs` |
| Dashboard page, sidebar entry and top-bar count | `nucleus-dashboard/web/src/pages/NeedsYouPage.tsx`, `App.tsx`, `lib/needsYou.ts` |
| Settings | `[needs_you]` in `nucleus.toml` (`NeedsYouConfig`) |

`reminders.db` belongs to the reminders crate, so the failed-fire source
and the set of all sources (`reminders::needs_you::sources`) live there;
the reminders tick and the dashboard both depend on that crate.

## Lines are code-written

A source reports `Pending` values: the item kind, its number, and the few
code-owned fields its line needs (a plan version, a finding count, a
failure count, a review verdict). `Pending::text()` writes the line,
`<kind> #<n> · <state> → <recommendation>`, and `Pending::line()` adds the
dashboard route. A source has no field through which text reaches a line.

A source may attach the text its store already holds as a recommendation
(`Entry::with_source_text`). Only kinds that carry one (skill and knowledge
suggestions, agent reviews) show it, on the dashboard only, under a
code-owned label, after `secret_filter::CredentialRules` and a cap of 280
characters (`SOURCE_TEXT_CHARS`, ADR-046 footnote 3). The daily message
never includes it.

## Sources

| Kind | Source | Listed when |
|---|---|---|
| work item | `WorkItems` (work.db, read-only) | refinement with a plan to approve while the item waits for the operator (below); held; failed; blocked |
| session question | `WorkItems` | refinement, no plan, and the item waits for the operator (below): the refinement agent asked and waits for his reply |
| skill suggestion | `SkillSuggestions` (skill_learner.db, read-only) | status `pending` |
| failed reminder fire | `FailedFires` (reminders.db) | the fire log shows the last occurrence failed (below), not cancelled, latest counted failure within 7 days |
| login step | `BrokerLogins` (ADR-045: open rows of `memory/broker_waits.db`, written by the locked-broker check `broker::alert` in the reminders minute tick; chore state `broker:operator-step` written by `nucleus broker login`) | a locked period in which the broker refused requests, until the unlock (numbered by the row: `login #N · …`, the same item the WhatsApp alert announced); the last login stopped at a step only the operator can do and none succeeded since (unnumbered `login · …`) |
| knowledge suggestion | `KnowledgeSuggestions` (skill_learner.db, read-only; ADR-042) | status `pending`; the rationale is the dashboard-only source text |
| agent review | `AgentReviews` (skill_learner.db, read-only; ADR-042) | monthly review item `pending`; code's reasons are the source text |
| automatic edit | `AutoEdits` (skill_learner.db, read-only; ADR-042 §6) | applied in the last 24 hours (`AUTO_EDIT_HOURS`) and not reverted; the line names only the edit id, whether a skill or an agent's knowledge changed, and `nucleus skills revert <id>` |
| vault conflict | `VaultConflicts` (vault_sync.db, read-only; ADR-047 §5) | `conflicts` rows with `state = 'open'`; the line names the row id only |
| backup | `OffsiteBackup` (backup_offsite.db, read-only; ADR-039 amendment) | an open `failed`, `size` or `overdue` item; route `/needs-you?backup=<id>` |
| job application | not built (`NotBuilt`: no store yet) | — |

A refinement item waits for the operator only when no turn runs, the
agent has answered at least once, and no operator message or Nucleus note
waits for the agent's next turn (`store::refinement_waits_for_operator`,
the same predicate the pipeline's refinement step uses). An item whose
operator reply is not read yet, one before its first refinement turn, and
one whose plan the agent is asked to shorten wait on the agent, so neither
its plan line nor a question line is listed.

`WorkItems` reads only the stages that can wait (`refinement`, `held`,
`failed`, `blocked`), with no cap, and opens `work.db` (or the legacy
`intake.db` before its rename) read-only without renaming anything.

A store that does not exist yet is an empty source, never created by a
read. A store that cannot be read is logged at warning level and named
in `unreadable`. The dashboard shows a warning on the Blocked page.

Footnote 2 (unanswered questions from sessions): the only store that
records a session's open question to the operator is the work item
thread (ADR-036), so the refinement agent's wait for a reply is the
session-question source. Other sessions' questions need a store before
they can be listed.

Failed fires are derived from the fire log (`reminder_fires`), not from
the alert ladder's `consecutive_failures` (which the body path never
touches and only a skill-fire success clears):

- a channel's occurrence failed when its delivery used up the retry budget
  (`MAX_ATTEMPTS` failed attempts in a row on that channel); an attempt
  that will still be retried is not a failure yet, and failures on several
  channels at the same tick are one occurrence;
- a broken watcher (`condition` row) counts until a later success or a
  later healthy watcher evaluation (`condition_checked_at`), so a reminder
  whose watcher recovered and is merely gated drops off;
- a success on a channel clears that channel's failures.

The line's count is the failed occurrences in a row. Rows older than the
7-day window plus a day are not read. A failed one-shot reminder cannot
be cancelled once it has fired, so a failed fire drops off the list 7 days
after its latest failure (`FAILED_FIRE_DAYS`); a delivered occurrence
clears it at once.

## Adding a source

1. Read the store in a type that implements `needs_you::Source`
   (`name()`, `pending() -> Vec<Entry>`); return an empty list when the
   store does not exist.
2. Report the `Pending` variant of its kind (for job applications,
   `Pending::JobApplication { id }`, whose route is
   `/needs-you?application=N`: the dashboard has no page for job
   applications, so the line links to its own mark on this view), with a source's own text through
   `Entry::with_source_text` where the kind shows one.
3. Replace the matching `NotBuilt { name: … }` entry in
   `needs_you::core_sources` (or, for a store owned by another crate, add
   the source in that crate the way `reminders::needs_you::sources` adds
   `FailedFires`).
4. A new kind needs a new `Kind` and `Pending` variant, its line and route
   in `Pending::written`, its label in `web/src/lib/needsYou.ts`, and
   regenerated wire types (Rule 12).

The routes of the built kinds: `/logins?wait=N`
(a locked broker) or `/logins` (an operator step), `/skills?suggestion=N`,
`/agents?knowledge=N`,
`/agents?review=N`, `/agents?auto_edit=N`, `/reminders?reminder=N`,
`/vault?conflict=N`, `/needs-you?backup=N`, `/work?item=N`, and for job
applications `/needs-you?application=N`.

Each page reads its parameter (`web/src/lib/focus.ts`): it scrolls to the
named item and marks it, or says that the item is not in its list (for
example, it was resolved after the "Blocked" list was read).
`/vault?conflict=N` opens the vault page's conflicts tab, which lists the
open rows of `vault_sync.db` (`GET /vault/api/conflicts`; a conflict on an
excluded note keeps its number and shows no paths). `/needs-you?backup=N`
and `/needs-you?application=N` mark the line on this view.

## Dashboard

Route `/needs-you`, first entry after the dashboard in the sidebar's daily
group (footnote 1). "Always visible": the sidebar entry and the top bar
show the number of waiting items on every page, refreshed every minute.
The page groups lines by kind; each line links to the item's page
(`safeRoute` follows only same-origin paths).

The view takes no action, so no route of this change approves, accepts or
unlocks. ADR-040 §6's confirmation belongs to the item pages that do, and
to any action added to this view later.

## Daily message

- The reminders tick (`nucleus reminders due`, every minute) runs
  `needs_you::daily_tick` after the auto-resume step; a failure is logged
  and never stops the reminder deliveries.
- Due on a configured day (`days`, default every day) from the configured
  local time (`time`, default `09:00`, in `NUCLEUS_TZ`). A tick later the
  same day (the machine was asleep at 09:00) still sends it; a day that
  passed is not sent late. `daily = false` turns it off.
- The day is recorded in chore state (`needs-you:daily`) once handled,
  sent or empty: a list that fills up later that day waits for the next
  day's message. When a source cannot be read, the day stays open: later
  ticks read the list again for 60 minutes from the first failed read
  (`UNREADABLE_RETRY_MINUTES`, `needs-you:daily:unreadable-since`); after
  that the message goes out if there is at least one blocked item.
- `[needs_you]` is checked when settings load: `time` must be `HH:MM`, each
  day `mon` … `sun` or its full name, `days` not empty while `daily` is on,
  and each `[needs_you.texts]` line at most 200 characters
  (`NEEDS_YOU_TEXT_MAX`). A bad value refuses to start instead of failing
  every tick.
- Lines: the configured header (`{count}`), one `• <line>` per item, and the bare link
  `NUCLEUS_PUBLIC_URL/needs-you` on its own line (none when unset).
- Split like the ADR-036 reports: at most 1 500 characters per message, at
  most 5 messages, the rest counted as "… and N more, see the dashboard"
  in the last one, which also carries the link. Further messages start with
  `[needs_you.texts] continued`.
- The 1 500 limit is a hard bound: the header lines are cut at 200
  characters, each item line at 375 (`LINE_MAX`), and a link
  over 500 characters is left out, so a first line always fits beside the
  closing lines.
- Queued to `outbound_queue` with target `dm` (operator-only in the target
  policy; the bot's secret filter reads it), source `needs-you`, dedup key
  `needs-you:daily:<date>:<part>`. All parts go in one `BEGIN IMMEDIATE`
  transaction (`whatsapp_queue::enqueue_texts_once`), and none when a row
  of that date exists already, so a retry never mixes two versions of the
  list.
- The reminders tick reads the time in `NUCLEUS_TZ`
  (`reminders::store::nucleus_tz`, through `needs_you::daily_tick_at`).

`nucleus needs-you list [--json]` prints the list and
`nucleus needs-you preview` prints the day's message without queueing it.

## ADR-038 notice removed

`chores/skill-gap-learner/src/notice.rs`, its call at the end of the
nightly `learn` run, `SkillLearnerTexts` and `[skill_learner] notify` are
removed. The run only logs how many suggestions it filed. A `nucleus.toml`
that still sets the old keys loads
(`config::skill_learner_config_tests::the_removed_notice_keys_still_load`).

## Integration with ADR-040 and ADR-042 (2026-11-11)

The approval-request, knowledge-suggestion and agent-review slots read
their stores (table above), each tested with its store
(`needs_you::sources::connected_tests`). The automatic-edit digest of
ADR-042 §6 is a new kind, `auto_edit` (`Kind::AutoEdit`,
`Pending::AutoEdit`), instead of the nightly learner's own WhatsApp
message: the operator gets one daily message, and the learner crate still
queues no WhatsApp message (`the_learner_queues_no_whatsapp_message`).
Each edit is listed for a day after it was applied, so the 09:00 message
reports each edit once. The routes `/agents?knowledge=N`,
`/agents?review=N` and `/agents?auto_edit=N` open the agents page, which
reads them (below). ADR-045's slot is built (`BrokerLogins`, table above).

## Deep links on the dashboard (2026-11-11)

Each line's route opens the row it names (`web/src/lib/focus.ts`): the
number is read from the parameter (`N` or `#N`, positive integers only),
the row gets an anchor `focus-<kind>-<n>`, is marked with the accent ring
and scrolled into view once it is loaded. A link to a row that is not on
the page says so instead of failing silently.

- `/reminders?reminder=N`: the manage tab opens; when the reminder's status
  is filtered out it is turned on; while the reminder is not in the loaded
  list, every hidden status is turned on, so the list is fetched again with
  fired and cancelled reminders; a reminder that is still missing then is
  reported as not in the list.
- `/agents?knowledge=N`: the pending knowledge suggestion opens with its
  review; one that is no longer pending is reported.
- `/agents?review=N`: the profile whose current review item is N is marked;
  an older review item is reported as not current.
- `/agents?auto_edit=N`: the agents page lists the newest 50 automatic
  edits (`GET /agents/api/auto-edits`, read-only, the edit's kind, target,
  suggestion, reviewer and times; never its text) and marks edit N. A revert
  stays the terminal's `nucleus skills revert N`.

Tests: `web/src/lib/focus.test.ts` (parameter parsing, the reminders
decision for each case, the agents parameters),
`web/src/components/agents/AutoEditsSection.test.tsx` (static render: the
linked edit is marked; a missing one is reported), and
`handlers::agents::profiles_tests::the_page_lists_the_newest_automatic_edits`.

## Not done

- No end-to-end test runs the nightly `learn` run (it needs a review
  session); `the_learner_queues_no_whatsapp_message` checks structurally
  that no source file of the crate touches the outbound queue.
- The job-application source is a `NotBuilt` placeholder;
  `each_not_built_kind_is_a_named_source_that_reports_nothing` checks that
  every source reports nothing for an empty workspace, and each kind's line
  is tested from a `Pending` fixture.

## Review fixes (2026-11-11)

The review of the first build found the session-question and plan lines
listed while the item waited on the agent (M1), failed-fire lines that
went stale or never appeared (M2), settings checked only at tick time,
an unreadable source spending the day, a soft length limit, possible
mixed parts on a retry, a legacy-DB rename and a silent cap in a read
path, and tests that did not test their claim. Each is fixed above, with
a regression test from the review's scenario; the dashboard page has a
static-render test (`NeedsYouPage.test.tsx`, through `NeedsYouView`).
