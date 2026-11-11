# ADR-042 implementation notes

Date: 2026-11-11

What the first build of [[ADR-042]] does, which open questions it decided,
and what it does not do yet. Everything listed as not done fails closed:
it writes nothing, or it refuses.

## Built

| ADR-042 part | Where |
|---|---|
| §1–§2 one profile format; private registry | `core/src/agents/profiles.rs`, `Registry::load_workspace` |
| §3.2 engineer key (any remote name, else root commit) | `core/src/agents/repo_key.rs` |
| §3.3 pipeline repositories get an engineer; `nucleus engineers add` | `profiles::load`, `profiles::add_engineer`, `core/src/cmd/engineers.rs` |
| §3.4 the import never takes `CLAUDE.local.md` | `core/src/work/git.rs` (`is_local_md`, `keep_base_local_md`) |
| §3.5 work log, written by code | `core/src/agents/worklog.rs`, `pipeline::record_work_log` |
| §3.6 engineer in every pipeline step | `pipeline::engineer_agent`, `tasks.agent_label` / `tasks.agent_context` (tasks.db v7) |
| §3.6 operator sessions: `SessionStart` hook | `core/src/agents/session_hook.rs`, `tools/hooks/engineer-session-start.sh.example`, `nucleus engineers context --hook`, `nucleus engineers install-hook` |
| §3.7 knowledge file, 12,000-character limit, first draft, size review | `core/src/skill_learner/knowledge.rs` (skill_learner.db v6), `core/src/agents/knowledge_review.rs`, `core/src/agents/refs.rs` |
| §3.8.1 learning from pipeline results | `knowledge_review::worklog_review` |
| §4 knowledge suggestions on the terminal and the dashboard | `nucleus agents knowledge …`, `/agents/api/knowledge*` |
| §6 automatic edits, second review, revert, digest | `core/src/skill_learner/auto.rs`, `auto_edit.rs` (skill_learner.db v7), `nucleus agents auto …`, `nucleus skills revert <id>` |
| §7 agent labels | pipeline tasks run as `engineer-<name>`; usage attribution reads the run log of that label |
| §8 track record and the monthly review | `core/src/agents/track_record.rs` (skill_learner.db v8), `nucleus agents track-record`, `nucleus agents review …`, the agents page |

The nightly skill-gap learner (`nucleus skill-gap-learner learn`) runs the
due knowledge reviews, this month's agent review items, the automatic
edits, and queues the automatic-edit digest.

## Open questions decided

- **Footnote 2.** `[agents] auto_max_diff_chars = 2000` (characters of the
  changed lines, removed plus added). `claude_md_max_chars = 8000` is in
  the configuration; nothing uses it yet (see "Not done").
- **Footnote 3.** The private registry is `.nucleus/agents/registry.toml`
  (`[[engineer]]` and `[[area]]` tables). Each profile's files are in
  `.nucleus/agents/<name>/` (`knowledge.md`, `worklog.jsonl`); retired
  profiles move to `.nucleus/agents/.archive/<name>-<time>/` with their
  registry entry.
- **Footnote 4.** The engineer reaches a pipeline step as text appended to
  the worker's system prompt (`tasks.agent_context`), not in the brief, so
  it does not count against `tasks::MAX_BRIEF_CHARS`.
- **Footnote 5.** The hook skips every session that has `NUCLEUS_SESSION`
  set. Every Rust and TypeScript Nucleus spawn sets it (venue bots, task
  workers, reminder fires). Pipeline workers get the knowledge from
  Nucleus itself.
- **Footnote 6.** The digest is its own WhatsApp message to the operator's
  DM (outbound queue, operator-only target), queued by the nightly learner.
  It carries only the automatic-edit ids and the revert command; no target
  name or model text.
- **Footnote 7.** A `CLAUDE.local.md` that the base commit tracks keeps its
  base version: the import puts the base entry back after `git add`, so the
  item's commit neither changes nor deletes it.

