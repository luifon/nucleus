# Claude rules for working on Nucleus

This file is auto-loaded into every Claude Code session opened in this
workspace (including the long-lived `claude` sessions the bots run inside
tmux). Apply these rules without being asked.

## Rule 1 — Identifiers live in `.env`, not in committed files

If you're about to type any of these into a committed source/doc file, stop
and route through `.env` instead:

- Any user's name (use `${USER_NAME}` in personas/prompts; substituted at
  load via `nucleus_core::config::substitute()`)
- Any Discord/WhatsApp user, channel, or group ID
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
- `tools/cloudflared/*.yaml` ← `*.yaml.example`
- `tools/launchd/*.plist` ← `*.plist.example`

Templates use these placeholders, substituted at install/load:

- `${USER_NAME}` → substituted by `nucleus_core::config::substitute()` when
  reading persona files at startup
- `__USER_HOME__` → substituted by `tools/launchd/install.sh` (plists) or
  manually for cloudflared yaml

When adding a new committed template, follow the same pattern. Don't bake
real values into the template "as a default."

## Rule 4 — Never use `claude -p` (headless). Use Session / SessionPool.

`-p` is API-only billing; the Max subscription only covers interactive
mode. Every Nucleus call goes through tmux-hosted long-lived sessions.

- **Rust**: `nucleus_core::claude_session::Session` for one-shot use, or
  `SessionPool` for keyed-per-chat live sessions (Discord uses this).
- **TypeScript** (`messaging/whatsapp/`): `Session` / `SessionPool` in
  `src/claude_session.ts` — mirrors the Rust API.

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
at install time. We've hit this once — the discord bot couldn't find
`claude` when launchd-spawned despite a working shell. Don't recreate.

The same holds for the systemd user units on Linux (ADR-047). Both sets of
templates are generated from `tools/jobs.toml`: edit a job there, run
`./target/release/nucleus deploy units write`, and never edit a
`tools/launchd/*.plist.example` or generated `tools/systemd/nucleus-*`
template by hand (`cargo test -p deploy` fails on drift). Each machine's
`NUCLEUS_MACHINE_ROLE` (`control` / `node`) decides which jobs its install
script installs. Every job also names `swarm = "control" | "every-node"`;
with `[swarm]` on every job is installed on every node and a control job's
command exits 0 at once on a node without a control permit (ADR-049 S6).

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

Both bots can technically send anywhere their accounts are authed for. Before
sending to a destination that isn't:

- A DM from the user / a message in the user's self-group
- A WhatsApp DM from the operator's JID (per `WHATSAPP_ALLOWED_DM_JIDS`,
  ADR-005b) — replying in the same DM thread is pre-authorized
- The configured home channel (`DISCORD_HOME_CHANNEL_ID`)
- A pre-authorized scheduled output (daily news, weekly distillation digest)

…ask. Don't infer "the user probably wants this." For WhatsApp specifically,
remember messages appear from the user's own identity, not a separate bot
account — accidentally posting in the wrong chat is socially expensive.

## Rule 7 — Code identity is the venue, not the persona

The two existing messaging surfaces follow this split:

- **Crate / binary / launchd service / DB / log / diary dir** → named after
  the **venue** (`discord`, `whatsapp`). This is what shows up in `ps`,
  `launchctl list`, file paths.
- **Persona** (the character voice configured per bot) lives in
  `messaging/<venue>/persona.md` and is decoupled. Substituted into the
  system prompt via `--append-system-prompt` at spawn time.

The bot can sign messages with the persona name in user-facing content
(diary entries, /remember footer, etc.) — that's the character. But code
identifiers stay venue-based for searchability.

We renamed `jerry` → `discord` once for this reason. Don't recreate. No
further venues are planned; if that ever changes, keep the split.

## Rule 8 — WhatsApp gotchas worth remembering

- `sock.end(undefined)` to close a short-lived helper script's connection.
  **Never** `sock.logout()` — that unlinks the device and forces a fresh QR
  pair. (`messaging/whatsapp/src/send.ts` is the reference.)
- For Baileys connection setup, use `fetchLatestWaWebVersion({})` (not the
  Baileys-shipped version) and `browser: Browsers.macOS('Chrome')`. Without
  these the connection 405-loops silently.

## Rule 9 — Writing into the Obsidian vault (T3 / second brain)

The vault at `~/Documents/Obsidian/` is PARA-organized with three
extension buckets (see ADR-005). 8 top-level folders, renumbered
2026-05-21 to a rainbow scheme:

| # | Folder | Belongs here |
|---|---|---|
| 0 | `0-Inbox` | Unclassified captures; "I'll figure out where this goes later" |
| 1 | `1-Main-Notes` | Hubs / MOCs / recurring-question answers (curated by user) |
| 2 | `2-Daily-Notes` | Time-anchored journal entries (`YYYY-MM-DD.md`) |
| 3 | `3-Projects` | Short-term efforts with deadline + outcome |
| 4 | `4-Areas` | Ongoing responsibilities, no end date |
| 5 | `5-Resources` | Reference material on topics of interest |
| 6 | `6-Slipbox` | Atomic evergreen ideas (Zettelkasten, flat, no sub-folders) |
| 7 | `7-Archives` | Inactive items from any of the above |

The brain-dump pipeline writes via a multi-op plan — each capture can
emit multiple `create` / `append` / `move` ops. When you (or a bot)
write into the vault, follow these rules:

