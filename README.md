# Nucleus

A personal-assistant stack that wires the Claude Code CLI into your
WhatsApp and a unified operator dashboard.

Every brain call runs as a long-lived interactive `claude` session inside a
tmux window — so you can `tmux attach -t nucleus-whatsapp` and watch a bot
think in real time. Everything runs locally on your Mac via launchd. The
brain is your existing Claude subscription — no separate API billing.

## What it does

| Surface | What you get |
|---|---|
| **WhatsApp bot** (Alfred) | Self-only group, voice memos transcribed locally via whisper.cpp, sent images and documents archived in a local document library. Iron-tight allowlist scoping. |
| **nucleus-dashboard** | Single operator app subsuming dashboard widgets and the operator pages (Home, documents) at `nucleus.<your-domain>`. See ADR-015/016. Your own static pages can be added to its sidebar with `[[dashboard.local_pages]]` in `nucleus.toml`; they stay outside this repository and run in a sandboxed frame (ADR-053); `new_tab_links = true` lets one page open its links in a new browser tab. A web app of yours on another origin can be added the same way with `url` instead of `dir`; the browser frames it directly and the dashboard gives it no cookies and no API. They are under the dashboard's read policy: anyone who can read the dashboard can read the local pages. |

## Architecture at a glance

```
              ┌────────────────────────────────────────────────────────┐
              │  Cloudflare tunnel                                     │
              │              nucleus.<dom>                             │
              └──────────────────────┬─────────────────────────────────┘
                                     │
                          ┌──────────▼───────────┐
                          │ nucleus-dashboard    │  ←── Obsidian vault
                          │ axum :8092           │
                          │ + React SPA          │
                          └──────────────────────┘
   WhatsApp ←─┐
              │   (all agents declared in agents.toml — ADR-016)
              │
              │  ┌──────────────────────────────────────────────┐
              │  │  nucleus-core (Rust lib)                     │
   whatsapp ──┘  │  - claude_session::Session                   │
   (TS,          │       (tmux-hosted long-lived claude — only  │
   Baileys,      │        path to the brain)                    │
   whisper.cpp)  │  - diary (Tier 1.5 per-agent journals)       │
                 └──────────────────────────────────────────────┘
```

Every binary that needs Claude goes through `core::claude_session::Session`
— the single seam for permission mode, denylist, persona injection, the tmux
window lifecycle, and transcript-tail parsing. The TS port lives at
`messaging/whatsapp/src/claude_session.ts` and mirrors `Session`. WhatsApp
chats run on a turn engine (`messaging/whatsapp/src/chat_engine.ts`,
ADR-033) that follows each session's transcript and replies when the turn
really ends; its `ChatEngine` keeps one actor per chat, each owning that
chat's session, and runs the daily compaction. Long work can run as a
background task (`nucleus tasks`, ADR-033).

Why tmux? `claude -p` (headless) is moving to API-only billing; the Max
subscription only covers interactive mode. Long-lived sessions also win on
latency — first message in a chat pays a ~5s cold spawn, every follow-up
in that chat is ~5s wall-time on a `--resume`d session. The 4-hour idle
reaper keeps the tmux server tidy.

## Quick start

### Prerequisites

- **macOS** (the launchd plists and shell paths assume this)
- **Rust** stable — `brew install rust` (or rustup; build is verified on 1.95.0)
- **Node 22+** — for the WhatsApp bot (uses built-in `node:sqlite`)
- **tmux** — `brew install tmux`. Every brain call runs inside a tmux window;
  no tmux, no bots.
- **claude CLI** — installed and authenticated against your Claude account.
  This is the brain. Verify with `claude --version`; then `claude` in a fresh
  shell to confirm the TUI loads (Ctrl+C to exit).
- **No Claude.ai connector is needed.** The inbox sweep, the last part
  that used one (Gmail, ADR-007), was removed in ADR-052's round 14
  (2026-12-10).
