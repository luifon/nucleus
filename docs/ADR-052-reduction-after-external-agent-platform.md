# ADR-052 — Reduction of Nucleus after the move to an external agent platform

Date: 2026-12-06 (third to sixth rounds added 2026-12-07, seventh and
eighth rounds 2026-12-08)
Status: accepted. Decision 1, round 2 and the third to eighth rounds are
done on the branch that contains this ADR. Decision 3 is a plan
for later rounds.
2026-12-09: the ninth round (the dashboard's operator unlock and the
diary page) is added and done on the branch that contains it.
2026-12-20: the fifteenth round (the brain dump and the distiller) is added
and done on the branch that contains it.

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
2026-12-09, ninth round: the dashboard's operator authentication was
removed and `[operator_auth]` is a retired section.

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
(`agents.toml`) stayed; the skill suggestions were removed in the fourth
round.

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
- **Generations with manual rollback (ADR-043)** — kept in the first round;
  removed in the sixth round (below).
- **Store migrations (ADR-020)** — the versioned migrations, so that old
  databases open after every change.
- **The model check job (ADR-049 C6)** — kept in the first round; removed
  in the third round (below).
- **The operator's list of things he must do (ADR-051)** — his own tasks in
  his own store (`memory/attention.db`).
- **The document library (ADR-018)** — his personal documents stay in his
  own store and are sent only to his own DM.
- **Backups (ADR-039)** — encrypted copies of his own data.
- **Vault search (ADR-035)** — search over his own notes (the CLI; the
  dashboard vault page was removed in the fourth round).
- **The dashboard and the home feeds (ADR-015)** — his own view of his
  data. The news ranking (ADR-031) was removed in the sixth round, the
  dashboard chat (ADR-012) in the seventh.

## Decision 3 — What moves to the platform in later rounds

Round 2 removed the ADR-036 work pipeline and the ADR-047 and ADR-049
cluster code on 2026-12-06. The Work page, the Work API, work-related bot
routing, forwarding, placement and the role-based job checks are gone. Old
`work.db` and `intake.db` files remain in `memory/` and continue to be
backed up. The WhatsApp bot still records every operator DM in
`work_inbound`. Jobs run on the one machine.

These functions remain in Nucleus pending a future decision.

- **Agent sessions and agent-to-agent messages (ADR-021, ADR-033 tasks).**
  The platform runs agent sessions and passes messages between them.
- **Scheduled reminders that an agent runs (ADR-006, ADR-008 skill-fires).**
  Removed in the fourth round; the platform runs these as routines.
- **The chat venue (the WhatsApp bot).** The Discord bot was removed in
  the third round.

The operator set this rule for the migration: a function is removed from
Nucleus only after the same capability works on the platform. Each removal is
a new commit. History is not rewritten.

## Third round (2026-12-07)

The agents now run on the external platform. The operator approved each
removal below on 2026-12-07. Each is its own commit.

**The Discord bot.** Removed: the `discord` crate and `nucleus discord`,
its job and templates, its persona, `core::discord_sdk` and
`core::health`, the `[discord]` settings and the `DISCORD_*` variables,
the `discord-home` reminder channel, the `discord-home` origin of
background tasks with the outbox send, the mail job's Discord digest (its
counts now go to the job's diary entry), and the WhatsApp bot's Discord
alerts on link outages (now error lines in its log). The reminders CLI
has no built-in channel any more: `--body` needs `--channels`, and a
`--system-prompt` reminder without `--channels` uses `[reminders]
default_channels` or is refused. Required was chosen over a `whatsapp-dm`
default because a default sends text to a place the caller did not name.
Stored rows that name `discord-home` still load; a due one fails on that
channel with a message that says to cancel and add it again. The live
database had only finished and cancelled reminders on that channel.

**The dashboard's agents and tasks pages.** Removed with their API routes,
DTOs, navigation entries, the status page's agents tile and the dashboard
link in task result messages. The automatic skill edits list moved to the
skills page (`/skills?auto_edit=N`). The `nucleus tasks` CLI and the
`memory/tasks.db` code stay: the WhatsApp chat session starts and reads
tasks with the CLI, and the bot runs `nucleus tasks sweep`. The operator
may want a similar view later, built on what the external platform
provides.

**The model check job (ADR-049 C6).** Removed with `core::models::check`,
the `models check|record|due|recommendation` commands, the
`model-recommendation` reminder channel, its Blocked-list line and the
`memory/models.db` store registration. Nothing else read them.
`nucleus models show` and `nucleus models fallback` stay.

**What stays.** The documents page, the document library and its send
path: the operator uses them and wants the page to read the home server's
library later. Until the switch of WhatsApp to the platform, these stay
too: the WhatsApp bot, reminders (removed in the fourth round), the
brain-dump group, the distiller, the diary, the bot restart job and the
mail job.

**Not in the code.** The rehearsal jobs are removed from the machine by
the operator; they have no definition in this repository.

## Fourth round (2026-12-07)

On 2026-12-07 the operator decided that skills, reminders, the vault page
and the logins in Nucleus should go, because the agents repository or the
external platform's setup already has them. On reminders he accepted a
gap: Nucleus may stop them before the platform's WhatsApp delivery is
switched on, and he does not get new reminders on WhatsApp until then.
This is the one exception to the migration rule in Decision 3. Each
removal below is its own commit.

**Reminders (ADR-006, ADR-008 skill-fires, ADR-024).** Removed: the
`reminders` crate and `nucleus reminders`, the `reminders-tick` job and
its templates, the fire sessions and their persona, condition watchers,
fallback commands, the calendar channel with `[gmail]
calendar_default_duration_min` and `NUCLEUS_PERSONAL_EMAIL`, the heartbeat
seed, the failed-fire kind of the Blocked list, the dashboard reminders
page with its status page glance, `[reminders]`, and CLAUDE.md Rule 10
(now one line). Before the removal, 13 reminders were live; all but one
monthly news review have a routine or trigger on the platform.

Kept from it, because something that stays calls it:

- The minute tick also ran the locked-broker check, the login-step
  notices (ADR-045) and the daily Blocked message (ADR-046). They run
  unchanged from `nucleus needs-you tick`, started every minute by the new
  `needs-you-tick` job.
- The backup and the vault check used the crate for cron matching, the
  operator's DM target and a queue insert that goes out once per source.
  These moved to `core::cron` and `core::whatsapp_queue`.
- The ntfy channel code stays: the backup and update alerts use it.
- Usage accounting still reads `memory/reminders.db` read-only, so the
  sessions of past reminder fires keep their labels. Nothing writes the
  file; it stays on disk and in the backups.
- The operator's list keeps its recurring series. In remote mode the home
  server's sync job runs the schedule pass, so the laptop does not need
  the tick for it. A series whose trigger is a reminder number no longer
  files tasks, because no reminder fires. The `reminder-fired` commands
  of `nucleus needs-me` stay unchanged (the needs-me code was not part
  of this round). In local mode (no `[needs_me] mode = "remote"`) the
  schedule pass now runs only by hand (`nucleus needs-me materialize`).
- The delete guard keeps its check of `nucleus reminders add` commands;
  it was not part of this round. The command no longer exists, so the
  check never applies.
- The WhatsApp bot's target policy still lets the `reminders` source
  reach the DM; the bot was not part of this round.

**The skills page and the skill learner (ADR-017, ADR-038).** Removed: the
`skill-gap-learner` crate and job (the transcript sweep, the curator and
the diary gap pass, which only fed suggestions), `core::skill_learner`
(skill suggestions, automatic edits, the record of skill use),
`nucleus skills` and `nucleus agents`, the `Skill` use hook in the
repository settings and in the settings Nucleus gives its sessions, the
dashboard skills page, the Blocked list kinds for suggestions and learned
changes with the source-text field only suggestions used, `[skill_learner]`
and the learner keys of `[agents]`. The skill files in `.claude/skills/`
and the private tree stay, and so does `--add-dir` for the private tree.
CLAUDE.md Rule 11 keeps where skills live and the authoring steps.

**The logins broker and page (ADR-045): not removed.** The off-site backup
job on the home server (`nucleus backup offsite run`, ADR-039 amendment)
reads its storage key through the broker's value request as a registered
consumer. Removing the broker would stop the off-site copy, and the backup
stays. The broker, its socket, its hardened runner, the operational
account unlock, the logins page and the minute checks stay until the
off-site job gets its key another way. The fifth round removed them.

**The dashboard vault page (ADR-035).** Removed with its routes, DTOs,
navigation entry, the status page's latest-note glance, the vault types'
TypeScript export, the helpers only the page used, and the `[vault_search]`
dashboard search keys. The vault check's WhatsApp summary linked to the
page; it now carries the counts only. `nucleus vault-search` and its index
stay: sessions on the laptop use them. The `vault-check` job stays for
now; it moves to an agent on the external platform later.