1. **Decompose by major theme.** A long capture should produce multiple
   files (one per major theme), not one big markdown. Sub-headings
   inside each file separate sub-themes. Don't atomize into
   one-idea-per-file unless you're writing to `6-Slipbox` (where one
   idea per note IS the convention).

2. **Pick the right bucket** using the per-bucket README files as ground
   truth (`0-Inbox/README.md`, `1-Main-Notes/README.md`,
   `2-Daily-Notes/README.md`, `3-Projects/README.md`,
   `4-Areas/README.md`, `5-Resources/README.md`,
   `6-Slipbox/README.md`, `7-Archives/README.md`). Quick routing rules:
     - Time-anchored ("log this for today", "today I learned...") → `2-Daily-Notes/YYYY-MM-DD.md`
     - Atomic evergreen idea, not tied to a Project/Area → `6-Slipbox/`
     - Concrete project work → `3-Projects/<X>/` (X must already exist)
     - Ongoing responsibility → `4-Areas/<X>/` (X must exist)
     - Reference material → `5-Resources/<X>/` (X must exist)
     - Hub / index / "main notes" (ONLY when explicitly directed) → `1-Main-Notes/`
     - Explicit archive → `7-Archives/`
     - Can't classify → `0-Inbox/` (better under-classify than mis-file)

3. **Sub-folder creation is allowed but gated.** New sub-folders under
   `3-Projects/`, `4-Areas/`, or `5-Resources/` may be created ONLY when
   the capture itself explicitly directs it ("create a folder for X",
   "this is a project for Y", "Y is one of my projects, put it there").
   Speculative creation by the bot is forbidden — when in doubt,
   `0-Inbox/` (or `6-Slipbox/` for atomic ideas). The op carries a
   `createsSubfolder: true` flag that the validator gates on; lying
   about the flag means your op gets rejected. `6-Slipbox` is flat —
   never create sub-folders there.

4. **Prefer APPEND over CREATE** when an existing file already covers a
   theme. Look at existing notes' titles + frontmatter; if a captured
   fragment overlaps, append to that file (the bot adds a dated
   separator) instead of creating a new duplicate. For `2-Daily-Notes`,
   if today's note already exists, ALWAYS append with a `## HH:MM`
   sub-heading rather than creating a new file.
   Find the existing note with the vault search, not the folder tree:
   `./target/release/nucleus vault-search <theme words> [--bucket <folder>]`
   (ADR-035; skill `vault-search`). It covers titles, headings, tags,
   frontmatter and text, and never returns credential notes.

5. **META-CORRECTIONS use `move` ops.** When a capture is correcting a
   prior misfile ("that note from earlier should be in Projects/X"),
   use a `move` op to actually relocate the prior file. Don't create a
   new note describing what should happen — the correction does the work.

6. **Link siblings.** Read the immediate sibling notes in the destination
   folder and add `[[wiki-links]]` to anything thematically related.
   Don't fabricate links to notes that don't exist. `6-Slipbox` notes
   especially: link liberally to other slipbox notes or to the relevant
   Area/Resource so they don't orphan.

7. **Frontmatter every NEW file.** YAML block at top:
   ```yaml
   ---
   created: 2026-05-14
   source: distiller-contemplation   # or alfred-braindump, obsidian-chat, etc.
   tags: [optional, free-form]
   ---
   ```
   Append fragments don't need their own frontmatter (the target file
   already has one).

8. **Multi-file plans get an index.** When you create multiple files in
   a NEW sub-folder, also create an `index.md` or `README.md` in that
   folder linking the siblings.

T2-vs-T3 promote rule: if the candidate is a short, recurring,
behaviorally-binding fact ("user prefers terse replies"), promote to T2
(`$NUCLEUS_TIER2_DIR/`). If it's longer-form, narrative, or
project/area-tied ("design notes for the news-fetcher rescore pipeline"),
write to T3. Both can happen for the same candidate.

## Rule 10 — Scheduling reminders via the `reminders` CLI

A reminder is the universal primitive for time-triggered notifications
(see ADR-006). Use the `reminders` binary directly via Bash whenever
the user asks to be nudged at a future time or on a schedule.

