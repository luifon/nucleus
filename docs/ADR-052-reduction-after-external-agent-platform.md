# ADR-052 — Reduction of Nucleus after the move to an external agent platform

Date: 2026-12-06
Status: accepted. Decision 1 is done on the branch that contains this ADR.
Decision 3 is a plan for later rounds.

## Context

On 2026-12-05 the operator installed a large set of features on the live
machine in one step. The set included:

- [[ADR-040]] — operator approvals: approval requests for tool calls,
  pushes and large deletes, the dashboard and WhatsApp decision paths, and the
  signer and broker parts that existed only for approvals.
- [[ADR-041]] — the delete guard, the session write sandbox, and the
  authorization of reminder commands (`--condition`, `--fallback-cmd`).
- [[ADR-042]] — engineer and area agent profiles, their knowledge files and
  knowledge suggestions.
- [[ADR-043]] — update generations, database snapshots, the check window,
  automatic rollback and manual rollback.
- [[ADR-044]] — checked session output: a note added to replies and a
  code-built action list for summary turns.
- [[ADR-045]] — browser logins through the secret store.
- [[ADR-046]] — the list of items that wait on the operator and its daily
  digest.
- [[ADR-047]] — machine nodes, placement, the job manifest and vault sync.
- [[ADR-049]] — the swarm design and its packages, among them model levels
  (§4.1), test-copy installs (§6), the model check job (C6) and the
  scheduled service watch (C13).

On 2026-12-05 and 2026-12-06 the operator reviewed these features one by one
and decided which to remove. In the same review he decided to move the
assistant functions that a self-hosted multi-agent platform already provides
to such a platform, and to keep in Nucleus only what the platform does not
do, or what he wants in his own code and data.

## Decision 1 — Features removed in this round

**Operator approvals (ADR-040).** Removed completely: the approval store
access, the `nucleus approvals` CLI, the global hooks and their installers,
the dashboard request pages, the WhatsApp decision handlers and the signer
and broker parts used only by approvals. Reason: the hooks refused too much
ordinary work, and the machinery was much larger than the problem it was
built for. The operator judged that no part was worth keeping. Dashboard
operator authentication, which used to live under `[approvals.dashboard]`,
stays under `[operator_auth]`.

**Session write sandbox (ADR-041).** Removed. The sandbox limited where a
session could write. It was removed together with approvals, and the delete
guard (Decision 2) is the remaining check on destructive commands.

**Reminder command authorization (ADR-041 M7).** Removed, with
`nucleus reminders authorize`. Reason: it blocked a session from creating a
reminder with a condition or fallback command when the operator asked for
one. Such reminders work at once again, and existing rows keep working.

**Checked session output (ADR-044).** Removed in Rust and TypeScript. The
operator decided to remove the note added to replies and the code-built
action list. The older rule that infrastructure banners are never delivered
as content (`classify_infra_reply`, `classifyInfraReply`) stays.

**Automatic rollback (ADR-043).** Removed. Reason: the operator decides
whether to roll back. When a check fails in the check window, Nucleus sends
one notice that names the failed check and recommends either a rollback or a
fix, with the exact rollback command. It does not roll back by itself.

**Scheduled service watch (ADR-049 C13).** Removed: the `services-check`
job, `nucleus services check` and the registry reading used only by it.
Reason: an external uptime monitor that the operator already runs does the
same work.

**Test-copy installs (ADR-049 §6).** Removed: the install mode that ran a
second copy next to the live one, its runtime selectors, its isolated
WhatsApp groups and test transports, and the rehearsal tooling. The operator
decided it is not needed.

**Model levels (ADR-049 §4.1).** Removed. The operator decided to drop the
mapping of work to model levels. New sessions use the configured default
model, as before the feature.

**Engineer and area agent profiles (ADR-042).** Removed with their knowledge
files, knowledge suggestions, profile-only `nucleus agents` commands,
dashboard routes and the profile session-start hook. Reason: the
implementation did not meet the operator's needs, and the agents of the
platform cover the need. Skill suggestions and the venue agent registry
(`agents.toml`) stay.

**The skill learner's own nightly message (ADR-038).** Removed. The 04:30
run still files suggestions; they appear on the dashboard list.

**The digest with no items (ADR-046).** The 09:00 digest is now sent only
when the list has at least one item. The list title shown to the operator is
"Blocked". Tables and commands keep their names.

## Decision 2 — What stays in Nucleus

- **Delete guard (ADR-041)** — a dry run that lists the targets and issues a
  single-use token, for every delete or overwrite, with no escalation. It
  checks destructive commands in every session at low cost.
- **Credential scanner and commit guard (`tools/check-secrets.sh`,
  `docs/SECRETS.md`)** — the repository is public, and these checks keep
  identifiers and secrets out of commits.
- **Generations with manual rollback (ADR-043)** — kept builds and database
  snapshots, with rollback started only from the operator's terminal after a
  typed confirmation. They allow a return to a working build.
- **Store migrations (ADR-020)** — the versioned migrations, so that old
  databases open after every change.
- **The model check job (ADR-049 C6)** — the monthly model comparison. The
  platform does not provide it.
- **The operator's list of things he must do (ADR-051)** — his own tasks in
  his own store (`memory/attention.db`).
- **The document library (ADR-018)** — his personal documents stay in his
  own store and are sent only to his own DM.
