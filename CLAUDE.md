# Claude rules for working on Nucleus

This file is auto-loaded into every Claude Code session opened in this
workspace (including the long-lived `claude` sessions the bots run inside
tmux). Apply these rules without being asked.

## Rule 1 — Identifiers live in `.env`, not in committed files

If you're about to type any of these into a committed source/doc file, stop
and route through `.env` instead:

- Any user's name (use `${USER_NAME}` in personas/prompts; substituted at
  load via `nucleus_core::config::substitute()`)
- Any WhatsApp user, chat, or group ID
- Any specific public hostname (route via `NUCLEUS_*_PUBLIC_URL` env vars)
- Any absolute path containing a user's home dir
- **Personal information of any kind** — anything identifying a person,
  account, contact, or external party
- **Operator-personal-skill content** — anything belonging to a skill in the
  gitignored `.nucleus/.claude/skills/` tree (as opposed to the repo-wired
  `.claude/skills/`; see ADR-032). That tooling and everything it names
  lives in the private tree, never in a tracked file.

**This repo is public.** Nothing above may appear in tracked source, docs,
comments, or test fixtures. If the value should be identical for everyone
who clones the repo (cron schedules, ports, denylists, behavior toggles), it
goes in `nucleus.toml`. If it identifies a specific operator's setup, it goes
in `.env`. The specific real literals a value-scan can't infer (names that
aren't env values) go in the machine-wide commit-guard denylist
`~/.config/commit-guard/denylist` (outside every repo, one term per line).

**Placement rule:** anything that integrates or names a specific external
product/service is operator-personal → `.nucleus/.claude/skills/` + `.env`, never
under `tools/`, `core/`, `chores/`, or `docs/` (those are venue/
infrastructure code that refers to any external party by role, not name).

Two guards enforce this. The global git hooks (`core.hooksPath =
~/.config/git/hooks`) run `~/.config/commit-guard/scan` on every commit on
the machine: added lines, new file paths and the commit message against the
denylist (whole word, case- and accent-insensitive). `tools/check-secrets.sh`
(wired into Write/Edit, `git commit`, and the repo pre-commit hook) adds the
Nucleus layers: `.env` values, the same denylist through that scanner,
generic PII (emails/JIDs/phones/home paths), operator-personal-skill names
(in content and in file paths), and staged `.nucleus/` paths. Bypass
intentionally only with `git commit --no-verify`. Full policy in
`docs/SECRETS.md`.

## Rule 2 — Personal project state stays gitignored

Roadmaps, todo lists, sprint plans, references to specific third-party tools
or contracts you happen to use — all gitignored. The `docs/` folder holds
**architecture and policy docs only** (how the system works); ephemeral
planning docs live locally.

- Architecture / policy → `docs/ADR-*.md`, `docs/SECRETS.md` → committed
- Personal state → `docs/ROADMAP.md`, `docs/TODO.md`, `docs/PRIVATE.md` → gitignored (already in `.gitignore`)

If you find yourself writing "what I want to build next" into a committed
file, you're in the wrong file.

## Rule 3 — Templates ship; real configs don't

Every config file that gets a real-values copy has an `.example` template
committed alongside it:

- `.env` ← `.env.example`
- `nucleus.toml` ← `nucleus.toml.example`
- `tools/launchd/*.plist` ← `*.plist.example`

Templates use these placeholders, substituted at install/load:

- `${USER_NAME}` → substituted by `nucleus_core::config::substitute()` when
  reading persona files at startup
- `__USER_HOME__` → substituted by `tools/launchd/install.sh` (plists)

When adding a new committed template, follow the same pattern. Don't bake
real values into the template "as a default."

## Rule 4 — Never use `claude -p` (headless). Use Session.

`-p` is API-only billing; the Max subscription only covers interactive
mode. Every Nucleus call goes through tmux-hosted long-lived sessions.

- **Rust**: `nucleus_core::claude_session::Session`. The Rust `SessionPool`
  was removed with the dashboard chat (ADR-052, seventh round).
- **TypeScript** (`messaging/whatsapp/`): `Session` in
  `src/claude_session.ts` mirrors the Rust API. The TypeScript
  `SessionPool` was removed (ADR-033): `ChatEngine`
  (`src/chat_engine.ts`) keeps one actor per chat, each owning that
  chat's live `Session`, and runs the daily compaction.