**One-shot** ("remind me at 16:45 about dentist", "in 30 min nudge me
to check the deploy", "tomorrow 9am about Q3 sync") — use `--at`:

```bash
./target/release/nucleus reminders add \
  --at "2026-05-14T16:45:00<offset>" \
  --body "dentist appointment at 17h" \
  --channels whatsapp-dm
```

**Recurring** ("every weekday at 18:30 send an end-of-day reminder", "every
Monday morning at 9 send me the weekly review prompt") — use `--cron`
with a standard 5-field cron expression (minute hour day month dow),
evaluated in `NUCLEUS_TZ`:

```bash
./target/release/nucleus reminders add \
  --cron "30 18 * * 1-5" \
  --body "⏰ End of day — wrap up." \
  --channels whatsapp-dm
```

`--at` and `--cron` are mutually exclusive. `--at` accepts RFC3339 with
offset (e.g. `2026-05-14T16:45:00-03:00`), a naive local timestamp
that's interpreted in `NUCLEUS_TZ`, or `now` (due at the next tick). The
DB is always `$NUCLEUS_WORKSPACE_ROOT/memory/reminders.db`, whatever the
shell's current directory is. You're responsible for converting
natural language to ISO — read `$NUCLEUS_TZ` (or `/etc/localtime` if
unset) to resolve the offset, and resolve relative phrases ("tomorrow",
"in N hours") against *now*, not session start.

`--channels` is plural, comma-separated, and validates against the
known set. The CLI's default is `discord-home`; sessions pass
`--channels whatsapp-dm` unless the operator names another channel (see
below). Examples:

- `--channels whatsapp-dm`
- `--channels discord-home`
- `--channels discord-home,whatsapp-dm` (delivers to both, per-channel retry)

**Condition watchers (ADR-024).** `--condition "<shell cmd>"` gates the
fire: at each due tick the command runs (`sh -c`, 15s timeout by default —
`--condition-timeout <secs>` raises it per reminder, max 55) and only
exit 0 lets the reminder fire. Gated cron ticks skip to the next match;
gated one-shots keep watching every tick ("fire as soon as X" — e.g.
`--at now --condition "test -f /tmp/done"` watches until a marker
appears). `--condition-mode change` fires only on a false→true
transition (a persistently-true condition alerts once, not every
match). Truthy stdout of the form `{"context":"..."}` is appended to
the fire payload as evidence. A `--condition` or `--fallback-cmd` runs
later outside the sandbox (ADR-041 M7): a watcher created from a session
waits for the operator's approval of its command (an ADR-040 request that
shows the exact command; until then the condition counts as false), so tell
him the request number and do not retry. From his terminal it runs at once. The approval
covers the script files the command runs (their SHA-256): a changed script
waits for a new approval. Use this instead of scheduling a skill-fire that spawns a session just to discover there's nothing to
do — the check costs a subprocess, the session only spawns on change.
A broken watcher (timeout/spawn failure) is recorded as a failure;
one-shots auto-pause on it, fix the script and `reminders resume`.

Other subcommands:
- `reminders list` — active/pending reminders with next fire time and
  channels. Add `--include-fired` / `--include-cancelled` to broaden.
- `reminders show <id>` — full detail incl. channel state + recent fires
- `reminders cancel <id>` — terminate (the `add` command prints the new
  id on stdout — keep it in case the user wants to cancel)
- `reminders pause <id> [--until <iso>]` — temporarily disable; with
  `--until`, the ticker auto-resumes at that time
- `reminders resume <id>` — re-activate a paused reminder
- `reminders history [--days N] [--channel c] [--reminder id]` — audit
  log of fire attempts (per channel, success/error)

Delivery is once-per-minute by the `reminders-tick` job (`tools/jobs.toml`:
a launchd plist on the Mac, a systemd timer on Linux), on the machine that
runs the control plane (ADR-047); a node refuses `reminders`. With `[swarm]`
on (ADR-049 S4b), on a worker `reminders add|cancel|pause|resume|set-title`
are forwarded to the primary and run there, or fail with a named
`forward-…` error; `list|show|history` read the local replica. A reminder due at 16:45:00 fires somewhere in
[16:45:00, 16:45:59]. **Fire-late policy:** if `next_fire_at` is in
the past (laptop closed, missed minute, whatever) the next tick fires
it anyway — one delivery, then advance to the next future match.

Supported `--channels` values:
- `discord-home` (default) — posts in the configured Discord home channel
- `whatsapp-dm` — WhatsApp DM to the operator's JID (first entry of
  `WHATSAPP_ALLOWED_DM_JIDS`, ADR-005b). Goes through the outbound_queue
  in `memory/whatsapp.db`; the WhatsApp bot drains every 1s. The
  delivery target may be supplied as a bare digit string or a full
  `<digits>@s.whatsapp.net` JID — the bot normalizes either form.
- (The brain-dump group is NOT a reminder destination. The brain-dump
  pipeline owns that surface for capture only; personal reminders go
  to DM.)
- `calendar` — creates a Google Calendar event via JARVIS + Claude.ai
  Calendar MCP (ADR-007). The event is created on the trash account
  (`$NUCLEUS_GMAIL_ACCOUNT`) with `$NUCLEUS_PERSONAL_EMAIL` as attendee,
  so the invite lands on the user's main calendar with native phone/watch
  alerts. Event duration defaults to `[gmail].calendar_default_duration_min`
  (30 min). Use this when the user wants an actual *calendar invite*,
  not just a one-shot ping — "put dentist Monday 17h on my calendar",
  "schedule the Q3 review for tomorrow 9am". Cron-recurring reminders
  on `--channels calendar` create one event per fire — fine for
  occasional recurrence, wrong for "every weekday" (you'd flood the
  calendar). Prefer `discord-home` or `whatsapp-dm` for those.
- `model-recommendation` — only for the monthly model comparison
  (ADR-049 C6): the skill-fire's reply is filed as the one open model
  recommendation in `memory/models.db` (a needs-you item; the dashboard
  shows its text, nothing is sent anywhere). A reply of exactly
  `HEARTBEAT_OK` files nothing.
- `ntfy` — push notification to the operator's phone through the ntfy
  server in `NUCLEUS_NTFY_URL` (ADR-037), on the topic in
  `NUCLEUS_NTFY_TOPIC`, with the publish-only token in
  `NUCLEUS_NTFY_TOKEN`. Arrives as a phone notification with high
  priority, not a chat message. Unavailable unless all three are set.

