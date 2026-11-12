# ADR-047 — Multi-machine Nucleus: nodes, placement and vault sync

Date: 2026-11-11
Status: accepted; implemented 2026-11-12 (code, templates, scripts and
tests), not installed: the operator runs the install order of §8. The end
state is deployed directly: the control plane runs on the homelab, the Mac
is a node, placement and vault sync are on. Open: the review of unusual
vault changes (§5, footnote 3). What is built is in
[[ADR-047-implementation-notes]]; the runbook is `tools/deploy/README.md`.

**Relates to:**
- [[ADR-011]] — the tailnet perimeter. Nodes talk only over the tailnet. The
  ACL work that ADR-011 left as future work is partly done: the allow-all
  rule is replaced with rules per device role (§7), and the node daemon and
  Syncthing ports are added to them (the policy snippet is in the
  implementation notes). The dashboard stays tailnet-only: it moves from the
  Mac's Caddy to the homelab's, never to a public route.
- [[ADR-020]] — the Session substrate and DB ownership. A node starts,
  types into and reads tmux sessions with the same Session code; the single
  writer per database stays on the control plane.
- [[ADR-030]] — code signing and the fixed binary path are Mac-only. Linux
  has no signing step. Every launchd job has a systemd unit, generated from
  the same manifest (§4).
- [[ADR-033]] — tasks have a `host`; the Session API works across nodes and
  transcripts return to the control plane.
- [[ADR-040]] — the passkey or TOTP confirmation of §6 is the model for
  the open review of unusual vault changes (§5).
- [[ADR-035]] — the weekly vault check lists any sync conflict the
  resolver leaves; credential notes stay out of search and out of sync.
- [[ADR-036]] — the work pipeline runs on the control plane, the homelab.
  The SHA-256 pins of `git` and `gh` are per machine.
- [[ADR-039]] — the backups cover the homelab: it backs itself up to its own
  HDD (a local repository) and runs the off-site copy; the Mac backs up what
  only it holds.
- [[ADR-026]] — the heartbeat covers the homelab: a system condition watcher
  reports a stopped homelab service.
- [[ADR-041]] — the delete guard is installed on the homelab as on every
  machine; the sandbox is turned on there last (ADR-041 §3).
- [[ADR-043]] — the restore gate's writers lock and early check also hold the fence of a machine the control
  plane moved out of (§8); the move starts a new authorization epoch.
- [[ADR-045]] — each node has its own broker and operational account;
  browser logins run on the Mac until their collections are shared to the
  homelab.

## Context

Nucleus runs on the Mac. The operator wants to reach several machines when
needed, under strict security, starting with the tailnet. Agents on the Mac
should work with the homelab and later other machines. Heavy work should run
on the homelab, which has more RAM and CPU, without losing context. The Mac
is where the operator watches work such as the job-application tasks, and
running Nucleus, his larger projects and other heavy work on it limits what
he can do there. Later there will be more machines and the load will be
spread across them. The design holds for more machines from the start, so
adding one needs no rework.

## Decision

### 1. Nodes with declared capabilities

Each machine runs a Nucleus node daemon, `nucleus node`, reachable over the
tailnet.

- It starts, types into and reads tmux sessions with the same Session code
  as today (CLAUDE.md Rule 4).
- It returns transcripts and results.
- It reports its capabilities: OS, CPU and RAM, toolchains, repos, logins,
  Mac-only apps. It reports its health.
- Callers are checked with Tailscale's identity lookup plus a signed
  request. The identity is the full node name with its login or tag, never a
  self-reported short name. The control plane's signing key is held by a
  signer broker that runs as its own OS user and signs a session request
  only for that task's own worker process; sessions of the operator's user
  cannot read it. The broker trusts the task ledger, which that user can
  write: like ADR-033's checks, this is not isolation.

Orca stays only for coordinating build workers. It is not Nucleus's
transport, for three reasons: its CLI changes between releases, it needs
Electron and Xvfb, and its security model would become Nucleus's.

### 2. Placement

- A task declares its requirements.
- Placement picks a node that matches them and has the most free capacity.
- Any task can be pinned to a machine.

Defaults:

| Node | Work |
|---|---|
| Homelab | All work-pipeline tasks (the `/work` page: eval, refinement, implementation), builds, `cargo test`, heavy project work. A project joins the pipeline when the operator labels its issues with the configured label (ADR-036). |
| Mac | Apple Mail, EventKit, the notch widget, browser logins (until their collections are shared to the homelab, ADR-045), interactive sessions. |
| Either | Everything else, on the node with more free capacity. |