Centralizes permission mode, denylist plumbing, persona injection, the
tmux-window lifecycle, transcript-tail parsing. Bypassing it = lose
visibility (`tmux attach -t nucleus-<bot>`) + inconsistent security
posture + duplicate wiring.

## Rule 5 — launchd-spawned processes need explicit env

launchd does **not** inherit your shell's PATH or any user env. Any plist
that needs to spawn `claude`, `npm`, or other dev-installed tools must set
in its `EnvironmentVariables` dict:

- `NUCLEUS_CLAUDE_BIN=__USER_HOME__/.local/bin/claude`
- `PATH=__USER_HOME__/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`

Use `__USER_HOME__` and let `tools/launchd/install.sh` substitute `$HOME`
at install time. We've hit this once — a bot couldn't find `claude` when
launchd-spawned despite a working shell. Don't recreate.

The same holds for the systemd user units on Linux (ADR-047). Both sets of
templates are generated from `tools/jobs.toml`: edit a job there, run
`./target/release/nucleus deploy units write`, and never edit a
`tools/launchd/*.plist.example` or generated `tools/systemd/nucleus-*`
template by hand (`cargo test -p deploy` fails on drift). Jobs run on the local machine.


`USER` and `LOGNAME`: launchd and systemd set `USER` for their jobs; a
process started by hand from an environment without it does not have it.
On macOS a Claude Code session without `USER` reports "Not logged in ·
Please run /login" although the login exists, and a tmux server keeps the
environment it started with, so windows opened later by a restarted daemon
still lack it. Every session start therefore sets both from the operating
system's account database (never from another variable) when they are
missing: in the session's start environment, in the environment of a tmux
server it starts, and with `tmux set-environment -g` in a server that was
started earlier without them (`core/src/runner/account.rs`,
`messaging/whatsapp/src/claude_session.ts` `ensureTmuxAccountEnv`). Do not
add a plist or unit variable for them. Precedence, for every runner in both
languages (one environment builder each, `runner::session_env` and
`launchEnvWith`): a value the caller supplies in the session's `env` wins,
then the starting process's own value, and the account database fills only
what both lack.

## Rule 6 — Outbound messages to shared audiences need explicit user authorization

The WhatsApp bot can technically send anywhere its account is authed for.
Before sending to a destination that isn't:

- A DM from the user / a message in the user's self-group
- A WhatsApp DM from the operator's JID (per `WHATSAPP_ALLOWED_DM_JIDS`,
  ADR-005b) — replying in the same DM thread is pre-authorized

…ask. Don't infer "the user probably wants this." For WhatsApp specifically,
remember messages appear from the user's own identity, not a separate bot
account — accidentally posting in the wrong chat is socially expensive.

## Rule 7 — Code identity is the venue, not the persona

The messaging surface follows this split:

- **Crate / binary / launchd service / DB / log / diary dir** → named after
  the **venue** (`whatsapp`). This is what shows up in `ps`,
  `launchctl list`, file paths.
- **Persona** (the character voice configured per bot) lives in
  `messaging/<venue>/persona.md` and is decoupled. Substituted into the
  system prompt via `--append-system-prompt` at spawn time.

The bot can sign messages with the persona name in user-facing content
(diary entries, /remember footer, etc.) — that's the character. But code
identifiers stay venue-based for searchability.

A venue was once renamed from its persona's name to the venue name for
this reason. Don't recreate. The Discord venue was removed (ADR-052); no
further venues are planned; if that ever changes, keep the split.

## Rule 8 — WhatsApp gotchas worth remembering

- `sock.end(undefined)` to close a short-lived helper script's connection.
  **Never** `sock.logout()` — that unlinks the device and forces a fresh QR
  pair. (`messaging/whatsapp/src/send.ts` is the reference.)
- For Baileys connection setup, use `fetchLatestWaWebVersion({})` (not the
  Baileys-shipped version) and `browser: Browsers.macOS('Chrome')`. Without
  these the connection 405-loops silently.

## Rule 9 — Writing into the Obsidian vault (T3 / second brain)

The vault at `~/Documents/Obsidian/` has 7 top-level folders (ADR-055;
the PARA model behind them is in ADR-005). There is no inbox.

