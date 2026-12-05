# ADR-042 implementation notes

**2026-12-05 update.** ADR-040 was withdrawn. References below to tool
approval requests, delete escalations, reminder-command authorization, and
the session write sandbox describe the earlier implementation. Dashboard
operator authentication uses `[operator_auth]` and `nucleus operator-auth`.


Date: 2026-11-11

What the build of [[ADR-042]] does, which open questions it decided, and
what it does not do. Everything listed as not done fails closed: it writes
nothing, or it refuses.

## Built

| ADR-042 part | Where |
|---|---|
| §1–§2 one profile format; private registry | `core/src/agents/profiles.rs`, `Registry::load_workspace` |
| §3.2 engineer key (any remote name, else root commit) | `core/src/agents/repo_key.rs` |
| §3.3 pipeline repositories get an engineer; `nucleus engineers add` | `profiles::load`, `profiles::add_engineer`, `core/src/cmd/engineers.rs` |
| §3.4 the import never takes `CLAUDE.local.md` | `core/src/work/git.rs` (`is_local_md`, `keep_base_local_md`) |
| §3.4 output into the repository: routing, `local` | `core/src/agents/repo_output.rs` (skill_learner.db `repo_outputs`, v10) |
| §3.4 `draft-pr` through the ADR-036 git and gh paths | `core/src/work/engineer_pr.rs`, `git::commit_files`, `git::push_engineer`; the work tick (`engineer_outputs`), `nucleus engineers publish`, `nucleus engineers output` |
| §3.6 questions from WhatsApp | `core/src/agents/profile_task.rs` (`engineer_question`), `nucleus engineers ask`, `cmd::tasks::start_profile_task`, the DM session's `PROFILES_CAPABILITY_PROMPT` (`messaging/whatsapp/src/index.ts`) |
| §3.8.2 / §4.4 the learner on other repositories and area folders | `core/src/agents/repo_sessions.rs`, `knowledge_review::session_review` / `run_session_reviews` (skill_learner.db `profile_sessions`, pass `sessions`, v10), the nightly learner |
| §5 area-agent sessions | `profile_task::area_session`, `nucleus areas list|run`, registry `[[area]] workdir` |
| §3.5 work log, written by code | `core/src/agents/worklog.rs` (skill_learner.db `work_log`, v9; `worklog.jsonl` is a mirror), `pipeline::record_work_log` |
| §3.6 engineer in every pipeline step | `pipeline::engineer_agent`, `tasks.agent_label` / `tasks.agent_context` (tasks.db v8) |
| §3.6 operator sessions: `SessionStart` hook | `core/src/agents/session_hook.rs`, `tools/hooks/engineer-session-start.sh.example`, `nucleus engineers context --hook`, `nucleus engineers install-hook` |
| §3.7 knowledge file, 12,000-character limit, first draft, size review | `core/src/skill_learner/knowledge.rs` (skill_learner.db v6), `core/src/agents/knowledge_review.rs`, `core/src/agents/refs.rs` |
| §3.8.1 learning from pipeline results | `knowledge_review::worklog_review` |
| §4 knowledge suggestions on the terminal and the dashboard | `nucleus agents knowledge …`, `/agents/api/knowledge*`; the dashboard's accept needs ADR-040's operator confirmation (`OperatorGate`: a TOTP code or a passkey; without one set up the accept is refused and the operator accepts from the terminal) |
| ADR-046 items: knowledge suggestions, monthly reviews, automatic edits of the last 24 hours | `core/src/needs_you/` (`knowledge suggestion`, `agent review`, `automatic edit`) |
| §6 automatic edits, second review, revert, digest | `core/src/skill_learner/auto.rs`, `auto_edit.rs` (skill_learner.db v7), `nucleus agents auto …`, `nucleus skills revert <id>` |
| §6.2 evidence the reviewer reads, resolved by code | `core/src/agents/evidence.rs` |
| recorded hashes of knowledge, registry and reviewer | `core/src/agents/trust.rs` (skill_learner.db `trusted_files`, v9), `nucleus agents trust …` |
| §7 agent labels | pipeline tasks run as `engineer-<name>`; usage attribution reads the run log of that label |
| §8 track record and the monthly review | `core/src/agents/track_record.rs` (skill_learner.db v8), `nucleus agents track-record`, `nucleus agents review …`, the agents page |
| §8 reverted pull requests | `pipeline::poll_reverts`, `github::find_revert` (work.db meta `revert:<item>`) |
| §8 the operator's corrections | skill_learner.db `agent_corrections` (v10), written by `session_review` |
| §8 Discord and dashboard-chat turns | `core/src/venue_turns.rs`; `discord.db` v2 and `chat.db` v2 (`venue_turns`) |