Pick the channels based on where the user asked. When he names no
channel, use `whatsapp-dm`, and always pass `--channels` explicitly: the
CLI's own default for `--body` is `discord-home`. "Remind me on
Discord" → `discord-home`. "Push it to my phone" / "notify me on
ntfy" → `ntfy`. "Schedule X" / "put X on my calendar" /
"invite me to X" → `calendar` (typically combined with `whatsapp-dm`
for a same-day heads-up: `--channels calendar,whatsapp-dm`).
Multi-channel ("remind me on Discord AND WhatsApp") works: pass a
comma list. Each channel retries independently up to 3 attempts before
giving up for that fire; the others aren't redelivered while a laggard
retries.

System reminders (currently the ADR-026 heartbeat) are seeded as
`created_by = 'system'` rows on binary startup — don't add them
manually. If the user cancels one, the seeder won't re-create it
(cancellation is sticky).

### Skill-fire reminders (`--system-prompt`, ADR-008)

For a reminder whose job is to *do something at fire time* (run a skill,
read state and summarize, orchestrate a multi-step task) rather than
just post a static body, use `--system-prompt` instead of `--body`:

```bash
./target/release/nucleus reminders add \
  --cron "20 8 * * 1-5" \
  --system-prompt "Run pre-meeting-prep skill, post the result." \
  --channels whatsapp-dm
```

At fire time the worker spawns a one-shot interactive Claude session
inside the `nucleus-reminders-fire` tmux session, sends the
`system_prompt` as the first message (with a small routing-hint
preamble), and forwards the session's reply to the listed channels.
All skills (project `.claude/skills/` + operator
`.nucleus/.claude/skills/`, loaded through `--add-dir`, ADR-032) auto-load, so the prompt can name a skill by `/<name>` or describe an
ad-hoc task. The session's final reply IS the post — don't add
preamble like "Here is the summary:".

Rules:

- `--body` and `--system-prompt` are **mutually exclusive**. Pick one.
- `--channels` is **optional** for `--system-prompt` reminders. Falls
  back to `[reminders].default_channels` in `nucleus.toml`, then to
  `discord-home` if unset. For `--body` reminders `--channels` keeps
  its original default of `discord-home`.
- Outer-error alerts (spawn failure, empty reply, ask() timeout) go to
  the listed channels with a `⚠️ Reminder #N fire failed: …` body.
- Per-tick file lock at `memory/reminders-tick.lock` serializes ticks
  so a long fire doesn't get duplicated by the next minute's launchd
  tick. Stale (>10min) lockfiles are reclaimed automatically.

**Fallback content (`--fallback-cmd`).** A skill-fire that cannot spawn its
session produces nothing at all, so a broken session costs the whole message.
When the content has a deterministic source that the fire merely formats and
annotates, give the reminder a fallback:

```bash
./target/release/nucleus reminders add \
  --cron "0 12 * * 1-5" \
  --title "<short name>" \
  --system-prompt "Run <skill>, post the result." \
  --fallback-cmd 'node $NUCLEUS_WORKSPACE_ROOT/.nucleus/.claude/skills/<skill>/<data-script>.mjs <arg>'
```

When the fire exhausts its attempts, the command runs (`sh -c`, 90s timeout)
and its stdout is delivered in place of the bare ⚠️ alert, prefixed with a
note that the session failed. The operator loses the formatting and the
analysis, and keeps the actual content. A fallback that is missing, fails,
times out or prints nothing falls through to the normal alert, so it can
never silence the failure it replaces. Requires `--system-prompt`.

Do NOT add one where the judgment IS the product (the heartbeat sweep): there
is no deterministic source to fall back to.

Prefer `--body` for simple text pings. Reserve `--system-prompt` for
fires that genuinely need a Claude session — they cost a tmux+session
spawn each time.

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
read or write it.

Every Nucleus-spawned session gets `--add-dir <workspace_root>/.nucleus`
automatically (`build_claude_args` in Rust, `launchWindow` in TS).
Interactive shells get the same flag from `tools/claude-wrapper.zsh`,
sourced from `~/.zshenv`. A session started without it (a deep link,
`bash`, a script, a `claude --resume` outside the wrapper) does not see
the private skills; `/add-dir .nucleus` loads them. Never keep the same
skill name in two trees — the `~/.claude/skills/` or committed copy wins
without a warning. Skill bodies refer to their own files through
`${CLAUDE_SKILL_DIR}`. Do not create `.nucleus/CLAUDE.md`.

**The `skill-gap-learner` learns skills from sessions** (ADR-017, ADR-038).
Every night it reviews the completed turns of this workspace's session
transcripts (terminal, bot and dashboard chats, long-lived sessions
included; automated sessions are skipped), plus a limited backfill batch
of old sessions, and files **skill suggestions**: a new skill or a patch
of a personal one (written as edits, stored as the full result). Work it
sees repeated on two or more days becomes a suggestion through a
candidate workflow. The diary gap pass and the curator file suggestions
too; a curator consolidation names the agent-created skills it retires.
The same nightly run reviews the operator's own sessions in repositories
that have an engineer and in area agents' folders and files **knowledge
suggestions** for that profile (ADR-042), and the work log of each
profile files knowledge suggestions from its pipeline results.