| # | Folder | Belongs here |
|---|---|---|
| 1 | `1-Main-Notes` | One folder per subject: `<subject>/` holds the current-state notes (the record of the subject that is read before acting), `<subject>/handoff/` holds the handoff notes between sessions |
| 2 | `2-Daily-Notes` | Time-anchored journal entries: `<year>/<MM-Month>/YYYY-MM-DD.md`, for example `2026/12-December/2026-12-29.md` (`01-January` to `12-December`). A weekly review (`2026-W21.md`) is directly in the year folder, a monthly review (`2026-05.md`) in its month folder. `_needs-me/`, directly in `2-Daily-Notes`, holds tasks waiting for the operator's list (Rule 17) |
| 3 | `3-Projects` | Efforts with an outcome: `<group>/<project>/`, where the group is `Contracts` (work for a client), `Personal` (built for the operator's own use) or `Products` (product ideas) |
| 4 | `4-Areas` | Ongoing responsibilities, no end date, that belong to no single project |
| 5 | `5-Resources` | Reference material on topics of interest |
| 6 | `6-Pages` | Every HTML page: `<owner>/`, where the owner is the project or area it belongs to, each page with a note of the same name |
| 7 | `7-Archives` | Inactive items, each under the full path it had: `7-Archives/3-Projects/<group>/<project>/`, `7-Archives/4-Areas/<area>/`, `7-Archives/1-Main-Notes/<subject>/handoff/` |

Sessions write captures and notes into the vault directly; Nucleus has no
brain-dump pipeline and no distiller any more (ADR-052, fifteenth round).

Two rules for Main Notes hold for every session, whether or not it was asked
to write notes:

- **Update the current-state note when its subject changes.** When the work
  of a session makes a note in `1-Main-Notes/<subject>/` out of date, change
  that note in the same session. Correct the outdated text; do not append a
  dated fragment below it. Read the note before acting on its subject.
- **Write a handoff note at the end of a session, or before its context is
  compacted**, when work on a subject stays open: a new file
  `1-Main-Notes/<subject>/handoff/YYYY-MM-DD-<theme>.md` with what is done,
  what is open and what the next session must know. The next session on the
  subject reads the newest one first. When the work is finished, move the
  note to `7-Archives/1-Main-Notes/<subject>/handoff/` and write at its top
  whether the result is in use or was scrapped later, with the date.

When you write into the vault, follow these rules:

1. **Decompose by major theme.** A long capture should produce multiple
   files (one per major theme), not one big markdown. Sub-headings
   inside each file separate sub-themes. Don't atomize into
   one-idea-per-file.

2. **Pick the right bucket** using each bucket's list note as ground
   truth (`1-Main-Notes/Main Notes index.md`,
   `2-Daily-Notes/Daily Notes index.md`, `3-Projects/Projects index.md`,
   `4-Areas/Areas index.md`, `5-Resources/Resources index.md`,
   `6-Pages/Pages index.md`, `7-Archives/Archives index.md`).
   Quick routing rules:
     - Time-anchored ("log this for today", "today I learned...") →
       `2-Daily-Notes/<year>/<MM-Month>/YYYY-MM-DD.md`
     - Concrete project work → `3-Projects/<group>/<X>/` (X must already exist)
     - Ongoing responsibility → `4-Areas/<X>/` (X must exist)
     - Reference material → `5-Resources/<X>/` (X must exist), also when one
       project uses it; then link it from the project's list note
     - The current state of a subject → its note in `1-Main-Notes/<subject>/`
     - Open work for the next session → `1-Main-Notes/<subject>/handoff/`
     - An HTML page → `6-Pages/<owner>/`, with a note of the same name next
       to it that says what the page shows, links the page and links the
       owner's list note; add a link to that note in the owner's list note
     - An account note or recovery codes → `4-Areas/Accounts/`. Search and
       the dashboard never return what is there; never copy its content
       into another note
     - Explicit archive → `7-Archives/` + the full path the item had
     - A task for the operator → `nucleus needs-me add` (Rule 17); never
       write a note into `2-Daily-Notes/_needs-me/` yourself
     - Can't classify → ask the operator. When nobody can answer, append it
       to today's daily note and say that its place is undecided

3. **Sub-folder creation is allowed but gated.** New sub-folders under
   `3-Projects/<group>/`, `4-Areas/`, or `5-Resources/`, and new subjects in
   `1-Main-Notes/`, may be created ONLY when the capture itself explicitly
   directs it ("create a folder for X", "this is a project for Y", "Y is one
   of my projects, put it there"). When a new project's group is not clear,
   ask. Speculative creation is forbidden — when in doubt, use the
   can't-classify rule above. Allowed without direction: the `handoff/`
   folder of an existing subject, the owner's folder in `6-Pages/`, the
   folders of an archived item's path, and a missing year or month folder in
   `2-Daily-Notes/`. `3-Projects/` has no other groups, and `2-Daily-Notes/`
   no subfolders except these and `_needs-me/`.

4. **Prefer APPEND over CREATE** when an existing file already covers a
   theme. Look at existing notes' titles + frontmatter; if a captured
   fragment overlaps, append to that file (under a dated
   separator) instead of creating a new duplicate. A current-state note in
   `1-Main-Notes/` is corrected in place instead, and a handoff note is
   always a new file.
   The place of a day's note comes from its date, not from a search: look at
   the path of that day (`2-Daily-Notes/<year>/<MM-Month>/YYYY-MM-DD.md`).
   When the note exists, ALWAYS append there under a `## HH:MM` heading; when
   it does not exist, create it.
   Find every other existing note with the vault search, not the folder tree:
   `./target/release/nucleus vault-search <theme words> [--bucket <folder>]`
   (ADR-035; skill `vault-search`). It covers titles, headings, tags,
   frontmatter and text, and never returns credential notes.

5. **Corrections move the file.** When a capture is correcting a
   prior misfile ("that note from earlier should be in project X"),
   move the prior file. Don't create a
   new note describing what should happen — the correction does the work.

6. **Link siblings.** Read the immediate sibling notes in the destination
   folder and add `[[wiki-links]]` to anything thematically related.
   Don't fabricate links to notes that don't exist.
   A link to a day's note has its path
   (`[[2-Daily-Notes/2026/12-December/2026-12-29|2026-12-29]]`): another
   note can have the same date as its name, and a link by name alone then
   opens the other one.

7. **Frontmatter every NEW file.** YAML block at top:
   ```yaml
   ---
   created: 2026-05-14
   source: claude-code   # a value of [vault_check] source_vocabulary
   tags: [optional, free-form]
   ---
   ```
   Append fragments don't need their own frontmatter (the target file
   already has one).

8. **New sub-folders get a list note.** When you create multiple files
   in a NEW sub-folder, also create a list note in that folder linking
   the siblings. Not in a year or month folder of `2-Daily-Notes/`: on the
   operator's machine a job makes those list notes.

9. **List notes are named `<folder words> index.md`.** A folder's list
   note (the note that lists or explains the other notes of its folder)
   is named after the folder: the folder name without a leading PARA
   number, hyphens as spaces, then ` index.md` (`Side-Work` →
   `Side Work index.md`, `7-Archives` → `Archives index.md`); more words may
   be added (`Wellbeing check-ins index.md` in `check-ins`). A new note
   is never named `README.md` or `index.md`: many notes with one name
   cannot be told apart in Obsidian. Nucleus counts a note as a folder's
   list note when it is `README.md` or `index.md`, or when its last word
   is `index` and every word of the folder's name is in it (letter case,
   accents and hyphens ignored); `Stock index.md` in `_needs-me` is an
   ordinary note (`core::vault::list_note`). A folder has one list
   note: append to it. When a folder has more than one, write to
   none of them and say so; the Needs-me job files none of them and
   records a problem.