The nightly skill-gap learner (`nucleus skill-gap-learner learn`) runs the
due knowledge reviews, this month's agent review items, the automatic
edits; the automatic edits reach the operator through the ADR-046 list.

## Open questions decided

- **Footnote 2.** `[agents] auto_max_diff_chars = 2000` (characters of the
  changed lines, removed plus added). `claude_md_max_chars = 8000` limits
  the managed block Nucleus writes into CLAUDE.md (the operator's own text
  around it does not count); a longer block blocks the output with the
  reason.
- **Footnote 3.** The private registry is `.nucleus/agents/registry.toml`
  (`[[engineer]]` and `[[area]]` tables). Each profile's files are in
  `.nucleus/agents/<name>/` (`knowledge.md`, the `worklog.jsonl` mirror,
  and for an engineer `identity.toml`, the repository the directory
  belongs to); retired profiles move to
  `.nucleus/agents/.archive/<name>-<time>/` with their registry entry.
  `.nucleus/agents/bindings.toml` stores the name each pipeline repository
  got the first time it was loaded, and `retired_at` for a retired
  engineer's repository.
- **Footnote 4.** The engineer reaches a pipeline step as text appended to
  the worker's system prompt (`tasks.agent_context`), not in the brief, so
  it does not count against `tasks::MAX_BRIEF_CHARS`. The knowledge is
  inside a `briefs::Fence` data block with a nonce, introduced by code as
  data with who approved it (the operator, or an automatic edit); the
  `SessionStart` hook and the size and work-log reviews use the same
  fence.
- **Footnote 5.** The hook skips every session that has `NUCLEUS_SESSION`
  set. Every Rust and TypeScript Nucleus spawn sets it (venue bots, task
  workers, reminder fires). Pipeline workers get the knowledge from
  Nucleus itself.
- **Footnote 6.** The digest is delivered through ADR-046 (integration,
  2026-11-11): each automatic edit of the last 24 hours that was not
  reverted is an `automatic edit` line of the "what needs you" view and its
  daily WhatsApp message, with the edit id, whether a skill or an agent's
  knowledge changed, and `nucleus skills revert <id>`; no target name or
  model text. The nightly learner queues no message of its own.
  `nucleus agents auto digest` still prints the terminal digest.
- **Footnote 7.** A `CLAUDE.local.md` that the base commit tracks keeps its
  base version: the import puts the base entry back after `git add`, so the
  item's commit neither changes nor deletes it.

Other choices made in the build:

- A pipeline repository without a registry entry gets an engineer named
  after the repository (kebab-case; `owner-name` when taken), and the name
  is stored in `bindings.toml` the first time; later loads use the stored
  name whatever the order of `[[work.repos]]`. A registry or area profile
  that takes a bound name is refused. `nucleus engineers add` keeps the
  bound name, so its files stay where they are.
- Automatic edits apply only to a change of an existing file: a skill patch
  without retires, or a knowledge `change` or `prune`. A new skill, a
  consolidation and a first knowledge file always wait for the operator. A
  `prune` is applied automatically only when it deletes whole blocks
  (blank-line separated) and changes nothing else; a size review that
  rewrites text passes the word check at filing but waits for the
  operator.
- Automatic mode is *proposed* by code (streak of accepts without edits);
  only the operator at a terminal turns it on (`nucleus agents auto on`).
  A skill accept by a Claude session (ADR-038 allows it) does not count
  toward the streak.
- Code's monthly recommendation: `retire` when the agent had no session in
  30 days and no use for 60 days (and an engineer no item in 30 days);
  `split` when an engineer's knowledge is at `size_review_percent` of its
  limit; `keep` otherwise. Code never recommends `merge`; the operator can
  still decide it.
- The size review checks paths and commands against a checkout: the
  registry's `checkout` field or `--checkout`.
- Agent labels have their own limit (`MAX_LABEL_CHARS`, a 48-character
  name plus `engineer-`).