**What stays.** The WhatsApp bot and its chat engine, the outbound queue,
the `nucleus tasks` CLI the bot uses, the documents page and library, Home
with the operator's list, the Blocked list, news, operator access, status,
diary, usage, local pages, vault search and the vault check, backup,
generations, the logins broker and page (above; removed in the fifth
round).

**What the operator loses until the platform's WhatsApp is switched on.**
No reminder reaches him on WhatsApp from Nucleus or the platform. The
monthly news review does not run until the news moves to the platform.

## Fifth round (2026-12-07)

The fourth round kept the logins broker because the off-site backup job
reads its storage key through it. The install check of the fourth round
then found that only the home server's off-site job uses a broker, and that
nothing on the operator's Mac calls one. Checked on the Mac for this
round: no broker runs (no `/var/run/nucleus-broker` socket, no launchd job
or daemon for a broker or the logins dashboard), the live `nucleus.toml`
has no broker or logins setting and no `[backup] offsite_status`, and the
Mac's own `backup` job reads its restic password from the login Keychain
(`[backup] keychain_service`, `keychain_account`), not through the broker.
The `needs-you-tick` job called the broker's socket every minute for the
locked-broker check; with no broker that check found nothing. The
playwright-auth tool, the WhatsApp bot, the sessions and the skills did not
call the broker.

**The logins broker and page (ADR-045).** Removed: `nucleus broker`
(serve, status, unlock, lock, login), `core::broker` (the socket server
and client, the allowlist, the hardened runner, the Vaultwarden adapter
and its cryptography, the broker's own browser and live login view, the
login steps, the locked-broker store `memory/broker_waits.db`), the
dashboard's broker routes and its logins dashboard mode (the proxy socket,
the hardened page check), the logins page with its navigation entry and
the live view helpers, the generated wire types only they used, the login
kind of the Blocked list, the locked-broker check and the login-step
notices of `nucleus needs-you tick`, `core::local_peer`,
`tools/broker/` (the logins dashboard deployment) and its test, the logins
site of `tools/caddy/install.sh`, `NUCLEUS_LOGINS_PUBLIC_URL` and
`NUCLEUS_LOGINS_DASHBOARD_SOCKET`, and the crates only the broker used.

**Kept, moved out of the broker.** The agent-session ancestry check that
`nucleus secrets show` and `secrets cleanup --apply` use
(`core::session_ancestry`), the protected-file checks
(`core::protected_path`), the zeroed secret value (`core::secret`) and the
log redaction of URL queries (`secret_filter::redact_for_log`). The
credential cleanup scan (`nucleus secrets`, ADR-045 §5) stays.

**The off-site job's key.** The home server's off-site job (`nucleus
backup offsite run`, ADR-039 amendment) now reads the bucket's key id and
application key from a key file: by default the systemd credential
`backup-offsite-key`, which the unit loads from a root-only file with
`LoadCredential=` (ADR-039 amendment, decision 4). The job refuses a key
file that others can read or change. The configuration keys
`broker_socket`, `key_id_reference` and `key_reference` are refused; the
optional `key_file` replaces them. A status file written while the key
came from the broker still reads; its broker reason shows as `other`.
The home server keeps running its installed binary, which still asks the
broker, until it is updated; the update needs the key file and the new unit
line at the same time (README, "Remove round 5 settings").

**Settings no code read.** `[news] fetch_cron` (the schedule is the
`news-fetcher` job's) and `[gmail] classifier_model` (the inbox sweep
resolves its model through the model policy) were removed from the
settings and `nucleus.toml.example`; each loads with one warning. Every
other key of `nucleus.toml.example` and every variable of `.env.example` is
read by the binary, the WhatsApp bot or a tool script.

**What the operator loses.** The live login view and the broker's logins
in its own browser. Browser logins for sessions stay with
`tools/playwright-auth` (ADR-022). A home server restart no longer stops
the off-site copy until an unlock.

## Sixth round (2026-12-07)

On 2026-12-07 the operator decided that Nucleus, now much smaller, no
longer needs update generations, that the news feature goes off until it is
designed again on the external platform, and that the session index goes
if nothing that stays needs it. Each removal is its own commit.

**Update generations and rollback (ADR-043).** Removed: the generations
crate (the install, the kept builds and their store, the check window and
its supervisor job, the database snapshots, the self-test and
`schema-versions`), `nucleus generations` and `nucleus rollback`, the
restore gate and the writers lock in Rust and in the WhatsApp bot, the
authorization epoch, `[generations]` and `[install]`, the deny rule for the
generations folder in the settings Nucleus gives its sessions, and
CLAUDE.md Rule 16 (now one line). The code signing in `tools/build.sh`
stays: it exists for the Full Disk Access grant (ADR-030), not only for the
generations. The refusals of state left by the removed machine roles and
manual move moved out of the restore gate unchanged (`core::legacy_state`,
`legacy_state.ts`), and the schema fence stays.

`tools/build.sh` now refuses while another cargo or rustc process runs,
builds and signs a copy, asks the new build which databases its migrations
change (`nucleus stores pending`), and refuses when a database holds a
version the build does not know. It copies the databases that change with
`VACUUM INTO` (`nucleus stores copy`) into
`memory/backups/pre-install-<date>/` with the commit of the previous build,
keeps the last 5 sets, installs by a rename, migrates, restarts the
resident jobs whose program is the checkout's binary, and runs the job check
on the jobs installed from the checkout. When a step after the install
fails, it prints the commands that stop the jobs, put the copies back, build
the previous commit and start the jobs; nothing goes back by itself.
`--dry-run` reports what an install would do. On a machine that still has
the files of the generations, the script uses none of them and lists them
for removal; it refuses only while a generations restore or transaction was
left unfinished.

**News (ADR-031).** Removed: the news fetcher crate, its job and settings,
the dashboard news page with its API, the status glance and health check,
and the vote and open code. The fetcher pulled a fixed list of feeds twice a
day, ranked each item with Claude against a profile note in the vault, and
wrote the result for the notch widget, which sent the operator's votes and
opens back; its code last existed at commit `7743a035`. `memory/news.db`
stays on disk; no code opens it.

**Session index (ADR-023).** Removed: `core::session_index`, `nucleus
session-search`, the distiller's index maintenance and junk-transcript
prune, and `[session_search]`. Before the removal every caller was checked:
the WhatsApp agent messages used only the transcript folder helper and
usage accounting only the run-log reader, and both moved to `core::runlog`.
Usage accounting labels sessions from its own tables and reads
`memory/session_index.db` with its own read-only query as one label source;
it keeps that query, so the rows of the frozen file still label older
sessions when `usage.db` is built again. The credential scan keeps scanning
the file. Nothing writes it.

**What stays.** Vault sync (it keeps credential notes off the home server;
removed later), the WhatsApp bot and its chat engine, the mail sweep, the
distiller, the diary, the bot restart job, the operator's list, local
pages, documents, usage, status, operator access, Blocked, vault search and
the vault check, backup. `tools/syncthing/setup.sh` belongs to vault sync
and still creates the news feed folder.
2026-12-09, tenth round: it no longer does; it shares only the vault.

**What the operator loses.** A failed install is no longer returned to the
previous build automatically or by one command; he runs the printed
commands. There is no news feed and no transcript search in Nucleus.

## Seventh round (2026-12-08)

On 2026-12-08 the operator asked whether the dashboard chat (`/chat`) is
still needed. The external agent platform now gives him a chat with every
agent, so the chat goes. Before the removal every caller was checked with
`rg`; each part below was used only by the chat. Each removal is its own
commit.

**The dashboard chat (ADR-012, ADR-015).** Removed: the chat page with its
route and sidebar entry, its components, the canvas (`canvas_spec.md`, the
block parser and its widgets, ADR-012), the chat API
(`handlers/chat.rs`) with its mount, the chat start, the daily 04:00
compaction of the chat sessions, the `chat.db` store with its migrations
and its entries in the store registry and in `nucleus stores migrate`, the
`background` parameter of `build_app` (it only started that compaction),
the status page's `chat.db` health check and "last chat" glance, the route
class entries, the generated wire types only the chat used,
`InlineConfirm` and `jsonDelete` (only the chat used them), the chat entry
of the development proxy, `core::venue_turns` (the chat was its last
writer, and nothing read it), the dashboard chat persona row and the
`--dashboard-chat` flag of `nucleus instance check`, the `chat` agent of
`agents.toml` (tmux `nucleus-chat`) and `NUCLEUS_PERSONA_CHAT` in
`.env.example`. No `nucleus.toml` key was read only by the chat, so no
section was retired. The chat answered from the vault in Claude sessions
in tmux windows of the `nucleus-chat` session; its code last existed at
commit `85d117a0`.
2026-12-09: a `.env` that still sets `NUCLEUS_PERSONA_CHAT` (or a scoped
`NUCLEUS_PERSONA_CHAT_<CONTEXT>`) loads with one warning line, as a retired
`nucleus.toml` section does; it was the only `.env` key the seventh and
eighth rounds retired.