T2-versus-T3 rule, for any session that saves a fact: a short, recurring,
behaviorally-binding fact ("user prefers terse replies") goes to T2
(`$NUCLEUS_TIER2_DIR/`). If it's longer-form, narrative, or
project/area-tied ("design notes for the news-fetcher rescore pipeline"),
write to T3. Both can apply to the same fact. No Nucleus job moves facts
to T2 or T3 later; what the session does not write is not saved.

## Rule 10 — Reminders

Removed, see ADR-052 (fourth round).

## Rule 11 — Skills (ADR-008): never author in one shot

A skill (`SKILL.md`) is **procedural memory** — a memorized "when X
comes up, do Y" the bot can invoke. See ADR-008. Two storage trees:

- `.claude/skills/<name>/` — **developer/repo** workflows. Committed.
- `.nucleus/.claude/skills/<name>/` — **operator-private** routines.
  `.nucleus/` is gitignored and is its own local git repository; the
  operator owns this tree (ADR-032).

Default to `.nucleus/.claude/skills/` for anything that names a real tool,
contact, URL, or routine. Rule 1 still applies — identifiers don't go
into committed files even via skill bodies. `~/.claude/skills/` holds only
skills meant for every project on the machine; Nucleus tooling does not
read or write it. Since 2026-12-21 most of the operator's own skills are
installed there from his separate skills repository, and the private tree
keeps only the parts that must stay on this machine; change such a skill in
its source repository, not in the installed copy.