## Review fixes (2026-11-11)

The adversarial review of the first build (four High, nine Medium, one
Low finding) changed these rules.

- **Who decides.** A Claude session in the caller's process tree (one the
  operator started, a Nucleus session, or `CLAUDE_CODE_SESSION_ID` in the
  environment) is never the operator at a terminal
  (`Caller::is_human_terminal`). Accept, reject and edit of knowledge,
  `agents auto on`, `skills revert`, a review decision (retire),
  `engineers add`, `engineers install-hook` and `agents trust` need the
  operator at a terminal. A session the operator started keeps its ADR-033
  task rights and may still file a knowledge suggestion, but only for the
  engineer of the checkout it runs in, and its filing is a `session`
  suggestion with its transcript as evidence. `agents auto off` stays open
  to any operator caller: it only restricts.
- **Evidence resolved by code** (`core/src/agents/evidence.rs`). The
  automatic path never passes the proposer's quotes on. A transcript quote
  counts only when the session is not one Nucleus started (no run-log
  entry, no task worker, no chat session) and the quote is in one of the
  operator's own typed turns (not a tool result, a meta record, a typed
  agent message, command output or a system reminder). A work-log
  reference is rebuilt from the store. A suggestion the operator filed at a
  terminal counts as his. Anything else (diaries, the library, the session
  index, a missing transcript, a quote not found) waits for the operator.
  The reviewer gets the resolved evidence with its author; the proposer's
  rationale is marked as its own words.
- **Inputs a shell can change** (`core/src/agents/trust.rs`). Workers run
  as the operator's OS user, so their shell can write `.nucleus/`. Until
  ADR-041's write sandbox exists:
  - the work log is rows of skill_learner.db's `work_log` (v9); every
    reader uses the rows, and `worklog.jsonl` is a mirror written from them
    and committed, never read back;
  - code records the SHA-256 of each knowledge file it writes and of the
    registry it writes; a knowledge file that differs is not loaded into a
    pipeline step (the step fails), the hook gives nothing, and the reviews
    and automatic edits refuse it;
  - the Codex reviewer runs only from the canonical path whose hash the
    operator recorded, checked again immediately before each start;
  - `tools/check-secrets.sh` must be the version committed at the
    workspace's HEAD for an automatic edit;
  - after a hand edit or a reviewer upgrade the operator records the file
    again: `nucleus agents trust knowledge <profile> | registry | reviewer`
    (`agents trust list` shows the records).
  The records are in a database the same user can write: this detects a
  change through the ordinary paths; it does not stop a session that also
  rewrites the record.
- **Repository identity.** A checkout with a GitHub remote is identified by
  its remotes only; the root commit is used only when it has none; two
  matching engineers give none. Remote URLs are normalized for letter case,
  `.git` in any case and `ssh.github.com`. Each engineer directory has an
  `identity.toml`; a directory of another repository is not loaded or
  appended.
- **Retirement.** A retired engineer's repository keeps a retired binding
  and is not given an engineer again by the pipeline; `nucleus engineers
  add` gives it a new one under a new name. Retirement turns automatic mode
  off (new generation) and rejects the pending knowledge suggestion.
