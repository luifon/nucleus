# ADR-046 — implementation notes

Notes on how the "what needs you" view was built (2026-11-11), the
decisions ADR-046 left to build time, and what the other designs' branches
plug in.

## Where the code is

| Part | Place |
|---|---|
| Item kinds, lines, recommendations, the builder | `core/src/needs_you/mod.rs` |
| Sources whose stores core owns (work items, skill suggestions) | `core/src/needs_you/sources.rs` |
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

| Kind | Source on main | Listed when |
|---|---|---|
| work item | `WorkItems` (work.db, read-only) | refinement with a plan to approve; held; failed; blocked |
| session question | `WorkItems` | refinement, no agent running, no plan: the refinement agent waits for the operator's reply |
| skill suggestion | `SkillSuggestions` (skill_learner.db, read-only) | status `pending` |
| failed reminder fire | `FailedFires` (reminders.db) | `consecutive_failures > 0`, not cancelled, latest failed fire within 7 days |
| approval request | not built (ADR-040, ADR-041) | — |
| login step | not built (ADR-045) | — |
| knowledge suggestion | not built (ADR-042) | — |
| agent review | not built (ADR-042) | — |
| job application | not built (no store on main) | — |

A store that does not exist yet is an empty source, never created by a
read. A store that cannot be read is named in `unreadable`; the dashboard
shows a warning and the daily message gets a code-owned line
(`[needs_you.texts] unreadable`).

Footnote 2 (unanswered questions from sessions): the only store on main
that records a session's open question to the operator is the work item
thread (ADR-036), so the refinement agent's wait for a reply is the
session-question source. Other sessions' questions need a store before
they can be listed.

A failed one-shot reminder cannot be cancelled once it has fired, so a
failed fire drops off the list 7 days after its latest failure
(`FAILED_FIRE_DAYS`); a success clears it at once.

## Plugging in a source from another branch

1. Read your store in a type that implements `needs_you::Source`
   (`name()`, `pending() -> Vec<Entry>`); return an empty list when the
   store does not exist.
2. Report the existing `Pending` variant for your kind:
   - ADR-040: `Pending::Approval { request, delete }` (`delete` for an
     ADR-041 escalation);
   - ADR-045: `Pending::Login { request, need: LoginNeed::BrokerLocked |
     LoginNeed::OperatorStep }`;
   - ADR-042: `Pending::KnowledgeSuggestion { id }` and
     `Pending::AgentReview { id, verdict }`, with the reviewer's text through
     `Entry::with_source_text`;
   - job applications: `Pending::JobApplication { id }`.
3. Replace the matching `NotBuilt { name: … }` entry in
   `needs_you::core_sources` (or, for a store owned by another crate, add
   the source in that crate the way `reminders::needs_you::sources` adds
   `FailedFires`).
4. Each variant's route is a placeholder for the page that branch builds
   (`/approvals?request=N`, `/logins?request=N`, `/agents?knowledge=N`,
   `/agents?review=N`, `/jobs?application=N`); change it in
   `Pending::written` together with that page. A new kind needs a new
   `Kind` and `Pending` variant, its line in `written`, its label in
   `web/src/lib/needsYou.ts`, and regenerated wire types (Rule 12).

## Dashboard

Route `/needs-you`, first entry after the dashboard in the sidebar's daily
group (footnote 1). "Always visible": the sidebar entry and the top bar
show the number of waiting items on every page, refreshed every minute.
The page groups lines by kind; each line links to the item's page
(`safeRoute` follows only same-origin paths).

The view takes no action, so no route of this change approves, accepts or
unlocks. ADR-040 §6's confirmation belongs to the item pages that do; when
the ADR-040 branch lands, it applies there and to any action added to this
view later.

## Daily message

- The reminders tick (`nucleus reminders due`, every minute) runs
  `needs_you::daily_tick` after the auto-resume step; a failure is logged
  and never stops the reminder deliveries.
- Due on a configured day (`days`, default every day) from the configured
  local time (`time`, default `09:00`, in `NUCLEUS_TZ`). A tick later the
  same day (the machine was asleep at 09:00) still sends it; a day that
  passed is not sent late. `daily = false` turns it off.
- The day is recorded in chore state (`needs-you:daily`) once handled,
  sent or empty: the list is read once per day, and a list that fills up
  later that day waits for the next day's message.
- Lines: the configured header (`{count}`), one `• <line>` per item, a
  code-owned line per unreadable source, and the bare link
  `NUCLEUS_PUBLIC_URL/needs-you` on its own line (none when unset).
- Split like the ADR-036 reports: at most 1 500 characters per message, at
  most 5 messages, the rest counted as "… and N more, see the dashboard"
  in the last one, which also carries the link. Further messages start with
  `[needs_you.texts] continued`.
- Queued to `outbound_queue` with target `dm` (operator-only in the target
  policy; the bot's secret filter reads it), source `needs-you`, dedup key
  `needs-you:daily:<date>:<part>`.

`nucleus needs-you list [--json]` prints the list and
`nucleus needs-you preview` prints the day's message without queueing it.

## ADR-038 notice removed

`chores/skill-gap-learner/src/notice.rs`, its call at the end of the
nightly `learn` run, `SkillLearnerTexts` and `[skill_learner] notify` are
removed. The run only logs how many suggestions it filed. A `nucleus.toml`
that still sets the old keys loads
(`config::skill_learner_config_tests::the_removed_notice_keys_still_load`).

## Not done here

- The reminders page does not yet scroll to `?reminder=N`; the link opens
  the reminders page.
- No end-to-end test runs the nightly `learn` run (it needs a review
  session); the removal is verified by the code: the crate no longer
  touches `outbound_queue`.
- `TaskEvent.ts` was regenerated with this change: main's copy had drifted
  from its Rust doc comment.