Every Nucleus-spawned session gets `--add-dir <workspace_root>/.nucleus`
automatically (`build_claude_args` in Rust, `launchWindow` in TS).
Interactive shells get the same flag from `tools/claude-wrapper.zsh`,
sourced from `~/.zshenv`. A session started without it (a deep link,
`bash`, a script, a `claude --resume` outside the wrapper) does not see
the private skills; `/add-dir .nucleus` loads them. Never keep the same
skill name in two trees — the `~/.claude/skills/` or committed copy wins
without a warning. Skill bodies refer to their own files through
`${CLAUDE_SKILL_DIR}`. Do not create `.nucleus/CLAUDE.md`.

Nucleus has no skill learner and no skill suggestions any more (ADR-052,
fourth round). Skills are written and changed by hand, with the steps
below.

When invoking `/skill-creator create`, **name the destination path in
the prompt** rather than letting the model infer it. Example:
`/skill-creator create daily-digest at .nucleus/.claude/skills/daily-digest` (personal)
vs `/skill-creator create rust-build-check at .claude/skills/rust-build-check`
(generic, repo-committed). If a SKILL.md appears unexpectedly in
`git status`, that's the signal — the model placed it in the committed
tree when you meant personal. Move it before committing.

Authoring discipline:

1. **Do not author a new skill in a single bot turn.** Too many wrong
   turns get baked in. The right pattern is exploratory session →
   capture what worked → formalize via skill-creator → test from a
   fresh session.
2. **Every skill must include a `# Failure modes` section.** An empty
   one signals the skill hasn't been thought through. Reviewers
   (the user, or future-you) should bounce skills that skip it.
3. **Frontmatter additions on top of Claude Code's contract** (per
   ADR-008): `flavor: recipe|learned`, `mcp_needed`,
   `last_failure`, `failure_count_30d`, `notify_on_failure`. These
   are bot/operator-edited; Claude Code ignores unknown frontmatter,
   the bot reads them as part of its system context.

## Rule 12 — Dashboard wire types are generated, not hand-written

`nucleus-dashboard/web/src/lib/api/generated/` is ts-rs output derived
from the Rust DTO structs (ADR-020). Never edit those files. When you
change a `#[derive(ts_rs::TS)]` struct in the API (or the shared types in
core), regenerate and commit the result:

```bash
cd nucleus-dashboard/web && npm run generate:api
```

`npm run check:api` is the drift gate (regenerate + `git diff
--exit-code`) — run it before committing API-shape changes. Hand-written
files under `lib/api/` keep only fetch functions and documented UI-layer
narrowings (status unions etc.) layered over the generated wire types.
New `i64`/`u64` DTO fields need `#[ts(type = "number")]` (or
`"number | null"`) — ts-rs defaults them to `bigint`, which breaks
JSON-parsed numbers.

## Rule 13 — WhatsApp turns and background tasks (ADR-033)

- The WhatsApp conversational path is the turn engine
  (`messaging/whatsapp/src/chat_engine.ts`). It types each message into the
  chat session when it arrives, replies with the turn's final text when the
  turn ends (`turn_duration`), quotes the operator's message, and sends
  everything through `outbound_queue`. The document-job replies use the queue
  too. Do not add direct `sock.sendMessage` calls or request/response asks to
  those paths.
- While `memory/whatsapp-dm-chat.off` exists, the operator's DM messages do
  not reach the turn engine (ADR-056): text, voice transcripts and files
  (stored in the document library) are recorded in `work_inbound` without an
  answer, and the external receiver's command
  (`WHATSAPP_EXTERNAL_RECEIVER_COMMAND` in `.env`) gets each one as JSON on
  standard input, in order, until it exits with 0. The queue is
  `external_delivery` in `memory/whatsapp.db`; only the bot writes it. The
  receiver answers with `nucleus whatsapp-send`. Tracked files call it "the
  external receiver", never by its name.
- Every prompt Nucleus puts into a session is TYPED (plain prompt), in Rust
  and TypeScript alike; there is no paste path. Agent messages are typed
  inside the code-owned envelope (`agent_msg::envelope` / `agentEnvelope`),
  never with a hand-written header.