- **Automatic edits.** The reviewer's reply must be exactly the JSON object
  (or the only content of one ```json block). The diff size is an
  order-sensitive line diff with each line keyed by its heading, so moved
  lines count in full. Mode, generation and the daily limit are checked
  again under `memory/auto-edits.lock` immediately before the write; mode
  changes, reverts and retirements take the same lock, so a mode change
  during the review stops the write. Without `.nucleus/.git` no knowledge
  accept, automatic edit, revert or work-log entry is written; a write
  whose commit fails is restored.
- **Intake.** A knowledge draft with content a Markdown reader does not see
  (`work::hidden`) is refused.

## Open parts built (second build, 2026-11-11)

**Output into the repository (§3.4).** `repo_output::route` splits the
accepted knowledge: a section whose heading is `Paths: <glob>, …` (any
level; globs repository-relative, no `..`, ordinary characters, else the
section stays general) becomes `.claude/rules/nucleus-<slug>.md` with
`paths` frontmatter; everything else is one managed block of CLAUDE.md
between `<!-- nucleus-engineer:begin -->` and `<!-- nucleus-engineer:end -->`.
Text outside the block is kept byte for byte; a file with a broken block
(begin without end, two blocks) is refused. Procedures and machine-checkable
rules are not generated: code cannot tell them apart from facts, and they
stay skills (suggestions), hooks, tests and lints.

- `draft-pr` (`work::engineer_pr::propose`): the accepted knowledge (trusted
  hash) and the registry (recorded hash) or nothing. With the pipeline's
  pinned git and gh (checked before the step; draft-pr needs `[work]`
  enabled with a repository, otherwise it blocks with that reason), the
  mirror is fetched from the configured URL; CLAUDE.md and the
  `nucleus-*.md` rule files are read from the default branch; one commit
  with the configured identity and a code-owned message is built in a
  private index (`git::commit_files`: no working tree, paths checked,
  stale `nucleus-*.md` rules removed); nothing is pushed when the tree
  equals the base. The added lines, the commit header, the title and the
  code-owned body pass the secret guard. `git::push_engineer` pushes only to
  `nucleus/engineer-<name>` (never the default or a protected branch),
  leased on the commit recorded in `repo_outputs`; a branch at a commit
  Nucleus did not push blocks. An open pull request Nucleus opened on that
  branch (same lookup as items: head branch, head repository, author) is
  updated by the push; otherwise `gh pr create --draft`. Unchanged
  knowledge (same hash as the last proposal) does no network step.
- `local` (`repo_output::write_local`): the registry's `checkout` must be a
  checkout whose keys resolve to this engineer. `CLAUDE.local.md` at its
  root gets the managed block (path sections included, each under
  `## Paths: …`); `/CLAUDE.local.md` is added once to the exclude file of
  the checkout (`.git/info/exclude`, the main repository's for a linked
  worktree) before the file is written. `.gitignore` is never read or
  written. Symlinks at either file are refused.
- The work tick runs both at most once per `[agents] output_check_secs`
  (default 3600); `nucleus engineers publish [<name>]` (operator at a
  terminal) runs them now; `nucleus engineers output` shows the stored
  state.

**Questions from WhatsApp (§3.6).** `nucleus engineers ask <name|owner/repo>
--question -` builds a task in code (`profile_task::engineer_question`): a
`read-only` worker in the registry's checkout (or the empty
`memory/agent-workdirs/<name>/` when there is none), the engineer's label,
its accepted knowledge in the system prompt (inside the data fence), the
question in the brief. `cmd::tasks::start_profile_task` applies the same
caller rules as `tasks start` (the operator, or the WhatsApp DM session for
its own chat, never a turn that reacts to an agent message) and pins the
task to the control plane. The answer is the task's result: ADR-033 delivers
it to the DM session, whose digest goes through the outbound queue. The DM
session knows the command from `PROFILES_CAPABILITY_PROMPT` and has it
pre-approved (`PROFILES_TOOL_ALLOWLIST`). There is no TypeScript fast path:
the DM session recognises "ask the engineer of X …" and runs the command.

**The learner on other repositories (§3.8.2, §4.4).** `repo_sessions::discover`
walks `~/.claude/projects/*/` (not this workspace's own directory, which the
ADR-038 sweep reads), reads each transcript's recorded `cwd`, and assigns it
to the area whose `workdir` contains it, else to the engineer its repository
keys resolve to. The nightly learner (`run_session_reviews`) reviews
transcripts quiet for `session_review_idle_mins`, at most
`session_reviews_per_night`, each from the line the last review reached
(`profile_sessions`). A session Nucleus started is skipped. The review
(no tools) gets the trusted knowledge and the new part (operator turns,
assistant text, tool names; never tool results; at most
`session_review_max_chars`, newest kept) inside data fences, and answers
edits with the operator quotes they rest on plus the operator's corrections.
Code files a `learner` suggestion only when every quote is in his typed
turns (`evidence::verify_quotes`), so the automatic path can verify it too.
A model that cannot be reached leaves the part for the next night; any
other answer advances the mark.

**Track record (§8).** Reverted pull requests: the review poll looks, for
30 days after a merge and once per poll interval, for a merged pull request
whose body has the line `Reverts owner/repo#N` or whose head branch is
`revert-N-<branch>` (`github::find_revert`), and records it in work.db's meta
(`revert:<item>`). The operator's corrections: `agent_corrections`, verified
quotes from the session review, counted for engineers and areas over 30
days. Discord and the dashboard chat write one `venue_turns` row per turn
(`ok`/`failed`, and whether ADR-044 notes were added). No counter of the
track record is `null` for lack of a source any more; a missing store still
makes one `null`.