A task that states no requirement and no pin runs on the control plane; a
task leaves it only when it opts in with a pin or a requirement of its own.
Work bound to the control plane's databases, the vault or the Mac declares
it (`needs:db`, `needs:vault`, `needs:mac`, a Mac-only app), and every task a
chat session starts declares the databases and the vault (review of the node
daemon, 2026-11-11).

### 3. Per-machine pins

ADR-036 pins `git` and `gh` by SHA-256. The pins become per machine: each
node resolves and pins its own executables.

### 4. The end state

The operator chose to build and install the end state directly instead of
moving the control plane in stages (2026-11-11).

| Machine | Role | Runs |
|---|---|---|
| Homelab | **control plane** | the databases (all of `memory/`), the WhatsApp and Discord bots, the dashboard (behind its own Caddy on its tailnet address), the reminder tick, the work pipeline and its tasks, every chore (distiller, skill-gap learner, inbox sweep, news fetcher, vault check, bot recycle), the backup to its HDD and the off-site copy, the signer broker, the vault-sync primary |
| Mac | **node** | Mac-only work (Apple Mail, EventKit, the notch widget, browser logins), the operator's interactive sessions, the node daemon, vault sync, its own backup |

- **Placement is on** (`[nodes] enabled` on both machines). A task without a
  requirement or a pin runs on the control plane; a task that needs the Mac
  declares it (`app:Mail`, `login:browser`, `needs:mac`) and the control
  plane places it on the Mac's daemon.
- **Vault sync is on**, the homelab is the primary (footnote 2 is decided).
- **One manifest for the jobs.** `tools/jobs.toml` lists every background
  job once, with its schedule and its role (`control`, `node` or both).
  The launchd plists and the systemd user units are generated from it and a
  test fails when a template drifts. Each machine sets its role in `.env`
  (`NUCLEUS_MACHINE_ROLE`); the install scripts install that role's jobs and
  remove the others.
- **systemd user units** run the jobs on Linux as the worker user, with
  linger on. System services on the homelab: Caddy, the signer broker, the
  off-site backup, Tailscale.
- Mac-only parts stay on the Mac: Hammerspoon, Apple Mail, EventKit, the
  notch widget, code signing (ADR-030). The news fetcher runs on the
  homelab (it owns `news.db`); the widget's feed folder is synced to the
  Mac.

The homelab as a build-worker machine (§6) and the node daemon were built
before this decision. More machines are what the design is built for: each
one is a node with its own role and capabilities.

### 5. The vault on every node

Every machine that runs Nucleus has the Obsidian vault.

- **Syncthing on every node.**
- **Sync gate.** When a node starts or reconnects, it does no vault work
  until it has synced. It tries peers in hierarchy order: the primary
  first, then the other nodes. If no peer is reachable within a timeout,
  it works from its local copy, and every vault read reports the copy's
  age.
- **The primary resolves conflicts.** Syncthing keeps a `.sync-conflict`
  file when two machines edit the same note at the same time. A resolver on
  the primary merges appends (daily notes, brain-dump `append` ops) in time
  order and reports the other conflicts. The weekly vault check (ADR-035)
  lists any conflict file left.
- Writes made while a node is disconnected stay local and sync on
  reconnect, through the same resolver.
- Credential notes are excluded from sync (`.stignore`).
- **Trust boundary today.** Every machine in the vault sync can change or
  delete shared notes. Syncthing propagates such a change to every peer;
  only two edits of the same note at the same time become a conflict. A
  change that no other machine edits at the same time is applied without
  review. The conflict resolver does not authorize incoming changes.
- **Git history on the primary.** The primary commits the vault to a local
  git repository on a schedule, so any change from any machine can be
  found and reverted. This is a history of the vault, not its sync method
  (git as the sync method stays rejected).
- **Open, not decided: a review of unusual changes.** Routine changes from
  other machines (appends, small edits) would apply automatically. Unusual
  ones (note deletions, bulk or large rewrites) would be held, or reverted
  on the primary from the git history, until the operator confirms them
  with a passkey or TOTP code, in the same way as the dashboard
  confirmation of ADR-040 §6. See footnote 3.

### 6. Worker machine requirements

The homelab was prepared as a worker machine for build workers on
2026-11-11. Every worker machine meets these requirements:

- **A dedicated worker user.** Non-root, no groups, no password, linger on
  (its user services run without a login).
- **No uid collision.** The worker user's uid must not match a uid that any
  container on the host runs as, so a process in a container never has the
  worker user's file access on the host. The check runs before the user is
  created and again when a container is added.
- **No sudo.** Where the distribution's default sudo rule lets any user run
  sudo with root's password, a sudoers drop-in denies every command to the
  worker user only.
- **Toolchains and logins as that user.** The toolchains and the logins
  the build workers need are installed for the worker user, not for root.