**Learned changes (ADR-049 C10 and its fix round).** The source of a
learned change cannot be proven (its provenance is read from files sessions
can write, and every kind of session can read text from outside the
operator), so by default **every skill change waits for the operator**,
and only a profile's own knowledge applies by itself, where only its own
pipeline uses it. The learner's last pass decides each new suggestion once
(`skill_learner::apply`):

- **knowledge of a profile learned from its own pipeline results** (the
  work log) applies on the code checks; with `[agents]
  auto_apply_operator_session_knowledge = true` (default off) knowledge
  from the operator's own sessions does too, after the second review. It
  is written to the profile's automatic knowledge file
  (`.nucleus/agents/<profile>/knowledge-auto.md`, its own trust record),
  never to the accepted `knowledge.md`, and a draft that changes or removes
  accepted text waits. Only that profile's pipeline sessions (its lead,
  builders and reviewer) load it, in a data fence labelled as not reviewed
  by the operator; the operator's own sessions (the SessionStart hook),
  `CLAUDE.local.md`, generated skills in his checkout, draft PR proposals,
  engineer question tasks, the bots, interpreters and other profiles never
  do. The operator's accept (of any knowledge suggestion of the profile, or
  `nucleus agents knowledge accept-auto <profile>` / the dashboard route)
  moves it into `knowledge.md`;
- **a patch of a private skill** applies by itself only with `[agents]
  auto_apply_private_skills = true` (default off; the setting's
  documentation states the risk), when the stored source rule, the code
  checks and the second review (Codex, Claude as fallback; its answer
  validated as data) all pass. A new skill and a consolidation always wait.

No automatic change may change a skill's frontmatter or add a line Claude
Code runs or that changes loading (`` !`cmd` ``, a ```` ```! ```` block, an
`@path` import); a line the check cannot classify waits
(`skill_learner::line_check`). The code checks also cover the SKILL.md
contract with `# Failure modes` or the knowledge size limit,
`tools/check-secrets.sh`, the diff size, no heading removed and `[agents]
auto_daily_limit`. Everything that waits is listed on the dashboard with
its reason and the stored provenance (labelled not verified); the
needs-you list has one line per kind with the number waiting.
**Revert:** within 14 days after a change applied, a failed pipeline item
whose builder session used that skill, or for knowledge a failed item of
that profile's repository, reverts the automatic text only (newest first;
with later automatic changes on top it removes its own lines; otherwise it
waits for the operator), records the result as automatic and reports it
once; text the operator accepted is never reverted, and a reverted
target's later change waits. The operator decides waiting changes with
`nucleus skills suggestions list|show|accept|reject|edit`, `nucleus agents
knowledge …` or on the dashboard, and undoes an applied one with `nucleus
skills revert <id>`. Accept writes into `.nucleus/.claude/skills/` with
`flavor: learned` + `created_by: agent` after the contract check and moves
retired skills to `.archive/` (never deletes). The learner also archives
agent-created, unpinned skills idle past `archive_after_days`. `nucleus
skill-gap-learner backlog` lists sessions whose completed turns wait too
long for review.
`/skill-creator` remains the operator's *manual* path. The authoring
discipline below governs all of them.

**When a skill you loaded turns out wrong or incomplete**, file a patch
suggestion before the session ends: take `shasum -a 256` of its SKILL.md
before you write the draft, then `nucleus skills suggest --kind patch
--name <skill> --base <that hash> --rationale "<what was wrong>" --file -
<<'EOF'` followed by the complete corrected SKILL.md, or `--edits -` followed
by a JSON array of edits (`{"old": …, "new": …}` or
`{"append_to_section": "<heading line>", "new": …}`; use this for a large
skill). `--kind create` without `--base` for a missing skill. It follows the
rule above: from a pipeline worker or a turn that read an agent message it
waits for the operator. With `[swarm]` on (ADR-049 S4b), on a worker `skills suggest`,
`skills revert` and `skills suggestions accept|reject|edit` are forwarded
to the primary or fail with a named `forward-…` error; give file contents
on standard input (`--file -`), since a path names this machine's file.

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
   the bot reads them as part of its system context. The last use of a
   skill is not a frontmatter field: the `Skill` hook records each use in
   `memory/skill_learner.db` (`nucleus skills uses`, ADR-049 §4.4).
4. **Fires from a reminder**: the spawned session's reply is what
   posts. The persona at `chores/reminders/persona.md` enforces the
   ready-to-send-reply contract — don't undo it.

## Rule 12 — Dashboard wire types are generated, not hand-written

`nucleus-dashboard/web/src/lib/api/generated/` is ts-rs output derived
from the Rust DTO structs (ADR-020). Never edit those files. When you
change a `#[derive(ts_rs::TS)]` struct in the API (or the shared types in
core / reminders), regenerate and commit the result:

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
  automatically; do not message the operator about it yourself. With
  `[nodes] enabled` (ADR-047) a task the operator starts may be placed with
  `--host <node>` or `--requires <key>` (`app:Mail`, `needs:mac`, …); a
  chat session cannot pass them, and its tasks stay on the control plane.
  With `[swarm]` on (ADR-049 S4b), on a worker `tasks start|cancel` are
  forwarded to the primary under the caller this machine detects, or fail
  with a named `forward-…` error; nothing is queued.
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
  `send.ts`, `ack.ts`, `enqueue-media.ts`) accepts only the operator's DM and
  the configured groups, whoever the caller is
  (`messaging/whatsapp/src/target_policy.ts`). A new sending path uses the
  same policy.
