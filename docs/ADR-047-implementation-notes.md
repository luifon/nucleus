# ADR-047 — implementation notes (stage 2: the node daemon; §5: vault sync)

Date: 2026-11-11 (review fixes the same day: see "Review fixes")
Scope: the stage-2 build of [[ADR-047-multi-machine-nodes]]: `nucleus node`,
caller authentication, capabilities, placement and the task `host`; and the
Nucleus side of the vault sync (§5), in "Vault sync" below. Syncthing itself is
not installed or configured by this build.

## Switch

Everything sits behind `[nodes] enabled` in `nucleus.toml`, default `false`.
While it is off:

- no task is placed; `host` stays NULL and every task runs on this machine
  exactly as before (the worker code path is the old one); `needs:db` and
  `needs:vault` (which every chat-started task declares) are met here;
- `nucleus tasks start --host/--requires` is refused;
- a task that carries a pin or requirements (created while nodes were on)
  fails at placement with a clear error instead of running somewhere else;
- `nucleus node serve` refuses to start.

## Code map

| Piece | Where |
|---|---|
| Config `[nodes]`, `[[nodes.callers]]`, `[[nodes.peers]]` | `core/src/config.rs` (`NodesConfig`) |
| Tailnet identity (`whois`): LocalAPI socket, `tailscale whois --json`, fixed table for tests | `core/src/node/identity.rs` |
| Ed25519 request signatures, nonce cache | `core/src/node/sign.rs` |
| Signer broker (holds the key; signs only a task's own worker requests) | `core/src/node/signer.rs` |
| Capability report and health | `core/src/node/capabilities.rs` |
| Placement (requirements + free capacity + pin) | `core/src/node/placement.rs` |
| Daemon (axum on the tailnet address) | `core/src/node/server.rs` |
| Client (control plane) | `core/src/node/client.rs` |
| CLI `nucleus node serve|signer|keygen|pubkey|caps|check` | `core/src/cmd/node.rs` |
| Task `host`, `host_pin`, `requirements` (tasks.db v9), placement, remote drive | `core/src/tasks.rs` |
| `tasks start --host --requires` | `core/src/cmd/tasks.rs` |
| systemd user unit template | `tools/systemd/nucleus-node.service.example` |

## Authentication

Every daemon request is checked twice before a handler runs:

1. **Tailnet identity**, before the body is read. The connection's source
   must be a tailnet address, the `x-nucleus-caller` header must name a
   `[[nodes.callers]]` entry, and tailscaled (`whois`, answers cached per
   address for 5 s) must say the peer is that caller: its **full MagicDNS
   name** (`Node.Name`, assigned by the coordination server), its
   `tailscale_login` (an owned device) or `tailscale_tag` (a tagged device),
   and `tailscale_stable_id` when set. A short machine name never counts:
   it is what a device reports about itself. `serve` refuses a caller entry
   without a full name and a login or tag; the client checks peers the same
   way. At most `[nodes] max_connections` requests are served at once.
2. **Signature.** Ed25519 over `nucleus-node-v1`, target node, caller,
   method, path with query, unix time, nonce and SHA-256 of the body. The
   target node's name is inside, so a request for one node is refused by
   another. A time outside `clock_skew_secs` (default 60 s), a time before
   the daemon's start (no backward allowance: the nonce cache starts empty
   at each start) and a nonce already seen are refused.

Refusals answer 401 with a generic body; the reason is logged on the node.
The client checks the node the same way before sending: the peer URL must be
an `http://` IP literal on the tailnet (no DNS), and tailscaled must say the
address is the configured peer (full name, login or tag).

## Signing (the signer broker)

The control plane never reads its signing key. `nucleus node signer` holds
it:

- it runs as **its own OS user** (it refuses to run as
  `[nodes] signer_client_uid`, the workspace user) and loads
  `[nodes] key_file` only if that user owns it with mode 0600;
  `nucleus node keygen` is run as that user;
- it listens on `[nodes] signer_socket` and answers only processes of the
  workspace uid (peer credentials; the pid from `SO_PEERCRED`, on macOS
  `LOCAL_PEERPID`); the client refuses a broker that runs as its own uid;
- it signs only this control plane's caller name, configured peers, and
  the routes the task worker uses (capabilities, health, start, submit,
  transcript with a numeric offset, close; never `ask`), with its own time
  and nonce;