- **Backups (ADR-039)** — encrypted copies of his own data.
- **Vault search (ADR-035)** — search over his own notes.
- **The dashboard and the home feeds (ADR-015, ADR-031)** — his own view of
  his data, and the news ranking against his own profile note.

## Decision 3 — What moves to the platform in later rounds

This section is a plan. None of it is done in this round.

- **Agent sessions and agent-to-agent messages (ADR-021, ADR-033 tasks).**
  The platform runs agent sessions and passes messages between them.
- **Scheduled reminders that an agent runs (ADR-006, ADR-008 skill-fires).**
  The platform runs these as routines. Plain text reminders move with them
  when the platform delivers them to the same places.
- **The chat venues (the WhatsApp and Discord bots).**
- **The issue-to-pull-request work pipeline (ADR-036).** Its dependencies
  are: the dashboard Work page and the `/work/api` routes; work items in the
  Blocked list, task links and activity; the WhatsApp work interpreter and
  decision routing; the `work-tick` job, `nucleus work`, `nucleus intake`
  and `nucleus events`; the pipeline origin of tasks; the skill learner's
  revert of skill changes after failed runs; and the tables in `work.db`,
  `intake.db`, `tasks.db` and the WhatsApp store. The removal plan has seven
  steps: (1) record active runs, queued tasks and unsent notices; (2) stop
  producing new pipeline work while old rows stay readable until settled;
  (3) remove the Work page and routes and the pipeline sources of the
  Blocked list, activity and task links; (4) remove the WhatsApp work
  interpreter and its decision routing, and keep ordinary chat, outbound
  delivery and the operator's identity check; (5) remove `work-tick`, the
  work and intake CLIs and their swarm registrations, and detach event
  ingestion, the model check and skill-change monitoring from the pipeline
  tables; (6) archive the pipeline state with the generation backup and
  remove the tables in a versioned migration when rollback no longer needs
  them; (7) verify tasks, reminders, the Blocked list, the model check,
  WhatsApp, the dashboard and manual generations with old and new settings.
- **The swarm (ADR-047, ADR-049).** The swarm work was paused. Its design is
  replaced by a simpler one: one always-on machine is the primary and runs
  the platform; the laptop is a client and still works when the primary is
  offline.

The operator set this rule for the migration: a function is removed from
Nucleus only after the same capability works on the platform. Each removal is
a new commit. History is not rewritten.

## Consequences

**At install on an existing clone.** A `nucleus.toml` that still has
`[approvals]`, `[sandbox]`, `[checked_output]`, `[[service]]`, `[instance]`,
`[[models.level]]`, the learner notice keys or the profile-only `[agents]`
keys still loads; each retired section is ignored with one warning line. The
operator should remove those sections, and move any `[approvals.dashboard]`
settings to `[operator_auth]` first. The `services-check` job must be
unloaded and its unit file removed. The approval hooks are removed with
`tools/hooks/uninstall-approvals.sh` (run with `--dry-run` first), the
profile session-start hook is removed from the Claude Code settings, and the
installer-owned `sandbox` entries are removed from those settings. The
first install across the generations protocol change follows the order in
[ADR-043-implementation-notes.md](ADR-043-implementation-notes.md). The
README section "Remove features retired by ADR-052" lists the steps.

**Protection lost, and what replaces it.**

- A `git push` outside the work pipeline is no longer checked by Nucleus.
  The pipeline's own pushes keep their checks (ADR-036). The commit guard
  still scans every commit.
- A session can write anywhere its user account can write. The delete
  guard still lists and confirms every delete and overwrite.
- A failed check after an install no longer rolls back by itself. The
  operator gets a notice and decides. A rollback restores databases, so it
  needs the operator's terminal and a typed confirmation (Rule 16).
- Service outages are reported by the external uptime monitor, not by
  Nucleus.

**Simpler.** Before this ADR, the branch changed 416 files against `main`,
with 4,239 lines added and 62,139 lines removed
(`git diff --shortstat main...HEAD`).

## Status of the ADRs this round touches

| ADR | Status line after this round |
| --- | --- |
| ADR-036 | Amended 2026-12-05: approval references describe the earlier implementation. Planned for removal in a later round (ADR-052). |
| ADR-038 | Amended 2026-12-06: the nightly learner sends no WhatsApp message; suggestions appear on the dashboard. |
| ADR-040 | Withdrawn 2026-12-05. |
| ADR-041 | Delete guard active. Write sandbox and reminder command authorization removed 2026-12-05. |
| ADR-042 | Withdrawn 2026-12-06. |
| ADR-043 | Revised 2026-12-05: no automatic rollback; manual rollback from the operator's terminal only. |
| ADR-044 | Withdrawn 2026-12-05. |
| ADR-046 | Revised 2026-12-06: the list is titled "Blocked"; the digest is sent only when it has items. |
| ADR-049 | Paused 2026-12-06. Model levels, test copies, the service watch and the profiles removed; the design is replaced by the plan in ADR-052. |

## Where the full earlier code is kept

The complete code as installed on 2026-12-05, with every feature and before
any removal, is commit `a08fba78` in the history of `main`. The branch
`before-swarm-2026-12-03` (commit `bcd7d8f6`) holds `main` as it was before
the merge of 2026-12-05 that brought in these features.