- Every write to `memory/tasks.db` goes through `nucleus_core::tasks` (the
  `nucleus` binary), one `BEGIN IMMEDIATE` transaction per transition. Never
  write it with sqlite3 or from TypeScript.
- To give the WhatsApp DM session context, use
  `nucleus session-send --to whatsapp-dm`; `session-send` refuses raw tmux
  injection into the `nucleus-whatsapp` and `nucleus-whatsapp-dm` sessions.

## Rule 14 — Work items (ADR-036)

- In `memory/work.db` and the Rust code a work item is a run (ADR-049 §1.1):
  the `runs` and `run_*` tables, the `Run` and `RunState` types, and `#n` is
  the run's number. The texts, the dashboard, the WhatsApp bot and the names
  on GitHub (the markers, and `nucleus/item-<n>` of pull requests opened
  before ADR-049 P11) still say item. Every run, from an issue or from the
  terminal, moves on the run states (`core/src/work/run_state.rs`):
  queued → planning (the lead) → building (builders, one per item) →
  testing → reviewing → publishing → in_review / finished / merged.
- Sources become events through adapters (`core/src/work/event.rs`) or
  `nucleus events emit`; the store deduplicates by `(source, external_id)`.
  A new source is a new adapter, not a change to the core.
- An issue becomes an item only with the configured label, on a repo listed
  in the untracked `nucleus.toml`. Repo names of the operator's projects
  never go in a committed file; examples use `owner/repo`, tests use
  `acme/widget`.
- Agent steps are ADR-033 tasks (`origin = pipeline`) with a working
  directory and a profile (`read-only` for the lead and the reviewer,
  `code` for builders). Network steps — fetch, push, `gh pr create`,
  `gh issue comment` — are Nucleus code in `core/src/work/`, never an
  agent. An issue run is published in the result mode of its approved plan:
  a draft PR (the default), a branch, or a merge only where the repository
  allows it and every merge condition holds (ADR-049 P10); Nucleus never
  runs `gh pr merge`. After the draft PR
  is open it posts one code-owned comment on the issue with the PR link
  (`[work.texts] pr_comment`), without approval, and the item goes to
  `in_review`. That comment must never carry model output or issue text.
  The poll reads an in-review item's PR state (`gh pr view`, pinned gh,
  the item's own PR opened by the authenticated account) once per repo
  poll interval and moves it to `merged` or `not_merged` (terminal); a
  failed read never fails the item, and the issue closing, the label or
  an edit do not move it. A `not_merged` item is still read for 30 days:
  a reopened PR moves it back to `in_review`, a merge to `merged`.
- Issue text and comments go into briefs only between the nonce data
  markers of `briefs::Fence`; only collaborator comments are included.
- Before the clone and before every agent task that carries issue text
  (each lead turn, each builder, a resolve lead, the reviewer and the
  independent reviewer), `core/src/work/hidden.rs`
  scans the bound issue title,
  body and used collaborator comments for content GitHub's page does not
  show. Markdown structure comes from comrak's GFM syntax tree (code,
  fences, tables, links, images, math, raw HTML nodes, in any container),
  never from hand-written rules; the source text is read only where the
  tree has no node (reference definitions, entities). Invisible characters
  are scanned on the raw text, code included, with character references
  decoded into the same stream exactly as each range's renderer does:
  CommonMark in Markdown text (only references ending in `;`), the WHATWG
  rules in raw HTML nodes (`hidden/charref.rs`, the full named table, the
  attribute-value rule in tags), both for an HTML node of unknown
  position. A finding moves the item to `held` (`[work]
  hidden_content_hold`, default true) with the complete findings and raw
  sources stored; no agent runs until the operator releases it or cancels
  it. Every release names the hold the operator reviewed (`nucleus work
  release <n> --hold <code>` from the terminal, the dashboard's rendered
  fingerprint, or the fingerprint a WhatsApp release was confirmed for); a release
  of an earlier hold is refused, checked again in the transaction that
  changes the stage, and a changed issue or used comment refuses it and
  makes the item stale. The hidden content is never stripped; released
  briefs carry `briefs::RELEASED_NOTE` outside the fence.