- **The runtime is bound to the tailnet address only.** The build-worker
  runtime runs as a user service of the worker user and listens only on
  the machine's tailnet address.

### 7. Tailnet access rules per device role

The allow-all grant is replaced with rules per device role:

- every operator device → the HTTPS sites (80/443) on the homelab and the
  Mac;
- the Mac (the machine that coordinates the work) → a worker machine on
  SSH, the build-worker runtime's port and the telemetry ports;
- a second workstation → the homelab on SSH (22) as its only port in
  addition to the general 80/443 rule;
- a worker machine → the Mac on 80/443 (uptime checks).

Hosts are named by address in the rules, so the rules hold with or without
a machine's tag. Tests in the policy guard the Mac's access. For the end
state the node daemon's port (homelab → Mac only) and Syncthing (both
directions, TCP and UDP 22000) are added; the snippet is in the
implementation notes ("Tailnet policy").

### 8. Install order

The homelab first, and tested; then the dashboard moves off the Mac; then
the Mac. Each step has a rollback, and none removes the old path before the
new one is proven (the ADR-011 rule).

1. **The homelab, tested.** The worker user (§6) and linger; the checkout,
   built with `cargo build --release`; the homelab's `nucleus.toml` (the
   final example) and `.env` (`NUCLEUS_MACHINE_ROLE=control`); the signer
   user and broker; Syncthing (vault and news feed folders), with the vault
   sync gate passing; the backup's password file and a first manual backup
   and restore test; Caddy rendered and started on the homelab's tailnet
   address, checked with the hostname pinned to that address. The jobs are
   installed but the bots, the ticks and the dashboard are not enabled (a
   reboot starts none of them) until the move goes live there. Gate: `tools/systemd/check.sh` passes, the
   heartbeat's service watcher fires on a stopped test unit and stops firing
   when it is back, a restore from the homelab's own repository succeeds.
2. **The move.** On the Mac, `nucleus deploy move export --stop` stops the
   control plane's jobs and disables them, refuses while anything is in
   flight, copies the databases with the SQLite backup API and the WhatsApp
   login state into a bundle, and fences the Mac (a fence file that no
   rollback removes; the login state leaves the workspace). The bundle is
   copied to the homelab over the tailnet. Three commands follow, each
   typed in a terminal of its own machine: `nucleus deploy move import
   --from <bundle> --move-id <id>` on the homelab verifies the bundle, takes
   it only if it is the newest move, installs it in standby (still fenced)
   and prints a receipt; `nucleus deploy move hand-over confirm --move-id
   <id> --receipt <receipt>` on the Mac records the hand-over to that one
   machine and signs a go-live code with a key made for this move, which
   never leaves the Mac; `nucleus deploy move live --move-id <id> --start`
   on the homelab verifies the code for its own machine id and installed
   state, starts a new authorization epoch, lifts its fence and enables and
   starts the jobs. Nothing secret travels between the machines. Rollback
   before the confirm: `nucleus deploy move discard` on the homelab and
   `nucleus deploy move reopen` on the Mac. After it: the same move in
   reverse.
3. **The dashboard moves off the Mac.** The hostname's DNS record is pointed
   at the homelab's tailnet address (`tools/caddy/dns-point.sh`, dry run
   first). Rollback: the same script with the Mac's address.
4. **The Mac.** `NUCLEUS_MACHINE_ROLE=node` and the Mac's final
   `nucleus.toml`; `tools/launchd/install.sh` installs the node jobs and
   removes the bots, the ticks and the dashboard, and removes the Mac's
   Caddy when it serves nothing else; then, once the homelab runs, `nucleus
   deploy move retire` (refused while a control job is still installed)
   sets the Mac's stale copy of the state aside and lifts the fence, so the
   node's own jobs can start; `tools/cloudflared/remove-route.sh`
   removes any route to the dashboard left in the Mac's tunnel config; the
   node daemon is installed root-owned and its `[[nodes.callers]]` names the
   homelab's key. Gate: a placed Mac-only task runs on the Mac and its
   transcript returns to the homelab.

## Consequences

- Heavy work and the always-on services leave the Mac. The operator's
  interactive use of the Mac is not limited by builds, tests, pipeline tasks
  or the bots.
- The homelab is a single point for the control plane. The heartbeat's
  service watcher and the backups (its own HDD and the off-site copy) cover
  it; a homelab that is down stops the bots, the reminders and the
  dashboard until it is back.
- A move is an operator step with a fence: while the bundle is in transit
  no machine runs the control plane, and the old machine refuses Nucleus
  commands until it is reopened or receives a move back.
- Every node has a full vault copy. A node that works offline reports the
  age of its copy on every read.
