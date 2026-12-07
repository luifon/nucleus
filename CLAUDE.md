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
the fire payload as evidence. The reminder uses its stored command at the
next applicable tick. The delete guard checks literal `--condition` and
`--fallback-cmd` commands when a session schedules a reminder. Use this instead of scheduling a skill-fire that spawns a session just to discover there's nothing to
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

Delivery is once per minute by the local `reminders-tick` job
(`tools/jobs.toml`), via launchd on macOS or a systemd timer on Linux.
A reminder due at 16:45:00 fires somewhere in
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
The learner logs its 04:30 run. Pending suggestions appear in the dashboard’s Blocked list. The 09:00 digest sends only when the list has at least one item.

Every skill change waits for the operator by default. With `[agents] auto_apply_private_skills = true`, an eligible patch may apply automatically after the code checks and the second review. A new skill and a consolidation always wait. The code checks cover changes to executable or loading lines, the SKILL.md contract, the secret scanner, the diff size, removed headings and the daily limit. The operator can run `nucleus skills revert <id>`.

Use `nucleus skills suggestions list|show|accept|reject|edit` or the dashboard to decide suggestions. Accepted skills are written into `.nucleus/.claude/skills/`. The learner archives idle unpinned skills it created after `archive_after_days`. Use `nucleus skill-gap-learner backlog` to list sessions awaiting review.

**When a skill you loaded turns out wrong or incomplete**, file a patch
suggestion before the session ends: take `shasum -a 256` of its SKILL.md
before you write the draft, then `nucleus skills suggest --kind patch
--name <skill> --base <that hash> --rationale "<what was wrong>" --file -
<<'EOF'` followed by the complete corrected SKILL.md, or `--edits -` followed
by a JSON array of edits (`{"old": …, "new": …}` or
`{"append_to_section": "<heading line>", "new": …}`; use this for a large
skill). `--kind create` without `--base` for a missing skill. A suggestion from a turn that read an agent
message waits for the operator.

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

## Rule 15 — Delete guard (ADR-041)

The global `PreToolUse` delete guard refuses a Bash command that deletes or
overwrites and returns the list of what it would remove with a token. Check
the list, then send the same command again with `# delete-guard: <token>` at
its end. A changed list or command needs a new token. Rewrite commands the
guard cannot read in plain form, or move the files to the Trash.

## Rule 16 — Generation rollback (ADR-043)

Run `nucleus rollback` from the operator's own terminal. Read the preview
of the database writes that may be lost, then type `rollback` to confirm.
Pass `--yes` from that terminal to confirm without a prompt. Bot sessions,
skill-fires, and other Nucleus sessions cannot use this command.

## Rule 17 — The operator's list (ADR-051)

Read and write the list only with `./target/release/nucleus needs-me`; never
open `memory/attention.db` or the vault's `.needs-me/` folder directly. With
`[needs_me] mode = "remote"` in `nucleus.toml` the list is one database on
the homelab and the command reaches it over SSH. When the homelab is not
reachable, a read shows the copy and says from when (`origin`), `add` writes
the task as one markdown note into the vault's `0-Inbox/Needs-me/` folder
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
- `docs/ADR-034-usage-accounting.md` — token and estimated-cost questions
  ("how much did X cost", "which reminder is expensive"): answer from
  `nucleus usage report --days N [--vendor claude|codex]` or the dashboard
  `/usage` page. `memory/usage.db` is written only by `nucleus_core::usage`
  (`nucleus usage refresh`; the work tick stores limit readings through the
  same module function under the same lock, ADR-049 C5); never write to it
  directly. Dollar figures are estimates at API prices,
  not billing; a figure that includes a third-party estimate says so.
- `$NUCLEUS_TIER2_DIR/MEMORY.md` (typically `~/.claude/projects/<cwd-encoded>/memory/MEMORY.md`) — Tier 2 shared facts (auto-loaded; check the index there for what's already known about the user)