- The operator decides in plain words on WhatsApp (approve the plan,
  release a held item, cancel). Each of his messages that reaches the
  pipeline is read by an interpreter: a one-shot `Session` with
  `SessionProfile::one_shot_no_tools`, which receives only his text, where
  it came from, and a code-built list of pending decisions (never issue
  text, titles, plans, thread messages or agent output) and returns JSON
  that `decide::parse_reading` validates. Code decides: a decision runs only
  for an item and decision the list allows, bound to the plan version or
  hold fingerprint the list showed. Releases, cancels, decisions from voice
  notes or forwards, and items inferred in the DM while several wait are
  confirmed first (stored in `confirmations`, 15 minutes). Replies are
  `[work.texts]` texts; the interpreter's question is cut, stripped of
  Markdown and passed through the secret guard. Only the operator's exact
  identity counts, decided by one function (`isOperatorId` in
  `messaging/whatsapp/src/work.ts`: his phone digits, a LID listed in
  `WHATSAPP_OPERATOR_LIDS`, or a LID the connection maps to his phone) for
  the DM gate, approvals, the DM fast paths, the stored `chat` rows
  and the block. Other `WHATSAPP_ALLOWED_DM_JIDS` entries are contacts the
  bot chats with, never the operator.
  The terminal keeps explicit commands; the dashboard has its board and
  explicit routes too (see the dashboard bullet below). With `[swarm]` on
  (ADR-049 S4b), on a worker `work start|reply|approve-plan|cancel|retry|release`
  and `nucleus intake --words` are forwarded to the primary or fail with a
  named `forward-…` error; `work interpret-latest` and `work tick` are
  refused there.
  A `#n` message, a quote of a pipeline message or an answer within 15
  minutes of a DM question goes straight to the interpreter; any other DM
  message goes to the DM chat session, which gets a code-built block of
  the waiting decisions (no issue text) with each operator message and runs
  `nucleus work interpret-latest` when he asks for one. That command takes
  no text: it interprets the stored DM rows (`item_key = chat`, `sender =
  operator`) that the session's current turn covers, in order, every one,
  each row once, and prints which ones it handled. A message answers only
  a question sent before it arrived (the arrival is stamped before the
  message is handled, and WhatsApp's timestamps must agree); a decision after a question asked in
  the same turn is not run but reported under the question; only the
  DM chat session and the operator's terminal may run it. Operator-only
  outbound (the pipeline, reminders, `dm`) reaches only the operator's
  identities, checked live at send time (`resolveQueuedTarget`). A chat
  session may list and show items and trigger that interpretation; it
  never cancels, approves or releases.
- Every item's WhatsApp surface is the operator's DM; there are no per-item
  groups (the bot leaves the old ones once at start and then drops their
  tables). WhatsApp gets only short, code-owned `[work.texts] notice_*`
  texts through `outbound_queue` (target policy, secret filter), each with
  the run's dashboard link (`NUCLEUS_PUBLIC_URL/work?run=<n>`, none when
  unset). Never send a plan, an agent reply, issue text, a finding list or
  another long body to WhatsApp. The dashboard thread keeps the full text.
  There are three notices (ADR-049 P13): `plan_ready` (the run waits for
  the operator in planning, a plan or a lead question; one per lead turn),
  `blocked` (held, failed or blocked; one per stop, keyed by the stop's
  transition) and `finished` (a branch pushed, a draft PR open, or merged;
  one per run). The unique index on `run_messages (run_id, notice_kind,
  notice_key)` makes each at most once; never check in code first. A
  notice holds only code-owned words: the run number, the link and one
  text per kind from a closed list (`work::notice`: stop reasons, results,
  waits; texts in `[work.texts]`); never a title, a command's output, a
  file, path or branch name, or an error of git, gh or a task. While the item's page was open on the dashboard in the last 2
  minutes (`last_viewed_at`, `POST /work/api/viewed`) a notice waits
  (`wa_hold`) and goes out once the page has not been viewed for 2
  minutes, unless the operator acted on its event meanwhile (the stage or
  plan version changed, or he wrote after it): then it is dropped.
  Confirmation questions for WhatsApp decisions still go to WhatsApp.
  Reports about unhandled operator messages are split into messages of at
  most 1 500 characters, at most 5, the rest counted. A `nucleus.toml`
  that still has `[intake]` or `work_dir` is refused at start. Plans live in `plan_versions` and the plan panel: a
  lead reply is stored without its plan, and Nucleus notes are one
  short line plus collapsed `details`.
- A plan reaches an agent whole or not at all: a proposed plan over
  `briefs::PLAN_LIMIT` never becomes a version (the agent is asked to
  shorten it), briefs carry the latest or approved plan whole, and a brief
  over `tasks::MAX_BRIEF_CHARS` blocks the item. Never add a clip of plan
  text. Every accepted version is kept in `plan_versions`.
- While an item waits on the operator, the dashboard's item page shows a
  decision board of code-derived options (`boardFor` in
  `nucleus-dashboard/web/src/lib/work.ts`: approve plan vN, release,
  retry, continue discussing, cancel with a second step), never options
  from model text. Text typed on the page (`POST /work/api/reply`,
  `pipeline::dashboard_message`) is the operator's, as his DM is: while the
  item's pending entry is waiting or a question of the page is open, it
  goes through the same interpreter path, limited to that item, with the
  same binding and confirmation rules (questions in scope `dashboard:<n>`,
  answered by words or `POST /work/api/answer`, ordered by stored times,
  never by WhatsApp timestamps). Otherwise it is discussion and no
  interpreter starts. Every text from a lead, a builder or a reviewer
  (replies, plans, item titles, findings) is shown as literal text, never
  as Markdown, a link or an option; a canvas block in it is text. A reply
  sent with `kind: "canvas"` is discussion only, and as a second guard any
  text with a canvas-response tag (parsed by `decide::canvas_text` with a
  real JSON payload, or malformed) never reaches the interpreter.