**Area agents (§5).** `[[area]]` takes `workdir` (the folder its sessions run
in; the learner reads the operator's sessions under it). `nucleus areas run
<name> --request -` starts the area's session through the same
`start_profile_task`, with the area's permission (`read-only` or `code`).
Which areas exist is the operator's choice in the private registry
(footnote 8); this repository names none.

## Review fixes, second round (2026-11-11)

Design choices made by these fixes; each one fails closed.

- **Every publication is an approval request (H1, M4).** `engineer_pr::propose`
  builds the commit, runs the secret guard, then submits an ADR-040 request
  (`approvals::hook::submit_local`, route `background`, kind `git_push`,
  tool `nucleus-engineer-output`). The identity binds the repository, its
  visibility, the branch, the base commit, the tree, the knowledge hash, every
  file with its content hash and the whole diff (`git::diff_text`, at most
  256 KB; a larger change blocks rather than showing a cut). The notes are
  code-built lines: the target, the visibility (a visibility `gh` cannot
  read is shown as "UNKNOWN (treated as PUBLIC)"), who recorded the
  knowledge (an automatic edit is named as such), the recorded sources, the
  file list, and the diff inside a fence whose nonce is derived from the
  diff (`briefs::Fence::derived`), so the same change hashes the same on
  every tick. The push runs only on `Outcome::Granted`, which consumes the
  grant. While a request waits, the tick does no network step; a denied or
  expired request is not asked again by the tick (the state says how to ask
  again), only by `nucleus engineers publish` from a terminal. A grant makes
  the next tick run the output without waiting for `output_check_secs`.
  The approval is required for every repository, private or public: it is
  the simpler rule and the stricter one. Saved rules (ADR-040 §3) never
  apply (they exist for form submissions only).
- **Sources (M4).** `knowledge::accept` records each evidence of the
  accepted suggestion in `knowledge_sources` (skill_learner.db v11) with the
  repository it was learned for: an engineer's sessions, work log and
  checkout are its own repository's (code attributes them by repository
  keys), an area's are `area:<name>`, the operator's own text has none. A
  publication with any source recorded for another repository is blocked:
  the registry pointing an engineer at a different (for example public)
  repository cannot carry the old repository's content there. The sources
  are listed in the approval request. The text inside the knowledge file is
  not marked per sentence; the record is per accepted change.
- **Registry bytes (M1).** `trust::verified_registry_text` reads the
  registry once and checks its hash; `trust::trusted_profiles` builds the
  profiles from exactly those bytes (`profiles::load_from_text`). The work
  tick's output, `engineers ask`, `engineers publish` and `areas run` use it.
- **Operator only (M2).** `cmd::tasks::profile_scope_allowed` refuses a chat
  scope that is not the operator's own identity (`whatsapp_queue::is_operator_chat`:
  the first `WHATSAPP_ALLOWED_DM_JIDS` entry's digits, or a LID from
  `WHATSAPP_OPERATOR_LIDS` or the bot's live verification), the Rust form of
  `isOperatorId`. The DM prompt says contacts are refused; the refusal is
  code.
- **Learner evidence (M3).** The session check fails closed: a missing or
  unreadable tasks.db or whatsapp.db makes the session "unknown", not the
  operator's (it is tried again on a later night, not marked). A transcript
  whose first typed turn is a Nucleus task brief or whose `entrypoint` is
  `sdk-*` is skipped. `typed_text` drops `<pasted_content>` spans, records
  with `pastedContents`, and task briefs. Folders are skipped by path:
  `[work] clones_dir`, `memory/agent-workdirs/` and the new
  `[agents] session_review_exclude_dirs` (folders other automation drives
  sessions in through the interactive CLI, which code cannot recognise on
  its own). A quote counts only from the reviewed part
  (`evidence::verify_quotes_from`), and the quotes must contain each edit's
  claim (`evidence::quotes_support`: every meaningful word of the edit's
  text, up to one in five for rewording, and every identifier, path or
  number exactly); otherwise the change is refused. Corrections count only
  from the reviewed part too.
- **Skills and hooks (part B).** See §3.4 of the ADR. Hook templates are
  code (`repo_output::HookTemplate`); knowledge picks one and gives a
  `command:` that `check_hook_command` accepts (third round: one of the
  closed `HOOK_FORMS`). The script single-quotes
  the words. The project `.claude/settings.json` is changed only when it is
  already in the form Nucleus writes (pretty JSON as serde prints it);
  otherwise the output blocks rather than reformatting the owner's file.
  Only entries whose command is exactly one Nucleus writes are Nucleus's
  (third round).
  Hooks are not written by `local` output.
- **Lows.** L1: a `nucleus-*` rule, skill or hook in the base is removed
  only when it carries this engineer's managed comment. L2: knowledge with a
  block marker is refused. L3: the rule body is kept in `RuleFile`. L4:
  `repo_key::git` runs the pinned git, hash checked before the spawn. L5:
  `engineers ask` uses the checkout only when its keys resolve to the
  engineer, else the empty folder. L6: `engineers publish` takes the work
  tick's `poll` lock. L7: an engineer's checkout under an area folder is
  the engineer's. L8: `find_revert` also queries the head branch
  `revert-<n>-<branch>`; `revertpoll:<id>` rows of items no longer watched
  are deleted. A removal in `git::commit_files` now goes through
  `update-index --index-info` (the old `--force-remove` needs a working
  tree and failed on the bare mirror).

## Review fixes, third round (2026-11-11)

Design choices made by these fixes; each one fails closed.

- **Quotes and claims (M3, N1).** `evidence::quotes_support` keeps
  negations, modals and order words (`not`, `never`, `always`, `must`,
  `only`, `before`, `after`, `first`, `then`, `unless`, …; any `n't` is
  `not`) as polarity words. Every sentence of an edit's new text must be
  stated by one sentence of one quote: the longest common subsequence of
  the words, every polarity word of either side inside that match (a
  dropped, added or moved negation or order word refuses it), every
  identifier, path or number inside it, at most one meaning word in five
  reworded. A leading "no," / "yes," / "ok," of the quote is an answer to
  the agent and is not part of the sentence. `evidence::edit_supported`
  also requires the words an edit's `old` text loses to be named in the
  quotes. The check is lexical: it cannot tell what the operator meant, so
  every session-review suggestion (origin `learner`) carries the note
  `SUPPORT_NOT_CHECKED` with each claim next to the quotes, and
  `auto_edit::try_knowledge` leaves it pending before any review
  ("support not checked"). Suggestions a session files with
  `nucleus agents knowledge suggest` (origin `session`) and skill patches
  keep their earlier automatic path (code resolves the quotes, a second
  reviewer reads them); they were not part of this finding.