- Every outbound WhatsApp text passes the runtime secret filter
  (`secret_filter.ts`); code-owned texts are English and live in
  `messaging/whatsapp/src/texts.ts` (`[whatsapp.texts]`) or `[tasks.texts]`.
- Work that takes more than a few minutes, or that the operator asks to run in
  the background, is a task: `./target/release/nucleus tasks start --title …
  --requested-by <operator|model> --brief - <<'EOF' … EOF` (add `--origin
  <venue>` outside a chat session; inside the WhatsApp DM session the origin
  comes from the session's task scope). Inspect or stop tasks with
  `tasks list|status|output|cancel`. The result is delivered to the origin
  automatically; do not message the operator about it yourself.
- The tasks CLI, `session-send` and the WhatsApp send scripts decide what a
  caller may do from the process tree: the start environment of the
  outermost ancestor that carries `NUCLEUS_SESSION` (`core/src/caller.rs`,
  `core/src/proc_tree.rs`, `messaging/whatsapp/src/caller_guard.ts`), never
  from the command's own environment. A chat session sees only its own
  chat's tasks, a worker may not start, cancel or send, other Nucleus
  sessions may not use tasks and send only as their own agent, and a turn
  that read an agent message may not start or cancel tasks or send onward.
  Do not work around these checks (detaching, editing the CLIs, writing the
  databases directly); ADR-033 records that they are not isolation.
- Every path that puts a message on WhatsApp (the outbound queue drain,
  `send.ts`, `enqueue-media.ts`) accepts only the operator's DM and
  the configured groups, whoever the caller is
  (`messaging/whatsapp/src/target_policy.ts`). A new sending path uses the
  same policy.
- Every write to `memory/tasks.db` goes through `nucleus_core::tasks` (the
  `nucleus` binary), one `BEGIN IMMEDIATE` transaction per transition. Never
  write it with sqlite3 or from TypeScript.
- To give the WhatsApp DM session context, use
  `nucleus session-send --to whatsapp-dm`; `session-send` refuses raw tmux
  injection into the `nucleus-whatsapp` and `nucleus-whatsapp-dm` sessions.

## Rule 15 — Delete guard (ADR-041)

The global `PreToolUse` delete guard refuses a Bash command that deletes or
overwrites and returns the list of what it would remove with a token. Check
the list, then send the same command again with `# delete-guard: <token>` at
its end. A changed list or command needs a new token. Rewrite commands the
guard cannot read in plain form, or move the files to the Trash.

## Rule 16 — Generation rollback

Removed, see ADR-052 (sixth round).

## Rule 17 — The operator's list (ADR-051)

Read and write the list only with `./target/release/nucleus needs-me`; never
open `memory/attention.db` or the vault's `.needs-me/` folder directly. With
`[needs_me] mode = "remote"` in `nucleus.toml` the list is one database on
the homelab and the command reaches it over SSH. When the homelab is not
reachable, a read shows the copy and says from when (`origin`), `add` writes
the task as one markdown note into the vault's `2-Daily-Notes/_needs-me/` folder
and says so (the homelab files it later; the notes waiting there are listed
under `notes`), and every other change is refused with "The change was not
made" (tell the operator; do it again when the homelab is back). A change
that got no answer ends with "It is not confirmed whether the change was
made": read the list and repeat the change only if it is not there. "The
homelab refused the change" means the list's rules refused it (say why). Do
not retry in a loop, and do not report a task written as a note as being on
the list.

## When in doubt

- `docs/SECRETS.md` — env-vs-toml policy + pre-commit audit
- `docs/ADR-*.md` — architecture decisions and why (especially ADR-005 for the vault, ADR-008 for skills)
- `README.md` — setup + operating cheatsheet
- `docs/ADR-034-usage-accounting.md` — history only: the usage accounting
  (`nucleus usage`, the dashboard `/usage` page, `core::usage`) was removed
  on 2026-12-10 (ADR-052, fourteenth round, second part). Nucleus has no
  token or cost figures; `memory/usage.db` is a leftover file that nothing
  reads or writes.
- `$NUCLEUS_TIER2_DIR/MEMORY.md` (typically `~/.claude/projects/<cwd-encoded>/memory/MEMORY.md`) — Tier 2 shared facts (auto-loaded; check the index there for what's already known about the user)