Other choices made in the build:

- A pipeline repository without a registry entry gets an engineer named
  after the repository (kebab-case; `owner-name` when taken). `nucleus
  engineers add` keeps that name, so its files stay where they are.
- Automatic edits apply only to a change of an existing file: a skill patch
  without retires, or a knowledge `change` or `prune`. A new skill, a
  consolidation and a first knowledge file always wait for the operator.
- Automatic mode is *proposed* by code (streak of accepts without edits);
  only the operator turns it on (`nucleus agents auto on`).
- Code's monthly recommendation: `retire` when the agent had no session in
  30 days and no use for 60 days (and an engineer no item in 30 days);
  `split` when an engineer's knowledge is at `size_review_percent` of its
  limit; `keep` otherwise. Code never recommends `merge`; the operator can
  still decide it.
- The size review checks paths and commands against a checkout: the
  registry's `checkout` field or `--checkout`.
- A session may file a knowledge suggestion only for the profile it runs
  as (a worker's task label, or its session's agent label); the operator
  for any profile.

## Not done

1. **§3.4 output into the repository.** The `output` setting (`off`,
   `draft-pr`, `local`) is stored and loaded, but Nucleus writes nothing
   into any repository yet: no CLAUDE.md draft pull request, no
   `CLAUDE.local.md`, no `.git/info/exclude` entry, and no routing of
   knowledge to `.claude/rules`, skills or hooks. Every value behaves as
   `off`. The `CLAUDE.local.md` skip of the import is built.
2. **§3.6 questions from WhatsApp** ("ask the engineer of X") are not
   built.
3. **§3.8.2 and §4.4, the learner on other repositories.** The transcript
   sweep still reads only this workspace's transcripts. Knowledge
   suggestions come from the work-log review, the first draft, the size
   review and `nucleus agents knowledge suggest`.
4. **ADR-040.** The dashboard's accept routes (skill and knowledge
   suggestions) call `require_fresh_operator_confirmation`, which refuses
   every request until ADR-040 replaces `Adr040NotBuilt` with its cookie
   check. Until then the dashboard cannot accept a skill suggestion either
   (it could before this build); the operator accepts from the terminal.
5. **ADR-046.** The review items (`track_record::items`) and the pending
   knowledge suggestions (`knowledge::list`) are stored for the "what needs
   you" view; the view does not exist yet. The agents page lists both.
6. **Track-record counters without a source** are `null` and listed as not
   counted: reverted pull requests, approvals denied (ADR-040), the
   operator's corrections (the learner does not record them per agent),
   and the turns of the Discord and dashboard-chat venues.
7. **Area agents** load and appear in the track record, but nothing spawns
   an area agent's session yet.
8. **Root commit of pipeline engineers.** An implicit pipeline engineer
   stores no root commit; a checkout without its GitHub remote does not
   find it. `nucleus engineers add owner/repo --checkout <dir>` stores it.
9. **Work-log writes by `Bash`.** Workers that run as a profile are denied
   the file tools under `.nucleus/agents/`; a `code` worker's shell can
   still write there. The next append compares the log with its last
   `.nucleus` commit and stops when they differ. A full block needs the
   ADR-041 write sandbox.
10. **Reviewer isolation (footnote 1).** Codex runs `codex exec` with the
    read-only sandbox, in an empty directory, `--ephemeral`,
    `--ignore-rules`; it still reads the operator's Codex configuration and
    login.
11. **Verification on a case-sensitive file system.** The import test ran
    on the build machine's case-insensitive file system. The code skips
    every letter-case variant of `CLAUDE.local.md` on both kinds.
12. **The hook in a real bot session.** The skip was tested with
    `NUCLEUS_SESSION` set on the script; the hook was not installed (the
    installer was tested against temporary settings files only). Install
    it with `nucleus engineers install-hook --settings ~/.claude/settings.json`.