- A compromised machine in the vault sync can change or delete shared
  notes on every machine. Until the review of unusual changes is designed
  (§5), the protection is the primary's git history, from which the
  operator finds and reverts the change.
- Conflicts that the resolver cannot merge wait for the operator in the
  weekly vault check.
- Each node needs its own pins, its own broker and operational account
  (ADR-045) and, on the Mac, its own signing identity (ADR-030).
- The operator's Claude Code sessions on the Mac keep their transcripts on
  the Mac; the homelab's chores (the skill-gap learner, session search) see
  the homelab's sessions.
- Orca remains a dependency for build workers only.

## Rejected alternatives

- **git for the vault.** Rejected by the operator.
- **Obsidian Sync.** Rejected by the operator.
- **A vault service that every read goes through.** It adds a dependency on
  the vault machine being up.
- **Orca as Nucleus's transport between machines.** Its CLI changes between
  releases, it needs Electron and Xvfb, and its security model would become
  Nucleus's.

## Open questions / footnotes

1. The sync gate's timeout values are the `[vault_sync]` defaults
   (`reach_timeout_secs` 120, `sync_timeout_secs` 900); the hierarchy order
   beyond the primary is the listed order of `[[vault_sync.peers]]`.
2. The primary is the homelab (decided with the end state, 2026-11-11).
3. The review of unusual vault changes (§5) is open: which changes count
   as routine and which as unusual (deletions, bulk rewrites, a size
   threshold for a large rewrite), whether unusual changes are held before
   they apply or reverted after, and how the primary does this with
   Syncthing. Its confirmation uses a passkey or TOTP code, in the same way
   as ADR-040 §6.
4. The primary's git commits of the vault run hourly (`history_cron`
   default); a different schedule is a `nucleus.toml` setting.
5. In the installed Orca release, pairing a new client needs: stop the
   unit, run `serve` in the foreground with the same bind, run `orca
   environment add`, start the unit.
6. Never install a package that provides `/usr/bin/orca` on a worker
   machine: that is the GNOME screen reader, and it would shadow the IDE's
   command.

## Verification

- **Node daemon:** from the Mac, a node call starts a session on the
  homelab, types a prompt, reads the reply and returns the transcript. A
  call from a tailnet device that is not allowed, or with a bad signature,
  is refused.
- **Capabilities:** each node's report lists its OS, CPU, RAM, toolchains,
  repos, logins and Mac-only apps; a missing toolchain is absent from the
  report.
- **Placement:** a task that requires a Mac-only app goes to the Mac; a
  pipeline task goes to the homelab; a pinned task goes to its machine;
  with two matching nodes, the one with more free capacity is chosen.
- **Pins:** each node pins its own `git` and `gh`; a changed file on one
  node blocks only that node's steps.
- **Sync gate:** a node restarted while its peers are reachable does no
  vault work until synced; with every peer down past the timeout, vault
  reads report the copy's age.
- **Conflict resolver:** two machines appending to one daily note at the
  same time produce one note with both appends in time order; a conflicting
  edit of the same paragraph is reported and listed by the vault check.
- **Credential notes:** a credential note is absent on every peer.
- **Vault history:** a note changed and a note deleted on one machine are
  each visible in the primary's next scheduled git commit and can be
  restored from it.
- **Worker machine:** the worker user cannot sudo; its services run without
  a login; its uid matches no uid that a container on the host runs as;
  the build-worker runtime's port answers on the tailnet address only.
- **Access rules:** the policy tests pass; the second workstation reaches
  the homelab on 22, 80 and 443 and on no other port; a port on the
  homelab that no rule names is refused over the tailnet.
- **Jobs:** every launchd job has a systemd unit; the committed templates
  equal what `tools/jobs.toml` generates; with a role set, only that role's
  jobs are installed and the others are removed.
- **Move:** an export refuses while a WhatsApp message is being sent, a
  turn runs, a task runs, a reminders tick runs or any process holds the
  state; the bundle has every outbound message once (pending ones still
  pending); the source refuses Nucleus commands and has no login state;
  the import refuses a damaged bundle and a target with its own state (or
  sets it aside on request); only the target whose receipt the source
  confirmed goes live, and a copied bundle, receipt or code makes no second
  machine live; the reverse move brings the target's newer state back;
  `reopen` undoes an export before the confirm.
- **Homelab gate (§8 step 1):** the heartbeat's service watcher reports a
  stopped homelab service, and a restore test from the homelab's backups
  succeeds, before the control plane moves.
- **Dashboard:** after the DNS change the hostname resolves to the
  homelab's tailnet address and serves through its Caddy; the Mac serves no
  route to it (no Caddy block, no tunnel rule).