**The Rust session pool.** `core::claude_session::SessionPool` was used
only by the dashboard chat. It is removed with what only it used: its
configuration and result types, the daily compaction of a pool (the
stored-session input, the counts, the summary prompt and its reply split,
the time limits), `Session::compact` and `Session::interrupt`, the wait for
a compaction record, the window name helper, the turn count since the last
compaction in `core::turn_tracker`, and `session_profile::interactive_pool`.
The WhatsApp bot has its own TypeScript `SessionPool` and compaction, which
are unchanged; the shared test vectors in `core/testdata/` stay because its
tests read them.
Correction 2026-12-09: the bot has no TypeScript `SessionPool`; ADR-033
removed it. Its `ChatEngine` (`messaging/whatsapp/src/chat_engine.ts`)
keeps one actor per chat and runs the daily compaction, and it is
unchanged.

**What stays, and why.**

- `memory/chat.db` stays on disk and in the backups. Usage accounting keeps
  its read-only query of `obsidian_chats`, so the chat's sessions keep the
  label `chat` when `usage.db` is built again. Nothing writes the file. The
  sixth round did the same for `session_index.db`.
  Correction 2026-12-09: no Nucleus feature writes the file, but the
  scheduled backup opens it read-write for its copy
  (`chores/backup/src/sqlite.rs`), and SQLite folds a leftover WAL file
  into the main file when that connection closes. The data does not
  change.
- The chat's diary (`memory/diaries/chat/`) stays; the diary page shows it.
  2026-12-09, ninth round: the diary page was removed; the files stay.
- `core::compaction_lock` stays, and `claude_session::duration_until_next_compaction`
  with it. It is the Rust side of the lock protocol that the WhatsApp bot's
  TypeScript copy (`compaction_lock.ts`) and `tools/restart-bots.sh` share.
  After this round no Rust code takes the lock; the bot takes it as before.
  2026-12-08, eighth round: removed with both functions, because no Rust
  code used them; the bot's `compaction_lock.ts` and the lock handling in
  `tools/restart-bots.sh` stay.
- The "chat" session kind (`SESSION_CHAT`) and its checks stay: the
  WhatsApp chat sessions use them.
- The source names `obsidian-chat`, `nucleus-chat*` and `chat-braindump`
  stay in the vault's default source vocabulary: notes written earlier
  carry them, and the vault check accepts them.
- The other pages stay: Home, Blocked, operator access, documents, status,
  diary, usage and the local pages, with the operator gate.
  2026-12-09, ninth round: operator access with the operator gate, and the
  diary page, were removed.

**What the operator loses.** The chat in the dashboard, its canvas widgets
and the view of past chats; the chats stay in `memory/chat.db` without a
viewer. The chat's daily summary and memory flush entries in its diary
stop. The status page no longer checks `chat.db` or shows the last chat.
He talks with his agents on the external platform.

## Eighth round (2026-12-08)

On 2026-12-08 the operator accepted that off-site backup problems and
Nucleus session start problems are reported only once, when they happen.
That leaves nothing for the Blocked list (ADR-046) to do: after the fourth
and fifth rounds those two were its only sources. Before the removal
every caller was checked with `rg`. Each removal is its own commit.

**The Rust compaction lock.** `core::compaction_lock`,
`claude_session::duration_until_next_compaction` and
`duration_until_next_4am` (with its test) had no Rust caller after the
seventh round. The seventh round kept them as "the Rust side" of the lock
protocol, but the WhatsApp bot uses its own TypeScript copy, not the Rust
module, so they are removed. The comments that pointed at the Rust module
(in `tools/restart-bots.sh` and the bot) were corrected.

**The Blocked list (ADR-046).** Removed: `core::needs_you` (the list, its
sources, the code-written lines, the daily WhatsApp message and the
placeholder job applications kind, `Kind::JobApplication`), the
`nucleus needs-you` command (`list`, `preview`, `tick`) and its help
line, the `[needs_you]` and `[needs_you.texts]` settings, the
`needs-you-tick` job (in `tools/jobs.toml`, `agents.toml` and its three
generated templates, removed by `nucleus deploy units write`), the list
check of `tools/healthcheck.sh`, the dashboard's `/needs-you/api` with
its route class entry, the Blocked page with its sidebar entry, its badge,
its top bar link and the minute polling of its count, the deep-link
helpers of `lib/focus.ts` that only the page used, the generated wire types
`NeedsYouKind`, `NeedsYouLine` and `NeedsYouList`,
`runner::start_problems::cause_of` and `whatsapp_queue::enqueue_texts_once`
(each used only by the list). The binary answers `nucleus needs-you` as an
unknown command and writes nothing. A `nucleus.toml` that still has
`[needs_you]`, with or without `[needs_you.texts]`, loads with one warning.

**What stays, and why.**

- `core::backup_offsite`: the store `memory/backup_offsite.db`,
  `open_items`, the observe step and its WhatsApp alerts. `nucleus backup
  offsite report` still updates the store and prints the open items. The
  backup chore's test now checks the items through `open_items`.
- `core::runner::start_problems` (`memory/start-problems.json`) and the one
  notice the first failure of a standing start problem sends. A start is
  still not retried on such a problem.
- The needs-me list (ADR-051, `nucleus needs-me`, `memory/attention.db`)
  is a different list and is unchanged.
- The rows the list already queued stay in the outbound queue, and its
  watermark rows stay in the chore state store. `memory/needs-you.log`
  stays on disk. Nothing writes them any more.
  Correction 2026-12-09: on the Mac the log rotation rule `memory/*.log`
  (`tools/newsyslog/nucleus.conf.example`) still matches
  `memory/needs-you.log` and may still rotate it: a file over 1 MiB is
  moved once to `needs-you.log.0` and an empty file is left. The file and
  its archives can be moved to the Trash.
- `needs-you` stays a reserved local page slug, as the names of the other
  removed pages do, so an old link never opens an operator's page.
- `tools/launchd/check.sh --start` stays: it starts jobs whose interval is
  at most 60 seconds, and no job in `tools/jobs.toml` has one any more.
  The deploy and build script tests use `vault-check` as their sample job.
- The interlock tests that load the settings run `nucleus models show`
  instead of `nucleus needs-you list`.

**What the operator loses.** A standing view and a daily repeat of open
off-site backup problems and Nucleus session start problems. Each is now
reported once, when it happens: an off-site problem by its WhatsApp alert
(once per failed run, warning or overdue period), a session start problem
by its one notice at the first failure. To see what is still open, the
operator runs `nucleus backup offsite report`, or reads
`memory/start-problems.json`.
The dashboard no longer has the Blocked page or the count in its sidebar
and top bar.

## Ninth round (2026-12-09)

On 2026-12-09 the operator decided to remove the "Operator access" page
(`/operator`) and the unlock it gives, and, the same day, the diary page
(`/diary`). The dashboard is reachable only over the tailnet (ADR-015), and
its read routes were already open to the tailnet by default
(`[operator_auth] reads = "open"`). Before the removal every user was
checked with `rg operator_auth` and `rg -i unlock`. Each removal is its own
commit.