- **Where a publication is allowed (N2).** `approvals::identity::
  allow_needs_dashboard` marks the engineer-output tool; `store::decide`
  refuses an `allow` for it unless `via` is `dashboard` or `terminal`
  (`NotDecided::DashboardOnly`), in the same transaction as every other
  check. A deny works from anywhere. The WhatsApp notice uses
  `[approvals.texts] notice_dashboard_only`, and the interpreter path
  answers an "allow" with `dashboard_only` (the request number and the
  dashboard link) before any confirmation question. `what()` names the
  repository and the visibility, both code-derived. The approvals page
  shows the notes as preformatted text, one note per line, so the diff
  keeps its line breaks and indentation.
- **Hook scripts (N3).** `git::file_mode` gives `100755` to a path
  `.claude/hooks/nucleus-*.sh` (one level, nothing else) and `100644` to
  every other file; the mode is decided from the path by code, never
  passed by a caller. A test runs the committed script as Claude Code
  does: a failing check before `git commit` exits 2.
- **Hook commands (N4).** `repo_output::HOOK_FORMS` is a closed list of
  `(program, subcommand, exact flags, operand kind)`: `cargo
  test|check|clippy|build|fmt`, `npm|pnpm test`, `npm|pnpm|yarn run
  <script>`, `yarn test`, `go test|vet|build ./…`, `pytest`, `make
  <target>`, `just <recipe>`, `ruff check|format`, `./gradlew <task>`,
  `./mvnw <phase>`. Operands are plain words (no `=`, no `:` except a
  script name, no leading `-`); a flag must be on the form's list; `--` is
  allowed only for cargo, followed by listed words. No word may hold a
  URL, start with `+`, be absolute, contain `..` or `~`, or use `@`.
  Anything else is refused, including `npm x/exec/install`, `dlx`, `bun`,
  `deno`, `uv`, `go run`, `cargo install`, `make -f/-C/VAR=`, `pytest
  -p/-c`, `mvn group:artifact:goal`.