- Every write to `memory/work.db` goes through `nucleus_core::work`.
  Nucleus keeps one bare mirror per repo and one clone per item under
  `[work] clones_dir`, outside this checkout. Nucleus's own git commands
  run with no global or system config (`GIT_CONFIG_GLOBAL=/dev/null`,
  `GIT_CONFIG_NOSYSTEM=1`), hooks disabled, the mirror's config rewritten,
  an HTTPS remote URL from `nucleus.toml` and gh as the only credential
  helper. `git` and `gh` run from canonical paths pinned by SHA-256 and started
  only through one function that checks the hash immediately before each
  spawn.
  Nucleus never runs git against an item clone: it imports the
  clone's file tree into the mirror as one commit with the configured
  identity and a code-owned message. The import reads a private snapshot
  built by Nucleus's own no-follow, descriptor-relative walk (no git command
  reads the clone; ignore rules come from bounded private copies of each
  `.gitignore`, decided by `git check-ignore --no-index` with the letter-case rule of
  the clone's file system; every directory entry counts against
  `[work] import_max_entries` as it is read) under enforced
  byte and file-count limits (`[work] import_max_*`), refuses hard links and
  special files, keeps base submodules and `.gitmodules` unchanged, and
  installs new objects as one pack. Before pushing, Nucleus reads the remote
  run branch: a commit it already pushed is recorded, an unknown one blocks
  the run. The first push only creates `nucleus/run-<n>`; later pushes
  lease on the recorded commit. PR and comment lookups match only Nucleus's
  own (the run branch in the configured repo, the authenticated account, a
  random per-comment marker). Do not add a git step that breaks this.
- Nucleus reads the issue live (open, label added by a collaborator, no
  edit since) before preparing and again right before every write: each
  lead turn, each builder start, the reviewer, the push, PR creation (after
  the PR lookup) and comment (after the comments lookup). The last read is the authorization point; a difference
  from the first read fails closed. Task titles and branch names are code-owned;
  issue text reaches a session only inside the data fence. The PR body is built from code-owned fields, and the
  diff and all public text pass `tools/check-secrets.sh` first.

## Rule 15 — "Ask me first" approvals (ADR-040)

- A global `PreToolUse` hook (`nucleus approvals hook`, installed by
  `tools/hooks/install-approvals-hook.sh`) holds sending email, moving or
  deleting many mail messages at once, calendar invites to anyone but the
  operator, form submissions on the configured sites, `git push` outside the
  work pipeline, and deletes the ADR-041 delete guard escalates. When it
  refuses a call with "waiting for approval #N", end your turn with exactly
  that line. Do not retry, rephrase or work around the call. After the
  approval, run exactly the same call once, unchanged.
- A call the hook cannot resolve (a message piped from another command, an
  expansion, a script that builds the message) is refused; rewrite it with
  the destinations and the payload as arguments or files named in the
  command.
- Never answer an approval request yourself, and never touch what an
  answer depends on: the hook refuses writes to `memory/approvals.db`, the
  epoch marker, the installed hook files, Claude Code settings files, git's
  hooks folder, and (until the settings are sealed) `nucleus.toml` and
  `.env`; reads of the secrets under `~/.config/nucleus/`; running the hook
  by hand; and typing an answer into a pane. `nucleus approvals allow`,
  `rules add` and `seal` need the operator's terminal and a TOTP code typed
  on it; in an interactive session the operator answers in the chat
  (`allow #N` / `deny #N`, read from the prompt hook, never from the
  transcript); background requests are answered on WhatsApp (through the
  ADR-036 interpreter) or on the dashboard behind the ADR-040 §6
  confirmation.
- Every `git push` is also checked by git's pre-push hook
  (`tools/hooks/approvals-pre-push.sh`): never push with `--no-verify`, a
  changed `core.hooksPath` or `GIT_*` variables.
- The ADR-041 delete guard (`delete-guard`, a second global `PreToolUse`
  hook) refuses a Bash command that deletes or overwrites and returns the
  exact list of what it would remove with a token. Check the list, then
  send the same command again with `# delete-guard: <token>` at its end;
  a changed list or command needs a new token. A command it cannot read
  (a variable in a delete operand, `eval` of built text, inline code that
  deletes) is refused: rewrite it in a plain form, or move the files to
  the Trash. Large, outside or top-level deletes become an approval
  request as above.
- `memory/approvals.db` is written only through `nucleus_core::approvals`;
  its rows carry a MAC under a key outside the workspace. ADR-040 and
  ADR-043 share one authorization epoch (`memory/authorization-epoch.json`,
  written only by `nucleus_core::authz_epoch`): a restore of database
  snapshots starts a new one, which ends every outstanding grant, request
  and confirmation (ADR-043 §4).
  Details: `docs/ADR-040-implementation-notes.md`.

## When in doubt

- `docs/SECRETS.md` — env-vs-toml policy + pre-commit audit
- `docs/ADR-*.md` — architecture decisions and why (especially ADR-005 for the vault, ADR-008 for skills)
- `README.md` — setup + operating cheatsheet
- `docs/ADR-034-usage-accounting.md` — token and estimated-cost questions
  ("how much did X cost", "which reminder is expensive"): answer from
  `nucleus usage report --days N [--vendor claude|codex]` or the dashboard
  `/usage` page. `memory/usage.db` is written only by `nucleus_core::usage`
  (`nucleus usage refresh`; the work tick stores limit readings through the
  same module function under the same lock, ADR-049 C5); never write to it
  directly. Dollar figures are estimates at API prices,
  not billing; a figure that includes a third-party estimate says so.
- `$NUCLEUS_TIER2_DIR/MEMORY.md` (typically `~/.claude/projects/<cwd-encoded>/memory/MEMORY.md`) — Tier 2 shared facts (auto-loaded; check the index there for what's already known about the user)