- **A Cloudflare tunnel** (optional, but nucleus-dashboard expects to be
  reachable via a subdomain; you can also just hit `localhost:8092` if you
  don't care about remote access).
- **An Obsidian vault, PARA-organized** — required for the vault search, the
  weekly vault check and the dashboard's Home page. The default vault path is
  `~/Documents/Obsidian/` (override in `nucleus.toml` under
  `[obsidian].vault_path`). The vault MUST have these seven top-level
  folders, each containing a list note named `<folder words> index.md`
  that describes what belongs there (a session that writes a note reads
  these to choose the folder). A new note is never named `README.md` or
  `index.md` (CLAUDE.md Rule 9):
  ```
  ~/Documents/Obsidian/
  ├── 1-Main-Notes/<subject>/              current-state notes; handoff/ holds the notes between sessions
  ├── 2-Daily-Notes/                       time-anchored journal
  │   ├── <year>/<MM-Month>/               YYYY-MM-DD.md, for example 2026/12-December/2026-12-29.md
  │   └── _needs-me/                       tasks waiting for the operator's list; filed/ below it
  ├── 3-Projects/<group>/<project>/        the group is Contracts, Personal or Products
  ├── 4-Areas/<area>/                      ongoing responsibilities; Accounts is never searched or shown
  ├── 5-Resources/<topic>/                 reference material on topics of interest
  ├── 6-Pages/<owner>/                     every HTML page, each with a note of the same name
  └── 7-Archives/                          inactive items, under the full path they had
  ```
  See `docs/ADR-055-vault-layout.md` for the layout, `docs/ADR-005-second-brain.md`
  for the PARA model and CLAUDE.md Rule 9 for the writing rules. A vault with
  the older folders is moved first: "Install the new vault layout" below.
- **Optional, for WhatsApp voice memos:**
  - `brew install whisper-cpp ffmpeg`
  - Whisper model (~3GB for large-v3):
    ```bash
    mkdir -p ~/.cache/whisper/models
    curl -L -o ~/.cache/whisper/models/ggml-large-v3.bin \
      https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3.bin
    ```
  - Override the model path or binary via env if you keep them elsewhere:
    `WHISPER_MODEL_PATH=/path/to/model.bin`, `WHISPER_BINARY=whisper-cli`.

### 1. Clone + configure

```bash
git clone <this-repo> ~/Development/nucleus
cd ~/Development/nucleus

cp .env.example .env
cp nucleus.toml.example nucleus.toml
# Edit both — see "Configuration" below for what to fill in.

# Operator-private skills tree (gitignored, own local git repo — ADR-032)
mkdir -p .nucleus/.claude/skills
git -C .nucleus init
echo '/.nucleus' >> "$(git rev-parse --git-common-dir)/info/exclude"

# Load that tree in your own `claude` sessions in this repo and its worktrees
echo "source $PWD/tools/claude-wrapper.zsh" >> ~/.zshenv
```

### 2. Build

Everything ships as one signed binary, `target/release/nucleus`, which
dispatches to every service (`nucleus dashboard`, `nucleus backup`, …).
It holds a macOS Full Disk Access grant, and that grant is pinned to the signing
identity — so build through `tools/build.sh`, never bare `cargo build
--release`, or the grant stops applying and vault reads fail (ADR-030).

```bash
./tools/codesign/create-identity.sh   # once per machine: self-signed identity
./tools/build.sh                      # build + sign + verify + install + launchd job check
./tools/build.sh --no-job-check       # same, without the launchd job check
./tools/build.sh --dry-run            # build, then print what an install would do
# The first build shows a keychain dialog. Click "Always Allow", not "Allow".
# build.sh refuses while another cargo build runs, builds into
# target/install-build/ and signs a copy. Before the install it copies every
# database the new build migrates into memory/backups/pre-install-<date>/
# (the last 5 sets are kept), then moves the copy over target/release/nucleus,
# migrates, restarts the resident jobs of this checkout and runs
# tools/launchd/check.sh (see tools/launchd/README.md). When a check fails it
# prints the commands that go back to the previous commit with the copies;
# it never goes back by itself.
# Then grant Full Disk Access to target/release/nucleus in
# System Settings → Privacy & Security → Full Disk Access.
(cd messaging/whatsapp && npm install)
(cd nucleus-dashboard/web && npm install && npm run build)
(cd tools/playwright-auth && npm install && node playwright-auth.mjs init)
# init creates the (empty) browser-auth snapshot the Playwright MCP
# server seeds isolated sessions from (ADR-022). To carry real logins:
#   node playwright-auth.mjs login --url <site>   # log in, close window
```

### 3. Cloudflare tunnel (skip if running localhost-only)

```bash
# If you already have a tunnel, just add an ingress route; otherwise:
cloudflared tunnel create my-tunnel
cloudflared tunnel route dns my-tunnel nucleus.<yourdomain>

# Add an ingress entry in ~/.cloudflared/config.yml routing
# nucleus.<yourdomain> → http://localhost:8092 and run the tunnel:
cloudflared service install
```

> This exposes the whole dashboard publicly. Step 6 (Perimeter) locks the
> operator paths down to Tailscale. The repository ships no tunnel
> configuration templates (removed in ADR-052's eleventh round).

### 4. Pair WhatsApp (one time)

```bash
cd messaging/whatsapp
npm run discover    # prints a QR code as PNG (opens in Preview) + ASCII
# WhatsApp → Settings → Linked Devices → Link a Device → scan
# Once paired, create a self-only WhatsApp group named (e.g.) "Alfred"
# and put that name in .env under WHATSAPP_ALLOWED_GROUP_NAMES.
```

### 5. Install services

```bash
./tools/launchd/install.sh
# Substitutes __USER_HOME__ → $HOME and __TZ__ → $NUCLEUS_TZ (auto-
# detected from /etc/localtime if unset) in each plist template, copies
# to ~/Library/LaunchAgents/, loads via launchctl. The jobs are listed in
# tools/launchd/README.md.
```

> **Upgrading from a pre-ADR-009 install?** The WhatsApp service was
> renamed `alfred → whatsapp` (Rule 7 — venue names in code, persona
> names only in config). Before re-running `install.sh`, unload the old
> service so launchctl doesn't keep firing it:
>
> ```bash
> launchctl bootout gui/$UID/${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}.alfred
> # then re-run install.sh — it will load dev.nucleus.whatsapp fresh
> ```

> **Upgrading from a pre-ADR-016 install?** The distiller's two jobs and
> preference-learner were removed. Unload
> the retired services before re-running `install.sh`:
>
> ```bash
> P=gui/$UID/${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}
> launchctl bootout $P.distiller-hourly $P.distiller-weekly $P.preference-learner 2>/dev/null
> tmux kill-session -t nucleus-jarvis 2>/dev/null   # renamed → nucleus-gmail
> # then re-run install.sh
> ```

Verify:
```bash
launchctl list | grep "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"
curl http://127.0.0.1:8092/api/health | jq   # the dashboard answers

# Optional: prove the Session machinery actually round-trips against your
# claude install. Burns one ~15s claude turn.
cargo test --release -p nucleus-core --test session_smoke -- --ignored --nocapture

# End-to-end: message your WhatsApp bot. First reply ~5–6s (cold spawn),
# follow-ups in the same chat ~5s warm. While replying, in another terminal:
tmux attach -t nucleus-whatsapp      # detach with Ctrl-b d
```

### 6. Perimeter — make the dashboard tailnet-private at its real hostname (ADR-011)

The whole operator surface goes behind Tailscale (no public path), while keeping `$NUCLEUS_PUBLIC_URL`'s real hostname and a valid
cert via Caddy. No login: a device gets an answer when it is on the tailnet
and its address is in `NUCLEUS_CADDY_ALLOWED_DEVICES`; every other device that
reaches the port gets 403.

```bash
# One-time bootstrap (interactive — browser auth + admin-console steps):
brew install tailscale && sudo tailscale up   # authenticate via printed URL
#   admin console: approve device, rename it `nucleus`, ENABLE HTTPS (DNS tab).
#   Install the Tailscale client on every device you want access from
#   (macOS/iOS/Windows `winget install tailscale`/Linux install.sh).

# Caddy terminates TLS for the real hostname (cert via ACME DNS-01), so put
# a Cloudflare token (Edit zone DNS, scoped to your zone) in .env:
#   CF_API_TOKEN=...
# Fetch a Caddy build with the cloudflare DNS module → ~/.local/bin/caddy
# (caddyserver.com/download, or xcaddy build --with github.com/caddy-dns/cloudflare).

# List the devices that may open the sites in .env: their tailnet addresses
# (`tailscale status` shows them) or IPv4 ranges. This machine is always
# allowed. Required: without it install.sh writes nothing and stops.
#   NUCLEUS_CADDY_ALLOWED_DEVICES=100.64.0.11,100.64.0.12

./tools/caddy/install.sh          # generates Caddyfile + LaunchDaemon plist
sudo tailscale serve --https=443 off                      # free :443 for Caddy
sudo cp tools/caddy/<prefix>.caddy.plist /Library/LaunchDaemons/
sudo chown root:wheel /Library/LaunchDaemons/<prefix>.caddy.plist
sudo launchctl bootstrap system /Library/LaunchDaemons/<prefix>.caddy.plist

# Point the hostname's public DNS at the tailnet IP, DNS-only (grey cloud):
#   A  <nucleus-host>  →  $(tailscale ip -4)     proxied = false
# (do it in the CF dashboard, or via the API with the same token)

# Finally drop the now-dead nucleus route from ~/.cloudflared/config.yml
# (keep containers) and restart the tunnel.
```

After this, `$NUCLEUS_PUBLIC_URL` resolves to your tailnet IP and serves the
dashboard with a Let's Encrypt cert — to the listed devices on the tailnet,
and to no other (another device on the tailnet gets 403; off-tailnet the name
resolves to an unroutable `100.x` and times out). An install from before
2027-01-02 needs `NUCLEUS_CADDY_ALLOWED_DEVICES` in `.env` before the next run
of `tools/caddy/install.sh`, or of `tools/launchd/install.sh` when that run
includes Caddy: with a site configured and no device list, both stop and change
nothing. There, and after each change of the list, the running Caddy must also
load the new file; the commands are in `tools/caddy/README.md`, "The device
rule". Full rationale, the exact commands, rollback, and the `tools/caddy/`
setup are in
[`docs/ADR-011-perimeter-tailscale.md`](docs/ADR-011-perimeter-tailscale.md)
and [`tools/caddy/README.md`](tools/caddy/README.md).

## Configuration

Two files, **separated by what they contain**:

### `.env` (gitignored — identifiers + secrets)

Everything personally identifying lives here so no committed file ever
encodes who you are or what your accounts are.

```env
NUCLEUS_USER_NAME=YourName
NUCLEUS_WORKSPACE_ROOT=/absolute/path/to/nucleus
NUCLEUS_TIER2_DIR=/absolute/path/to/.claude/projects/<encoded-cwd>/memory
NUCLEUS_TZ=Region/City           # plist scheduling TZ; auto-detected if unset
WHATSAPP_ALLOWED_GROUP_NAMES="My Group"
```

Values with spaces must be quoted (`"My Group"`) so the install.sh
shell sourcing handles them correctly. The whatsapp config also strips
matching surrounding quotes at parse time.

See `.env.example` for the full template and `docs/SECRETS.md` for the policy.

### `nucleus.toml` (commit-safe — non-identifying tunables)

Cron schedules, ports, permission mode, the disallowed-
tools denylist, behavior toggles.

```toml
[claude]
binary = "claude"
permission_mode = "auto"
disallowed_tools = ["Bash(rm *)", "Bash(sudo *)", ...]

[obsidian]
vault_path = "~/Documents/Obsidian"

[whatsapp.turns]
# ADR-033: code-sent acknowledgement, progress rate, safety ceiling.
ack_after_secs = 30
progress_interval_secs = 180
turn_ceiling_hours = 6

[whatsapp.texts]
# ADR-033: every fixed text the bot sends (English defaults in
# messaging/whatsapp/src/texts.ts); override any key here.
# ack = "⏳ Working on it…"

[tasks]
# ADR-033: internal safety limits for background workers.
max_concurrent = 6
max_runtime_hours = 12

[ports]
nucleus_dashboard = 8092
```

## Memory model

Four tiers, each with a clear lifetime:

| Tier | Where | Lifetime | Who reads |
|---|---|---|---|
| **T1** Session DBs | `memory/*.db` | Per-chat continuity | The owning bot only |
| **T1.5** Diaries | `memory/diaries/<agent>/YYYY-MM-DD.md` | Kept; no code deletes them (about 1 MB a month) | The operator and sessions, for triage |
| **T2** Shared facts | `$NUCLEUS_TIER2_DIR/*.md` | Auto-loaded into every `claude` session | All Claude spawns |
| **T3** Second brain | `~/Documents/Obsidian/{1-Main-Notes, 2-Daily-Notes, 3-Projects, 4-Areas, 5-Resources, 6-Pages, 7-Archives}/` | Forever | User browses; bots read via `--add-dir` and sessions write notes by the rules of CLAUDE.md Rule 9 (see ADR-055) |

Nothing in Nucleus moves a fact from one tier to another. A session that
learns a lasting fact writes it itself, to T2 or T3 (CLAUDE.md Rule 9). The
daily distiller that did this was removed (ADR-052, fifteenth round).

Full design: `docs/ADR-002-memory.md` and `docs/ADR-004-diary-and-distillation.md`.

## Skills (procedural memory)

Where memory tiers store *facts*, **skills** store *procedures* —
"when X comes up, do Y." Skills use Claude Code's native `SKILL.md`
mechanism with Nucleus-specific frontmatter on top (see ADR-008).

| Path | Audience | Committed? |
|---|---|---|
| `.claude/skills/<name>/SKILL.md` | Skills for *working on* Nucleus (debug helpers, dev workflows) | Yes |
| `.nucleus/.claude/skills/<name>/SKILL.md` | Skills for the operator's own recurring flows (pre-meeting prep, weekly review, etc.) | No — operator-private; `.nucleus/` is gitignored and is its own local git repo (ADR-032) |

Invoke a skill from any session with `/<skill-name>`. Scheduled runs of a
skill moved to the external agent platform with the reminders (ADR-052,
fourth round).

Nucleus-spawned sessions receive `--add-dir <repo>/.nucleus`
automatically, which is how they load the operator-private skills.
Interactive shells get the same flag from `tools/claude-wrapper.zsh`
(see Quick start step 1). A session started without the flag (a deep
link, `bash`, a script) does not see those skills; `/add-dir .nucleus`
inside the session loads them. `~/.claude/skills/` is loaded in every
project on the machine, so it holds only skills meant for all projects.

The session sees every skill's description in its tool listing, so the
prompt can compose (`"Run skill-A, then skill-B, summarize both."`) or
go free-form (`"Read today's diary, post a one-line blockers summary."`).

### Authoring

Skills are written and changed by hand. The skill learner and its
suggestions were removed (ADR-052, fourth round).

The bot **should not author a skill in one shot.** The recommended flow
(per ADR-008):

1. **Explore** interactively in a regular Claude Code session — walk
   the surface together, hit failures, work around them.
2. **Capture** what worked: trigger, steps, observed failure modes.
3. **Formalize** with the [skill-creator plugin](https://claude.com/plugins/skill-creator).
   It's declared in this repo's `.claude/settings.json` under
   `enabledPlugins`, so Claude Code prompts you to install it the
   first time you `cd` into the repo and trust the folder — accept.
   If you ever land in a session without it, install manually with
   `/plugin install skill-creator@claude-plugins-official` then
   `/reload-plugins`. Invoke `/skill-creator create` and let it
   scaffold `SKILL.md`. Hand-edit the Nucleus-specific frontmatter
   additions (`flavor: recipe`, `mcp_needed`, `notify_on_failure`,
   `last_failure` / `failure_count_30d`).
4. **Test** from a fresh session — close the exploratory one, open a
   new one and invoke the skill.
5. **Iterate** via `/skill-creator improve` after observing real runs.

### Sensitivity defaults

Skill bodies that name real tools, contacts, URLs, or recurring routines
**must** live in `.nucleus/.claude/skills/` (gitignored, not committed). Per `CLAUDE.md`
Rule 1, anything identifying belongs in `.env`-substituted strings or
operator-personal files. The `.claude/skills/` tree is for generic
dev/debug workflows that any contributor could use.

If you're unsure where a skill belongs, default to `.nucleus/.claude/skills/`.
Never keep the same skill name in two trees: a copy in `~/.claude/skills/`
or `.claude/skills/` is loaded instead of the `.nucleus` copy, without a
warning.

## Folder layout

```
nucleus/
├── Cargo.toml              workspace manifest
├── nucleus.toml            non-identifying tunables (gitignored copy)
├── .env                    identifiers + secrets (gitignored)
├── .nucleus/               operator-private skills, own local git repo (gitignored, ADR-032)
├── agents.toml             agent registry — single source of truth (ADR-016)
├── core/                   shared Rust lib — claude wrapper, config, diary, agents, runlog, …
├── messaging/
│   └── whatsapp/           WhatsApp bot (TS, Baileys, whisper.cpp)
├── nucleus-dashboard/      unified operator app (ADR-015) — axum API + React SPA;
│                           subsumes the old dashboard/, chat/ and news/api/ crates
│                           (the chat was removed in ADR-052, seventh round)
├── chores/
│   ├── backup/             daily encrypted backup (ADR-039)
│   ├── deploy/             job templates from tools/jobs.toml (ADR-047)
│   └── vault-check/        weekly vault check (ADR-035)
├── tools/
│   └── launchd/            plist templates + install.sh
├── docs/                   ADRs + roadmap + secrets policy
└── memory/                 runtime state (DBs, diaries, logs) — gitignored
```

## Docs index

- `docs/ADR-001-architecture.md` — workspace layout, stack, slice roadmap
- `docs/ADR-002-memory.md` — tier model + path conventions
- `docs/ADR-003-permissions.md` — bot security posture (its Discord parts are history, ADR-052)
- `docs/ADR-004-diary-and-distillation.md` — the diaries; the distillation part is removed (ADR-052 fifteenth round)
- `docs/ADR-005-second-brain.md` — T3 = PARA-organized Obsidian vault (its brain-dump pipeline was removed, ADR-052 fifteenth round)
- `docs/ADR-005a-braindump-review.md` — brain-dump review-before-apply (removed, ADR-052 fifteenth round)
- `docs/ADR-005b-whatsapp-dm-mode.md` — WhatsApp DM mode: operator-only conversational channel
- `docs/ADR-006-reminders.md` — reminders (removed, ADR-052 fourth round)
- `docs/ADR-007-gmail-calendar-via-mcp.md` — Gmail + Calendar via Claude.ai MCP (removed: the calendar half in ADR-052's fourth round, the inbox sweep in its round 14)
- `docs/ADR-008-skills.md` — procedural memory via Claude Code's native `SKILL.md` mechanism (its reminders `system_prompt` extension was removed, ADR-052 fourth round)
- `docs/ADR-009-persona-configurability.md` — venue→persona mapping via `NUCLEUS_PERSONA_<VENUE>`; venue names in code, persona names in config
- `docs/ADR-010-setup-wizard.md` — guided one-shot Nucleus install (proposed)
- `docs/ADR-011-perimeter-tailscale.md` — perimeter: Tailscale + Caddy, dashboard at its real hostname
- `docs/ADR-012-canvas.md` — agent-rendered interactive components in dashboard chat (withdrawn with the chat, ADR-052 seventh round)
- `docs/ADR-013-vault-ingestion.md` — PDFs/Word/HTML → markdown in the PARA tree (deferred)
- `docs/ADR-014-obsidian-vault-customization.md` — vault appearance/config for read-mostly operator use
- `docs/ADR-015-nucleus-dashboard-unified-operator-app.md` — the single operator app + aesthetic guardrails
- `docs/ADR-016-agent-registry-and-log-capture.md` — `agents.toml` registry, run-log capture (its `/agents` page and the distiller were removed, ADR-052)
- `docs/ADR-017-skill-gap-learner.md` — the skill learner (removed, ADR-052 fourth round)
- `docs/ADR-018-whatsapp-media.md` — WhatsApp media + personal document library, encrypted Drive (proposed)
- `docs/ADR-019-image-generation-surface.md` — local Bonsai image gen + dashboard gallery (withdrawn 2026-09-26)
- `docs/ADR-020-architecture-hardening.md` — hardening pass: session profiles, migrations, DB ownership rule, ops pruning/rotation, typegen — and the rejected alternatives
- `docs/ADR-021-agent-session-messaging.md` — `session-send`: the one sanctioned agent-to-agent session injection primitive (attributed, idle-gated, logged)
- `docs/ADR-022-concurrent-browser-automation.md` — Playwright MCP isolated contexts + shared storage state; `tools/playwright-auth/` owns logins
- `docs/ADR-023-session-search.md` — FTS5 transcript retrieval and junk-session pruning (removed, ADR-052 sixth round; `memory/session_index.db` stays on disk)
- `docs/ADR-024-reminder-condition-watchers.md` — reminder condition watchers (removed with the reminders, ADR-052 fourth round)
- `docs/ADR-025-pre-rotation-memory-flush.md` — the 04:00 job compacts each chat session in place (`/compact`, same session id) after a summary turn that goes to the diary; the compaction lock that makes the 04:00 restart wait
- `docs/ADR-026-heartbeat.md` — HEARTBEAT.md checklist sweep + reply-gated silent fires
- `docs/ADR-027-adapter-circuit-breaker.md` — WhatsApp connection supervisor: close-reason taxonomy, backoff ladder, open-circuit alerts (proposed)
- `docs/ADR-035-vault-search-and-vault-check.md` — FTS5 vault search (`vault-search` CLI, credential exclusions; the dashboard search was removed, ADR-052 fourth round) and the weekly deterministic `vault-check` report
- `docs/ADR-032-repo-private-skills-tree.md` — operator-private skills in the gitignored `.nucleus/.claude/skills/`, loaded via `--add-dir`; rejected alternatives
- `docs/ADR-034-usage-accounting.md` — token and estimated-cost accounting for every Claude Code and Codex session: parsing and dedupe rules, cost-state reconciliation, price table, project and Nucleus attribution, `/usage` surface (removed 2026-12-10, ADR-052 fourteenth round, second part)
- `docs/ADR-033-turn-engine-and-task-ledger.md` — WhatsApp turn engine (real end of turn, mid-turn messages, ack/progress, quoted replies via the queue, typed input everywhere, outbound idempotency and secret filter) + the background task ledger (`nucleus tasks`, per-chat scopes)
- `docs/ADR-036-work-items-and-issue-pipeline.md` records the withdrawn work pipeline.
- `docs/ADR-038-skill-suggestions-and-transcript-sweep.md` — skill suggestions and the transcript sweep (removed, ADR-052 fourth round)
- `docs/ADR-039-backup-to-homelab.md` — daily encrypted restic backup of Nucleus's state to the homelab HDD: what is backed up, SQLite copies with the backup API, the HDD guard, Keychain password, retention, alerts, restore (`nucleus backup`). Amended 2026-11-11 with a nightly off-site encrypted copy of the homelab's repositories (`nucleus backup offsite`), and the homelab's own backup under ADR-047
- `docs/ADR-040-operator-approvals.md` — withdrawn operator approvals
- `docs/ADR-041-delete-guard-and-write-sandbox.md` — the global delete guard lists targets and issues a single-use token
- `docs/ADR-042-agent-profiles-and-engineers.md` records the withdrawal of agent profiles.
- `docs/ADR-043-update-generations-and-rollback.md` — update generations, snapshots, check window and rollback (removed, ADR-052 sixth round; `tools/build.sh` copies the databases a build changes instead)
- `docs/ADR-044-checked-session-output.md` — withdrawn checked session output
- `docs/ADR-045-browser-logins-through-the-secret-store.md` — browser logins through a memory-only broker and its dashboard page (removed in ADR-052's fifth round); the credential cleanup scan (`nucleus secrets`) stays
- `docs/ADR-046-what-needs-you.md` — the withdrawn Blocked list of what waited on the operator (removed in ADR-052's eighth round)
- `docs/ADR-047-multi-machine-nodes.md` records the replaced node and placement design.
- `docs/ADR-052-reduction-after-external-agent-platform.md` — what was removed on 2026-12-05 and 2026-12-06 and why, what stays in Nucleus, and the plan for moving agent functions to a self-hosted multi-agent platform
- `docs/ADR-054-calendar-from-a-delivered-file.md` — the Home calendar tile reads a calendar file delivered into the vault's hidden `.calendar` folder when `NUCLEUS_HOME_CALENDAR_FILE` (in `.env`, beside `NUCLEUS_HOME_CALENDAR_APP`) names its full view `calendar.json`; the file's states (fresh, late, old, none), the days it does not cover, and the agents' read script `calendar-feed/agent-skill/calendar/read.py`
- `docs/ADR-055-vault-layout.md` — the vault's seven folders (no inbox, no slipbox; project groups, current-state and handoff notes, HTML pages, mirrored archive) and what changed in the needs-me notes, the vault check, the search exclusions and the Home feeds
- `docs/ADR-056-external-receiver-for-the-operator-dm.md` — while the DM chat session is off (`memory/whatsapp-dm-chat.off`): files are stored without an answer, and each DM message of the operator goes to the command in `WHATSAPP_EXTERNAL_RECEIVER_COMMAND` as JSON, in order and with retries
- `agents.toml` — the agent registry (single source of truth); add/remove an agent by editing it
- `docs/SECRETS.md` — env-vs-toml policy + pre-commit audit
- `CLAUDE.md` — workspace-level rules auto-loaded into every claude session

## Operating cheatsheet

```bash
# Service state at a glance
./tools/launchd/check.sh

# Tail any service's log
tail -f memory/whatsapp.log
tail -f memory/nucleus-dashboard.log

# Watch a bot think live (the tmux window claude is running in)
tmux attach -t nucleus-whatsapp          # detach: Ctrl-b d

# Reload a specific service after a code change
./tools/build.sh && ./tools/launchd/install.sh --jobs whatsapp

# Stop everything
./tools/launchd/install.sh --uninstall

# Manually trigger a scheduled job (re-uses the launchd-configured environment)
launchctl kickstart -k gui/$(id -u)/${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}.vault-check     # runs the check only when its cron is due

# Force a stuck per-chat session to respawn fresh (next message cold-spawns,
# but with --resume so prior turns are still there)
tmux kill-window -t nucleus-whatsapp:<window-prefix>

# Background tasks (ADR-033). The WhatsApp DM session starts and inspects
# them for you when you ask in plain language; the CLI is the same.
./target/release/nucleus tasks start --title "Weekly report" --brief - <<'EOF'
<full instructions for the worker>
EOF
./target/release/nucleus tasks list                 # running + recently finished
./target/release/nucleus tasks status <id>          # state, timings, progress log
./target/release/nucleus tasks output <id>          # result (or latest progress)
./target/release/nucleus tasks cancel <id>
tmux attach -t nucleus-tasks                        # watch the workers

# Give the WhatsApp DM session context without a message from you (ADR-021/033)
./target/release/nucleus session-send --to whatsapp-dm --from main --message "<brief>"

# Queue a text for the operator's own WhatsApp DM (the running bot sends it)
./target/release/nucleus whatsapp-send --source <label> --text "<message>"

# External receiver of the operator's DM (ADR-056). It works while this file
# exists, with WHATSAPP_EXTERNAL_RECEIVER_COMMAND set in .env; a change of
# .env needs a bot restart, the file does not.
touch memory/whatsapp-dm-chat.off
# Messages the receiver has not accepted yet, with the last error
sqlite3 -readonly memory/whatsapp.db "select inbound_id, attempts, last_error from external_delivery where status = 'pending'"

# Find vault notes by content (ADR-035; the index refreshes on every run)
./target/release/nucleus vault-search "weekly review" --bucket 3-Projects
# Structural vault report; --apply also moves empty Untitled files into the quarantine
./target/release/nucleus vault-check

# Daily encrypted backup to the homelab HDD (ADR-039). launchd runs
# `backup run --scheduled` every 15 min; it runs at 05:30 (or the next wake),
# alerts on WhatsApp on failure, and checks the repository on Sundays.
./target/release/nucleus backup status                  # last success, last run, last check
./target/release/nucleus backup plan                    # paths and SQLite databases a run reads
./target/release/nucleus backup run                     # back up now (--check also verifies)
./target/release/nucleus backup guard                   # is the repository on the HDD? (exit 1 = no)
./target/release/nucleus backup snapshots
./target/release/nucleus backup restore --to /tmp/nucleus-restore --path memory/tasks.db --path .nucleus
./target/release/nucleus backup offsite status          # the homelab's off-site copy (ADR-039 amendment)
tail -f memory/backup.log

# The delete guard (ADR-041)
./target/release/nucleus delete-guard check --cwd . --session test -- rm -r build

# Check scheduled job templates and the databases a build changes
./target/release/nucleus deploy units check             # templates equal tools/jobs.toml
./target/install-build/nucleus stores pending           # databases this build would migrate
./target/release/nucleus vault-sync stignore --print     # inspect Syncthing credential exclusions

# One-shot WhatsApp send (uses the paired session)
cd messaging/whatsapp && npm run send -- <phone-or-jid> "<message>"

# Re-pair WhatsApp (e.g. moving to a new number)
rm -rf messaging/whatsapp/auth
launchctl bootout gui/$(id -u)/"${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}".whatsapp
cd messaging/whatsapp && npm run discover
# scan QR, update .env if the group changed, then re-install via install.sh
```

## Install the new vault layout

ADR-055 (2026-12-21) changed the folders of the vault. The new version reads
and writes only the new folders, and the older version only the old ones, so
the move of the vault and the install belong together. The steps run once, in
this order, from the workspace root of the machine they name.

1. **Stop what reads, writes or copies the vault**, on every machine, in this
   order. Close Obsidian too.
   - **The Nucleus jobs, the dashboard included.** The older dashboard does
     not know `4-Areas/Accounts`: after the move it would show the titles and
     paths of the notes there. The 04:00 job `bot-restart` starts the bot
     again when it is stopped, so it is stopped too. On macOS:

     ```sh
     for job in bot-restart nucleus-dashboard whatsapp vault-check backup; do
       launchctl bootout "gui/$(id -u)/${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}.$job"
     done
     ```

     A login or a restart of the Mac loads the jobs again: run the loop again
     then. Do not use `launchctl disable` (`tools/launchd/README.md`). On
     Linux, `systemctl --user disable --now` for each installed
     `nucleus-*.timer`, `nucleus-dashboard.service` and
     `nucleus-whatsapp.service`.
   - **The filing job of the offline notes**, on the machine that has it.
     Stop what starts it, then wait for a run that has begun; do not stop the
     service itself:

     ```sh
     systemctl --user stop needs-me-file-notes.path needs-me-file-notes.timer
     until systemctl --user show needs-me-file-notes.service -p ActiveState --value | grep -qxE 'inactive|failed'; do sleep 5; done
     ```

     The folder `notes-taken/` next to the list's database must be empty.
   - **Compare the offline notes of both machines** while Syncthing still
     runs. Run this in the vault folder `0-Inbox/Needs-me` on each machine
     (`sha256sum` on Linux); the two outputs must be equal:

     ```sh
     find . -type f ! -name .DS_Store -exec shasum -a 256 {} + | LC_ALL=C sort -k2
     ```

     A note that the job has taken but that is still on the other machine
     would be moved and filed a second time. A note that is only on the Mac
     would not reach the list until Syncthing runs again, and never when its
     name holds a word that Syncthing leaves out (see step 9).
   - **Syncthing.** With Homebrew: `brew services stop syncthing`; it also
     removes the login entry, so launchd does not start it again.
     `pgrep -x syncthing` must print nothing. On Linux:
     `systemctl --user stop syncthing.service`. Then compare the notes once
     more. Keep a copy of each machine's `.stignore` outside the vault.

   Until step 4 a task that is added while the homelab is not reachable is
   refused, because the older version finds no `0-Inbox`.
2. **Move the vault** on one machine:
   - `0-Inbox/Needs-me/` becomes `2-Daily-Notes/_needs-me/`, with its list
     note and `filed/`. Move `filed/` too: Nucleus looks there for a note
     that was written before.
   - every other note of `0-Inbox/` and `6-Slipbox/` goes to its place by
     CLAUDE.md Rule 9, account notes and recovery codes to
     `4-Areas/Accounts/`; then delete the two empty folders;
   - every project goes into a group: `3-Projects/<group>/<project>/`;
   - HTML pages go to `6-Pages/<owner>/`, and archived items to the full path
     they had, below `7-Archives/`.
3. **Change `nucleus.toml`** on every machine:
   - `[vault_check]`: delete `inbox_max_age_days` (Nucleus prints one warning
     line until then) and take `"0-Inbox/**"` out of `orphan_exempt`. When the
     file has its own `duplicate_exempt`, add `"**/handoff/**"`: a list in the
     file replaces the default. Change every glob that names a moved folder;
     it matches nothing now.
   - `[needs_me]`: when `notes_dir` is set, change it to
     `<vault>/2-Daily-Notes/_needs-me`. When it is not set, change nothing.
   - `[home]`: in a widget's `filters`, replace a removed top folder. Project
     names stay as they are, without the group.

   In `.env`, change each `NUCLEUS_HOME_*_NOTE` and `NUCLEUS_HOME_*_DIR` whose
   note or folder moved. The keys of `NUCLEUS_HOME_PROJECT_REPOS` stay the
   project folder names.
4. **Install the new code** on every machine that runs Nucleus:
   `./tools/build.sh --no-job-check`. It copies `memory/vault_check.db` before
   it migrates it. It does not start the stopped jobs, and the job check would
   fail because they are stopped; step 8 runs it. The web app does not change.
5. **Write the sync exclusions again**, on the machine where the vault was
   moved, before Syncthing starts:

   ```sh
   ./target/release/nucleus vault-sync stignore
   grep -nF '**/4-Areas/Accounts' ~/Documents/Obsidian/.stignore
   ```

   The second command must print a line. The block in `.stignore` names
   credential notes by their exact path, and the move changed those paths.
   With the old block Syncthing sends the moved notes to the other machine.
   A line that the command did not write is kept, also inside the block:
   correct by hand each one that names a moved file. The accounts area is not
   synced after this step. Check the `.stignore` of the other machine for the
   same pattern.
6. **Change the filing job**, on the machine that files the offline notes:
   - `needs-me.toml` next to the `needs-me` program: `notes_dir` is
     `<vault>/2-Daily-Notes/_needs-me`;
   - `~/.config/systemd/user/needs-me-file-notes.path`: `PathChanged=` is the
     same folder; then run `systemctl --user daemon-reload`;
   - when its agents read a copy of `needs-me/agent-skill/needs-me/SKILL.md`,
     change the folder name in that copy.

   The `needs-me` program itself needs no new build.
7. **Start Syncthing** (`brew services start syncthing`,
   `systemctl --user start syncthing.service`) and wait until both machines
   show the vault as up to date. The folder of step 6 must exist there before
   the next step.
8. **Start the rest**, on each machine only after its step 4: the filing job
   (`systemctl --user start needs-me-file-notes.path needs-me-file-notes.timer`)
   and the Nucleus jobs of step 1. On macOS:

   ```sh
   for job in nucleus-dashboard whatsapp vault-check backup bot-restart; do
     label="${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}.$job"
     launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/"$label".plist
   done
   ./tools/launchd/check.sh
   ```

   On Linux, `systemctl --user enable --now` for the same units, then
   `./tools/systemd/check.sh`. Claude Code sessions that were open before the
   install still have the old Rule 9: start them again.
9. **Check.**

   ```sh
   ./target/release/nucleus vault-check
   ./target/release/nucleus vault-search <a word of a moved note>
   ./target/release/nucleus vault-search <a word of an account note>
   ```

   The first prints no line about a stale inbox and no warning about
   `inbox_max_age_days`. The second finds the note under its new path; its
   first run rebuilds the index. The third does not return the account note.
   The Home page shows the active projects. A note written by hand into
   `2-Daily-Notes/_needs-me/` is on the list within half an hour and its copy
   is in `filed/<YYYY-MM>/`. This is not so for a note whose file name holds a
   word of the exclusion floor (for example `password`, `senha`, `secret`):
   Syncthing does not copy it, so give such a note another name. Notes that
   Nucleus writes leave those words out of the file name.

To go back, do step 1 again, put the vault back to the state before step 2 and
undo steps 3 and 6. Put the saved copy of `.stignore` back on each machine
before Syncthing starts: the older version has no rule for the accounts, and
its `vault-sync stignore` removes rules that were written by hand inside the
block, so do not run it. Put the copy of `memory/vault_check.db` from
`memory/backups/pre-install-<date>/` back (the older version refuses the
migrated file) after deleting `memory/vault_check.db-wal` and
`memory/vault_check.db-shm`, check out the commit named in `PREVIOUS_COMMIT` in that folder
and run `./tools/build.sh --no-job-check`. Then do steps 7 and 8.

## Remove features retired by ADR-052

ADR-052 lists the features removed from 2026-12-05 to 2026-12-09. On each
machine that ran the earlier build, do the following from the checkout that
contains this update.

Unload the scheduled service watch and remove its unit. On macOS:

```sh
launchctl bootout gui/$(id -u)/"${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}".services-check
```

Then move `~/Library/LaunchAgents/<prefix>.services-check.plist` to the
Trash. On Linux, preview with
`./tools/systemd/install.sh --dry-run --remove-job services-check`, then
run it without `--dry-run`; it removes the job's timer and service under
this instance's unit prefix.

With a custom `NUCLEUS_LAUNCHD_PREFIX`, the installer reads the unit names
from the checkout's `nucleus` binary and stops when there is none: build
first (`cargo build --release -p nucleus`) or set `NUCLEUS_BIN` to the
installed binary, then run the cleanup.

If the installer refuses a unit as unowned (`cannot remove unowned unit:
<path>`), an older installer wrote it without this instance's ownership
marker. The installer leaves it. Whether it is yours to remove is
decided by reading the unit, not by a script. The error line names one
file; the job has two units, and each is decided on its own. For the
default prefix they are `nucleus-services-check.timer` and
`nucleus-services-check.service` (with a custom prefix, the names the
installer printed). Run these steps in a login session of the user that
owns the jobs (not a shell entered with `su -`, which has no user bus).
Print each unit, one command per unit:

```sh
systemctl --user cat nucleus-services-check.timer
systemctl --user cat nucleus-services-check.service
```

`systemctl --user cat` prints the file on disk, which can differ from the
loaded job when the file was replaced without a reload. Before the
checklist, run for each unit:

```sh
systemctl --user show -p NeedDaemonReload <unit>
```

It must print `NeedDaemonReload=no`. If it prints `NeedDaemonReload=yes`,
leave the unit: it does not pass.

Remove a unit only if you see all of these in what it prints:

- The header line (`# <path>`) names one file, with no drop-in, and that
  file is `${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/<unit>`
  (`<unit>` is the unit's name, for example
  `nucleus-services-check.timer`).
- For the service: `ExecStart=` runs the `nucleus` binary of this
  checkout (`<checkout>/target/release/nucleus`).
- For the timer: it has no `Unit=` line, or its `Unit=` names the
  matching Nucleus service of the same prefix
  (`nucleus-services-check.service` for the default prefix).
- The unit has no `Also=` line.

A timer passes only when the service it starts (its `Unit=`, or the
service of the same name when it has no `Unit=`) also passes every item
of this list. When that service fails any item or cannot be read, leave
both the timer and the service.

If any item differs, or you cannot tell, do not remove that unit: leave
it and its file. If a `systemctl --user` command exits with an error (for
example `Failed to connect to bus`), stop, and do not treat the unit as
absent; the one error that is not a reason to stop is
`systemctl --user cat` reporting `No files found for <unit>.`. A unit
counts as absent only when `systemctl --user cat` reports that no files
were found for it and no file exists at its path under the installer's
unit directory
(`${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/<unit>`); an absent unit
has no file to delete.

Then, for each unit that passed, the timer before the service, one unit
per command: stop it, remove its enablement links (only because it has
no `Also=` line; with one, `disable` would also disable the unit that
line names) and delete its file:

```sh
systemctl --user stop <unit>
systemctl --user disable --no-reload <unit>
rm "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/<unit>"
```

Last, run `systemctl --user daemon-reload` once.

Remove the profile session-start hook: in the Claude Code settings file,
delete only the `hooks.SessionStart` entries that run
`nucleus-engineer-session-start.sh`.

### Remove round 2 jobs

If installed, unload and remove the `work-tick`, `node`, `vault-sync`,
`swarm-report`, `swarm-clone`, `machine-upkeep` and
`skill-learner-machine` jobs. The job installer can preview removal with
`--dry-run --remove-job NAME`. Use the installed prefix and check the
paths before applying it. Deploy the binary and rebuild and restart the
WhatsApp bot as part of the normal install. Keep `memory/work.db` and
`memory/intake.db` with the other backed-up state.

The settings loader ignores legacy `[work]`, `[intake]`, `[swarm]`,
`[nodes]` and `[vault_sync]` sections and warns once per section.
Syncthing credential exclusions can still be updated with
`nucleus vault-sync stignore`.

### Remove round 3 jobs and settings (2026-12-07)

Unload and remove the `discord` and `models-check` jobs (preview with
`--dry-run --remove-job discord` and `--dry-run --remove-job models-check`;
a full `install.sh` run also lists them for removal, because their
templates are gone). In `.env`, delete `DISCORD_BOT_TOKEN`,
`DISCORD_HOME_CHANNEL_ID`, `DISCORD_ALLOWED_USER_IDS` and
`NUCLEUS_PERSONA_DISCORD`. In `nucleus.toml`, delete `[discord]` (it loads
with one warning until then), any `model_list` key of a
`[[models.provider]]`, and `{link}` in a customized
`[tasks.texts] result_notice`. Make sure `[reminders] default_channels`
names a channel that exists (for example `["whatsapp-dm"]`): it no longer
has a built-in value. A stored reminder that still names `discord-home`
fails on that channel when it is due; cancel it and add it again with
another channel. `memory/discord.db` and `memory/models.db` are no longer
opened; keep them with the backed-up state or move them to the Trash.

### Remove round 4 jobs and settings (2026-12-07)

Unload and remove the `reminders-tick` and `skill-gap-learner` jobs
(preview with `--dry-run --remove-job reminders-tick` and
`--dry-run --remove-job skill-gap-learner`; a full `install.sh` run also
lists them, because their templates are gone), and install the new
`needs-you-tick` job (`./tools/launchd/install.sh --jobs needs-you-tick`
on the Mac, the systemd installer on Linux). The new job sends the daily
Blocked message that the reminders tick sent before.
(2026-12-08: the eighth round removed this job again; on an install after
it, skip it and follow "Remove round 8 jobs and settings" below.)

In `nucleus.toml`, delete `[reminders]`, `[skill_learner]`,
`calendar_default_duration_min` under `[gmail]`,
`dashboard_reindex_fresh_secs` and `dashboard_reindex_wait_secs` under
`[vault_search]`, and `auto_apply_private_skills`, `auto_daily_limit`,
`auto_max_diff_chars`, `codex_bin` and `reviewer_timeout_secs` under
`[agents]`. Each loads with one warning until it is removed. In `.env`,
delete `NUCLEUS_PERSONAL_EMAIL`; keep the `NUCLEUS_NTFY_*` lines if the
backup or update alerts use ntfy.

The `Skill` hook is gone from the repository's `.claude/settings.json`
and from the settings Nucleus gives its sessions; restart open Claude
Code sessions in this checkout to drop it. `memory/reminders.db` stays:
usage accounting still reads it to name the sessions of past reminder
fires (2026-12-10, round 11: not any more; see "Install round 11").
`memory/skill_learner.db`, the reminders and learner logs, lock
files and diaries are no longer written; keep them with the backed-up
state or move them to the Trash.

### Remove round 5 settings (2026-12-07)

The logins broker and page were removed (ADR-052, fifth round). In
`.env`, delete `NUCLEUS_LOGINS_PUBLIC_URL` and
`NUCLEUS_LOGINS_DASHBOARD_SOCKET` if they are set. `memory/broker_waits.db`
is no longer opened; keep it with the backed-up state or move it to the
Trash. In `nucleus.toml`, delete `fetch_cron` under `[news]` (the
schedule is the `news-fetcher` job's) and `classifier_model` under
`[gmail]`; no code read them, and each now loads with one warning until it
is removed. A machine that ran a broker or a logins dashboard (`tools/broker/`
at commit `da5a0668`) stops and removes those services by hand.

The home server's off-site job (`nucleus backup offsite run`) reads its
storage key from a key file. When its binary is updated to this version,
in the same step: write `/etc/nucleus-backup/offsite-key.toml` (root,
0600) with `key_id` and `application_key`, add
`LoadCredential=backup-offsite-key:/etc/nucleus-backup/offsite-key.toml`
to its unit (`tools/systemd/nucleus-backup-offsite.service.example`),
delete `broker_socket`, `key_id_reference` and `key_reference` from
`/etc/nucleus-backup/offsite.toml` (the job refuses them), run
`systemctl daemon-reload`, then run the job once by hand
(`systemctl start nucleus-backup-offsite.service`).

### Remove round 6 jobs and settings (2026-12-07)

The update generations, the news fetcher and page, and the session index
were removed (ADR-052, sixth round).

- Before the install, unload and remove the `generations-supervisor` job
  (`./tools/launchd/install.sh --dry-run --remove-job generations-supervisor`
  first, then without `--dry-run`; on Linux the same with
  `./tools/systemd/install.sh`, which removes the job's timer and service
  under this instance's unit prefix) and the `news-fetcher` job the same
  way. With a custom `NUCLEUS_LAUNCHD_PREFIX`, either installer reads the
  names from the checkout's `nucleus` binary and stops when there is none:
  build first (`cargo build --release -p nucleus`) or set `NUCLEUS_BIN` to
  the installed binary, then run the cleanup. If the Linux installer
  refuses a unit as unowned (an older installer wrote it without the
  ownership marker; the error line names one file), decide each of the
  job's two units on its own by reading it, with the steps for the
  service watch at the start of "Remove features retired by ADR-052"
  (print the unit, check every item, then stop, disable without reload
  and delete only a unit that passed, and reload once at the end). For
  the default prefix the units are `nucleus-generations-supervisor.timer`
  and `nucleus-generations-supervisor.service`, and the same for
  `news-fetcher`. One item reads differently: the
  `generations-supervisor` service's `ExecStart=` is a `/bin/sh -c` line
  that runs `generations supervise` and ends with this checkout's path,
  not the checkout's `nucleus` binary. For this service only, `stop` can
  leave a process running: the old template
  (`tools/systemd/nucleus-generations-supervisor.service.example` at
  commit `7743a035^`, lines 15 and 23) starts the supervisor as a
  background child of that shell, as
  `<dir>/supervisor/nucleus generations supervise --root <checkout> --dir <dir>`,
  and sets `KillMode=process`, and the supervisor
  (`chores/generations/src/supervisor.rs` at the same commit, `supervise`)
  keeps running until no check window and no transaction is open. So after
  `stop` and before deleting the service's file, list those processes:

  ```sh
  pgrep -af 'generations supervise'
  ```

  For each line whose `--root` names this checkout's path, stop it with
  `kill <pid>` and check that it has exited (the same `pgrep` line no
  longer lists that pid). Leave any process that names another path.
- Install with the new `./tools/build.sh` (`--dry-run` first shows the
  databases it copies, the jobs it restarts and the generations files it
  no longer uses). It refuses only while a generations restore or
  transaction was left unfinished (`memory/restore-in-progress.json` or
  `txn.json` in the generations folder).
- In `nucleus.toml`, delete `[generations]`, `[install]`, `[news]` and
  `[session_search]`; each loads with one warning until it is removed.
- Files no longer used, which the install lists: the generations folder
  (`generations/` or the one named in `memory/generations-location`),
  `memory/generations-location`, `memory/generations.lock`,
  `memory/generations-supervisor.{lock,log,progress}`,
  `memory/writers.lock`, `memory/writers.d/`,
  `memory/authorization-epoch.{json,lock}`. Remove them by hand after the
  new build runs well. `memory/news.db`, `memory/news-fetcher.log` and
  `memory/session_index.db` stay on disk; no code writes them
  (`session_index.db` is still read for usage labels; 2026-12-10,
  round 11: not any more, see "Install round 11").
- The notch widget's news feed folder is no longer written.
  `tools/syncthing/setup.sh` (vault sync) still creates the news feed
  folder (2026-12-09, round 10: it no longer does; see "Remove round 10
  settings").

### Remove round 7 settings (2026-12-08)

The dashboard chat was removed (ADR-052, seventh round). No job changes:
the `nucleus-dashboard` job stays and keeps its unit.

- In `.env`, delete `NUCLEUS_PERSONA_CHAT` (and any
  `NUCLEUS_PERSONA_CHAT_<CONTEXT>`); nothing uses it, and it loads with one
  warning until it is removed. No `nucleus.toml` key belonged only to the
  chat.
- After the install restarts the dashboard, the tmux session `nucleus-chat`
  (one window per chat session) has no owner. List it with `tmux ls` and
  close it with `tmux kill-session -t nucleus-chat`.
- `nucleus instance check` has no `--dashboard-chat` flag any more; a
  script of yours that passes it must drop it.
- Files that stay: `memory/chat.db` stays on disk and in the backups;
  no Nucleus feature writes it, and usage accounting still reads its
  session labels (2026-12-10, round 11: not any more; see "Install
  round 11"). The scheduled backup opens it for its copy and may fold
  a leftover WAL file into it; the data does not change.
  The chat's diary (`memory/diaries/chat/`) stays and the diary page
  shows it (2026-12-09: the diary page was removed; the files stay). `memory/compaction/chat.lock` exists only if the dashboard
  stopped during a compaction; `tools/restart-bots.sh` ignores it once
  its process is gone, and it can be moved to the Trash.

### Remove round 8 jobs and settings (2026-12-08)

The Blocked list (ADR-046), its daily message and its dashboard page were
removed (ADR-052, eighth round). Off-site backup problems and session
start problems are now reported once, when they happen.

- Unload and remove the `needs-you-tick` job. On the Mac, preview with
  `./tools/launchd/install.sh --dry-run --remove-job needs-you-tick`, then
  run it without `--dry-run` (launchd label `dev.nucleus.needs-you-tick`,
  or your `NUCLEUS_LAUNCHD_PREFIX`); a full `install.sh` run also lists it,
  because its template is gone. On Linux, preview with
  `./tools/systemd/install.sh --dry-run --remove-job needs-you-tick`, then
  run it without `--dry-run`: it disables and stops the job's timer and
  service under this instance's unit prefix (`nucleus-needs-you-tick` for
  the default prefix), deletes both unit files and reloads the user
  manager. With a custom `NUCLEUS_LAUNCHD_PREFIX`, either installer reads
  the names from the checkout's `nucleus` binary and stops when there is
  none: build first (`cargo build --release -p nucleus`) or set
  `NUCLEUS_BIN` to the installed binary, then run the cleanup. If the
  Linux installer refuses a unit as unowned (an older installer wrote it
  without the ownership marker; the error line names one file), decide
  each of the job's two units on its own by reading it, with the steps
  for the service watch at the start of "Remove features retired by
  ADR-052" (print the unit, check every item, then stop, disable without
  reload and delete only a unit that passed, and reload once at the end).
  For the default prefix the units are `nucleus-needs-you-tick.timer` and
  `nucleus-needs-you-tick.service`.
- In `nucleus.toml`, delete `[needs_you]` and `[needs_you.texts]`; the
  section loads with one warning until it is removed.
- `nucleus needs-you` is gone; a script of yours that runs it must drop
  it. `nucleus backup offsite report` still prints the open off-site
  items.
- Files that stay: `memory/needs-you.log` stays on disk and no Nucleus
  code writes it. On the Mac the log rotation (`memory/*.log`,
  `tools/newsyslog/nucleus.conf.example`) may still rotate it: a file over
  1 MiB is moved once to `needs-you.log.0` and an empty one is left. The
  file and its archives (`needs-you.log.*`) can be moved to the Trash. The messages the list already queued
  stay in the WhatsApp outbound queue, and its watermark rows stay in the
  chore state store.

### Remove round 9 settings and files (2026-12-09)

The dashboard's operator access page (`/operator`) and its unlock, the
`nucleus operator-auth` command and the diary page (`/diary`) were removed
(ADR-052, ninth round). No job or unit changes: the `nucleus-dashboard` job
stays and keeps its unit. Round 9 deletes no diary file: the diaries
under `memory/diaries/` are still written, and the distiller still
deletes a day older than today that holds only routine entries, as
before. (2026-12-20: round 15 removed the distiller; no code deletes a
diary file any more.)

Follow the steps in this order. The old dashboard keeps running and
reading the unlock's files until the new one is installed, so nothing is
deleted before the new dashboard answers.

1. **Note the settings.** In `nucleus.toml`, note what `[operator_auth]`
   names:
   - `passkey_file`: missing, empty or blank: the default
     `~/.config/nucleus/operator-passkeys`.
   - `totp_secret_file`: missing: the default
     `~/.config/nucleus/operator-totp`. Empty or blank is not replaced by
     the default: there is no code secret and no `.tmp` to check, and the
     device key and epoch of step 4 are in the folder the dashboard runs
     in (the workspace root).
   - `passkey_origin`, if it is set (step 5).

   `~/` is expanded; a relative path is relative to the workspace root.
2. **Install the new code.** Build and install the new binary
   (`./tools/build.sh`), then rebuild the web app: the dashboard serves
   `nucleus-dashboard/web/dist` from disk, and the old bundle still shows
   Diary and Operator access, calls the removed APIs and asks for the
   unlock on a document. `build.sh` does not build it. At its end,
   `build.sh` restarts a loaded or active dashboard job, so until the
   restart below the new binary can serve the old bundle, and an open tab
   can stop at the old unlock prompt when it opens a document: reload
   every tab opened before that restart once it is done. Before the
   reload, submit or copy any text typed into an open form (such as Home's
   "File task" form): a reload drops it.

   ```sh
   (cd nucleus-dashboard/web && npm install && npm run build)
   ```

   If `NUCLEUS_DASHBOARD_WEB_DIST` is set (in `.env` or in the job's
   environment), the dashboard serves that folder instead: copy the new
   bundle into it, `cp -R nucleus-dashboard/web/dist/. <that folder>/`.

   Then restart the dashboard job, under the name the install script gave
   it. Its prefix is `NUCLEUS_LAUNCHD_PREFIX` read as
   `tools/launchd/install.sh` and `tools/systemd/install.sh` read it: the
   workspace `.env` is loaded over the shell's environment, and unset means
   `dev.nucleus`. From the workspace root:

   ```sh
   prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
   # Mac:
   launchctl kickstart -k "gui/$(id -u)/$prefix.nucleus-dashboard"
   # Linux: nucleus-dashboard.service, or for another prefix that prefix
   # with . as -, then -dashboard.service
   unit=nucleus; [ "$prefix" = dev.nucleus ] || unit="$(printf %s "$prefix" | tr . -)"
   systemctl --user restart "$unit-dashboard.service"
   ```

   The new binary starts with the `[operator_auth]` section still in
   `nucleus.toml`: it ignores it with one warning line (`warning: ignoring
   the removed [operator_auth] section in nucleus.toml`).
3. **Check the new dashboard.** `curl -s
   http://127.0.0.1:<port>/diary/api/recent` (`<port>` is `[ports]
   nucleus_dashboard`) prints `{"error":"no such API route:
   /diary/api/recent"}`, and a reloaded dashboard tab shows neither Diary
   nor Operator access. If not, stop here: the unlock's files are still in
   place for the old dashboard.
4. **Delete the files the unlock wrote.** Nothing reads them any more, and
   some of them are secrets: the one-time code's secret, the passkeys'
   public keys and the device cookie key. A worker's sandbox
   (`runner_secret_dirs` in `core/src/tasks.rs`) still hides
   `~/.config/nucleus`, but it no longer reads `[operator_auth]`, so a
   secret or passkey file that `totp_secret_file` or `passkey_file` placed
   outside that folder is no longer hidden from a worker.

   First, while the code secret is still there, check its temporary file:
   the secret's name with its extension replaced by `.tmp` (`.tmp` added
   when it has none: `operator-totp.tmp` for the default). The old writer
   wrote 32 characters of A-Z and 2-7 and a newline to it, mode 600, then
   renamed it over the secret; a file left there is from an interrupted
   write. This prints `leftover` only when the secret file exists and the
   `.tmp` is a regular file of mode 600, exactly one line of exactly 32
   such characters, and not older than the secret:

   ```sh
   s=<totp_secret_file>; t=<the .tmp file>
   [ -f "$s" ] && [ -f "$t" ] && [ ! -L "$t" ] \
     && [ "$(stat -c %a "$t" 2>/dev/null || stat -f %Lp "$t")" = 600 ] \
     && [ "$(wc -c < "$t")" -eq 33 ] \
     && head -n 1 "$t" | LC_ALL=C grep -qxE '[A-Z2-7]{32}' \
     && ! [ "$t" -ot "$s" ] && echo leftover
   ```

   The check reads only the name, mode, size, content form and age, so it
   cannot prove where the file came from: a file of the same name and
   form made by another program also prints `leftover`. Delete the file
   only when you know that no other program on the machine writes a file
   of that name in that folder; when you are not sure, keep it. Keeping it
   is harmless: after this round nothing in Nucleus reads it.

   Delete the `.tmp` only when it prints `leftover` and you know that no
   other program writes that name there. Otherwise (the secret file is
   already missing, a check fails, or you are not sure) keep it; remove
   it by hand only when you know it is the unlock's.

   Then, for each file below, check that it exists (`ls -la <file>`) and
   delete it, or move it to the Trash:
   - the code secret: `<totp_secret_file>`, and next to it
     `<totp_secret_file>.used`, `<totp_secret_file>.locked` and
     `<totp_secret_file>.state`;
   - in the code secret's folder: `dashboard-device-key`,
     `dashboard-device-epoch`, and any leftover
     `.dashboard-device-key.<number>.tmp` or
     `.dashboard-device-epoch.<number>.tmp`;
   - the passkeys: `<passkey_file>`, and next to it `<passkey_file>.lock`
     and `<passkey_file>.tmp`.

   Keep `~/.config/nucleus` itself: other settings and secrets live there.
5. **Delete the settings.** In `nucleus.toml`, delete the
   `[operator_auth]` section. The running dashboard already ignores it, so
   this needs no restart; the warning line is gone at its next start. If
   an old `[approvals.dashboard]` section is still there, delete it too; do
   not move it anywhere.

   If the noted `passkey_origin` named a dashboard address whose host is
   neither the public URL's (`NUCLEUS_PUBLIC_URL`) nor a loopback host, no
   `[[dashboard.local_pages]]` live page may use that address. The
   dashboard counts as its own the public URL, the loopback addresses and
   the `Host` a request arrives with, and refuses a live page on the same
   host as any of them, at any port or scheme; it no longer knows the
   passkey origin. A request whose `Host` carries another host name
   (another address, or a proxy that rewrites the host name) would list a
   page at the old `passkey_origin` address as available and allow that
   origin in `frame-src`. A page at the request's own host name is still
   refused, at any port (ADR-053, "Behind a reverse proxy").

Also:

- `nucleus operator-auth` is gone; a script of yours that runs it must
  drop it. Every browser that had unlocked the dashboard keeps its old
  cookies until they expire; the dashboard ignores them.
- The dashboard is reachable without a sign-in by any browser that can
  reach it, so keep it on the tailnet only (ADR-015).

### Remove round 10 settings (2026-12-09)

Parts that no code used were removed (ADR-052, tenth round). No job or
unit changes.

- In `nucleus.toml`, delete the `[distiller]` section with everything
  under it (`cron`, or the older `model`). No code read it; the
  distiller ran on its job's schedule (round 15 removed it). A file that still has the
  section, even an empty one, loads with one warning line (`warning:
  ignoring the removed [distiller] section in nucleus.toml`) until it is
  removed. `[gmail] metabolism_cron` and
  `killlist_auto_promote_threshold` stay: the inbox sweep reads them.
  (2026-12-10: round 14 removed the inbox sweep and the whole `[gmail]`
  section; see "Install round 14".)
- A `[home] widgets` entry with `id = "system-lines"` is refused as an
  unknown widget id, as it was refused before as reserved; nothing
  changes for a file that loads today.
- `tools/syncthing/setup.sh` no longer shares the news feed folder and
  has no `--feed-dir` option. A `nucleus-news-feed` share it made before
  stays until you remove it in the Syncthing GUI; nothing writes it, and
  removing the share keeps the files.
- The status page has no "recent" tile. Until the web app is rebuilt (as
  in step 2 of round 9), an old bundle shows that tile without data.

Then put the new code in place. Until then the running dashboard still
serves the removed status route.

1. **Install the new code.** Build and install the new binary
   (`./tools/build.sh`), then rebuild the web app:

   ```sh
   (cd nucleus-dashboard/web && npm install && npm run build)
   ```

   If `NUCLEUS_DASHBOARD_WEB_DIST` is set, copy the new bundle into that
   folder, as in step 2 of round 9.
2. **Restart the dashboard job.** `build.sh` restarts a loaded or active
   dashboard job, but before the web app is rebuilt. Restart it again,
   with the commands of step 2 of round 9. Run only the block for your
   machine, from the workspace root. Each block works in bash and in zsh.

   On a Mac (launchd):

   ```sh
   prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
   launchctl kickstart -k "gui/$(id -u)/$prefix.nucleus-dashboard"
   ```

   On Linux (systemd user service). The unit is
   `nucleus-dashboard.service`, or for another prefix that prefix with `.`
   as `-`, then `-dashboard.service`:

   ```sh
   prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
   unit=nucleus; [ "$prefix" = dev.nucleus ] || unit="$(printf %s "$prefix" | tr . -)"
   systemctl --user restart "$unit-dashboard.service"
   ```
3. **Check the removed route.** The dashboard needs a moment after the
   restart before it listens, so the check waits for it:

   ```sh
   command curl -q -s --noproxy '*' --max-time 3 --retry 10 --retry-connrefused --retry-delay 1 http://127.0.0.1:8092/api/dashboard/glances
   ```

   It prints `{"error":"no such API route: /api/dashboard/glances"}`.
   8092 is the port in `nucleus.toml.example`; if `[ports]
   nucleus_dashboard` names another port, use that one. If it prints
   `{}`, the old binary still runs: repeat steps 1 and 2. If it prints
   nothing after about 45 seconds, the dashboard is not answering: look
   at its job's log (`memory/nucleus-dashboard.log`) and run step 2 again.

   Then reload every dashboard tab opened before the restart.
4. **The WhatsApp bot needs no restart.** `build.sh` does not restart it;
   it runs the code it loaded at its start. Round 10 changes only comments
   and tests under `messaging/whatsapp/src`, so the code it runs is the
   same as at the end of round 9.

### Install round 11 (2026-12-10)

Parts the operator does not use were removed (ADR-052, eleventh round),
and the Home calendar can read a delivered file (ADR-054). No job or unit
changes. Do the steps below on each install, from the workspace root.

- These commands are gone: `nucleus home calendar`, `nucleus home study`,
  `nucleus home vault`, `nucleus sandbox doctor`, `nucleus needs-me
  reminder-fired` and `nucleus needs-me reminder-fired-batch`. Each now
  ends with the usual unknown-command answer. `nucleus home attention`
  is unchanged.
- In `.env`, delete `NUCLEUS_CONTAINERS_PUBLIC_URL`; nothing reads it.
- `tools/cloudflared/` and `tools/netwatch/` are gone, and
  `tools/cloudflared/*.yaml` is no longer ignored by Git. If your checkout
  still has such a `.yaml` file, move it out of the checkout so that it
  is never committed.
- The `needs-me` program on the homelab need not be installed again for
  this round: nothing sends it the two removed commands.

1. **Install the new code.** Build and install the new binary, then
   rebuild the web app (the Home calendar tile changed):

   ```sh
   ./tools/build.sh
   (cd nucleus-dashboard/web && npm install && npm run build)
   ```

   If `NUCLEUS_DASHBOARD_WEB_DIST` is set, copy the new bundle into that
   folder, as in step 2 of round 9.
2. **Restart the dashboard job.** `build.sh` restarts a loaded or active
   dashboard job, but before the web app is rebuilt. Restart it again.
   Run only the block for your machine. Each block works in bash and in
   zsh.

   On a Mac (launchd):

   ```sh
   prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
   launchctl kickstart -k "gui/$(id -u)/$prefix.nucleus-dashboard"
   ```

   On Linux (systemd user service). The unit is
   `nucleus-dashboard.service`, or for another prefix that prefix with `.`
   as `-`, then `-dashboard.service`:

   ```sh
   prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
   unit=nucleus; [ "$prefix" = dev.nucleus ] || unit="$(printf %s "$prefix" | tr . -)"
   systemctl --user restart "$unit-dashboard.service"
   ```
3. **The WhatsApp bot needs no restart.** Round 11 changes nothing under
   `messaging/whatsapp` (`git diff --stat 40c9f04a HEAD --
   messaging/whatsapp` prints nothing), so the code it runs is the same
   as at the end of round 10.
4. **Check the dashboard.** Do not go on to step 5 until this check
   passes. (2026-12-10: on a build with round 14, the Usage page's
   status route answers `404` and this check fails on that line; use the
   check in step 5 of "Install round 14" instead.) The dashboard needs a moment after the restart before it
   listens, so the check waits for it. Run the block from the workspace
   root; it works in bash and in zsh:

   ```sh
   (
     port=8092
     cal="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; case "$NUCLEUS_HOME_CALENDAR_FILE$NUCLEUS_HOME_CALENDAR_APP" in *[![:space:]]*) echo 200 ;; *) echo 503 ;; esac')"
     get() { command curl -q -s --noproxy '*' --max-time 3 --retry 10 --retry-connrefused --retry-delay 1 "$@"; }
     ok=yes
     report() {
       if [ "$4" = 0 ]; then echo "$1 $2 (expected $3)"; else echo "$1 $2 (expected $3; curl exit status $4)"; ok=no; fi
       [ "$1" = "$3" ] || ok=no
     }
     for check in "$cal /api/home/calendar?date=$(date +%F)&period=week" "200 /usage/api/status"; do
       want="${check%% *}"
       route="${check#* }"
       code="$(get -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port$route")"; rc=$?
       report "$code" "$route" "$want" "$rc"
     done
     layout="$(get -w ' %{http_code}' "http://127.0.0.1:$port/api/home/layout")"; rc=$?
     code="${layout##* }"
     report "$code" /api/home/layout 200 "$rc"
     if [ "$code" = 200 ] && [ "$rc" = 0 ]; then
       if printf '%s\n' "$layout" | grep -qF '"notes":['; then
         echo "new build: the Home layout has the notes field"
       else
         echo "not the new build: the Home layout has no notes field"
         ok=no
       fi
     fi
     [ "$ok" = yes ] || { echo "CHECK FAILED: do not do step 5. Run steps 1 and 2 again, then this check; if it fails again, read memory/nucleus-dashboard.log."; exit 1; }
     echo "Check passed: go on with step 5."
   )
   ```

   It prints the HTTP code of the Home page's calendar route and of the
   Usage page's status route, each with the code it expects. The
   calendar route answers `200` when `.env` sets
   `NUCLEUS_HOME_CALENDAR_FILE` or `NUCLEUS_HOME_CALENDAR_APP`, and `503`
   when it sets neither: that is the answer without a calendar source.
   A value of only spaces counts as unset, as it does for the dashboard.
   The status route answers `200`.

   Both routes also answer in the round 10 build, so the block checks the
   build as well. Since this round the Home layout route
   (`/api/home/layout`) answers `200` with a `notes` field (ADR-054); the
   round 10 build has no such field. The block prints the layout route's
   code too, and looks for the field only in a `200` answer. This proves that the dashboard answering
   on the port runs a build that has this round's calendar change. It
   does not prove that the build has every commit of this round, that the
   web app was rebuilt, or which `nucleus` binary the commands use.

   The block ends with `Check passed: go on with step 5.` and exit code 0
   only when every line is as expected. Otherwise it ends with a line
   that starts with `CHECK FAILED` and exit code 1. A code of `000` means
   the dashboard did not answer, even after ten more tries a second
   apart. A line that ends with `curl exit status` and a number means
   the request failed or the answer broke off; that line fails the
   check even when its code is as expected. A missing `notes` field with
   codes that are as expected means the old dashboard still runs. curl also tries a `500` or `503` answer
   again, so the calendar line takes about 10 seconds on an install
   without a calendar source. 8092 is the port in
   `nucleus.toml.example`; if `[ports] nucleus_dashboard` names another
   port, set `port` to that one. After the check passes, reload every
   dashboard tab opened before the restart.
5. **Keep a copy, then delete the frozen stores.** After the check
   passes, nothing reads `memory/reminders.db`, `memory/session_index.db`
   or `memory/chat.db` any more. The scheduled backup has them only in
   the snapshots taken before the delete, and its retention removes
   those snapshots in time. So the block below first copies each file
   into a new folder `~/nucleus-retired-stores/round-11-<date>-<time>/`,
   then checks each copy, and deletes the three files with their journal
   files only when every copy passed and you confirm. Before the delete
   it lists the files it will delete and the copy folder, and asks
   `Delete these files? [y/N]`. It reads the answer from the terminal
   (`/dev/tty`) and deletes only on `y` or `yes`; any other answer
   deletes nothing, keeps the copies and ends with exit code 1. The
   block asks this itself, so it asks in any terminal. Without a
   terminal to ask in (for example in a script run by a service), it
   deletes nothing. Run it from the workspace root; it works in bash and in zsh:

   ```sh
   (
     command -v sqlite3 >/dev/null || { echo "STOPPED: sqlite3 is not installed. Install it, then run this step again. Nothing was copied or deleted."; exit 1; }
     backup_check() {
       min="$(date +%M)"; m=$(( ${min#0} % 15 ))
       if [ "$m" -ge 12 ] || [ "$m" = 0 ]; then echo "STOPPED: the backup job wakes at :00, :15, :30 and :45, and that is less than 3 minutes away or less than 1 minute ago. Run this step again in a few minutes. $1"; exit 1; fi
       if pgrep -f '[n]ucleus backup run' >/dev/null; then echo "STOPPED: a backup is running. Wait until it ends, then run this step again. $1"; exit 1; fi
     }
     backup_check "Nothing was copied or deleted."
     orphans=""
     for db in reminders session_index chat; do
       [ -f "memory/$db.db" ] && continue
       for f in "memory/$db.db-wal" "memory/$db.db-shm"; do [ ! -e "$f" ] || orphans="$orphans $f"; done
     done
     [ -z "$orphans" ] || { echo "STOPPED: these journal files have no database file next to them and can hold data that no copy has:$orphans. Nothing was copied or deleted."; exit 1; }
     dest="$HOME/nucleus-retired-stores/round-11-$(date +%Y%m%d-%H%M%S)"
     mkdir -p "$dest" || exit 1
     for db in reminders session_index chat; do
       if [ ! -f "memory/$db.db" ]; then echo "memory/$db.db: not present, skipped"; continue; fi
       sqlite3 "memory/$db.db" ".backup '$dest/$db.db'" &&
         [ "$(sqlite3 "$dest/$db.db" 'PRAGMA quick_check')" = ok ] ||
         { echo "STOPPED: the copy of memory/$db.db failed or did not pass its check. Nothing was deleted."; exit 1; }
       echo "memory/$db.db: copied to $dest/$db.db, quick_check ok"
     done
     if rmdir "$dest" 2>/dev/null; then echo "Done: none of the three files was present. Nothing was deleted."; exit 0; fi
     echo "The copies are in $dest. These files will be deleted:"
     for db in reminders session_index chat; do
       for f in "memory/$db.db" "memory/$db.db-wal" "memory/$db.db-shm"; do [ ! -e "$f" ] || echo "  $f"; done
     done
     printf 'Delete these files? [y/N] '
     read -r answer </dev/tty || answer=""
     case "$answer" in
       y|yes) ;;
       *) echo "Nothing was deleted; the copies are in $dest."; exit 1 ;;
     esac
     backup_check "Nothing was deleted; the copies are in $dest."
     for db in reminders session_index chat; do
       rm -f "memory/$db.db" "memory/$db.db-wal" "memory/$db.db-shm"
     done
     left=""
     for db in reminders session_index chat; do
       for f in "memory/$db.db" "memory/$db.db-wal" "memory/$db.db-shm"; do [ ! -e "$f" ] || left="$left $f"; done
     done
     [ -z "$left" ] || { echo "FAILED: these files could not be deleted and are still there:$left. The copies are in $dest."; exit 1; }
     echo "Done: the files are deleted; the copies are in $dest."
   )
   ```

   - The copy uses SQLite's online backup (`.backup`), which reads one
     consistent state of the database even while another process reads
     it. `PRAGMA quick_check` must answer `ok` for every copy. A store
     whose database file and journal files (`-wal`, `-shm`) are all
     missing on this install is skipped. When a copy fails, the block
     stops before it deletes anything, and the files stay.
   - When a database file is missing but its `-wal` or `-shm` file is
     there (for example after an earlier cleanup that was cut short), the
     block stops at the start with a `STOPPED:` line that names those
     files, and copies and deletes nothing. A `-wal` file can hold rows
     that are in no copy. Move those files out of `memory/` into a folder
     of your own and keep them, then run the step again.
   - After the delete, the block checks that none of the files is left.
     When one is (for example because `memory/` does not allow the
     delete), it prints a `FAILED:` line that names the files and the
     copy folder, and ends with exit code 1. The copies stay.
   - It needs the `sqlite3` command. macOS includes it; on Linux, install
     your distribution's `sqlite3` package. Without it the block stops
     before it copies or deletes anything.
   - The block must not delete while a backup runs: a backup that has
     listed a file which is then deleted records a failed copy and sends
     an alert. The backup job wakes every 15 minutes (at :00, :15, :30
     and :45), backs up when `[backup] cron` in `nucleus.toml` is due
     (default 05:30), and runs a missed slot at the next wake. So the
     block checks twice, at the start and again right before the delete.
     Each time it stops with a `STOPPED:` line when a `nucleus backup
     run` process is running, or when the clock is less than 3 minutes
     before a wake or less than 1 minute after one (the service manager
     may start the job up to a minute late). A stop before the delete
     keeps the copies. A backup that you start by hand does not follow
     the wake times: only the process check catches it, and only when it
     runs at the moment of a check. Do not start one while the block
     runs.
   - The backup never deletes the copies. The folder is outside the
     workspace and outside the default `[backup] paths`, so the backup
     does not read it, and the backup's retention removes only old
     snapshots in its repository; `tools/build.sh` prunes only
     `memory/backups/pre-install-*`. Keep the folder as long as you may
     want these labels or reminders. To have it in every later snapshot
     as well, add `"~/nucleus-retired-stores"` to `[backup] paths` in
     `nucleus.toml`.

   On the Usage page, older sessions that only these files named may show
   without a label once `memory/usage.db` is built again; the labels it
   holds now stay. (2026-12-10: round 14 removed the Usage page and the
   usage accounting; nothing builds `memory/usage.db` any more.)

### Install round 14 (2026-12-10)

Round 14 removed two parts (ADR-052, round 14, and its second part):

- The inbox sweep: the `gmail-metabolism` job, `nucleus
  gmail-metabolism` with its kill-list commands, the `[gmail]` settings
  and the `.env` keys `NUCLEUS_GMAIL_ACCOUNT` and `NUCLEUS_PERSONA_GMAIL`.
- The dashboard's Usage page and Status page with their routes, and the
  usage accounting behind the Usage page: `nucleus usage`, the `[usage]`
  settings, the `usage_guard` key of `[[models.provider]]` and the status
  line of the sessions Nucleus starts.

The terminal session runs the steps below once on each machine (a Mac
with launchd, Linux with systemd), in this order, from the workspace
root. Each block works in bash and in zsh. No step deletes a data file.

1. **Stop and remove the inbox-sweep job.** This step comes before the
   install (step 3): on Linux, `tools/build.sh` ends with the job check
   (`tools/systemd/check.sh`), which fails while the inbox-sweep units
   are installed with their timer disabled or with a failed last sweep,
   so the install would stop there every time. The removal uses only
   this checkout's job installer, which this round does not change, and
   the binary installed now (the build before this round); it does not
   need the new binary. Run only the block for your
   machine. Each block hands the job to the job installer
   (`--remove-job gmail-metabolism`), which checks the files and the
   loaded job before it stops or deletes anything. To see first what it
   would do, run the installer's command with `--dry-run` added. On a
   machine that never had the job, the installer prints `already
   removed:` and the job's name, and the block ends with `Done:`.

   On a Mac (launchd). The job's label is `<prefix>.gmail-metabolism`,
   and its plist is `~/Library/LaunchAgents/<prefix>.gmail-metabolism.plist`
   (`<prefix>` is `NUCLEUS_LAUNCHD_PREFIX` from `.env`, default
   `dev.nucleus`):

   ```sh
   (
     prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
     plist="$HOME/Library/LaunchAgents/$prefix.gmail-metabolism.plist"
     had=no; if [ -e "$plist" ] || [ -L "$plist" ]; then had=yes; fi
     ./tools/launchd/install.sh --remove-job gmail-metabolism; rc=$?
     if [ "$rc" = 0 ]; then echo "Done: the inbox-sweep job is stopped and its plist deleted, or it was not there."; exit 0; fi
     if [ -e "$plist" ] || [ -L "$plist" ]; then
       echo "FAILED: the installer ended with exit status $rc and did not delete the plist $plist (or put it back after a failed step). Read its lines above, run the check in step 2 to see whether the job is still loaded, then run this step again."
     elif [ "$had" = yes ]; then
       echo "FAILED: the installer deleted the plist $plist, then ended with exit status $rc. Read its lines above, then run the check in step 2: it shows whether the job is still loaded."
     else
       echo "FAILED: the installer ended with exit status $rc; there was no plist $plist to delete. Read its lines above, then run this step again."
     fi
     exit 1
   )
   ```

   The installer stops nothing and deletes nothing, and the block ends
   with `FAILED:`, when the plist does not carry this instance's
   ownership marker, when a job of that label is loaded but the plist is
   missing, or when the loaded job does not come from that plist (`loaded
   job … does not identify …`). It deletes the plist only after the job
   stopped. When the stop fails, the plist stays; when a later step
   fails, the installer puts the plist back and loads the job again if
   it was loaded. After a failure the block says whether the plist is
   still there or was deleted.

   On Linux (systemd user units). The units are
   `nucleus-gmail-metabolism.timer` and `nucleus-gmail-metabolism.service`,
   or for another prefix that prefix with `.` as `-` in place of
   `nucleus`, in `${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/`:

   ```sh
   (
     prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
     unit=nucleus; [ "$prefix" = dev.nucleus ] || unit="$(printf %s "$prefix" | tr . -)"
     dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
     timer="$dir/$unit-gmail-metabolism.timer"
     service="$dir/$unit-gmail-metabolism.service"
     t0=no; if [ -e "$timer" ] || [ -L "$timer" ]; then t0=yes; fi
     s0=no; if [ -e "$service" ] || [ -L "$service" ]; then s0=yes; fi
     ./tools/systemd/install.sh --remove-job gmail-metabolism; rc=$?
     if [ "$rc" = 0 ]; then echo "Done: the inbox-sweep units are stopped and their files deleted, or they were not there."; exit 0; fi
     gone="" left=""
     if [ -e "$timer" ] || [ -L "$timer" ]; then left="$left $timer"; elif [ "$t0" = yes ]; then gone="$gone $timer"; fi
     if [ -e "$service" ] || [ -L "$service" ]; then left="$left $service"; elif [ "$s0" = yes ]; then gone="$gone $service"; fi
     if [ -z "$gone" ]; then
       echo "FAILED: the installer ended with exit status $rc and deleted no unit file of the inbox-sweep job${left:+ (still there:$left)}. Read its lines above, then run this step again."
     elif [ -n "$left" ]; then
       echo "FAILED: the installer ended with exit status $rc after it removed part of the inbox-sweep job. Deleted:$gone. Still there:$left. Read its lines above, then run this step again: it removes what is left."
     else
       echo "FAILED: the installer deleted the inbox-sweep unit files$gone, then ended with exit status $rc: the reload of the user manager failed. Run systemctl --user daemon-reload (or this step again), then the check in step 2."
     fi
     exit 1
   )
   ```

   The installer stops nothing and deletes nothing, and the block ends
   with `FAILED:`, when a unit file does not carry this instance's
   ownership marker, when the user manager has a unit of that name loaded
   from another file, or when a unit still runs without its file. It
   stops and disables the timer, then the service, and deletes each
   file only after its unit stopped; when a stop fails, it ends with an
   error and that unit's file stays, while the timer's file may already
   be deleted. Then it reloads the user manager. After a failure the
   block compares the two files with what was there before and says
   what was done: no unit file deleted; part of the job removed, with
   the files deleted and the files still there (running the step again
   removes the rest); or both files deleted and the reload of the user
   manager failed, with the command to run (`systemctl --user
   daemon-reload`, or this step again).

   With a custom `NUCLEUS_LAUNCHD_PREFIX`, either installer reads the
   names from the installed `target/release/nucleus`; the build before
   this round gives the same names as the new one. If the
   installer refuses a file as unowned (an older installer wrote it
   without the ownership marker), it changed nothing: decide by reading
   the file, as for the service watch at the start of "Remove features
   retired by ADR-052", not by a script. If a sweep was running when the
   job stopped, its tmux session may be left: `tmux kill-session -t
   '=nucleus-gmail'` closes it. The `=` makes tmux accept only a session
   of exactly that name, never another session whose name starts with
   it (such as `nucleus-gmail-notes`); keep the quotes, which zsh needs
   for a word that starts with `=`. When there is no such session, tmux
   answers `can't find session`.
2. **Check that the job is gone.** On a Mac:

   ```sh
   (
     prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
     label="$prefix.gmail-metabolism"
     plist="$HOME/Library/LaunchAgents/$label.plist"
     ok=yes
     launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; rc=$?
     case "$rc" in
       113) echo "not loaded: $label" ;;
       0) echo "still loaded: $label"; ok=no ;;
       *) echo "launchctl print ended with exit status $rc: the state of $label is not known"; ok=no ;;
     esac
     if [ -e "$plist" ] || [ -L "$plist" ]; then echo "still there: $plist"; ok=no; else echo "no file: $plist"; fi
     [ "$ok" = yes ] || { echo "CHECK FAILED: the inbox-sweep job is not gone. Run step 1 again and read its lines."; exit 1; }
     echo "Check passed: the inbox-sweep job is gone."
   )
   ```

   On Linux:

   ```sh
   (
     prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
     unit=nucleus; [ "$prefix" = dev.nucleus ] || unit="$(printf %s "$prefix" | tr . -)"
     dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
     ok=yes
     for u in "$unit-gmail-metabolism.timer" "$unit-gmail-metabolism.service"; do
       load="$(systemctl --user show "$u" -p LoadState --value 2>&1)"; rc=$?
       active="$(systemctl --user show "$u" -p ActiveState --value 2>&1)" || rc=$?
       if [ "$rc" != 0 ]; then echo "systemctl --user show $u failed (exit status $rc): $load $active"; ok=no
       elif [ "$load" = not-found ] && { [ "$active" = inactive ] || [ "$active" = failed ]; }; then echo "not loaded: $u"
       else echo "still known to the user manager: $u (LoadState=$load, ActiveState=$active)"; ok=no; fi
       if [ -e "$dir/$u" ] || [ -L "$dir/$u" ]; then echo "still there: $dir/$u"; ok=no; fi
     done
     [ "$ok" = yes ] || { echo "CHECK FAILED: the inbox-sweep units are not gone. Run step 1 again and read its lines."; exit 1; }
     echo "Check passed: the inbox-sweep units are gone."
   )
   ```

   Each block ends with `Check passed:` and exit code 0 only when the
   service manager no longer knows the job and its files are gone;
   otherwise it names what is left, ends with `CHECK FAILED:` and exit
   code 1. A `launchctl` or `systemctl` command that fails (for example
   `Failed to connect to bus`) fails the check too: it does not count as
   a job that is gone.
3. **Install the new code.** Do this only after the check in step 2
   passed. Build and install the new binary, then rebuild the web app
   (the Usage and Status pages left it):

   ```sh
   (
     ./tools/build.sh || { rc=$?; echo "FAILED: the binary install (./tools/build.sh) ended with exit status $rc. The web app was not rebuilt. Read the lines above, fix the cause, then run this step again."; exit 1; }
     cd nucleus-dashboard/web || { echo "FAILED: there is no folder nucleus-dashboard/web: run this block from the workspace root."; exit 1; }
     npm install || { rc=$?; echo "FAILED: npm install ended with exit status $rc. The binary is installed; the web app was not rebuilt. Run this step again."; exit 1; }
     npm run build || { rc=$?; echo "FAILED: the web build (npm run build) ended with exit status $rc. The binary is installed; the web app is not rebuilt. Run this step again."; exit 1; }
     echo "Done: the new binary is installed and the web app is rebuilt."
   )
   ```

   Each part runs only when the part before it succeeded. The block ends
   with `Done:` and exit code 0, or with one line that starts with
   `FAILED:`, names the part that failed, and exit code 1. Do not go on
   with step 4 after a `FAILED:` line.

   If `NUCLEUS_DASHBOARD_WEB_DIST` is set (in `.env` or in the dashboard
   job's environment), the dashboard serves that folder instead: after
   the block ends with `Done:`, copy the new bundle into it,
   `cp -R nucleus-dashboard/web/dist/. <that folder>/`. The check in step
   5 fails when the dashboard still serves the old bundle.
4. **Restart the dashboard job.** `build.sh` restarts a loaded or active
   dashboard job, but before the web app is rebuilt. Restart it again.
   Run only the block for your machine.

   On a Mac (launchd):

   ```sh
   prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
   launchctl kickstart -k "gui/$(id -u)/$prefix.nucleus-dashboard"
   ```

   On Linux (systemd user service). The unit is
   `nucleus-dashboard.service`, or for another prefix that prefix with `.`
   as `-`, then `-dashboard.service`:

   ```sh
   prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
   unit=nucleus; [ "$prefix" = dev.nucleus ] || unit="$(printf %s "$prefix" | tr . -)"
   systemctl --user restart "$unit-dashboard.service"
   ```
5. **Check the dashboard.** The dashboard needs a moment after the
   restart before it listens, so the check waits for it. Run the block
   from the workspace root; it works in bash and in zsh:

   ```sh
   (
     port=8092
     get() { command curl -q -s --noproxy '*' --max-time 3 --retry 10 --retry-connrefused --retry-delay 1 "$@"; }
     ok=yes
     for check in "404 /usage/api/status" "404 /api/dashboard/health" "200 /api/health" "200 /api/home/layout"; do
       want="${check%% *}"
       route="${check#* }"
       answer="$(get -w ' %{http_code}' "http://127.0.0.1:$port$route")"; rc=$?
       code="${answer##* }"
       if [ "$rc" = 0 ]; then echo "$code $route (expected $want)"; else echo "$code $route (expected $want; curl exit status $rc)"; ok=no; fi
       [ "$code" = "$want" ] || ok=no
       if [ "$want" = 404 ] && [ "$code" = 404 ] && ! printf '%s\n' "$answer" | grep -qF "\"error\":\"no such API route: $route\""; then
         echo "  not the dashboard's JSON 404 for $route"
         ok=no
       fi
     done
     page="$(get -w ' %{http_code}' "http://127.0.0.1:$port/")"; rc=$?
     code="${page##* }"
     if [ "$rc" = 0 ] && [ "$code" = 200 ]; then
       echo "$code / (expected 200)"
       assets="$(printf '%s\n' "$page" | grep -oE '/assets/[A-Za-z0-9._-]+\.(js|css)' | sort -u)"
       printf '%s\n' "$assets" | grep -q '\.js$' || { echo "  the page names no script under /assets/"; ok=no; }
       while IFS= read -r asset; do
         [ -n "$asset" ] || continue
         body="$(get -w ' %{size_download} %{http_code}' "http://127.0.0.1:$port$asset")"; rc=$?
         code="${body##* }"
         rest="${body% *}"
         size="${rest##* }"
         if [ "$rc" != 0 ] || [ "$code" != 200 ]; then echo "$code $asset (expected 200; curl exit status $rc)"; ok=no; continue; fi
         if [ "$size" = 0 ]; then echo "$code $asset (expected 200 and content): it is empty"; ok=no; continue; fi
         case "$asset" in *.css) echo "$code $asset (expected 200): $size bytes"; continue ;; esac
         old="$(printf '%s\n' "$body" | grep -oF -e 'usage/api' -e 'api/dashboard' -e '"/usage"' -e '"/status"' | sort -u | tr '\n' ' ')"
         if [ -n "$old" ]; then echo "$code $asset (expected 200): the old web app, it still has $old"; ok=no; else echo "$code $asset (expected 200): the new web app"; fi
       done <<< "$assets"
     else
       echo "$code / (expected 200; curl exit status $rc): the dashboard does not serve its page"
       ok=no
     fi
     [ "$ok" = yes ] || { echo "CHECK FAILED: run steps 3 and 4 again (with the copy of step 3 when NUCLEUS_DASHBOARD_WEB_DIST is set), then this check; if it fails again, read memory/nucleus-dashboard.log."; exit 1; }
     echo "Check passed."
   )
   ```

   It prints the HTTP code of four routes, each with the code it
   expects: the Usage page's status route and the Status page's health
   route answer `404` with the dashboard's JSON error `no such API route`
   (the build before this round answers `200` on both, so these two lines
   also show that the new build runs), and `/api/health` and the Home
   layout route (`/api/home/layout`) answer `200`. Then it checks the web
   app the dashboard serves: the page (`/`) answers `200` and names at
   least one script under `/assets/`; each script and each stylesheet
   the page names under `/assets/` answers `200` with a body that is not
   empty; and each script contains none of `usage/api`,
   `api/dashboard`, `"/usage"` and `"/status"` (the old web app has all
   four). A line that says `the old web app` means that the web app was
   not rebuilt, or not copied into the folder
   `NUCLEUS_DASHBOARD_WEB_DIST` names; a page that does not answer `200`
   (the dashboard answers `500` when the folder has no `index.html`, after
   about ten seconds of tries), and a script or stylesheet that does not
   answer `200` (the dashboard answers `404` for a file missing under
   `assets/`) or that `is empty`, fail the check as well. The block ends with
   `Check passed.` and exit code 0 only when every line is as expected;
   otherwise it ends with a line that starts with `CHECK FAILED` and exit
   code 1. A code of `000` means the dashboard did not answer, even after
   ten more tries a second apart; a line that ends with `curl exit status`
   and a number means the request failed. 8092 is the port in
   `nucleus.toml.example`; if `[ports] nucleus_dashboard` names another
   port, set `port` to that one.

   After the check passes, reload every dashboard tab opened before the
   restart. The sidebar then shows only home and documents (and your
   local pages); a tab left on `/usage` or `/status` shows no page
   content, like any unknown path.
6. **Check that the removed commands are gone.** The check reads only
   the command list (`nucleus --help`); it never runs either command,
   because the build before this round would act on them: `nucleus
   gmail-metabolism` runs the inbox sweep, which labels and trashes mail,
   and `nucleus usage refresh` writes `memory/usage.db`.

   ```sh
   (
     listing="$(./target/release/nucleus --help 2>&1)"; rc=$?
     if [ "$rc" != 0 ]; then printf '%s\n' "$listing"; echo "FAILED: ./target/release/nucleus --help ended with exit status $rc."; exit 1; fi
     printf '%s\n' "$listing" | grep -q '^Usage: nucleus ' || { printf '%s\n' "$listing"; echo "FAILED: ./target/release/nucleus --help did not print the command list."; exit 1; }
     left="$(printf '%s\n' "$listing" | grep -E '^[[:space:]]+(gmail-metabolism|usage)([[:space:]]|$)')"
     if [ -n "$left" ]; then printf '%s\n' "$left"; echo "FAILED: ./target/release/nucleus still lists the commands above: it is the build before this round. Run step 3 again."; exit 1; fi
     echo "Check passed: the command list names neither gmail-metabolism nor usage."
   )
   ```

   It ends with `Check passed:` and exit code 0 when the installed
   binary's command list names neither command, and otherwise with a
   line that starts with `FAILED:` and exit code 1; when the old build is
   still installed, the lines above it are the two commands' lines of
   the list. The new build answers either command with the usual
   unknown-command answer (`Error: unknown command: gmail-metabolism`,
   `Error: unknown command: usage`, exit status 1).
7. **Delete the settings.** Do this only after step 3: the previous
   binary does not load a `nucleus.toml` without `[gmail]`.
   - In `nucleus.toml`, delete the `[gmail]` section with everything
     under it (`metabolism_cron`, `killlist_auto_promote_threshold`, or
     the older `calendar_default_duration_min` and `classifier_model`).
   - In `nucleus.toml`, delete the `[usage]` section with its subtables
     (`[usage.prices."<model>"]`, their `.long_context` tables,
     `[usage.guard]` and every `[[usage.guard.point]]`), and every
     `usage_guard = …` line under a `[[models.provider]]`.
   - In `.env`, delete `NUCLEUS_GMAIL_ACCOUNT` and
     `NUCLEUS_PERSONA_GMAIL`. Nothing reads them any more, and no warning
     names them.

   Until they are deleted, a command that loads the whole settings (for
   example `nucleus models show`) prints one warning line for each:

   ```text
   warning: ignoring the removed [gmail] section in nucleus.toml
   warning: ignoring the removed [usage] section in nucleus.toml
   warning: ignoring the removed usage_guard of [[models.provider]] in nucleus.toml
   ```

   `nucleus models fallback`, which the WhatsApp bot runs, reads only
   `[models]` and prints only the `usage_guard` line. A provider with
   `usage_guard` is not refused, so the fallback model is still chosen.
   After the edit, check the settings from the workspace root:

   ```sh
   (
     ok=yes
     grep -H -n -E '^[[:space:]]*\[+[[:space:]]*(gmail|usage)[].[:space:]]|^[[:space:]]*usage_guard[[:space:]]*=' nucleus.toml; rc=$?
     case "$rc" in 0) ok=no ;; 1) ;; *) echo "FAILED: could not read nucleus.toml (grep exit status $rc)."; exit 1 ;; esac
     if [ -f .env ]; then
       grep -H -n -E '^[[:space:]]*(export[[:space:]]+)?NUCLEUS_(GMAIL_ACCOUNT|PERSONA_GMAIL)[[:space:]]*=' .env; rc=$?
       case "$rc" in 0) ok=no ;; 1) ;; *) echo "FAILED: could not read .env (grep exit status $rc)."; exit 1 ;; esac
     fi
     out="$(./target/release/nucleus models show 2>&1)"; rc=$?
     if [ "$rc" != 0 ]; then printf '%s\n' "$out"; echo "FAILED: ./target/release/nucleus models show ended with exit status $rc: the settings do not load. Its whole output is above."; exit 1; fi
     warn="$(printf '%s\n' "$out" | grep -F -e 'removed [gmail] section' -e 'removed [usage] section' -e 'removed usage_guard')"
     [ -z "$warn" ] || { printf '%s\n' "$warn"; ok=no; }
     [ "$ok" = yes ] || { echo "CHECK FAILED: the lines above name retired settings that are still there. Delete them, then run this check again."; exit 1; }
     echo "Check passed: the settings load, and no retired key is left."
   )
   ```

   It prints each retired line still in `nucleus.toml` or `.env` (with
   the file name and line number) and each warning of `nucleus models
   show`, then `CHECK FAILED:` and exit code 1. When `nucleus models
   show` fails (for example the binary before this round with `[gmail]`
   deleted, or any other settings error), it prints that command's whole
   output and a line that starts with `FAILED:`, and ends with exit code
   1. Once every retired key is gone and the settings load, it prints one
   line, `Check passed: the settings load, and no retired key is left.`,
   and ends with exit code 0.
8. **Files that stay on disk.** This step deletes nothing; it only
   names the files the two parts leave:
   - `memory/gmail.db` (the sender list and the sweep's progress mark)
     and `memory/gmail-metabolism.log`. Whether the sender list is kept
     for a later sweep on the external agent platform is decided later.
     On the Mac the log rotation (`memory/*.log`) may still rotate the
     log file.
   - `memory/usage.db` with its `-wal` and `-shm` files if it has them,
     the folder `memory/usage-limits/`, `memory/usage-refresh.lock`,
     `memory/usage-refresh.log` and the folder
     `memory/opencode-run-usage/`.

   No Nucleus command uses them any more, and `nucleus stores` neither
   opens nor copies `gmail.db` or `usage.db`. The one exception is the
   scheduled backup: as long as `memory/gmail.db` and `memory/usage.db`
   are there, it finds them like any SQLite file under `memory/` and
   copies each with SQLite's online backup, for which it opens the file
   for reading and writing. Their data stays in the database files. A
   backup has a database's copy only when that copy succeeds: when the
   read-write copy of one fails (for example in a read-only folder with
   a leftover `-wal` file and no `-shm` file), the backup records the
   failure (`SQLite copy failed:` and the database's path), leaves that
   database and its `-wal`, `-shm` and `-journal` files out, and still
   saves a snapshot without them. Their side files may not stay: when the backup's connection closes, SQLite
   may move what a leftover `-wal` file holds into the database file and
   delete the `-wal` and `-shm` files. The committed rows stay in the
   database file.
9. **Sessions started before the install.** A tool-free session that
   Nucleus started before the install keeps the settings it started
   with, and so its status line, until it ends. That status line runs
   `<the workspace's target/release/nucleus> usage limit-reading`. Once
   the new binary is installed the command gets the unknown-command
   answer: it prints nothing on standard output and exits with status 1,
   so the session's status line shows no limit reading. If the binary at
   that path is gone, the command fails the same way. Nothing needs to be
   done; sessions started after the install have no status line from
   Nucleus.
10. **The WhatsApp bot needs no restart.** Round 14 changes nothing
    under `messaging/whatsapp`: from the workspace root, `git diff
    --exit-code --stat 4f690a53 HEAD -- messaging/whatsapp` prints
    nothing and ends with exit code 0 on this round's branch (a change
    there prints the changed files and ends with exit code 1), so the
    code the bot runs is the same as at the end of round 13. `build.sh`
    does not restart it.

### Install round 15 (2026-12-20)

Round 15 removed the brain-dump pipeline of the WhatsApp bot and the
distiller (ADR-052, fifteenth round). The steps run once on each machine,
in this order, from the workspace root. Each block works in bash and in
zsh. No step deletes a data file.

1. **Check the ordinary group lists for the brain-dump group.** The new bot
   has one kind of group. A group that is also in
   `WHATSAPP_ALLOWED_GROUP_NAMES` or `WHATSAPP_ALLOWED_CHAT_IDS` becomes a
   conversation: the bot answers its messages and may send to it. The block
   compares the lists in `.env`, and the group names and JIDs in the
   running bot's last `allowlist resolved` log line, so it also finds a
   group that is listed by name in one list and by JID in the other:

   ```sh
   bash -c 'set -a; [ ! -f .env ] || . ./.env; exec node -e "$0"' '
     const fs = require("fs");
     const list = (k) => (process.env[k] || "").split(",").map((s) => s.trim()).filter(Boolean);
     const low = (a) => a.map((s) => s.toLowerCase());
     let seen = null;
     for (const l of fs.readFileSync("memory/whatsapp.log", "utf8").split("\n")) {
       if (!l.includes("whatsapp: allowlist resolved")) continue;
       try { seen = JSON.parse(l); } catch {}
     }
     if (!seen) { console.log("CHECK FAILED: no allowlist line in memory/whatsapp.log; compare the lists by hand."); process.exit(1); }
     const jids = new Set(list("WHATSAPP_BRAINDUMP_CHAT_IDS"));
     const names = new Set(low(list("WHATSAPP_BRAINDUMP_GROUP_NAMES")));
     for (const [jid, role] of Object.entries(seen.allowedJids || {})) if (role === "braindump") jids.add(jid);
     for (const [name, jid] of Object.entries(seen.matched || {})) {
       if (names.has(name)) jids.add(jid);
       if (jids.has(jid)) names.add(name);
     }
     const both = [
       ...low(list("WHATSAPP_ALLOWED_GROUP_NAMES")).filter((n) => names.has(n)).map((n) => "WHATSAPP_ALLOWED_GROUP_NAMES: " + n),
       ...list("WHATSAPP_ALLOWED_CHAT_IDS").filter((j) => jids.has(j)).map((j) => "WHATSAPP_ALLOWED_CHAT_IDS: " + j),
     ];
     if (both.length) { console.log("CHECK FAILED: a brain-dump group is also in an ordinary list:\n  " + both.join("\n  ")); process.exit(1); }
     console.log("Check passed: no brain-dump group is in an ordinary list.");
   '
   ```

   When it names an entry, delete that entry from `.env` before step 4,
   unless the bot should answer in that group.
2. **Remove the distiller job**, before the install, for the reason given
   in step 1 of "Install round 14". The installer checks the files and the
   loaded job before it stops or deletes anything; add `--dry-run` to see
   what it would do.

   On a Mac: `./tools/launchd/install.sh --remove-job distiller`

   On Linux: `./tools/systemd/install.sh --remove-job distiller`

   It ends with exit code 0; it prints `already removed:` when the job was
   not there. Do not go on after an error.
3. **Install the new code:** `./tools/build.sh`. The web app does not
   change. `build.sh` does not restart the WhatsApp bot.
4. **Restart the WhatsApp bot, and check that the restart happened.** Until
   then the old bot runs the code it loaded at its start and still files
   brain dumps, and it still answers in its DM.
   `tools/restart-bots.sh` skips the bot and ends with exit code 0 while
   the outbound queue has a pending message, also at 04:00, so its exit
   code does not show a restart. The block waits up to 10 minutes for an
   empty queue, runs the restart, and then reads the bot's log. The restart
   itself first waits for a running compaction (at most 45 minutes):

   ```sh
   (
     prefix="$(bash -c 'set -a; [ ! -f .env ] || . ./.env; echo "${NUCLEUS_LAUNCHD_PREFIX:-dev.nucleus}"')"
     unit=nucleus; [ "$prefix" = dev.nucleus ] || unit="$(printf %s "$prefix" | tr . -)"
     waited=0
     while :; do
       n="$(sqlite3 -readonly memory/whatsapp.db "select count(*) from outbound_queue where status in ('pending','in_flight');")" || { echo "FAILED: the outbound queue could not be read. The bot was not restarted."; exit 1; }
       [ "$n" = 0 ] && break
       [ "$waited" -lt 600 ] || { echo "FAILED: $n message(s) still wait in the outbound queue. The bot was not restarted. Run this step again."; exit 1; }
       sleep 5; waited=$((waited + 5))
     done
     old="$(grep -a '"msg":"whatsapp: starting"' memory/whatsapp.log | tail -n 1 | grep -oE '"pid":[0-9]+' | cut -d: -f2)"
     since="$(date +%s)"
     out="$(./tools/restart-bots.sh | tee /dev/stderr)"
     printf '%s\n' "$out" | grep -qF -e "OK    $prefix.whatsapp — restarted" -e "OK    $unit-whatsapp — restarted" || { echo "FAILED: the output has no line 'OK ... whatsapp — restarted', so the old bot may still run. Run this step again."; exit 1; }
     tries=0
     while :; do
       start="$(grep -a '"msg":"whatsapp: starting"' memory/whatsapp.log | tail -n 1)"
       pid="$(printf '%s\n' "$start" | grep -oE '"pid":[0-9]+' | cut -d: -f2)"
       at="$(printf '%s\n' "$start" | grep -oE '"time":[0-9]+' | cut -d: -f2)"
       if [ -n "$pid" ] && [ "$pid" != "$old" ] && [ "${at%???}" -ge "$since" ] && grep -a "\"pid\":$pid," memory/whatsapp.log | grep -qF '"msg":"whatsapp: connected"'; then break; fi
       tries=$((tries + 1))
       [ "$tries" -lt 60 ] || { echo "FAILED: no new bot process connected within 60 seconds. Read memory/whatsapp.log."; exit 1; }
       sleep 1
     done
     case "$start" in *brainDumpGroups*) echo "FAILED: the new process still runs the old code: its start line names brainDumpGroups. Check that this checkout has round 15."; exit 1 ;; esac
     kill -0 "$pid" 2>/dev/null || { echo "FAILED: the new bot process $pid has ended. Read memory/whatsapp.log."; exit 1; }
     if [ -n "$old" ] && kill -0 "$old" 2>/dev/null; then echo "FAILED: the old bot process $old still runs."; exit 1; fi
     echo "Done: the new bot runs as process $pid; the old process ${old:-(none in the log)} has ended."
   )
   ```

   Go on only after the line that starts with `Done:`. It means that the
   restart's output has the line `OK    <prefix>.whatsapp — restarted (pid
   …)` (on Linux `OK    <unit> — restarted`), that a process with another
   pid wrote `whatsapp: starting` and `whatsapp: connected` after the
   restart, that this start line has no `brainDumpGroups` field (only the
   old code writes it), and that the old process has ended. After a
   `FAILED:` line, fix what it names and run the block again.
5. **Close the two tmux sessions that nothing uses any more.** Do this only
   after step 4: the old bot could start the brain-dump session again, and
   the new bot does not close it. The quotes are needed: zsh reads an
   unquoted `=name` as the path of a command.

   ```sh
   tmux kill-session -t '=nucleus-whatsapp-braindump'
   tmux kill-session -t '=nucleus-distiller'
   ```

   `can't find session` means that the session was not there.
6. **Check.** `./target/release/nucleus distiller` prints the usage text
   and ends with an error. `./target/release/nucleus deploy units check`
   reports that the templates match. The bot answers a message in its DM
   or group.
7. **Delete the settings nothing reads.** In `.env`:
   `WHATSAPP_BRAINDUMP_GROUP_NAMES`, `WHATSAPP_BRAINDUMP_CHAT_IDS` and
   `NUCLEUS_PERSONA_WHATSAPP_BRAINDUMP`. In `nucleus.toml`: `retain_days`
   under `[diary]` (one warning line until then), any `[distiller]`
   section, and any brain-dump text under `[whatsapp.texts]`
   (`received`, `transcribing`, `interpreting`, `applying`, `correcting`,
   `nothing_to_file`, `not_understood`, `plan_*`, `interpret_failed`,
   `apply_failed`). Keep the four retired names in `[vault_check]
   source_vocabulary`: existing notes carry them. Keep `[diary] root`.

The bot ignores messages in the former brain-dump group and sends nothing
to it, as long as the group is in no other list (step 1); the group can
then be deleted in WhatsApp.

These stay on disk: `memory/distiller.log`, `memory/diaries/distiller/`,
the `_pending.md` files in the diary folders, the tables `pending_plans`
and `pending_classifications` in `memory/whatsapp.db`, and the distiller's
rows in `memory/chore_state.db`. No code uses them for the removed
features. The backup still copies all of them with the rest of `memory/`,
and `nucleus secrets` still scans the text in the two databases. A diary
file is no longer deleted automatically.

### Remove retired settings

Both installs no longer have the ADR-040 approval hooks; the script that
removed them was deleted in ADR-052's eleventh round.

Remove the legacy `[approvals]`, `[sandbox]`, `[checked_output]`,
`[[service]]`, `[instance]` and `[[models.level]]` sections from
`nucleus.toml`, the skill learner's notice keys and the profile-only `[agents]`
keys. Nucleus ignores each of them with one warning line until they are removed.
Remove `[approvals.dashboard]` and `[operator_auth]` as well; the
dashboard confirmation was removed on 2026-12-09 (ADR-052, ninth round, see
"Remove round 9 settings and files"). If you previously installed the user-level Claude Code sandbox
fallback, remove the installer-owned `sandbox` settings from your Claude
settings file. To update the delete guard on that machine, build and
install its standalone binary.

```sh
./tools/build.sh -p delete-guard
tools/hooks/install-delete-guard.sh --binary "$PWD/target/install-build/delete-guard"
```

## License

MIT — see [`LICENSE`](./LICENSE). Fork freely, contribute back if it makes sense.