- **the ADR-033 caller check on every session request:** it reads
  `[nodes] signer_tasks_db` read-only and signs a start, submit or
  transcript read only when the requesting process is the task's own
  running worker (`runner_pid`), the task is placed on that node, the start
  is for that task and the session is the task's recorded session. Closing
  the session of a finished task is allowed to any workspace process (the
  sweep does it). Capability and health reads need no task.

A key holder can therefore no longer start sessions on a node for nothing,
or read or type into another task's session. **Residual:** the broker
trusts tasks.db, which the workspace user can write; code of that user that
forges a running task row with its own pid gets a session started for the
forged task (ADR-033 records the same limit: "do not work around these
checks"; it is not isolation). Not built here: the broker's service
templates (a system launchd daemon with `UserName` on the Mac, a system
unit with `User=` on Linux) and the OS user itself; until the operator sets
them up, `signer_socket` is unset and no node is called (fail closed).

Keys: nodes hold only public keys. The daemon binds only a Tailscale address
(100.64.0.0/10 or fd7a:115c:a1e0::/48); a wildcard, LAN or loopback bind is
refused.

## Daemon sessions

`POST /v1/sessions` takes a task id, a worker profile, an optional working
directory and the posture digest. The node builds the session itself with
`tasks::worker_profile`, the same function the local worker uses, so a
remote session has the local posture: the worker prompt, the worker and
profile denylists on top of the node's own Settings denylist, and
`NUCLEUS_SESSION=worker` + `NUCLEUS_TASK_WORKER=<id>` in the `claude` start
environment, which the process-tree caller checks on the node read (the
node's tasks CLI and session-send refuse the session). The worker is also
told it is not on the control plane (no databases, no vault). The caller
cannot pass a prompt, tools or environment. **Posture:** the control plane
sends `tasks::worker_posture` (a digest of the permission mode, denied and
allowed tools and prompt it would give the profile); a node whose own digest
differs answers 409, so a looser `[claude]` on a node cannot give remote
workers more than local ones. A working directory must exist inside
`[nodes] workdir_roots` after symlinks are resolved; none means the node's
workspace root.

A session belongs to the caller that started it (others get 404) and counts
against `max_sessions` together with the node's own running Nucleus tasks
(its tasks.db, read-only); a start past it is refused with 503 (slots are
reserved under a lock). It is closed when its owner closes it, when nobody
read it for `orphan_after_mins` (its control-plane worker died), and when
the daemon stops.

**Stop, crash, restart.** The daemon's windows live in its own tmux session
(`[nodes] tmux_session`, default `nucleus-node`, refused if equal to
`[tasks] tmux_session`), and every session is recorded in
`memory/node/sessions.json` (mode 0600). On stop it waits at most
`shutdown_grace_secs` (default 10 s, below the unit's `TimeoutStopSec`) for
in-flight requests, then closes every session, killing the window of one a
request still holds. On start it reconciles: a recorded session whose window
(id and `task-<id>` name in its tmux session) and transcript (same inode)
are intact is **adopted**: its worker keeps reading it, it takes no new
prompt. Every other recorded session, and every unrecorded `task-*` window
in its tmux session, is **ended**. Each decision is logged to
`memory/node/reconcile.jsonl` and to the daemon log; a worker that reads an
ended session is told it is not alive and fails at once.

`serve` runs only from the operator's terminal or detached (systemd/launchd):
never from a Nucleus session, and not inside the operator's own Claude Code
session (its variables would reach every worker through the tmux server).
`signer` runs from a terminal or detached, never inside a Claude Code
session. `keygen`, `pubkey`, `caps` and `check` are the operator's. All
decided from the process tree (`proc_tree::origin`), per Rule 13.

## Install

The daemon's remote workers run as the daemon's user, so `serve` refuses to
start when that user can change the daemon's binary or its directory, or
`nucleus.toml`, `.env` or the working directory they are read from. Install
the binary root-owned and run from a root-owned configuration directory
whose `.env` points `NUCLEUS_WORKSPACE_ROOT` at the writable workspace (the
unit template shows it). `[nodes] allow_writable_install = true` is for
development only and makes health report the problem.

## Placement and the remote worker

The control-plane worker (`nucleus tasks run`) claims its slot as before, then
places the task:

- nodes off → here, nothing recorded;
- a task with a working directory (the ADR-036 pipeline) → here: its clone
  lives on this machine. A pin elsewhere fails, and so do requirements this
  machine does not meet;
- **no requirement and no pin → here, the control plane.** A task leaves
  the control plane only when it opts in: a pin to a node, or a requirement
  of its own (the ADR's "Either" row applies to tasks that state what they
  need). Every task a chat session starts declares `needs:db` and
  `needs:vault` (its conversation keeps reminders, tasks and notes on the
  control plane), and a chat session still cannot pass `--host` or
  `--requires`;
- requirements that only the control plane meets (`needs:db`,
  `needs:vault`) or a pin to the control plane → here;
- otherwise the local report (running local tasks against `max_sessions`,
  marked as the control plane with the databases and the vault) and the
  report of every peer that answers go to `placement::place`: the pin if
  any (it must meet the requirements and have a free slot, or the task
  fails), else the matching node with a free slot and the most free
  capacity (free slots, then available RAM, then lower load per CPU, then
  name). A node's claim to hold the databases or a current vault is
  ignored. Peers that do not answer are skipped and named in the error when
  nothing fits. A chosen node without a client is an error, never a silent
  run here.

Requirement keys: `os:`, `toolchain:`, `repo:`, `login:`, `app:` (a Mac-only
app, implies macOS), `ram:`, and `needs:db`, `needs:vault`, `needs:mac`.

`host` is recorded with a `placed` event. A remote task is driven through the
client: the node starts the session, the brief is typed through
`/submit`, and the worker polls `/transcript` every second (15 s timeout per
poll, so a hung node does not hold back a cancel), appends each chunk to
`memory/logs/tasks/<id>.transcript.jsonl` (mode 0600; recorded as the
task's `transcript_path`, so the transcript is on the control plane) and
feeds the same `TurnTracker` as a local task. Cancel, the runtime limit and
the heartbeat work unchanged; the worker closes the remote session when it
stops, and the sweep closes the remote session of a task it marks
interrupted. A node that does not answer for 2 minutes, a closed or ended
remote window or a replaced transcript fails the task. `tmux_window` reads
`<node>:<window>`, which the local window cleanup ignores. The client reads
node answers up to 24 MiB and checks a started session's id (a UUID) and
window (`@N`) before storing them.

## Linux

The process-tree reader already had a `/proc` backend (`/proc/<pid>/stat`,
`cmdline`, `environ`, `exe`). This build adds a Linux test that a process
below a marked ancestor is classified as that ancestor's session even when its
own environment drops the marker, and the live-ancestry test passes on Linux.
Memory comes from `/proc/meminfo`, load from `getloadavg`. The systemd user
unit template is `tools/systemd/nucleus-node.service.example`: an installed,
root-owned binary and configuration directory, `KillMode=process` (a stop
signals the daemon only; the tmux server, which may hold other sessions of
the user, survives, and the next start reconciles), and no ordering on
`tailscaled.service` (a user unit cannot order on a system unit; the
10 s restart retries the bind until Tailscale is up). No launchd
template was added for the daemon, because `tools/launchd/install.sh`
installs every template it finds and the Mac does not need a daemon in
stage 2.

## Tests

Fake tailnet identities (`identity::Fixed`), a fake session backend
(`server::tests::FakeHost`), a fake task ledger for the broker and an
in-process key for the client (`signer::LocalKey`), on 127.0.0.1; no real
daemon, broker, tailnet or `memory/*.db`. Covered: whois parsing and the
LocalAPI socket protocol; full-identity matching (short names, logins, tags,
stable ids); tailnet address and bind checks; signature, tamper, replay
(also across a restart), staleness and wrong-target refusals; an unknown key,
an unknown caller, a connection from another tailnet node or a look-alike
device, a non-tailnet source refused before whois, an address tailscaled does
not know, and a client refusing an imposter node; the broker's routes, its
uid, caller, target and own-worker checks, its read-only tasks.db read and
the socket round trip; a full session round trip (spawn, full node, submit,
transcript chunks, ask, close); posture mismatch; the node's own tasks
using slots; working-directory confinement; orphan reaping; reconcile after
a crash (adopt, end, strays, log, ended session read); a stop during a long
request; capability detection with missing toolchains and repos and the
Mac-app path guard; placement (Mac-only app → Mac, database/vault/Mac-bound
work stays, two matching nodes → more free capacity, pin honoured or failing
closed, a silent node skipped); the control-plane default for tasks without
requirements and for chat tasks; requirements of a working-directory task;
nodes-off behaviour; a pinned task driven end to end on the fake node with
its transcript copied back (mode 0600); a closed remote window failing the
task and the sweep closing an interrupted task's session; bounded and
checked node answers; the writable-install refusal; the unit template; CLI
authorization. The macOS-only code (`LOCAL_PEERPID`, `memory_mb`) is not
compiled here.

## Not in this build / open

- Installing and configuring Syncthing, the folder and device pairing, the
  service units for `nucleus vault-sync run`, and the tailnet rules for the
  Syncthing port (§7). The §5 code is built (see "Vault sync").
- Per-machine `git`/`gh` pins (§3) and pipeline tasks on the homelab: a
  pipeline task runs where its clone is, which is still the control plane.
  Moving clones to nodes is the next step for "pipeline → homelab".
- The tailnet ACL rules for the daemon port (§7) are not changed here.
- The macOS Tailscale app has no plain LocalAPI socket; use
  `identity = "cli"` there. The `tailscale` binary is not hash-pinned.
- The dashboard shows `host` only through the wire type; no UI change.
- The signer broker's OS user and service templates are not created here
  (see "Signing"); without them no node is called. Its residual: it trusts
  tasks.db, which the workspace user can write.
- An adopted session takes no new prompt; a worker that needs to type into
  it again after a daemon restart fails.
- Requirements are declared, not inferred: an operator task with a
  requirement only a node meets runs there even if its brief also touches
  the vault, unless it adds `needs:vault`.

## Review fixes (2026-11-11)

| Finding | Fix |
|---|---|
| H1 placement default | requirement-free tasks stay on the control plane; `needs:db/vault/mac`; chat tasks declare db + vault; only the control plane's report claims them |
| M1 key readable by sessions | signer broker as its own OS user, own-worker check from tasks.db, client never loads the key; fail closed without it |
| M2 crash leaves sessions | own tmux session, session records, adopt/end reconcile with a log, bounded shutdown, `KillMode=process` |
| M3 self-reported names | full MagicDNS name + login or tag (+ stable id); short names never match |
| L1 replay across restart | nothing signed before the daemon's start |
| L2 pre-auth cost | tailnet source, known caller and identity before the body; whois cache; request limit |
| L3 trusting answers | bounded reads; session id and window checked |
| L4 silent fallbacks | chosen node without client and unmet workdir requirements fail |
| L5 node posture | posture digest, 409 on mismatch |
| L6 self-modification | `serve` refuses a writable install |
| L7 unit ordering | removed; documented restart |
| L8 copy permissions | 0600 |
| L9 cancel latency | 15 s polls; sweep closes remote sessions |
| L10 capacity | the node's own running tasks count |

## Vault sync (§5)

Built 2026-11-11, behind `[vault_sync] enabled` **and** `[nodes] enabled`
(both default `false`). With either off nothing changes: no read waits or
reports anything, and every `nucleus vault-sync` command but `status` refuses
to run. Nucleus never installs, configures or starts Syncthing; it reads
Syncthing's REST API on loopback with `NUCLEUS_SYNCTHING_API_KEY` (`.env`).

### Code map

| Piece | Where |
|---|---|
| Config `[vault_sync]`, `[[vault_sync.peers]]`, `load_vault_sync` | `core/src/config.rs` (`VaultSyncConfig`) |
| Syncthing REST client (read-only, loopback only) and the fake API for tests | `core/src/vault/sync/syncthing.rs` |
| Sync gate and monitor | `core/src/vault/sync/gate.rs` |
| Gate state file and the read guard | `core/src/vault/sync/state.rs` |
| Conflict resolver and `memory/vault_sync.db` | `core/src/vault/sync/conflict.rs` |
| `.stignore` credential block | `core/src/vault/sync/stignore.rs` |
| The primary's git history of the vault | `core/src/vault/sync/history.rs` |
| CLI `nucleus vault-sync run\|gate\|status\|resolve\|conflicts\|stignore\|commit` | `core/src/cmd/vault_sync.rs` |
| Vault check `sync_conflict` finding (vault_check.db v3) | `core/src/vault/check.rs`, `chores/vault-check` |
| Read guard on the vault reads | `core/src/cmd/vault_search.rs`, `chores/vault-check`, `nucleus-dashboard/api/src/handlers/vault.rs` |

### Sync gate

`nucleus vault-sync run` (a terminal or a service; never a Nucleus or
Claude Code session) writes `syncing` to `memory/vault_sync/state.json` at
start and runs the gate. Every `poll_secs` (5 s) it reads
`/rest/system/connections`, `/rest/db/status` and `/rest/db/completion`.
The peer it syncs with is the first **connected** one in hierarchy order:
the `[[vault_sync.peers]]` entry with `primary = true` first, then the
others as listed (`gate_order`). The vault is synced when the folder state
is `idle` with nothing left to pull and the completion against that peer is
100% with no bytes or deletes left. If the primary connects while the gate
waits on another peer, the gate switches to it.

- No peer reachable within `reach_timeout_secs` (120 s), or Syncthing's API
  not answering for that long → `local`.
- A reachable peer that does not finish within `sync_timeout_secs` (900 s)
  → `local` too, with that reason, so a stuck transfer cannot stop vault
  work for ever.

After the gate the monitor keeps asking: synced and still in sync refreshes
the time of the last confirmed sync; every peer gone (or the API silent)
writes `local`; a peer back on a node in `local` runs the gate again
("reconnect"). The state keeps the last confirmed sync across restarts.

Footnote 1 of the ADR (timeouts, order beyond the primary) is still open:
the values above are defaults in `nucleus.toml`, and the order beyond the
primary is the listed order.

### What a vault read does

The read guard (`vault::sync::state::read_guard`, deciding with the pure
`assess`) runs before:

- `nucleus vault-search` (also `--reindex`): during the gate it waits up to
  `read_wait_secs` (30 s), then fails with "the vault is syncing"; on a local
  copy the text output starts with a line like `(vault sync: working from the
  local copy for 12 min (no peer reachable within 120 s); last synced 3 h 5
  min ago with homelab)` and the JSON carries `vault_copy`;
- `nucleus vault-check`: the same wait; the notice goes to stderr;
- the dashboard's `/vault/api/recent`, `/file`, `/buckets`, `/search`: no
  wait — 503 during the gate; on a local copy the answer is normal and
  carries the line in the `X-Nucleus-Vault-Copy` header. `/check/*` reads the
  check database only and is not gated.

A missing state file ("the sync gate has not run on this machine") and a
state the monitor has not refreshed for `state_stale_secs` (300 s) are
reported the same way and never block. **Not covered:** reads and writes
that sessions make with their own file tools, and the TypeScript brain-dump
writer; they do not pass the guard. The guard is the code paths Nucleus
owns.

### Conflict resolver (primary)

`run` on the primary runs a pass every `resolve_every_secs` (60 s);
`nucleus vault-sync resolve` runs one by hand. For every
`<stem>.sync-conflict-<date>-<time>-<device>.<ext>` copy in the vault
(through the ADR-035 walk, so excluded paths are never touched):

1. Same text, or one copy is the other plus lines at the end → the longer
   one is kept.
2. Otherwise the resolver looks for the common earlier version in the
   primary's git history: the newest committed version of the note (last
   50 commits) that **both** copies start with, at a line boundary. Found →
   the note becomes that version plus both additions in time order: by
   their `## HH:MM` headings when every added block has one, else the
   addition of the copy that was changed earlier (modification times) goes
   first. An empty earlier version never counts.
3. Anything else → reported: an open row in `memory/vault_sync.db`
   `conflicts` (one per conflict file, re-detection does not duplicate it,
   closed when the file is gone). `nucleus vault-sync conflicts` lists them;
   the weekly vault check lists the files as `sync_conflict`. Also reported:
   a non-note conflict file, a copy over the size limit, a note that is
   gone.

A merge rewrites the note through a temporary file in its folder and a
rename, only when the note is still the file that was read (device, inode,
size, nanosecond mtime; otherwise the next pass retries). Each resolved
conflict copy is moved out of the vault to
`memory/vault_sync/resolved/<time>/<path>` (never deleted) and recorded in
`resolutions`; Syncthing propagates the removal. A conflict copy of a note
whose content the credential detector flags is neither merged nor listed
(counted only). `vault_sync.db` has one writer, this module.

**ADR-046 (integration, 2026-11-11):** `needs_you::sources::VaultConflicts`
lists every open row of `conflicts` as a `vault conflict` item with a
code-owned line ("vault conflict #N · a sync conflict the resolver could
not merge → merge it by hand; `nucleus vault-sync conflicts` shows #N"); the
note's path and the reason stay out of the line and the daily message.
`vault_sync.db` declares its `SCHEMA` and is in the ADR-043 registry.

### Credential notes and `.stignore`

`nucleus vault-sync stignore` (and `run`, at start and at every
`history_cron` match, on every node) writes a block between
`// BEGIN nucleus vault-sync` and `// END nucleus vault-sync` in the vault's
`.stignore`; the operator's other lines are kept, unbalanced markers are
refused, a non-regular `.stignore` is refused. The block holds the ADR-035
credential name floor as `(?i)` patterns (without the dot-entry rule:
`.obsidian/` syncs) and every note the content detector (plus
`[vault_search] credential_content_regex`) flags, as an escaped rooted path.
`[vault_search] exclude` (attachments) is a search setting and is not
copied.

**Limits:** the name floor stops a credential-named note before it ever
syncs. A note that becomes a credential note by its content is synced as
soon as it is written, before the next refresh; the refresh then stops
further changes from leaving this machine, but peers keep the copy they
have. Files under `.obsidian/` are not scanned.

### Vault history (primary)

`run` on the primary commits at every `history_cron` match (default hourly;
footnote 4 is still open) and at its first start; `nucleus vault-sync commit`
commits now. The repository is `history_git_dir` (default
`memory/vault_history.git`, refused inside the vault) with the vault as its
work tree. git is resolved from `git_bin` and pinned by SHA-256 for the run
(`work::tools::Pin`), and runs with a cleared environment, no global or
system config, hooks off, no prompt, a code-owned identity. Before every
commit `info/exclude` is rewritten: Syncthing's own files, conflict copies,
the credential floor and the content-flagged notes; a tracked note that
became a credential note is removed from the index (its earlier commits
still hold it: purge with `git filter-repo` if that matters). The schedule
watermark is `vault-sync.history` in chore_state.

Restore: `git --git-dir memory/vault_history.git --work-tree <vault> log --
<path>`, then `checkout <commit> -- <path>` (for a deleted note, the commit
before the deletion).

### Tests

A fake Syncthing REST API (axum on 127.0.0.1, the same routes and JSON
shapes, the API key checked) and temporary vaults and workspaces; no
Syncthing, no real vault, no `memory/*.db`. Covered: loopback-only URL and
key refusal; device ID matching; the gate syncing with the primary first,
falling back to the next peer in order, timing out to the local copy with
no peer, with a stuck peer and with the API down; the monitor going local
on a disconnect and reporting a reconnect, after which the gate runs again;
the read guard waiting, failing, going ahead and reporting the copy's age
(also on the dashboard, with 503 during the gate); conflict-name parsing;
two daily appends merged in time order; untimed appends in modification
order; the newest common history version chosen; same-paragraph edits and
diverging copies without history reported; a resolver pass merging,
reporting, skipping a credential copy, moving the copy out, not duplicating
rows and closing a row when the file is gone; the `.stignore` block (floor,
content-flagged notes, escaping, operator lines kept, idempotent, symlink
refused); the history committing a change and a deletion restorably,
keeping out credentials, Syncthing files and conflict copies, dropping a
note that became a credential note, and its schedule; the vault check's
`sync_conflict` finding and count; command authorization. The dashboard's
web tests were updated for the new count but not run here (no
`node_modules` in this worktree).

### Open

- Footnote 3 (review of unusual changes) is not built: the history is the
  only protection against a bad change from another machine.
- The ADR-046 view and its daily message (the conflicts table is ready as a
  source).
- No service template for `nucleus vault-sync run` (`tools/launchd/install.sh`
  installs every template it finds; add one with the Syncthing set-up).
- Session file tools and the TypeScript brain-dump writer do not pass the
  read guard.