- **Settings ownership (L-a).** An entry is Nucleus's only when its
  command is exactly one Nucleus writes for this engineer
  (`repo_output::owned_commands`: the engineer's script of every
  template, plus the first version's engineer-less path when that base
  script carries the engineer's marker). A group or event list is removed
  only when that removal emptied it; an owner's empty group stays.
- **Files Nucleus did not write (L-b).** Before the commit, every file
  `draft-pr` writes at a Nucleus path (rule, skill, hook script) is read
  from the base; one without this engineer's managed comment blocks the
  output and is named. A CLAUDE.md block whose comment names another
  engineer blocks too. Hook scripts carry the engineer's name
  (`nucleus-<engineer>-<template>.sh`); the old engineer-less script is
  removed when it carries the engineer's marker. Rule and skill slugs stay
  without the name (a clash with another engineer blocks rather than
  overwrites), and the block markers stay as they are (a second
  engineer's block is refused, not added).
- **A push that fails after a grant (L-c).** The state becomes
  `push-failed` with the request number and the error; the next run makes
  a new request for the same change (the grant was used and is never
  reused).
- **Skill bodies (L-d).** A `Procedure:` body containing "!`" (Claude
  Code's shell preprocessing in skills and commands) is refused. The
  approval request lists which files are skills and which are hook
  scripts.
- **Stage-task engineer (L5).** `item_engineer` builds the profiles from
  the checked registry bytes (`trusted_agent_profiles`).
- **Left.** The dashboard's knowledge accept does not print the "will be
  proposed in <repo>" line (M4 residual): it needs an API type change,
  and every publication is now an approval shown on the dashboard with
  the repository, visibility and diff. `start_profile_task`'s reading of
  `WHATSAPP_ALLOWED_DM_JIDS` and the operator LIDs has no test of its own
  (the caller is detected from the process tree; the predicate is
  tested).

## Not done

1. **Tests and lints from knowledge (§3.4).** Code routes `Paths:`,
   `Procedure:` and `Hook:` sections; it never generates a test or a lint.
   One hook template exists (`check-before-commit`); a hook that needs other
   shell text is the operator's to write.
2. **Root commit of pipeline engineers.** An implicit pipeline engineer
   stores no root commit; a checkout without its GitHub remote does not
   find it. `nucleus engineers add owner/repo --checkout <dir>` stores it.
3. **A write boundary for workers' shells.** Workers that run as a profile
   are denied the file tools under `.nucleus/agents/`; a `code` worker's
   shell can still write any file the operator can. The readers' checks
   above (store rows, recorded hashes, the pinned reviewer, the committed
   check-secrets script) detect ordinary changes; a session that also
   rewrites skill_learner.db is not stopped. A full block needs the ADR-041
   write sandbox or a separate OS identity. A `code` area agent's shell has
   the same reach.
4. **Reviewer isolation (footnote 1).** Codex runs `codex exec` with the
   read-only sandbox, in an empty directory, `--ephemeral`,
   `--ignore-rules`; it still reads the operator's Codex configuration and
   login.
5. **Verification on a case-sensitive file system.** The import test ran
   on the build machine's case-insensitive file system. The code skips
   every letter-case variant of `CLAUDE.local.md` on both kinds.
6. **The hook in a real bot session.** The skip was tested with
   `NUCLEUS_SESSION` set on the script; the hook was not installed (the
   installer was tested against temporary settings files only). Install
   it with `nucleus engineers install-hook --settings ~/.claude/settings.json`.
7. **The second build ran in tests only.** No draft pull request was opened
   on GitHub, no `CLAUDE.local.md` was written into a real checkout, no
   WhatsApp question went through a live DM session, the TypeScript change
   was not type-checked (no `node_modules` in the build worktree), and no
   real transcript directory was reviewed. The tests use a local bare
   remote, a scripted `gh`, temporary checkouts and scripted models.
8. **A `draft-pr` engineer outside the pipeline** needs the pipeline's pinned
    `gh`: with `[work]` off or without repositories, its output blocks with
    that reason.