**The documents' files.** `GET /documents/files/{file}` stays, reachable
over the tailnet without the unlock, together with the documents list and
the image previews. This is the operator's decision of 2026-12-09, part of
this round, in a commit of its own ("Serve the documents' files without the
unlock"). That commit's message was written before the decision and says
it can be dropped at review; the decision replaces that sentence.

**The operator unlock (ADR-040 §6, ADR-053 "`__Host-` cookie names").**
Removed: the operator access page with its route and sidebar entry, the
confirmation and unlock components, the page's unlock-and-retry step
(`lib/gate.ts`) with its tests, the passkey helpers of the page, the gate's
API (`handlers/operator.rs`: `/operator/api/unlock` GET and POST, `/lock`,
`/lock-devices`, `/passkey/options`, `/passkey/unlock`,
`/passkey/register/options`, `/passkey/register`), the gate itself
(`handlers/operator_gate.rs`: the unlock cookie and its tokens, the device
cookie, the passkey ceremony cookie, the cookie names and the layer that
expired the names from before 2026-12-07), the route class `act` and the
device cookie check of the class `read` with the `reads = "device"` mode,
`core::operator_auth` (the one-time code with its check state and
lockouts, the passkeys, the device key and epoch), the terminal command
`nucleus operator-auth` with the WhatsApp notices it and the gate queued,
the `[operator_auth]` settings and the generated wire types only these
used. A page request now goes out once, and a refusal is shown as any
other error. A request to `/operator` gets the answer of any unknown page;
every former `/operator/api/...` route gets the JSON 404 of an unknown API
path. The binary answers `nucleus operator-auth` as an unknown command. A
`nucleus.toml` that still has `[operator_auth]` (any key, `reads =
"device"` included) loads with one warning line naming the section. The
extra warning for `[approvals.dashboard]`, which said to move it to
`[operator_auth]`, is removed with that section.

**The former act routes.** Five routes needed the unlock:

| Route | After this round |
| --- | --- |
| `GET /documents/files/{file}` | read route, without the unlock (above) |
| the needs-me list's two POSTs under `/api/home/` (`attention` and `attention/{id}`) | read routes, without the unlock; their own same-origin check stays |
| `POST /usage/api/refresh` | read route, without the unlock; its one-at-a-time rule stays |
| `POST /operator/api/lock-devices` | removed |

**The cross-site refusal stays.** The gate refused a cross-site request
(`same_origin::cross_site_reason`, 403) before any other check, for every
act and read route. That refusal is now one layer that `route_policy::Routes`
puts on every route of the class `read`, whatever its method; the usage
refresh gets its cross-site check only from that layer. The route table
keeps the classes `read`, `open` (health and the static page) and `grant`
(the local pages' files). `tests/route_classes.rs` requests every recorded
read route cross-site (403) and same-origin without a cookie (no 401 or
403), and the snapshot lists every route's class. A route that is not a
GET must be a read route.

**The diary page.** Removed: the diary page with its route and sidebar
entry, its entry card, its API client and the plain-text helper only it
used, `handlers/diary.rs` with `/diary/api/agents`, `/recent` and `/entry`,
the status page's latest-diary glance and the diary folder check of the
status health overview, and the generated wire types `Agent`, `Entry` and
`DiaryGlance`. `/diary` is an unknown page and `/diary/api/...` an unknown
API path. The status page's glances route stays and answers an empty
object; the diary glance was its only one.
2026-12-09, tenth round: the route and its tile were removed.

**What stays, and why.**

- `core::diary`, every writer of the diaries, the distiller, the `[diary]`
  settings and the files under `memory/diaries/` (ADR-004). Round 9 adds no
  diary deletion; the existing retention stays as before: a distiller run
  still deletes a day file older than today whose entries are all routine
  (`diary::prune_routine_only_days`). The message of the commit "Remove
  the diary page and its API from the dashboard" says that nothing deletes
  a diary file; this paragraph corrects it.
- `random_hex` moved to `core::secret`: the local pages' grants and
  `memory_files` use it.
- `runner_secret_dirs` still hides `~/.config/nucleus` from a worker; it no
  longer reads the `[operator_auth]` paths. A code secret or passkey file
  that was configured outside that folder is therefore no longer hidden
  from a worker, so the README tells the operator to delete those files.
- `operator` and `diary` stay reserved local page slugs, as the names of
  the other removed pages do.
- The local pages' check of a live page's address keeps the public URL and
  the loopback address as the dashboard's own origins; the passkey origin
  is no longer one of them. A live address on the host of the public URL,
  of a loopback address or of the request's `Host` is still refused at
  any port or scheme. Known limit, with no new setting: it applies only to
  a dashboard alias that none of these checks recognizes. If the old
  `passkey_origin` named such an alias (a host other than the public
  URL's and not loopback), a request that does not arrive with that alias
  in `Host` (another address, or a proxy that rewrites `Host`; ADR-053,
  "Behind a reverse proxy") lists a live page there as available and
  allows it in `frame-src`, so no `[[dashboard.local_pages]]` live page
  may use that address (README "Remove round 9 settings and files").
- The files the unlock wrote stay on disk until the operator deletes them
  (README "Remove round 9 settings and files").

**What the operator loses.** A second confirmation before a change or a
document file: any browser on the tailnet that opens the dashboard (and
any client there that sends no cross-site headers, such as `curl`) can add
and edit items of the needs-me list, start a usage refresh and open the
documents' files, as it could already read every other route. The device
read mode, the terminal command and its notices are gone. The diary page
and the latest-diary glance are gone; the diaries are read as files.

## Tenth round (2026-12-09)

A read-only inventory of the tree at commit `2585c830` (the end of the
ninth round) found parts that no code calls and nothing reads: leftovers
of the earlier rounds. Each was checked again with `git grep` before its
removal. Each removal is its own commit.

**Removed.**

- `core::prompt_data`, the fence for external text in a code-owned
  prompt block. Nothing used it.
- The status page's glances: the route `GET /api/dashboard/glances`
  (it answered an empty object since the ninth round), its generated
  wire type `Glances`, the status page's "recent" tile and its polling.
  The route now gets the JSON 404 of an unknown API path.
- `Settings.public_urls.containers`. No Rust code read it. The `.env` key
  `NUCLEUS_CONTAINERS_PUBLIC_URL` stays: `tools/cloudflared/` uses it
  (2026-12-10, eleventh round: both removed).
- The `nucleus.toml` key `[distiller] cron`. No code read it, nor any
  other `[distiller]` key; the distiller's schedule is its job in
  `tools/jobs.toml`. It is removed from `nucleus.toml.example` with its
  comment. A file that still has a `[distiller]` section, whatever it
  holds (`cron`, the older `model`, or nothing), loads with one warning
  line: `warning: ignoring the removed [distiller] section in
  nucleus.toml`.
- The reserved Home widget id `system-lines` and the dashboard's branch
  that skipped it. A `[home] widgets` entry that names it was refused
  as reserved; it is now refused as an unknown widget id, so the settings
  still do not load.
- `NUCLEUS_PERSONA_DASHBOARD` in the persona tests of Rust and of the
  bot; those tests use the mail sweep's venue instead. No code read the
  key since the dashboard chat went (seventh round).
- The delete guard's walk of `nucleus reminders add --condition` and
  `--fallback-cmd` (ADR-041 §7). A `nucleus` command is judged like any
  other command: a quoted argument is text, so
  `nucleus reminders add --condition 'rm old-output'` and
  `./target/release/nucleus reminders add --fallback-cmd='rm old-output'`
  now pass without a list, as they would for any other program.
- The news feed folder (`nucleus-news-feed`) and the `--feed-dir` option
  of `tools/syncthing/setup.sh`. The news fetcher went in the sixth
  round. The vault share and the check of the `vault-sync stignore` block
  stay.
- Stale lines of `nucleus --help`: `sandbox` lists only `doctor`, the one
  subcommand it has; `vault-sync stignore` is described as what it does
  (it writes the credential-exclusion block into the vault's
  `.stignore`); the "(ADR-049)" labels are dropped.

**Kept, though named in the inventory.**

- `[gmail] metabolism_cron` and `[gmail] killlist_auto_promote_threshold`.
  The inbox sweep reads both (`messaging/gmail/src/metabolize.rs`: the
  run window and the kill-list threshold), so they are in use.
- The `reminders` queue source in the bot's target policy stays
  operator-only. The reminders went in the fourth round, but the old
  producer stored the operator's DM target of its time in the outbound
  queue, and the drain still sends pending and in-flight rows. Such a row
  goes only to the operator, never to another allowed contact. It is a
  retired source, kept like the work pipeline's `work` and `intake`.
- `tools/newsyslog/nucleus.conf.example` has no entry of its own for
  `memory/needs-you.log`. The file is matched only by the rule
  `memory/*.log`, which rotates every Nucleus log; it is unchanged. The
  eighth round's note stands: the file and its archives can be moved to
  the Trash, and then nothing matches.

**Not part of this round.** The parts whose live use is still being asked
of the operator stay as they are: the `nucleus home` commands, the
`alfred` and `jarvis` personas, the bot's `work_inbound` table,
`needs-me reminder-fired` and `reminder-fired-batch`,
`tools/hooks/uninstall-approvals.sh`, `nucleus sandbox doctor`, the usage
code's label reads of the frozen stores, `tools/launchd/check.sh
--start`, `tools/cloudflared`, `tools/caddy/dns-point.sh`,
`tools/netwatch`, and every page and job.

**What the operator loses.** Nothing in use. The status page no longer
shows the "recent" tile, which had nothing to show. An operator who ran
`tools/syncthing/setup.sh` before keeps the `nucleus-news-feed` share
until he removes it; nothing writes it.

## Eleventh round (2026-12-10)

The tenth round left out the parts whose live use was still being asked
of the operator. The operator's answers of 2026-12-09, read on both
installs, say that the parts below are not used. Each was checked again
with a search of the tree before its removal. Each removal is its own
commit. The round starts with the calendar file work of ADR-054, merged as
one commit.

**Removed.**

- `nucleus home calendar`, `nucleus home study` and `nucleus home vault`,
  the terminal versions of the Home feeds. Nothing called them: the
  Obsidian plugin runs `nucleus needs-me`, the reader app and a study
  script directly, and the Home page uses the dashboard's `/api/home`
  routes, which stay with the `home` library.
- The personas `personas/alfred.md` and `personas/jarvis.md`. Neither
  install's settings choose them. `assistant`, `robot` and the
  `.example` templates stay.
- `nucleus needs-me reminder-fired` and `reminder-fired-batch`, the Mac's
  path that sent them to the homelab program, and
  `series::reminder_fired`. Nothing called them since the fourth round.
  They never carried an operation id, so no record in the ledger's
  `operations` table names them; a test shows that a record under a
  removed command name would still leave the list readable. A series
  whose trigger is a reminder is still stored and files nothing. The
  ledger's tables are unchanged.
- `tools/hooks/uninstall-approvals.sh`, its test and the README steps
  that ran it. Both installs no longer have the ADR-040 hooks.
- `nucleus sandbox doctor`, the `sandbox::doctor` module and
  `sandbox::command::doctor_line`. Nobody runs it and nothing calls it.
  The command sandbox itself (`RunnerSandbox`, `COMMAND_MARKER`,
  `new_token`) stays: the task runners use it. `sandbox::command::probe`
  and `Private` now have no caller outside their tests.
- The usage code's label reads of the frozen stores: `chat.db`,
  `session_index.db` and `reminders.db`, and the refresh of
  `reminders_meta` from `reminders.db`. The other label sources
  (`discord.db`, `whatsapp.db`, `jobs.db`, the run logs, `tasks.db`) stay.
  The `usage.db` schema is unchanged; labels, reminder ids and
  `reminders_meta` rows already in it stay. The code does not delete the
  three files; the README section "Install round 11" deletes them on each
  install.
- `tools/cloudflared/` and `tools/netwatch/` with their tests, the
  `.gitignore` lines and the backup path for `tools/cloudflared/*.yaml`,
  the `.env` key `NUCLEUS_CONTAINERS_PUBLIC_URL`, and the tunnel section
  of `tools/healthcheck.sh`. No install runs a tunnel from these files or
  runs the network watchdog. The backup path `~/.cloudflared` stays: it is
  a credential location, not a repository file.

**Kept on purpose.**

- `nucleus home attention`. An operator-local producer outside the
  repository may still read it; whether it does is being asked of the
  operator. It goes in a later round if the answer is no.
- `tools/caddy/dns-point.sh`. `tools/caddy/install.sh` does not call it,
  but it is the rollback that points the dashboard back at the Mac
  fallback, which stays.
- The Status page with its tunnel probe, the Usage page and the focus
  timer, until the operator answers whether they are still opened.
- The bot's `work_inbound` table: the terminal session's WhatsApp watch
  reads it.
- `tools/launchd/check.sh --start` is not changed in this round.

**What the operator loses.** Nothing in use. On the Usage page, older
sessions that only the deleted files named may show without a label once
`usage.db` is built again.

2026-12-10, twelfth round: the sandbox probe that this round left without
a caller is removed: `sandbox::command::probe`, `touch_inside`,
`TOUCH_PATHS`, `ProbeFailure` and `Private`, with the probe's test. The
test of review S-08 (`a_changed_sandbox_tool_is_never_started`) now starts
the pinned tool the way the task runners do, through
`Mechanism::program()`. The command sandbox the task runners use stays.
Round 12 needs no install step of its own; it goes with the next install.

2026-12-10, thirteenth round: a correction, and the removal of the items
that `cargo check --workspace --all-targets` reported as unused.

**Correction.** The eleventh and twelfth rounds' notes say that the task
runners use the command sandbox. An ordinary `nucleus tasks` worker does
not: its session is built from the windowed profile, whose runner has no
command sandbox (`runner_sandbox` is unset). The command sandbox is used
only by the windowless launch paths of the codex and opencode runners, and
only for a session whose `runner_sandbox` is set. In this tree only tests
set it: `SessionProfile::runner_sandbox` and `tasks::runner_sandbox` have
no caller outside tests.

**Removed.**

- The unused import `anyhow::Context` in `runner::codex`.
- In the tests of `sandbox::command`: `checkout_in`, the `Duration`
  import, the field `Layout.checkout`, `connect_cmd` and
  `connects_outside`. They were left without a user when an earlier round
  removed the socket tests.
- The variant `ScheduledOutcome::Stopped` of `vault-check`, which nothing
  constructs.
- The unused parameter `workspace_root` of `finish` in the inbox sweep
  (`messaging/gmail`).

The doc comment of `Mechanism::counts_for_merge` no longer names
`CommandRun::sandboxed`, which no longer exists.

**Kept on purpose.** Two warnings remain on Linux, and both items are used
on macOS: the import `std::path::Path` in the backup job's HDD guard is
used by its macOS-only probe, and the pattern `EOPNOTSUPP` in
`vault::fsx::is_unsupported` has the same value as `ENOTSUP` on Linux but
not on macOS.

Round 13 needs no install step of its own; it goes with the next install.

## Round 14 (2026-12-10)

On 2026-12-10 the operator decided that the inbox sweep is removed from
Nucleus: the job, its code and its settings. A sweep of that mailbox is
wanted later on the external agent platform, not in Nucleus. Each part was
checked with a search of the tree and with the compiler before its
removal. Each removal is its own commit.

**Removed.**

- The `messaging/gmail` crate and `nucleus gmail-metabolism`, with its
  kill-list commands (`killlist add`, `killlist list`).
- `memory/gmail.db` from the store registry and from `nucleus stores
  migrate`. An install that still has the file starts, and `nucleus
  stores pending`, `copy` and `migrate` pass over it, as they pass over
  the stores retired in earlier rounds; the code neither opens nor
  deletes it (test `the_removed_inbox_sweep_store_is_left_in_place`).
- The `gmail-metabolism` job in `tools/jobs.toml` with its launchd plist
  and its systemd service and timer templates, and its `agents.toml`
  entry (tmux session `nucleus-gmail`, persona venue `gmail`).
- The `[gmail]` settings (`GmailConfig`, `substitute_gmail`) and, from
  the templates, the `.env` keys `NUCLEUS_GMAIL_ACCOUNT` and
  `NUCLEUS_PERSONA_GMAIL`. A `nucleus.toml` that still has `[gmail]`
  loads with one line, `warning: ignoring the removed [gmail] section in
  nucleus.toml`; it replaces the two warnings for the older removed keys
  `calendar_default_duration_min` and `classifier_model`. No code reads
  the two `.env` keys any more, and no warning names them.
- `SessionProfile::one_shot_mcp`, the session profile only the sweep
  used.

**Kept on purpose.**

- The weekly vault check (`vault-check`) is not removed in this round. It
  moves to the external agent platform first, and is removed from Nucleus
  only after it has run there once with a correct result.
- `SpawnOptions::allowed_tools` and its `--allowed-tools` argument: the
  argument builder, the no-tools guard and their tests use it. No profile
  sets it now.
- `config::resolve_persona`: `nucleus instance check` resolves the
  WhatsApp personas with it. Its tests use `gmail` as an example venue
  name; the code accepts any name. The WhatsApp bot's persona tests do
  the same and are not changed (no change under `messaging/whatsapp`).
- `memory/gmail.db` and `memory/gmail-metabolism.log` stay on disk.
  No Nucleus command uses them apart from the scheduled backup, which
  still copies `gmail.db` (see "Settings and files left by an install"
  in the second part), and neither the code nor the install step deletes
  them. Whether the sender list in `gmail.db` is kept for a later sweep is
  the operator's decision.

**What the operator loses.** The inbox sweep (the job woke hourly;
`[gmail] metabolism_cron` decided when it ran, by default daily at 05:00):
the labels, the trash of kill-list senders and of clear junk, the
automatic kill-list promotion and the diary line, and the kill-list
command. Nucleus no longer labels or trashes mail in that mailbox; until
the external agent platform runs a sweep, nothing does.

The second part below belongs to the same round. The README section
"Install round 14" lists the steps of both parts.

## Round 14, second part: the Usage and Status pages (2026-12-10)

The eleventh round kept the Usage page and the Status page until the
operator answered whether they are still opened. The operator's answer
of 2026-12-10: "Usage can never be faithful, so what is the point of it?
Remove it of course. As for the status, it can be removed." This part
removes both pages and every part that only they used. Each part was
checked with a search of the tree before its removal; each group is its
own commit. This part belongs to round 14: it was built from the same
base as the first part (the inbox sweep, above), on its own branch, and
the two were merged into one round with one install.

**Removed: the usage accounting.**

- The dashboard's Usage page (`/usage`), its components, helpers and
  API client, and its `/usage/api` routes (`status`, `summary`,
  `projects`, `nucleus`, `sessions`, `limits`, and `POST refresh`) with
  their handler. The routes get the JSON 404 of an unknown API path.
- `nucleus usage` (`refresh`, `report`, `limits` and the hidden
  `limit-reading`) with its help line, and the `limit-reading` case in
  `main` (its deadline thread and fixed text). The command gets the
  unknown-command answer.
- The status line of the sessions Nucleus starts: the per-session
  settings of a tool-free session no longer carry a `statusLine` that ran
  `nucleus usage limit-reading`, nor the copy of the operator's `padding`
  and `refreshInterval`.
- `core::usage` (refresh, ingest, the Claude Code, Codex and third-runner
  readers, pricing, attribution, the limit readings, the guard, schema,
  store and queries), its 21 wire types, `core::memdir` (only the limit
  readings used it), `runlog::load_agent_map` and the `memchr`
  dependency.
- The distiller's daily usage refresh after its two passes.
- The usage guard: `usage_guard` on a `[[models.provider]]`,
  `Provider::guarded`, the refusal `models-guard-without-reading`, the
  guard parameter of `models::choose_default` and `Chosen::Held`, which
  only the guard produced.
- The third runner's usage rows (`memory/opencode-run-usage/`) and the
  reader fields that carried them; the codex runner's comment that its
  kept session log is counted. Neither runner changes otherwise.
- `[usage]`, `[usage.prices]` and `[usage.guard]` (`UsageConfig`,
  `ModelPrice`, `LongContextPrice`) and their blocks in
  `nucleus.toml.example`.
- `usage.db` as a registered store: the stores commands no longer open,
  migrate, list or copy it.

**Removed: the Status page.**

- The page (`/status`) with its health, container and tunnel tiles, its
  API client, the polling hook only it used, and the shared tile
  component (`components/Tile.tsx`) only those tiles used.
- Its routes `/api/dashboard/health`, `/docker` and `/tunnel` with their
  handler, state and wire types (`HealthOverview`, `HealthCheck`,
  `DockerResp`, `DockerContainer`, `TunnelResp`), the tunnel probe of the
  public dashboard URL, and the container engine client the dashboard
  crate no longer needs. The routes get the JSON 404 of an unknown API
  path.
- The sidebar's "observability" group, empty once both pages went.
- The section header component only the Usage page used.

**Kept on purpose.**

- The focus timer and every other Home widget, and the `/api/home`
  routes.
- `StatusPill`: the Documents page uses it. (Corrected 2026-12-10: this
  line said that `StatusPill` and the shared `Tile` stay because the Home
  widgets and the Documents page use them. Neither uses that `Tile`: the
  Home widgets have their own `Tile` in `components/home/shared.tsx`,
  and the Documents page has `DocumentTile`. The Status page's tiles
  were its only callers, so `components/Tile.tsx` was removed as well.)
- `/api/health`, the open infra route that install checks use.
- `public_urls`: the dashboard reads it for its own origins (ADR-053).
- The session settings' `permissions.deny`, the file-tool deny rules of
  the program's folder; a test fixes its value and was run against the
  code before the change with the same result. The `hooks` key the brief
  named is not in this tree: the skill-use hook went in the fourth round.
- `models::choose_default` and the codex and opencode runners: whether
  they stay waits for the operator.
- The `[whatsapp.texts.infra_reasons] usage_limit` text: it names the
  account's usage limit in a WhatsApp notice, not this accounting.
- The off-site backup's bucket usage (`chores/backup/src/offsite*`): the
  size of the storage bucket, a different part.
- The reserved local-page slugs `status` and `usage`, like the slugs of
  pages removed in earlier rounds.

**Settings and files left by an install.** A `nucleus.toml` that still
has `[usage]`, with or without its subtables, loads with one warning
line: `warning: ignoring the removed [usage] section in nucleus.toml`. A
provider that still has `usage_guard = true` or `false`, on any runner,
loads with one warning line (`warning: ignoring the removed usage_guard of
[[models.provider]] in nucleus.toml`); its table is not refused, so the
fallback model is still chosen. `memory/usage.db`,
`memory/usage-limits/`, `memory/usage-refresh.lock`,
`memory/usage-refresh.log` and `memory/opencode-run-usage/` stay on disk,
and the code deletes no file. No Nucleus command uses them, with one
exception: the scheduled backup still finds `memory/usage.db` and
`memory/gmail.db` like any SQLite file under `memory/`
(`chores/backup/src/plan.rs`, `find_databases`) and copies each with
SQLite's online backup, opening the file for reading and writing
(`chores/backup/src/sqlite.rs`, `snapshot`). Their data stays in the
database files. A backup has a database's copy only when that copy
succeeds: when the read-write copy of one fails (for example in a
read-only folder with a leftover `-wal` file and no `-shm` file), the
backup records the failure (`SQLite copy failed:` and the database's
path), leaves that database and its `-wal`, `-shm` and `-journal` files
out of the snapshot, and still saves a snapshot without them
(`chores/backup/src/lib.rs`, `plan::exclude_file`). Their `-wal` and
`-shm` side files may not stay: when
the backup's connection closes, SQLite may move what a leftover `-wal`
file holds into the database file and delete both side files. The
committed rows stay in the database file. The backup code is unchanged.

**What the operator loses.** The Usage page and `nucleus usage`: no
token or estimated-cost figures and no weekly-limit reading. The status
line that showed the weekly limit in the sessions Nucleus starts; new
sessions have none. The usage guard: task work on the Claude Code account
is never held for the weekly limit. The Status page's health (vault
folder and tmux sessions), container and tunnel tiles. Service outages
are reported by the external uptime monitor, as before; on a Mac,
`tools/launchd/check.sh` still reads the state of the jobs.

**Status of the ADRs this part touches.**

| ADR | Line added |
| --- | --- |
| ADR-015 | Amended 2026-12-10 (fourteenth round, second part): the status page and the usage page with their routes were removed; the dashboard serves Home, documents and the local pages. |
| ADR-016 | Two dated lines: the `/status` page was removed. |
| ADR-023 | Its status line no longer says the usage accounting reads `session_index.db`. |
| ADR-034 | Removed 2026-12-10 (fourteenth round, second part). |
| ADR-049 | Dated lines at §4.3 (the usage guard) and at the weekly-limit reading; in the implementation notes at packages C4 and C5. |
| ADR-051 | A dated line: the status page's tiles were removed. |

The document-level table "Status of the ADRs this round touches" below
carries these lines for the whole round.

The README section "Install round 14" lists the install steps of both
parts, the check, the settings to delete and the files that stay. This
part changes no job or unit; the WhatsApp bot needs no restart.

**The merge of the two parts.** `SessionProfile::run_one_shot` and its
`OneShotOutcome` had two callers, the inbox sweep and the usage probe.
Each part removed one and kept the helper for the other; with both
removed nothing calls it, so it went with the merge. The profiles, their
`spawn` and `transcript_ends_with_clean_reply_async` (`Session::ended_clean`
uses it) stay.

## Fifteenth round (2026-12-20)

On 2026-12-20 the operator decided that the brain-dump pipeline of the
WhatsApp bot and the distiller are no longer used: sessions of the external
agent platform write captures and notes now. Both are removed, with every
part that only they used. Each part was checked with a search of the tree
and with the compiler before its removal.

**Removed: the brain dump.**

- `braindump.ts` and `braindump_flow.ts` with their tests: the planning and
  reply sessions, the review of a plan, the filing of its operations and
  the expiry of old plans. The tmux session `nucleus-whatsapp-braindump` is
  no longer started, nor closed at the bot's start.
- The brain-dump group role: its routing, its place in the target policy
  and its image and document archive. The bot ignores messages in that
  group and refuses to send to it, as long as the group is in no other
  list. A group that was in both kinds of list is an ordinary group now:
  the bot answers there and may send to it. The install steps begin with a
  check for this.
- `ack.ts`, `npm run ack` and the `ack` action of `caller_guard.ts`.
- `PendingPlansStore`, `PendingStore` (which nothing called any more), and
  the creation of their tables `pending_plans` and
  `pending_classifications`.
- `vault_list_note.ts` with its test.
- The brain-dump texts in `texts.ts`; the `.env` keys
  `WHATSAPP_BRAINDUMP_GROUP_NAMES`, `WHATSAPP_BRAINDUMP_CHAT_IDS` and
  `NUCLEUS_PERSONA_WHATSAPP_BRAINDUMP`; the brain-dump persona row of
  `nucleus instance check`. No warning names the keys.

**Removed: the distiller.**

- The `chores/distiller` crate, `nucleus distiller`, its job in
  `tools/jobs.toml` with the launchd and systemd templates, and its
  `agents.toml` entry.
- `core::memory` (`promote`, `merge`, `forget` and the `MEMORY.md` index
  update): only the distiller called it.
- The daily-session continuity of ADR-029:
  `SessionProfile::daily_session`, the session's record of it and the
  `daily_session` functions of `core::chore_state`. The migration that
  creates the `daily_sessions` table stays, because applied migrations are
  not edited; no code uses the table.
- `SessionProfile::one_shot_utility`, `add_dirs` and `max_wait`.
- In `core::diary`: `without_routine`, `has_substance` and
  `prune_routine_only_days`. `[diary] retain_days` and the Rust
  `DiaryConfig`; a file that still has the key loads with one line,
  `warning: ignoring the removed retain_days of [diary] in nucleus.toml`.
- The rules for writing a list note in `core::vault::list_note`
  (`list_note_name`, `list_notes_in`, `leaf_for`).
- The DURABLE section of the daily compaction's summary turn, its parser
  `splitRotationReply`, its vectors and the `memory_flush` diary entry. The
  section existed for the distiller to move into Tier 2.

**Kept on purpose.**

- The diary writers (the WhatsApp bot, `backup`, `vault-check`) and
  `[diary] root`: the `bot-triage` skill reads the WhatsApp diary.
- The daily compaction, its summary turn and the summary's diary entry.
- The Tier 2 folder and `NUCLEUS_TIER2_DIR`: Claude Code loads the folder
  into every session, and `nucleus secrets` scans it.
- `core::vault::list_note::is_list_note_of` and `is_old_name`: the vault
  check, the Home page and the Needs-me notes use them.
- The watermarks of `core::chore_state`: `backup` and `vault-check` use
  them.
- `extractJsonBlock`, moved to `doc_jobs.ts`: the document jobs use it.
- `transcribe.ts`: voice messages in the DM and the group use it.
- The source names `whatsapp-braindump`, `alfred-braindump`,
  `chat-braindump` and `distiller-contemplation` in `[vault_check]
  source_vocabulary`: existing notes carry them, and without them the
  weekly check would report those notes.
- The warning for a leftover `[distiller]` section.

**What the operator loses.**

- A message to the brain-dump group is not filed. When the group is also in
  an ordinary list, the bot answers it as a conversation.
- Nothing deletes diary files any more. The distiller deleted files older
  than seven days and days with only routine entries. The files under
  `memory/diaries/` now grow by about 1 MB a month and stay until someone
  deletes them.
- Nothing in Nucleus moves an observation from the diaries to Tier 2 or to
  the vault. A session that learns a lasting fact writes it itself
  (CLAUDE.md Rule 9).

**Files an install leaves.** `memory/distiller.log`,
`memory/diaries/distiller/`, the `_pending.md` files in the diary folders,
the two tables in `memory/whatsapp.db` and the distiller's rows in
`memory/chore_state.db` stay on disk, and no step deletes them. No code
uses them for the removed features. The backup still copies all of them
with the rest of `memory/`, and `nucleus secrets` still scans the text in
the two databases.

The README section "Install round 15" lists the install steps. The
WhatsApp bot needs a restart that is confirmed: `tools/restart-bots.sh`
skips the bot with exit code 0 while the outbound queue has a pending
message, and the old bot goes on filing captures until it is restarted.

## Consequences

**At install after round 15.** The README section "Install round 15" lists
the steps: check the ordinary group lists for the brain-dump group, remove
the distiller job, install the binary, restart the WhatsApp bot and confirm
that a new process runs the new code, close the two unused tmux sessions,
check, and delete the settings nothing reads.

**At install after round 14.** The README section "Install round 14"
covers both parts in one run on each machine: the steps to stop and
remove the `gmail-metabolism` job (first: on Linux the job check at the
end of `tools/build.sh` fails while its units are installed), to install
the new binary and rebuild the web app, to restart and check the dashboard (the removed
Usage and Status routes answer `404`), to check that `nucleus
gmail-metabolism` and `nucleus usage` are unknown commands, and the
settings to delete (`[gmail]`, `[usage]` and `usage_guard`, each a
warning until then). `memory/gmail.db`, `memory/gmail-metabolism.log`,
`memory/usage.db` and the other usage files stay on disk; no step deletes
them. The `[gmail]` section is deleted only after the new binary is
installed, because the previous binary refuses a `nucleus.toml` without
it. The WhatsApp bot needs no restart.

**At install after round 11.** The README section "Install round 11"
lists the setting to delete, the steps to install and check the new code,
and the frozen stores to delete after the check. No job or unit changes;
the WhatsApp bot needs no restart.

**At install after round 10.** The README section "Remove round 10
settings" lists the setting to delete. No job or unit changes.

**At install after round 9.** The README section "Remove round 9 settings
and files" lists the setting to delete and the files the unlock wrote. No
job or unit changes. The web app must be rebuilt and the dashboard
restarted: `tools/build.sh` installs the binary but does not build
`nucleus-dashboard/web/dist`, which the dashboard serves from disk.

**At install after round 8.** The README section "Remove round 8 jobs and
settings" lists the job to unload, the settings to delete and the file
that stays on disk.

**At install after round 7.** The README section "Remove round 7
settings" lists the `.env` key to delete, the `nucleus-chat` tmux session
to close and the files that stay on disk. No job changes.

**At install after round 6.** The README section "Remove round 6 jobs and
settings" lists the jobs to unload, the settings to delete and the files
that stay on disk.

**At install after round 3.** The README section "Remove round 3 jobs and
settings" lists the jobs to unload, the `.env` and `nucleus.toml` keys to
delete and how to handle a stored `discord-home` reminder.

**At install after round 4.** The README section "Remove round 4 jobs and
settings" lists the jobs to unload, the new `needs-you-tick` job, the
`.env` and `nucleus.toml` keys to delete and the files that stay on disk.

**At install after round 5.** The README section "Remove round 5
settings" lists the `.env` keys to delete, the file that stays on disk and
the home server's off-site key change.

**At install on an existing clone.** A `nucleus.toml` that still has
`[approvals]`, `[sandbox]`, `[checked_output]`, `[[service]]`, `[instance]`,
`[[models.level]]`, the learner notice keys or the profile-only `[agents]`
keys still loads; each retired section is ignored with one warning line. The
operator should remove those sections, and move any `[approvals.dashboard]`
settings to `[operator_auth]` first (2026-12-09, ninth round: not any more;
`[operator_auth]` is retired too, so both are deleted). The `services-check` job must be
unloaded and its unit file removed. The approval hooks are removed with
`tools/hooks/uninstall-approvals.sh` (run with `--dry-run` first), the
profile session-start hook is removed from the Claude Code settings, and the
installer-owned `sandbox` entries are removed from those settings. The
first install across the generations protocol change follows the order in
[ADR-043-implementation-notes.md](ADR-043-implementation-notes.md). The
README section "Remove features retired by ADR-052" lists the steps.

2026-12-10, eleventh round: `tools/hooks/uninstall-approvals.sh` is gone.
An existing clone runs nothing for the approval hooks, because both
installs no longer have them. The other steps above stay; the README
section "Remove retired settings" lists them.

**At install after round 2.** Remove the jobs `work-tick`, `node`,
`vault-sync`, `swarm-report`, `swarm-clone`, `machine-upkeep` and
`skill-learner-machine` if installed. Old `[work]`, `[intake]`,
`[swarm]`, `[nodes]` and `[vault_sync]` sections load with one warning
each and can be removed from the settings.

**Protection lost, and what replaces it.**

- The commit guard still scans every commit.
- A session can write anywhere its user account can write. The delete
  guard still lists and confirms every delete and overwrite.
- A failed check after an install no longer rolls back by itself. Since the
  sixth round there is no rollback command: `tools/build.sh` prints the
  commands that go back to the previous commit with the database copies it
  made before the install, and the operator runs them.
- Service outages are reported by the external uptime monitor, not by
  Nucleus.

**Simpler.** Before this ADR, the branch changed 416 files against `main`,
with 4,239 lines added and 62,139 lines removed
(`git diff --shortstat main...HEAD`).

## Status of the ADRs this round touches

| ADR | Status line after this round |
| --- | --- |
| ADR-001 | Amended 2026-12-10 (round 14): slice S10 (ADR-007) is removed: the calendar half in the fourth round, the inbox sweep in round 14. Amended 2026-12-20 (fifteenth round): the `distiller` crate was removed. |
| ADR-002 | Amended 2026-12-20 (fifteenth round): nothing in Nucleus writes Tier 2 any more (`core::memory` was removed); sessions write it. |
| ADR-004 | Amended 2026-12-09 (ninth round): the dashboard's diary page and its API were removed; the diaries, their writers and the distiller are unchanged. Amended 2026-12-20 (fifteenth round): the distiller, the deletion of old diary files and `[diary] retain_days` were removed; the diaries and their writers stay. |
| ADR-005 | Amended 2026-12-20 (fifteenth round): the brain-dump pipeline was removed; the vault layout and its rules stay. |
| ADR-005a | Withdrawn 2026-12-20 (fifteenth round). The review step went with the brain dump. |
| ADR-005b | Amended 2026-12-20 (fifteenth round): the brain-dump group and its persona context were removed; the DM mode is unchanged. |
| ADR-006 | Withdrawn 2026-12-07. The reminders were removed in the fourth round. |
| ADR-007 | Withdrawn 2026-12-10 (round 14): the inbox sweep, its job, its store registration and the `[gmail]` settings were removed; the calendar half had gone in the fourth round. `memory/gmail.db` stays on disk; only the scheduled backup still opens it, to copy it. |
| ADR-008 | Amended 2026-12-07: skills stay; the reminder `system_prompt` extension (skill-fires) was removed in the fourth round. |
| ADR-009 | Amended 2026-12-10 (round 14): the Gmail venue and `NUCLEUS_PERSONA_GMAIL` were removed; WhatsApp is the one venue. Amended 2026-12-20 (fifteenth round): the brain-dump persona context was removed. |
| ADR-010 | Amended 2026-12-10 (round 14): the `gmail-metabolism` job, its agent entry and its settings were removed; the text still lists them as written. Amended 2026-12-20 (fifteenth round): the `distiller` job was removed; the text still lists it as written. |
| ADR-012 | Withdrawn 2026-12-08 (seventh round). The canvas was removed with the dashboard chat. |
| ADR-015 | Amended 2026-12-08 (seventh round): the chat page, its API, its daily compaction and its status page check and glance were removed. Amended 2026-12-08 (eighth round): the Blocked page, its sidebar entry and its badge were removed. Amended 2026-12-09 (ninth round): the operator access page and the browser unlock were removed (every read route refuses a cross-site request; no route needs an unlock), and the diary page with its API and the status page's diary glance. Amended 2026-12-09 (tenth round): the status page's empty glances route and its tile were removed. Amended 2026-12-10 (fourteenth round, second part): the status page and the usage page with their routes were removed; the dashboard serves Home, documents and the local pages. |
| ADR-016 | Amended 2026-12-09 (tenth round): the unread `[distiller] cron` setting was removed; it loads with one warning. Amended 2026-12-10 (round 14): the `gmail-metabolism` agent was removed from the registry. Amended 2026-12-10 (fourteenth round, second part): the `/status` page, which summarized the agents, was removed. Amended 2026-12-20 (fifteenth round): the `distiller` agent was removed from the registry. |
| ADR-017 | Withdrawn 2026-12-07. The skill learner was removed in the fourth round. |
| ADR-018 | Amended 2026-12-20 (fifteenth round): the brain-dump role was removed; the DM and the group archive files as before. |
| ADR-020 | Amended 2026-12-08 (seventh round): the Rust `SessionPool` and `interactive_pool` were removed with the dashboard chat. Amended 2026-12-10 (round 14): `SessionProfile::run_one_shot` and `OneShotOutcome` were removed; their last callers went in the round's two parts. Amended 2026-12-20 (fifteenth round): `SessionProfile::one_shot_utility` was removed; the distiller was its only caller. |
| ADR-023 | Withdrawn 2026-12-07 (sixth round). The session index and `nucleus session-search` were removed. Amended 2026-12-10 (fourteenth round, second part): its status line no longer says the usage accounting reads `session_index.db`. |
| ADR-024 | Withdrawn 2026-12-07. Condition watchers were removed with the reminders. |
| ADR-025 | Amended 2026-12-08 (seventh round): the dashboard chat's daily compaction was removed; the WhatsApp bot compacts as before. Amended 2026-12-08 (eighth round): the unused Rust compaction lock was removed; the bot's lock and `tools/restart-bots.sh` are unchanged. Amended 2026-12-20 (fifteenth round): the DURABLE section and its diary entry were removed; the summary turn and the compaction stay. |
| ADR-029 | Amended 2026-12-20 (fifteenth round): the daily-session continuity and the distiller's watermarks were removed; the watermarks of `backup` and `vault-check` stay. |
| ADR-030 | Amended 2026-12-10 (round 14): `gmail-metabolism` (`messaging/gmail`) is no longer a subcommand of the binary. Amended 2026-12-20 (fifteenth round): `distiller` is no longer a subcommand of the binary. |
| ADR-031 | Withdrawn 2026-12-07 (sixth round). The news fetcher and page were removed. |
| ADR-033 | Amended 2026-12-20 (fifteenth round): the brain-dump flow and `ack.ts` were removed; the turn engine and the tasks are unchanged. |
| ADR-034 | Removed 2026-12-10 (fourteenth round, second part): `nucleus usage`, the usage page and its API, `core::usage`, `[usage]`, the distiller's refresh, the status line and the usage guard were removed; `memory/usage.db` stays on disk; only the scheduled backup still opens it, to copy it. Amended 2026-12-10 (eleventh round): the label reads of `chat.db`, `session_index.db` and `reminders.db` were removed; labels already in `usage.db` stay. |
| ADR-035 | Amended 2026-12-07: the dashboard vault page and its search were removed; the CLI search and the vault check stay. Amended 2026-12-20 (fifteenth round): the brain-dump planner and the distiller, which used the search, were removed; the search and the check are unchanged. |
| ADR-036 | Withdrawn 2026-12-06. The work pipeline was removed in round 2. |
| ADR-039 | Amended 2026-12-07: the off-site job reads its storage key from a systemd credential; the broker was removed in the fifth round. Amended 2026-12-08 (eighth round): off-site problems are no longer on a standing list; the alerts and `nucleus backup offsite report` stay. |
| ADR-038 | Withdrawn 2026-12-07. Skill suggestions and the transcript sweep were removed in the fourth round. |
| ADR-040 | Withdrawn 2026-12-05. Its §6, the dashboard confirmation kept after the withdrawal under `[operator_auth]`, was removed 2026-12-09 (ninth round). |
| ADR-041 | Delete guard active. Write sandbox and reminder command authorization removed 2026-12-05. The guard's walk of `nucleus reminders add` commands (§7) removed 2026-12-09 (tenth round). |
| ADR-042 | Withdrawn 2026-12-06. |
| ADR-043 | Withdrawn 2026-12-07 (sixth round). Revised 2026-12-05: no automatic rollback. |
| ADR-044 | Withdrawn 2026-12-05. |
| ADR-045 | Withdrawn 2026-12-07 except §5 (`nucleus secrets`). The broker, the logins dashboard and page were removed in the fifth round. |
| ADR-046 | Withdrawn 2026-12-08 (eighth round). The list, its daily message, its job, its settings and its page were removed. Revised 2026-12-06: the list is titled "Blocked"; the digest is sent only when it has items. Revised 2026-12-07: the skill suggestion, learned change and failed reminder kinds were removed; `nucleus needs-you tick` sends the digest. Revised 2026-12-07 (fifth round): the login kind was removed. |
| ADR-047 | Replaced 2026-12-06. Node placement and the vault sync service were removed in round 2. |
| ADR-048 | Withdrawn 2026-12-06. The earlier majority-election prototype had already been rolled back. |
| ADR-049 | Replaced 2026-12-06. The swarm, role checks and forwarding were removed in round 2. Amended 2026-12-10 (fourteenth round, second part): the usage guard (§4.3) and the weekly-limit reading of packages C4 and C5 were removed; an old `usage_guard` key loads with one warning. |
| ADR-051 | Amended 2026-12-09 (tenth round): the reserved Home widget id `system-lines` was removed; a settings file that names it is refused as an unknown id. Amended 2026-12-10 (eleventh round): `nucleus home calendar`, `study` and `vault` and `needs-me reminder-fired` and `reminder-fired-batch` were removed; `nucleus home attention` stays. Amended 2026-12-10 (fourteenth round, second part): the status page and its system health tiles were removed. |
| ADR-053 | Amended 2026-12-09 (ninth round): the dashboard sets and reads no sign-in cookie any more (the `__Host-` names, the development names and the expiry of the old names were removed with the unlock); the local pages, their grants and their frame rules are unchanged. |
| ADR-054 | Amended 2026-12-10 (eleventh round): `nucleus home calendar` was removed; the dashboard route reads the delivered file as before. |

2026-12-09, ninth round: ADR-036, ADR-043, ADR-045, ADR-046, ADR-047 and
ADR-049, and the implementation notes of ADR-043, ADR-045, ADR-046,
ADR-047 and ADR-049, said in a 2026-12-05 update that dashboard operator
authentication uses `[operator_auth]` and `nucleus operator-auth`; each got
a dated line that both were removed.

## Where the full earlier code is kept

The complete code as installed on 2026-12-05, with every feature and before
any removal, is commit `a08fba78` in the history of `main`. The branch
`before-swarm-2026-12-03` (commit `bcd7d8f6`) holds `main` as it was before
the merge of 2026-12-05 that brought in these features.
