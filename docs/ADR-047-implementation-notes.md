# ADR-047 — implementation notes (the node daemon, vault sync, the final-state deployment)

Date: 2026-11-11 (review fixes the same day: see "Review fixes")
Scope: [[ADR-047-multi-machine-nodes]]: `nucleus node`, caller
authentication, capabilities, placement and the task `host`; the Nucleus
side of the vault sync (§5), in "Vault sync"; and the final-state deployment
(§4, §8): the jobs manifest and the systemd units, the control-plane move,
the dashboard on the homelab, the machine configurations, the signer user,
Syncthing, the heartbeat and backups of the homelab, in "Final-state
deployment" at the end. Nothing here is installed by the build: every
script is run by the operator, and every one has a dry run.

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
| Approvals of remote workers (ADR-040): the ask types, the hook's socket client, the control plane's decision | `core/src/approvals/remote.rs` |
| The daemon's approvals socket, its in-memory asks and the two approval routes | `core/src/node/server.rs` |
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

## Approvals of remote workers (ADR-040)

Built 2026-11-11. A worker on a node that hits an "ask me first" action
waits for the operator exactly as a local worker does; the node never
records or holds a grant.

- **Marker.** The daemon starts its worker sessions with
  `NUCLEUS_NODE_WORKER=<node>` in the `claude` start environment (with the
  usual `NUCLEUS_SESSION=worker` and `NUCLEUS_TASK_WORKER`). The approval
  hook, git's pre-push check and the delete guard's `nucleus approvals
  request` read it from the process tree (`proc_tree::NucleusSession.node`)
  and give the caller the delivery `Delivery::Task(<task id>)`: its requests
  go to the daemon, never to the node's `memory/approvals.db`.
- **Hook → daemon.** The hook sends the **call**, never an identity: the
  tool name, its input, the working directory and the hash of its own
  resolution; the delete guard sends its delete request; the pre-push check
  sends git's remote, URL and ref updates. One JSON line goes to the
  daemon's socket `memory/node/approvals.sock` (folder 0700, socket 0600).
  The hook checks that the socket's server runs as its own uid and outside
  any Nucleus or Claude session (`remote::ServerCheck`). The daemon checks
  the asker from peer credentials and the process tree: the outermost marked
  ancestor must carry this node's name, a task and a session id, and the
  daemon must run that session for that task. **The daemon builds the
  identity itself** (`remote::resolve_on_node`, review H1, M3): a tool call
  through the hook's own resolver with the node's `[approvals]` scope (a
  resolution that differs from the hook's, a file changed in between, is
  refused, so the files the hook pinned are the ones approved), a delete
  through the local builder (`approvals::delete_identity`). The session is
  the one it identified, the agent the task worker's, no automation; it
  appends the note `runs on node <name> (ADR-047)` (part of the action hash,
  shown to the operator). So the ask's identity is daemon-resolved, not
  asserted by the asking process: whatever a session writes on the socket
  is resolved like a call it runs, and a session asks nothing it could not
  ask by running the call. It holds the ask **in memory** while the hook
  waits (30 s; 8 s for a delete guard request, whose program gets 10 s; at
  most 4 per session), inserted under the sessions lock, so a session that
  closes never leaves an ask behind (review L2). A hook that stops waiting,
  a closed session and a daemon stop drop the ask; the hook then refuses
  the action. The transcript read reports `pending_asks`. A connection holds
  one of 16 gate slots only while its asker is identified and its line is
  read (5 s at most); the wait for the control plane holds none (review
  L3). The probe that notices a hook giving up reads the socket itself, so
  an ask of exactly the size limit is held (review L4).
- **Control plane.** The task's own worker (`follow_remote`) reads the asks
  when `pending_asks > 0` (`GET /v1/sessions/{id}/approvals`) and decides
  each in the **control plane's** store through the hook's own path
  (`hook::submit_local`, `prepush::check_local`) as a background request of
  the task: WhatsApp notice, dashboard, ADR-046 line, expiry. It first checks
  that the ask belongs to the task: the task's recorded session, the worker
  agent label, no automation, the node's note naming the node the task is
  placed on (and no other note of that form), and a shape the node's
  resolver produces: a push's `push-target` notes name exactly its one
  `url` destination, its `ref` destinations and their committed payload
  (`prepush::targets_consistent`), a delete is a Bash command. The answer (`POST /v1/sessions/{id}/approvals/{ask}`, ask ids
  are 32 random hex characters) carries the action hash and manifest hash the
  store recorded; the daemon recomputes them from the ask and refuses
  another action's answer (409), and a second answer (410). The signer
  broker signs both routes only for the task's own running worker, like
  `submit`. With `[approvals] enabled = false` on the control plane the
  answer is a refusal (the node asked because its own approvals are on).
- **Grant.** After the approval the session runs the same action again; the
  daemon forwards it again and the control plane's store uses the grant
  (`used`) and answers `granted` for that one ask. A replayed ask asks
  again. The node never holds a grant: a daemon restart drops only asks
  (the hooks are refused). A grant used by the control plane whose answer
  cannot reach the hook any more (the hook gave up in between, or a
  transport error) is lost, fail closed: the operator approves again; the
  task's log records the answer that did not arrive (review L1).
- **Pre-push.** git's pre-push check of a node's push is decided for the
  task's recorded session (review M1): its request records that session, so
  the worker whose turn ends "waiting for approval #N" waits on it like any
  other request (review M2; it used to end the task "done"), and a hook
  grant covers the push only when that session's own hook used it (L5).
  `claim_prepush` reads a used push row's targets only when they are
  consistent with its destinations, so a push goes only to the URL the
  operator approved. The same binding holds locally (the session the
  process tree names; a caller whose tree names none claims only grants
  recorded without one).
- **Decision message.** The tick never types into a node's session: for a
  `Delivery::Task` row it waits while the task runs and gives the message up
  once the worker is gone. The task's worker types it through the daemon's
  `submit` route while the session waits, and marks it typed; an adopted
  session (daemon restart) takes no prompt, so the message fails and the
  task fails with "its answer could not be typed".
- **Cross-turn failures (ADR-044).** Local and remote workers now share the
  per-turn state (`tasks::Turns`): the failures of every turn reach the
  result, minus the refused call the session runs again after the answer.

**Install.** The approval hook must be installed for the daemon's user on
the node (`tools/hooks/install-approvals-hook.sh`), with `[approvals]
enabled` in the node's settings; without it a node worker's actions are not
held at all. Nothing checks this yet (open).

**Residual (same user, ADR-033).** A worker could remove the socket and
listen on its own: the hook refuses a server inside a session, but one
started detached with the session variables removed is not caught. The
ADR-041 sandbox's `denyWrite` on `memory/node/` closes it (and keeps
sessions from connecting to the socket at all; hooks run outside the
sandbox). Any process of a worker session can still write on the socket;
since the daemon resolves what it sends, it gets only what running the call
would get.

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
10 s restart retries the bind until Tailscale is up). The unit and a
launchd plist are now generated from `tools/jobs.toml` (job `node`, role
`node`); the install scripts install it only on a machine of that role (see
"Final-state deployment").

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
authorization; approvals of remote workers (the asker check from the process
tree, asks waiting in memory with their own answer only (409 for another
action, 410 twice), the per-session limit, a closed session and a daemon stop
refusing the waiting hook, the socket round trip and its modes, the broker's
approval routes, the control plane recording the request for the task and
using its grant once, foreign asks refused unrecorded, a delete's manifest, a
node's pre-push check bound to the task's session, a hook grant covering
that session's pre-push once and no other session's or URL's, a used row
whose push targets are not its destinations covering nothing, forged push
targets and second node notes refused, the daemon resolving a push itself
and refusing a differing resolution, the hook of a node worker sending the
call and getting the control plane's answer, the hook's check of the
socket's server (another uid, a server inside a session), the daemon's
identification of the asker from real peer credentials, an ask of exactly
the size limit, the tick leaving the message to a running task's worker and
giving it up after, and a remote task end to end: a pre-push wait, the
typed decision, the push covered once, and an earlier turn's tool failure
in the result). The macOS-only code (`LOCAL_PEERPID`, `memory_mb`) is not
compiled here.

## Not in this build / open

- Syncthing set-up, the `vault-sync run` service and the tailnet rules for
  the daemon and Syncthing ports are now built (scripts and templates; see
  "Final-state deployment"); none is installed.
- Per-machine `git`/`gh` pins (§3): a pipeline task runs where its clone
  is, the control plane; with the control plane on the homelab, pipeline
  tasks run on the homelab.
- The macOS Tailscale app has no plain LocalAPI socket; use
  `identity = "cli"` there. The `tailscale` binary is not hash-pinned.
- The dashboard shows `host` only through the wire type; no UI change.
- The signer broker's OS user and service templates are built as a set-up
  script (see "Final-state deployment"), not run. Its residual: it trusts
  tasks.db, which the workspace user can write.
- An adopted session takes no new prompt; a worker that needs to type into
  it again after a daemon restart fails.
- The daemon does not check that the approval hook is installed for its
  user (see "Approvals of remote workers").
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
| CLI `nucleus vault-sync run\|gate\|status\|resolve\|conflicts\|stignore\|commit\|history-purge` | `core/src/cmd/vault_sync.rs` |
| Vault check `sync_conflict` finding (vault_check.db v3) | `core/src/vault/check.rs`, `chores/vault-check` |
| Read guard on the vault reads | `core/src/cmd/vault_search.rs`, `chores/vault-check`, `nucleus-dashboard/api/src/handlers/vault.rs` |

### Sync gate

`nucleus vault-sync run` (a terminal or a service; never a Nucleus or
Claude Code session) writes `syncing` to `memory/vault_sync/state.json` at
start and runs the gate. Every `poll_secs` (5 s) it reads
`/rest/system/connections`, `/rest/db/status` and `/rest/db/completion`.
The peer it syncs with is the first **connected** one in hierarchy order
that shares the folder: the `[[vault_sync.peers]]` entry with
`primary = true` first, then the others as listed (`gate_order`). A
connected peer whose completion cannot be read, or whose `remoteState` is
`notSharing` or `paused`, is skipped for the next one. The vault is synced
when **this machine** has nothing left to pull (`/rest/db/status`: `idle`,
no needed files, deletes, folders or links) and there is evidence that the
peer's index has arrived: its `remoteState` is `valid` (a Syncthing that
does not report it counts as valid) and the connection has been up for at
least 20 s (`gate::INDEX_SETTLE`, at least two polls; `startedAt` from
`/rest/system/connections`). Right after a connection comes up local `need`
is 0 only because the peer's changes are not known yet; the settle time
covers that window. `/rest/db/completion` is the **peer's** completion
(what the peer still needs), so it no longer holds this machine back: a
primary that restarts while a laptop pulls a backlog is synced as soon as
it has what it needs itself. If the primary connects while the gate waits
on another peer, the gate switches to it.

- No peer reachable within `reach_timeout_secs` (120 s), or Syncthing's API
  not answering for that long → `local`.
- A reachable peer that does not finish within `sync_timeout_secs` (900 s)
  → `local` too, with that reason, so a stuck transfer cannot stop vault
  work for ever.

After the gate the monitor keeps asking: synced and still in sync refreshes
the time of the last confirmed sync; every peer gone (or the API silent)
writes `local`; connected but not in sync for more than `sync_timeout_secs`
(an `error` folder, a file that cannot be pulled, a long backlog) writes
`local` too, naming the peer, so reads report the copy's age instead of
nothing. A peer back on a node in `local` runs the gate again
("reconnect"); the same stuck peer does not (the gate would only block
reads for another `sync_timeout_secs`), until it is in sync again or
another peer connects. The state keeps the last confirmed sync across
restarts.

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
  check database only and is not gated. A `nucleus.toml` that cannot be read
  is a 503 with a generic text; the error (with the file's path) is logged,
  not sent. The routes parse `[nodes]` and `[vault_sync]` on every request
  (a small file; kept so a switch takes effect without a restart).

A missing state file ("the sync gate has not run on this machine") and a
state the monitor has not refreshed for `state_stale_secs` (300 s) are
reported the same way and never block. **Not covered:** reads and writes
that sessions make with their own file tools, and the TypeScript brain-dump
writer; they do not pass the guard. The guard is the code paths Nucleus
owns.

### Conflict resolver (primary)

`run` on the primary runs a pass every `resolve_every_secs` (60 s);
`nucleus vault-sync resolve` runs one by hand. A pass holds an exclusive
`flock` on `memory/vault_sync/resolve.lock`, so the monitor's pass and a
manual one never run at once (a second waits up to 10 s, then reports that
a pass is running). The walk uses the credential floor and the content rules
only, not `[vault_search] exclude`: a conflict copy in an attachments folder
syncs and is handled like any other. For every
`<stem>.sync-conflict-<date>-<time>-<device>.<ext>` copy:

1. **Contained.** The copies share a run of whole lines (the merge point,
   below); when every paragraph the copy adds after it is also in what the
   note adds (as many times), the note already holds the copy: kept. The
   reverse writes the copy. This covers the same text, an extension, and a
   note the resolver already merged the copy into, so a **second pass over
   a copy is a no-op** (a pass killed between the write and the move, a
   move that failed, two passes before the lock existed).
2. **The base.** The newest committed version of the note (last 50 commits)
   that **either** copy starts with, at a line boundary, must be a start of
   **both**. If only one copy still starts with it, the other changed or
   removed text the history had → reported. This is what stops the review's
   H2 case (an old title-only commit being a start of both while the newer
   paragraph was edited on one side). It also reports "the primary appended
   and committed, the laptop appended offline before that commit": the
   resolver cannot tell that from an edit, so the operator merges it.
3. **The merge point** is the longest run of whole lines both copies start
   with: at least the base, plus any text both received after the last
   commit, which is kept once (review H1: several appends an hour against
   an hourly history; a newer commit that caught a truncated note). It must
   fall between paragraphs (after a blank line, or before a heading on both
   sides); inside a paragraph → reported.
4. **No overlap.** A line of one addition that equals, or is the start of, a
   line of the other (`paragraph A` / `paragraph A edited`), or first lines
   that start with the same two words (`ship on monday` / `ship on
   thursday`), is read as two versions of one paragraph → reported. HTML
   comments (the brain-dump separators) and lines without words are not
   compared.
5. Otherwise the note becomes the shared text plus both additions in time
   order: by their `## HH:MM` headings when every added block has one, else
   the addition of the copy changed earlier (modification times) first.

Anything else is reported: an open row in `memory/vault_sync.db`
`conflicts` (one per conflict file, re-detection does not duplicate it,
closed when the file is gone). `nucleus vault-sync conflicts` lists them;
the weekly vault check lists the files as `sync_conflict`. Also reported: a
non-note conflict file, a copy over the size limit, a note that is gone, no
earlier version in the history.

A merge rewrites the note through a temporary file in its folder and a
rename, only when the note is still the file that was read (device, inode,
size, nanosecond mtime and ctime), checked when it is opened and again right
before the rename; otherwise the next pass retries. Each resolved conflict
copy is then moved out of the vault to
`memory/vault_sync/resolved/<time>/<path>` (never deleted; across file
systems the copy and its folder are fsynced before the source is removed)
and recorded in `resolutions`; Syncthing propagates the removal. A conflict
whose handling fails (an IO error, the database) is logged and counted
(`failed`) and the pass goes on with the others; its row is not closed. A
conflict where the note or the copy is a credential note (by the note's
path or either one's content) is neither merged nor listed (counted only);
the vault check makes the same decision and never names such a note.
`vault_sync.db` has one writer, this module.

**Limits.** The merge never rewrites or drops a line, so a deliberate
deletion is not kept when the other copy still has the text: one machine
removes the last paragraph while the other leaves the note unchanged → the
longer copy wins, silently (the history has both). Without the true common
ancestor (text written after the last commit and changed on one side
before the split) the overlap rule is a heuristic: a rewrite that changes a
paragraph's first words entirely, on a note whose last commit predates the
paragraph, can still be merged as two appends (both versions kept, nothing
lost). The window is at most one history interval.

**ADR-046 (integration, 2026-11-11):** `needs_you::sources::VaultConflicts`
lists every open row of `conflicts` as a `vault conflict` item with a
code-owned line ("vault conflict #N · a sync conflict the resolver could
not merge → merge it by hand; `nucleus vault-sync conflicts` shows #N"); the
note's path and the reason stay out of the line and the daily message.
`vault_sync.db` declares its `SCHEMA` and is in the ADR-043 registry.

### Credential notes and `.stignore`

`nucleus vault-sync stignore` (and `run`, at start and at every poll, on
every node) writes a block between `// BEGIN nucleus vault-sync` and
`// END nucleus vault-sync` in the vault's `.stignore`; the operator's other
lines are kept, unbalanced markers are refused, a non-regular `.stignore` is
refused, and the file is written only when the block changed. The block
holds the ADR-035 credential name floor as `(?i)` patterns (without the
dot-entry rule: `.obsidian/` syncs); every file or folder whose name the
floor matches only once folded (full-width letters, an invisible character
inside the word: `ｐａｓｓｗｏｒｄｓ.md`, `pass<U+200B>words.md`), as an escaped
rooted path, since neither Syncthing nor git folds names (any non-ASCII
excluded name is listed); and every note the content detector (plus
`[vault_search] credential_content_regex`) flags, as an escaped rooted path.
`[vault_search] exclude` (attachments) is a search setting and is not
copied. `run` keeps a `stignore::Collector` that remembers each note's
identity and verdict, so a refresh at every poll reads only the notes that
changed.

**Limits:** the name floor stops a credential-named note before it ever
syncs. A note that becomes a credential note by its content, a credential
note renamed or moved (its rooted path no longer matches), and a new note a
credential is pasted into are listed at the next poll (`poll_secs`, 5 s);
Syncthing may send the file in that window (its watcher waits about 10 s,
so usually it does not), and peers keep a copy they already have. During
the gate itself the block is not refreshed. To close the window entirely,
keep credential notes in a folder the floor names (`Credentials/`,
`Senhas/`): the floor's pattern covers every file in it, whatever its name
or content. Files under `.obsidian/` are not scanned.

### Vault history (primary)

`run` on the primary commits at every `history_cron` match (default hourly;
footnote 4 is still open) and at its first start; `nucleus vault-sync commit`
commits now. The repository is `history_git_dir` (default
`memory/vault_history.git`, refused inside the vault) with the vault as its
work tree. git is resolved from `git_bin` and pinned by SHA-256 for the run
(`work::tools::Pin`), and runs with a cleared environment, no global or
system config, hooks off, no prompt, a code-owned identity, and
`GIT_LITERAL_PATHSPECS=1` (a note path with `*`, `[` or a leading `:` is a
path). The git directory is checked against the canonical vault after its
own existing part is canonicalized, so a path through a symlink into the
vault is refused. Before every commit `info/exclude` is rewritten:
Syncthing's own files, conflict copies, the credential floor, the folded
credential names and the content-flagged notes. A tracked note that became
a credential note is removed from the index **before** `git add -A`, so its
new content is never written as an object (the first build added first and
left an unreachable blob with the secret until a gc). The schedule
watermark is `vault-sync.history` in chore_state.

**Purge.** `nucleus vault-sync history-purge [--path <rel>]...` (primary,
operator) removes credential content that reached the repository anyway: a
version committed before the note was flagged, a folded name committed by
the first build, or a file or folder the operator names. It rewrites every
commit (plumbing only: `ls-tree`, a temporary index, `write-tree`,
`commit-tree` with the original dates and messages) without the files the
floor names (folded), the notes and names the current `.stignore` list has,
any Markdown version whose content the detector flags, and the given paths;
moves the branch; resets the index; then `reflog expire --expire=now` and
`gc --prune=now` drop every unreachable object. Commit IDs change; the
`.obsidian/` folder and every other file keep their history. Run it with
the monitor stopped (it does not take the commit's lock); the commit right
after works on the rewritten history. Remaining race: a credential pasted
between the `.stignore` collect and `git add` (milliseconds) is committed;
the next commit removes it from the index and `history-purge` removes it
from the history.

Restore: `git --git-dir memory/vault_history.git --work-tree <vault> log --
<path>`, then `checkout <commit> -- <path>` (for a deleted note, the commit
before the deletion).

### Tests

A fake Syncthing REST API (axum on 127.0.0.1, the same routes and JSON
shapes, the API key checked; `remoteState`, connection age and failing
completion per device) and temporary vaults and workspaces; no Syncthing,
no real vault, no `memory/*.db`. Covered: loopback-only URL and key
refusal; no HTTP proxy from the environment; device ID matching; the gate
syncing with the primary first, falling back to the next peer in order,
skipping a peer whose completion fails or that does not share the folder,
not synced right after the connection came up or before the peer's
configuration arrived, not held back by the peer's own completion, timing
out to the local copy with no peer, with a stuck peer and with the API
down; the monitor going local on a disconnect and reporting a reconnect,
going local when connected but out of sync past the timeout without
re-running the gate for the same peer; the read guard waiting, failing,
going ahead and reporting the copy's age (also on the dashboard, with 503
during the gate and a generic 503 on a bad config); conflict-name parsing;
two daily appends merged in time order; untimed appends in modification
order; text shared after the last commit kept once (H1, also with a
truncated newer commit); an edit with a realistic history (title-only
commit, timed block, two edits of one paragraph) reported, never merged
(H2); a second decision over a merged copy keeping the note; repeated
separator comments not read as an edit; a resolver pass merging,
reporting, skipping a credential copy, moving the copy out, not duplicating
rows and closing a row when the file is gone; a failing move not stopping
the other conflict and the next pass only moving the contained copy; two
concurrent passes merging once; the lock; the `.stignore` block (floor,
folded names, content-flagged notes, a renamed and a new credential note at
the next collect, escaping, operator lines kept, idempotent, symlink
refused); the history committing a change and a deletion restorably,
keeping out credentials, Syncthing files and conflict copies, dropping a
note that became a credential note without writing its content as an
object, purging credential content from every commit and the object store
while keeping the rest, literal pathspecs, a git dir through a symlink
refused, and its schedule; the vault check's `sync_conflict` finding and
count, a clean copy of a credential note not listed, an unreadable copy
listed, a copy under a search exclude listed; command authorization. The
dashboard's web tests were updated for the new count but not run here (no
`node_modules` in this worktree).

  Review r4 (`r4_*`): only the source's signature makes a target live
  (forged codes, a reopen while the target is in standby, the key never in
  the bundle and deleted after signing, the same code for the same receipt;
  M1); one bundle in two workspaces, the second receipt refused and the
  first code refused there, a copied machine-id seed and receipt too (M2); a
  retire before the go-live and a lost code printed again, a confirm stopped
  before its signature (L1); an interrupted decision leaving no file (L2);
  the per-machine databases staying put through import and retire (L3); a
  state changed in standby not going live; every node job of
  `tools/jobs.toml` admitted on a retired fixture and the generated list in
  sync (M3); the backup alerting through a fake ntfy server on a retired
  workspace with the run's own reason kept, and the window alerter routing
  (M3, in `chores/backup`, `chores/generations`); the engineer hook's notice
  (L4, `core/src/agents/session_hook.rs`); the hook refusing
  `memory/moved-out/*/hand-over.key`; per-machine watermarks in
  `machine_state.db` (`core/src/chore_state.rs`).

### Open

- Footnote 3 (review of unusual changes) is not built: the history is the
  only protection against a bad change from another machine.
- The ADR-046 view and its daily message (the conflicts table is ready as a
  source).
- The service template for `nucleus vault-sync run` is generated from
  `tools/jobs.toml` (job `vault-sync`, both roles).
- Session file tools and the TypeScript brain-dump writer do not pass the
  read guard.
- Review fixes (2026-11-11, review of f2e9b42): H1, H2, M1–M6 and L1–L11
  are addressed above (L1 documented as a limit, L11's per-request config
  parse kept). Not verified against a real Syncthing: the `remoteState`
  values and `startedAt` follow its REST documentation; the settle time is
  a heuristic for "the peer's index has arrived" (a `RemoteIndexUpdated`
  event would be exact but needs the event API).

## Final-state deployment (§4, §8)

Built 2026-11-11 on the integration branch (ADR-039 … ADR-047 merged). The
operator's decision: no staged rollout; the end state is built and installed
directly. This build is code, templates, scripts and tests only: nothing is
installed, started, moved or pushed, and the tests use temporary folders and
fakes.

### Code map

| Piece | Where |
|---|---|
| The jobs manifest (one entry per background job: command, schedule, roles) | `tools/jobs.toml` |
| Generator and drift check of the launchd plists and systemd units | `chores/deploy/src/units.rs`; `nucleus deploy units check\|write\|list` |
| Generated templates | `tools/launchd/<job>.plist.example`, `tools/systemd/nucleus-<job>.service.example` (+ `.timer.example`) |
| systemd user-unit installer (role filter, prune, linger check) | `tools/systemd/install.sh` |
| Linux service check (also the heartbeat's watcher and `[generations] service_check`) | `tools/systemd/check.sh` |
| Role filter of the launchd installer | `tools/launchd/install.sh` (`NUCLEUS_MACHINE_ROLE`) |
| The bot recycle on Linux | `tools/restart-bots.sh` (`systemctl --user restart`) |
| The control-plane move (export, import in standby, `hand-over confirm`, `live --move-id`, discard, reopen, retire, status, live) | `chores/deploy/src/moving.rs`; `nucleus deploy move …` |
| The node allow list generated from the jobs manifest (review r4 M3) | `chores/deploy/src/units.rs` (`gate_command`, `node_jobs_rs`) → `core/src/restore_gate_node_jobs.rs` |
| Node alerts on a retired machine (review r4 M3) | `core/src/restore_gate.rs` (`alert_channels_here`); `chores/backup/src/lib.rs` (`notify`); `chores/generations/src/deps.rs` (`ChannelAlerter::channels_here`) |
| Per-machine watermarks (review r4 L3) | `core/src/chore_state.rs` (`MACHINE_DB_PATH`, `MACHINE_KEY_PREFIXES`) |
| Open-file detection (`/proc/<pid>/fd`, `lsof`) | `chores/deploy/src/holders.rs` |
| Stopping and starting the control plane's jobs for a move | `chores/deploy/src/services.rs` |
| The gate's owner check and the move fence (`memory/move-fence.json`); `deploy move` exempt from the early check | `core/src/restore_gate.rs` (`close`, `open`, `acquire_exclusive`, `set_fence`, `clear_fence`, `EXEMPT`) |
| The WhatsApp bot and scripts refuse to start, and every database open is refused, while the gate or the fence is closed | `messaging/whatsapp/src/restore_gate.ts` (`openGatedDb`) |
| Control units in standby before the import | `tools/systemd/install.sh`, `tools/launchd/install.sh` (`nucleus deploy move live`); `tools/systemd/check.sh`; generations' `restart()` |
| Caddy on Linux (system unit, render, `--apply`); a node's Caddy without the dashboard | `tools/caddy/caddy.service.example`, `tools/caddy/install.sh` |
| The DNS record that moves the dashboard | `tools/caddy/dns-point.sh` |
| The Mac's tunnel route removal; the homelab's tunnel base | `tools/cloudflared/remove-route.sh`, `tools/cloudflared/homelab.yaml.example` |
| The machines' final `nucleus.toml` sections | `tools/deploy/nucleus.homelab.toml.example`, `tools/deploy/nucleus.mac.toml.example` |
| The signer broker's OS user and service | `tools/deploy/setup-signer-user.sh`, `nucleus-signer.service.example` (Linux), `signer.plist.example` (macOS) |
| Syncthing set-up (vault and news feed folders, tailnet-only) | `tools/syncthing/setup.sh` |
| The homelab's backup: a local repository, the password from a file | `chores/backup/src/guard.rs` (`Repo`), `restic.rs` (`password_file`), `[backup] password_file` in `core/src/config.rs` |
| The heartbeat's service watcher | `chores/reminders/src/store.rs` (system seed `homelab-services`) |

### The jobs manifest

Every job that launchd runs today has one entry in `tools/jobs.toml`:
discord, whatsapp, nucleus-dashboard, reminders-tick, work-tick, distiller,
skill-gap-learner, gmail-metabolism, news-fetcher, vault-check, backup,
bot-restart, generations-supervisor, plus the two jobs the end state adds,
`vault-sync` (`nucleus vault-sync run`) and `node` (`nucleus node serve`).
`nucleus deploy units write` renders both platforms from each entry:

- launchd: the plist as before (`__USER_HOME__`, `__LAUNCHD_PREFIX__`,
  `__TZ__`), `KeepAlive`, `StartInterval` or `StartCalendarInterval`;
  strings are XML-escaped (the WhatsApp plist's `&&` was raw before).
- systemd: `Type=simple` + `Restart=always` + `RestartSec=<throttle>` for a
  resident job (`WantedBy=default.target`); `Type=oneshot` +
  `TimeoutStartSec=infinity` and a timer for a scheduled one
  (`OnBootSec`/`OnUnitActiveSec` for an interval, `OnCalendar=… __TZ__` with
  `Persistent=true` for clock times except bot-restart's (it must never
  run at start; `persistent = false`), so the schedule follows `NUCLEUS_TZ`
  like launchd's). `ExecStart` words are quoted, `$` and `%` escaped
  (systemd would expand `${…}` and specifiers). `PATH` and
  `NUCLEUS_CLAUDE_BIN` are set (Rule 5); logs append to the same
  `memory/<job>.log` files.
- Each template's header names its roles (`nucleus-roles: control node`).

`check` reports a template that is missing, differs from the manifest, or is
a generated template whose job is gone; `cargo test -p deploy` runs it on the
checkout, so a hand edit fails the tests. The hand-written system units in
`tools/systemd/` (the off-site backup) carry no generated tag and are left
alone. The ADR-043 supervisor's `SystemdServices` already manages every
`nucleus-*` user unit with a template here, so an update window on the
homelab restarts and checks the generated units.

**Roles.** `NUCLEUS_MACHINE_ROLE` in `.env`: `control` (the homelab) or
`node` (the Mac); unset installs every job (one machine runs everything, as
today). `tools/launchd/install.sh` and `tools/systemd/install.sh` install
only the jobs of that role and remove an installed job of another role (and
one whose template is gone), with `--dry-run`. Placement: control — the
bots, the dashboard, the ticks, the chores, bot-restart; node — the node
daemon; both — backup, vault-sync, generations-supervisor.

`tools/systemd/install.sh` renders into `~/.config/systemd/user`, enables a
scheduled job through its timer and a resident one through its service,
restarts resident ones so a changed unit takes effect, and warns (does not
run) `loginctl enable-linger` when linger is off. With role `control` (or no
role set, review r3 M-B) on a machine that does not hold the control plane
by its move records (`nucleus deploy move live` says `standby`: no finished
import and no genesis record, fenced or retired), both install scripts
write the control-only jobs but leave them disabled (standby, review H4);
they refuse when such a job runs there or the state is unknown (review r2).
A control plane that never moved records itself once with `nucleus deploy
move init --first-control-plane` (review r3 M-A). `tools/systemd/check.sh`
checks the installed units (a resident job active; a timer active and its
last run not failed), the system units the control plane needs
(`tailscaled.service`, `nucleus-caddy.service`, plus
`NUCLEUS_SYSTEM_UNITS`), Syncthing when vault sync is set up, and linger.

### The move (`nucleus deploy move`)

A bundle carries the control plane from one machine to another.

- **What moves.** Every SQLite database under `memory/` (found by its
  header, not its name), copied with the online backup API
  (`backup::sqlite::snapshot`: one read transaction, the WAL's content
  included, `quick_check` on the copy), with the row count of every table
  compared between the database and the copy; every other file under
  `memory/` (diaries, task transcripts, the vault's git history); and the
  WhatsApp login state (`messaging/whatsapp/auth`). Each file's SHA-256 and
  size, and each database's row counts, are in `manifest.json`, written last.
- **What stays.** This machine's own state: the writer registry and locks,
  the restore gate and the move fence, the authorization epoch (sealed with
  this machine's approvals key), the generations location, the node
  daemon's state (`memory/node/`), the vault-sync gate's state
  (`memory/vault_sync/`) and ledger (`vault_sync.db`), the vault search
  index (`vault_index.db`, derived from this machine's vault copy), the
  off-site backup observations (`backup_offsite.db`, this machine's backup
  job), the compaction locks, logs (`*.log`), SQLite sidecars, and the
  move's own records. A symbolic link or a special file in the state is a
  refusal, not a silent skip. A file with a `-wal` sibling is a database
  even before its main file has a header.
- **Refused while anything is in flight:** an outbound WhatsApp message in
  `in_flight` (sent, not yet marked: it would be sent again or lost), a chat
  turn `running`, a session inbox row `claimed`, a document job `running`,
  a task `queued` or `running`, a task result delivery claimed and not
  finished or a `task_outbox` row `pending` (it would be delivered again), a
  reminders tick (its lock younger than 10 minutes), a session compaction;
  any process registered as an ADR-043 writer; any other process with a
  file under `memory/` or the login state open (the WhatsApp bot opens its
  databases with its own driver, so the move reads the open files:
  `/proc/<pid>/fd` on Linux, `lsof +D` on macOS; a scan that cannot run is
  an error); an open ADR-043 update window or an unfinished install or
  rollback; a closed restore gate or a fence (checked first, and then no
  database is opened); a bundle inside the workspace or one that exists.
- **No lost or duplicated messages.** Pending outbound rows move and are
  sent once, by the target; a row being sent stops the move. WhatsApp holds
  messages for a login while none of its devices is connected and delivers
  them when the target connects with the same login state. The source can
  neither send nor connect after the export (below).
- **Export** (`--stop` first stops and disables every job of the control
  role, including the update window supervisor, backup and vault sync,
  through `launchctl disable` + `bootout` or `systemctl --user disable
  --now`, and ends the tmux sessions of the bots and fires; `--target` names
  the machine the bundle is for): the checks; the restore gate closed with a
  `move-out-<id>` transaction and the writers lock taken; the checks again;
  a read-only connection held to every database, the copy, the check of open
  files, of `PRAGMA data_version` (another connection committed) and of
  every copied file again; `manifest.json`; then the source is fenced: the
  records in `memory/moved-out/<id>/`, the fence file, the login state moved
  to `memory/moved-out/<id>/whatsapp-auth`, then the transient gate opens.
  A failure undoes these in reverse order (the login state comes back) and
  removes the partial bundle: nothing changed. On a fenced machine every
  `nucleus` command but `deploy move` refuses to run, and the WhatsApp bot
  and scripts exit with 75 (`openGatedDb` checks after opening a database).
- **Import**: the manifest's paths are validated (relative, no `..`, only
  `memory/` outside the machine-local parts, or the login state), every file
  is hashed and every database checked before anything changes; the bundle
  must be the newest move for this machine (below) and be named with
  `--move-id`; a target with databases or a login state of its own is
  refused unless `--set-aside-existing` (they go to
  `memory/moved-aside/<time>/`, with their sidecars); a target busy with
  writers, open files or an update window is refused. The target fences
  itself (`in`) under the writers lock, files are written to temporary
  names and renamed (mode 0600, the login state's folder 0700; a replaced
  database's POSIX ACL is kept on Linux), checked again, the saved approval
  rules that no longer verify are counted, a new authorization epoch starts
  (ADR-043 §4), `memory/moved-in/<id>.json` is written, the fence is
  lifted. An import that stops half way leaves the machine fenced; running
  the same import again finishes it. `--start` enables and starts the
  control role's jobs.
- **Rollback.** `reopen --move-id <id> --target-checked <host>` on the
  source brings the login state back, destroys the hand-over token and
  lifts the fence, only before the hand-over (review r2) and when the
  target the export recorded is named (after `deploy move status` there
  shows no import of the move); `--start` enables the jobs again. Once the
  target imported, the rollback is the reverse move: `export` on the
  target, `import` on the source, which takes it because the bundle follows
  the move that fenced it, and sets its stale copy aside.
- **Retire.** The source does not stay fenced: the Mac becomes a node, and
  its node jobs (the daemon, vault sync, its backup) are Nucleus commands
  that the fence refuses. Once the target runs and the Mac's node install
  removed the control plists, `retire --move-id <id> --target-runs` (with a
  `--dry-run`) moves every file the bundle carried, with SQLite sidecars,
  to `memory/moved-out/<id>/state/`, deletes the stale copy of the login
  state and lifts the fence. It refuses while `NUCLEUS_MACHINE_ROLE` is not
  `node` or a control job's plist or unit is installed or loaded. After a
  retire there is no `reopen`; the rollback is the reverse move, imported
  with `--set-aside-existing` (the node's own small databases are set
  aside).
- **Before the import on the homelab** stop what runs there and writes
  `memory/` (vault sync, the backup timer, the supervisor): the import
  refuses a target with writers; `--start` enables and starts them again
  with the control jobs.
- **Who.** `export`, `import`, `reopen` and `retire` run from the
  operator's terminal only; `plan`, `status`, `live` and the dry runs from
  any session; `units write` from the operator's terminal or session
  (decided from the process tree, Rule 13).

### Review r1: design choices (fail closed)

- **The fence is its own file (H1).** `memory/move-fence.json`, not the
  restore gate file. `restore_gate::open(root, txn)` removes only the gate
  its own transaction closed and never the fence; `close` and
  `acquire_exclusive` refuse a gate held by another transaction (the gate
  file is created by a hard link of a synced temporary file, so two callers
  cannot both win); `acquire_exclusive` refuses while the machine is fenced,
  so an ADR-043 rollback cannot restore snapshots on a fenced machine (it
  fails before it changes anything and keeps the window's jobs as they
  are); only `clear_fence(root, move_id)`, called by `deploy move` with the
  fence's own id, removes it. Every writer sees the fence as a closed gate
  (`closed`, `check`, `admit`, the WhatsApp reader). The export also stops
  and disables the update window supervisor and refuses while a window or a
  transaction is open, checked again under the writers lock; the import
  refuses the same way, so a window opened before an import can never roll
  back over the imported state.
- **The move sequence (H2).** Each bundle carries `seq` (one more than every
  move the source took part in) and `parent` (the move that brought the
  control plane to the source, its latest import). A machine fenced by move
  X takes only a bundle whose parent is X and whose sequence is higher; an
  unfenced machine only a bundle with a higher sequence than all its
  records, and, when its last record is an export that was not reopened,
  only the bundle that follows that export; a move id already imported is
  refused; an unfinished import of the same move resumes. The operator
  confirms the bundle with `--move-id` (the dry run prints the id, source,
  creation time and sequence). What this cannot see: a bundle copied to a
  third machine that took part in no move (the runbook deletes the bundle).
  A bundle whose export was reopened is unusable since review r2 (the
  hand-over, below).
- **Retire (H3).** `retire` reads the role from the environment or `.env`
  and the installed control jobs from the service manager (the plist or
  unit file, or `launchctl print` / `systemctl --user is-active`); the
  runbook installs the node role first. `--stop` disables the jobs, so a
  login or a reboot between the export and the node install loads none.
- **Standby before the import (H4).** The install scripts ask `nucleus
  deploy move live` and, in standby, write the control-only units without
  enabling them (review r2 replaced "any failure is standby" by three
  states; see below). `import --start` enables them.
  generations' `restart()` skips a unit that is not enabled (systemd) or
  not loaded (launchd), and `check.sh` reports such a unit as WARN.
- **Writers outside the writers lock (M1).** The WhatsApp package checks
  the gate after it opens a database (`openGatedDb`) and its scripts check
  it at start, and the export compares `PRAGMA data_version` of a connection
  held across the copy, and every file's hash, after its last look for open
  files. A writer either held the file when the gate closed (seen) or never
  writes. The TS side does not take the writers lock (Node has no `flock`);
  the post-copy check is the barrier for it.
- **Reopen (M2).** The export records the target the operator names
  (`--target`); `reopen` requires the same name (`--target-checked`) and
  tells the operator to check `deploy move status` there first. There is no
  network check of the target: the move tools never contact the other
  machine.
- **Per-machine databases (M6).** `vault_sync.db`, `vault_index.db` and
  `backup_offsite.db` stay. `session_index.db` and `usage.db` move: the
  session index keeps turns whose transcripts are gone (not rebuildable),
  and usage history is the control plane's accounting.
- **The signer (M7).** Its `.env` holds only `NUCLEUS_USER_NAME`,
  `NUCLEUS_WORKSPACE_ROOT`, `NUCLEUS_TIER2_DIR` and `NUCLEUS_TZ` (what
  `Settings::load` needs), written from stdin. The import keeps the ACL of
  the `tasks.db` it replaces (Linux); the runbook reruns the signer set-up
  after the import for the sidecars.
- **Left (L12).** A keep-alive unit or agent on a fenced machine restarts
  every 10–15 s and exits 75. `RestartPreventExitStatus=75` would also keep
  a bot down after a restore that a start raced (the rollback starts only
  the jobs it stopped), so the noise stays; on the Mac the export disables
  the jobs and on the homelab they are not enabled before the import, so
  it only happens to a job started by hand.

### Review r2: design choices (fail closed)

- **The hand-over (N-H1, H2 and M2 residual).** A reopened export's bundle
  was still importable: the target cannot know offline that its source
  reopened. The chosen design needs no step to remember and fails closed
  when the source cannot be reached. The export draws a random 32-byte
  token, keeps it only on the source (`memory/moved-out/<id>/hand-over.token`,
  0600, a machine-local folder that no bundle carries) and puts its SHA-256
  in the manifest (format 3; earlier bundles are refused). The import needs
  the token on stdin (`--hand-over-stdin`); the printed command reads it
  live from the source over ssh (`deploy move hand-over`, which refuses to
  print to a terminal, so it is not on screen or in scrollback, and which
  the operator's terminal or a detached process may run, never a Claude or
  Nucleus session). The source decides once per move, atomically
  (`decision.json`, created with `O_EXCL`): `hand-over` records `handed` and
  returns the token (again for a retried import); `reopen` records
  `reopened` and deletes the token. Consequences: a reopened export's
  bundle never installs anywhere (no token, and `hand-over` refuses); once
  the token was handed out, a plain `reopen` is refused (the target may
  have imported; the rollback is the reverse move), which turns M2's
  "operator's word" into a recorded fact; `retire` requires `handed`. The
  escape `reopen --after-hand-over` exists for a target whose import never
  started; it destroys the token, so a later import fails, and an import
  that is half way (fenced `in`) needs the token again to resume, so it
  stays fenced. What it cannot see: an import running at the very moment of
  an `--after-hand-over` reopen, and a token the operator copied out by
  hand. Rejected: a key file copied with the bundle (it would survive the
  reopen on the target), a bundle age limit (does not distinguish a
  reopened export), and asking `--bundle` on reopen (relies on the operator
  naming the right copy). A returning import deletes the stale login copy
  and token of the export that fenced the machine (N-L7).
- **One live state for every script (N-M1–N-M3, H4 residual).**
  `nucleus deploy move live` prints a word and exits 0 `live`, 3 `standby`,
  4 (or any other status, a missing binary included) unknown.
  Live: the latest move record is an import, or an export that was
  reopened (a reopen restores the state before it), and nothing fences the
  machine. Standby: fenced, retired, or no move recorded (a target before
  its import; a control plane that never moved is installed with
  `--first-control-plane`). Unknown: a restore or move holds the gate, the
  fence or a marker cannot be read, the records cannot be parsed.
  `tools/deploy/control-state.sh` is the one reader, sourced by both
  install scripts, `tools/systemd/check.sh` and `tools/restart-bots.sh`.
  Rules: no script stops a control job (the install scripts refuse, before
  any change, when a control-only job is enabled, running or loaded on a
  standby machine, and change nothing on an unknown state; with role node
  they refuse to remove control jobs from a live machine); no script starts
  a standby job (`restart-bots.sh` restarts a control-only job on a
  non-live machine only if it is running now, and on the live machine skips
  a disabled unit as generations' `restart()` does); `check.sh` WARNs a
  disabled control unit only in standby, FAILs it on the live machine,
  FAILs an unknown state, and FAILs a control unit enabled on a standby
  machine (two control planes). The retired Mac has no control units (the
  node install removed them), so its state does not matter to it.
- **A retired machine refuses the control plane (N-M4).** `retire` writes
  `memory/control-plane-elsewhere.json` (move id, peer) before it lifts the
  fence. `restore_gate::check` refuses the control-plane commands there
  (`CONTROL_COMMANDS`: the bots, the dashboard, `reminders`, `needs-you`,
  `tasks`, `work`, `events`, `session-send`, the chores) and
  `restore_gate::admit_db` refuses `reminders.db`, `tasks.db`,
  `whatsapp.db` and `work.db` before anything opens them, so the rows fail
  loudly instead of landing in a database nothing runs; the WhatsApp
  package treats the marker as a closed gate. Node jobs (`node`,
  `vault-sync`, `backup`, `generations`), `vault-search`, `approvals`
  (the ADR-040 hook runs on every tool call of the Mac's sessions) and
  `deploy move` still run. An unreadable marker still refuses. The import of
  a move back removes it; it is machine-local (never in a bundle).
- **An interrupted move (N-L1).** `deploy move abort --txn <txn>` opens the
  gate of a move whose process is gone: it refuses a gate younger than 2
  minutes (a move may still wait for the writers lock), takes the writers
  lock itself (refused while the move holds it), refuses a `move-in` whose
  fence is still there (run that import again), and for a `move-out`
  without a fence removes the export's records and token (the bundle can
  never be imported). `status` names such a gate.
- **Smaller ones.** The import checks the move sequence again under the
  writers lock (N-L2). `retire` and `reopen` refuse while an update window
  or transaction is open (N-L3); `retire --dry-run` shows every refusal
  (N-L8). `nucleus deploy --root X move …` is exempt like `deploy move …`
  (N-L5). The macOS Caddy plist is rendered with shell builtins, the token
  never on a command line, the file created 0600 (N-L9).
- **Left.** N-L4 (a reverse move into a retired machine after two hops on
  other machines needs `parent` = the retire's move): fails closed and
  needs a third machine; documented here. N-L6 / M7 residual (the signer's
  ACL on `tasks.db-wal`/`-shm`, which SQLite deletes and recreates): fails
  closed (signing refused) and predates the move; the fix is a different
  read path for the signer (persistent WAL on `tasks.db`, or a small export
  the workspace user maintains), not part of the move.

### Review r3: design choices (fail closed)

These supersede the r2 hand-over and retired-node rules above where they
differ.

- **Only the live control plane exports; a live one never imports
  (M-A).** `export` refuses unless `deploy move live` says live, and
  refuses a bundle with no database and no login state. `import` refuses on
  a live target, with `--set-aside-existing` too (a reverse move's target is
  fenced or retired, so it reads standby). For this the machine that runs
  the control plane before any move needs to read live: `deploy move init
  --first-control-plane` (terminal only, once) writes the genesis record
  `memory/moved-in/genesis.json` (an import record with sequence 0 that no
  bundle names as its parent). It is refused on a machine with any move
  record, a fence, a gate or the retired marker, and on one with neither
  `memory/whatsapp.db` nor a login state. The install scripts lost
  `--first-control-plane`; they read the live state only.
- **Every installer reads the live state (M-B).** The standby check runs
  whenever control-only units are installed: role `control`, and no role
  set (every job). Only role `node` skips it (and then refuses to remove
  control units from a live machine, as before).
- **A two-step hand-over (M-C, L-1, L-4, L-5).** `hand-over` (source) only
  shows the token; it records nothing. The import (target) runs every
  refusal first and asks for nothing while one is left. Then it asks for
  the token on its terminal, checks its hash, and shows a proof
  (`sha256(token, "import-checked", id)`, 20 hex digits). `confirm --proof`
  (source) checks the proof, records `handed` with `O_EXCL` (or finds it
  already recorded), and prints the confirmation (`sha256(token, "handed",
  id)`), which the import requires before it closes its gate and sets its
  fence. So a refused import never records `handed` and the plain reopen
  stays; once `handed` is recorded the source never reopens
  (`--after-hand-over` is gone: after the confirm the target fences and
  installs at once, and its interruption is finished by running the same
  import again); a token copied before a reopen is worthless, because the
  reopened source refuses the confirm. Before its fence the import writes
  `memory/moved-in/<id>.pending` (the manifest's SHA-256): an import that
  stopped after the fence resumes with the same bundle without asking the
  source, so a retire on the source cannot strand it (L-4). Each step is
  typed by the operator on a terminal of its machine; nothing runs over ssh
  any more (L-5).
- **The token is not readable by sessions (L-1).** It is kept at
  `~/.config/nucleus/moves/<id>.token` (0600 in a 0700 folder), outside
  the workspace; the ADR-040 hook refuses reads of that folder like the
  approvals key (`seal::MOVE_TOKENS_DIR`), and the sandbox profiles deny
  writes under `~/.config/nucleus`. `hand-over` and `confirm` run only for a
  strict terminal: `proc_tree` classifies the caller as Terminal (no
  `claude` ancestor, no Nucleus marker), it has a controlling terminal, and
  no `claude` process shares that terminal. That last condition is what
  catches a session's command that detached by a double fork or `nohup`
  (re-parented, the same terminal); `setsid -f` and ssh without `-t` have
  no terminal and are refused. `hand-over` then shows a random code on
  `/dev/tty` and needs it typed back before it writes the token there (never
  on stdout). Deciding from a recorded ancestry is not reliable for a
  process that left both its parent and its terminal, so the typed code is
  the check; it shares ADR-033's limit (a session that starts a terminal of
  its own, e.g. a detached tmux server, could type it), and the copied-token
  rule above is what prevents two live machines in that case too.
- **Interrupted exports (L-2, L-3).** The hand-over refuses while the
  fenced source has a login state in its workspace. `abort` of a fenced
  export moves such a login aside (refused when both copies exist).
  `retire` moves any login left in the workspace into `state/` with the
  stale databases. The "failed half-way and could not be undone" error
  names `abort --txn move-out-<id>`, then `reopen`.
- **A retired machine refuses everything not decided for it (M-D).** The
  lists are inverted: `restore_gate::NODE_COMMANDS` (`node`, `vault-sync`,
  `backup`, `vault-search`, `session-search`, `secrets`, `deploy`,
  `approvals`, `delete-guard`, plus the always-exempt commands) and
  `restore_gate::NODE_DBS` (r4: `NODE_JOB_COMMANDS` from jobs.toml plus
  `NODE_TOOL_COMMANDS`; the per-machine `vault_sync.db`,
  `vault_index.db`, `backup_offsite.db`, and `approvals.db` for the hook,
  `chore_state.db` for vault sync's watermark, `session_index.db` for the
  index of this machine's transcripts). Every other command and every other
  database under `memory/` is refused there, so `skills suggest`, `usage`,
  `agents`, `engineers`, `broker`, `actions` and their databases fail
  loudly too, and a new command or database is refused until it is added.
  Every Rust open goes through `admit_db` (`db::open`, and now the
  credential redaction); a test walks the sources and fails on a new direct
  SQLite open or a `memory/*.db` name a retired node would admit without a
  decision.
- **Smaller ones.** `export --stop --dry-run` notes that the listed running
  jobs are what `--stop` stops (L-6). The runbook stops
  `nucleus-backup.service` with its timer (L-7).

### Review r4: the signed hand-over (fail closed)

These supersede the r2 and r3 hand-over rules above (the token, the proof
and the confirmation, `hand-over --move-id`, `confirm --proof`, the
`.pending` record and `~/.config/nucleus/moves/`). Those are removed, with
no compatibility path: a bundle of format 3 is refused ("export it again").

r4 found that the r3 confirmation could be computed from the token alone
(M1: a copied token made both machines live) and that one bundle went live
on two targets (M2: nothing bound the import to one machine). Both came
from one cause: the hand-over was safe only while a token stayed secret.
The design now has no shared secret; the source signs which one target
goes live.

1. **`export`** (the live source) makes a one-move Ed25519 key pair
   (`nucleus_core::node::sign`, ring). The private key is written 0600 to
   `memory/moved-out/<id>/hand-over.key`, in the move's 0700 folder, which
   the ADR-040 hook refuses to sessions (`seal::MOVED_OUT_DIR`, read and
   write) and which no bundle carries (`moved-out` is a local directory).
   The public key goes into the manifest (`hand_over_public_key`, format 4);
   the move's folder keeps the bundle's `manifest.json` byte for byte.
2. **`import`** (the target) runs every check, fences itself (`in`),
   installs the files and stays fenced: **standby**. It writes
   `memory/moved-in/<id>.manifest` (the bundle's manifest, byte for byte)
   and `<id>.receipt`, and prints the receipt
   `nucleus-move-receipt:<move id>:<target id>:<manifest>:<state>`:
   - the target id is the machine id (`moving::machine_id`): the first 32
     hex digits of SHA-256 over a random seed recorded once in
     `memory/machine-id` (machine-local, never moved), the host's own id
     (`/etc/machine-id`; `gethostuuid` on macOS) and the workspace path, so
     a seed copied into another workspace or host gives another id;
   - `<manifest>` is the SHA-256 (32 hex digits) of the bundle's manifest;
   - `<state>` is the SHA-256 (32 hex digits) of the installed entries read
     back from disk (path, size, content hash, in path order).
   An import run again in standby prints the same receipt; a half-done one
   finishes. No epoch is started and no import record written yet.
3. **`hand-over confirm --move-id <id> [--receipt …]`** (the source, strict
   terminal plus a typed code) parses the receipt, checks the move id, that
   the manifest hash is the hash of the manifest it exported, and that no
   other receipt was confirmed for the move. It records `handed` with the
   target id and the receipt's SHA-256 (`decision.json`), which refuses
   `reopen` from then on, signs
   `nucleus-move-go-live-v1\n<move id>\n<target id>\n<receipt hash>`,
   writes the signature to `go-live.sig`, deletes the private key and
   prints the signature (base64) as the go-live code. It signs at most once
   per move: the same receipt prints the stored code again (also after
   `retire`); any other receipt is refused.
4. **`live --move-id <id> [--code …] [--start]`** (the target, terminal)
   recomputes its receipt (its own machine id, the stored manifest's hash,
   the state on disk now), refuses when it differs from the stored one,
   verifies the code with the stored manifest's public key over its own
   target id and receipt hash, and only then goes live under the move's
   gate and the writers lock: a new authorization epoch, the import record
   `<id>.json`, the stale login copy of a returning machine deleted, the
   retired marker and the fence removed. Without `--move-id`, `live` stays
   the read-only state query the scripts use.
5. **`reopen`** is possible only while no `handed` was recorded; it records
   `reopened` and deletes the private key, so no target of that export ever
   goes live. A target left in standby is cleared with **`discard --move-id
   <id>`** (its installed files go to `memory/moved-aside/<time>-discarded-<id>/`,
   the fence is lifted, or on a returning machine its own export's fence
   comes back (review r5 M1); refused once the move went live there).

What it guarantees: a second target, a copied bundle, a copied receipt or
machine-id seed, or a copied code never goes live. The code names one
target id and one receipt, and the source signs once per move, after it
recorded the hand-over. Nothing the operator handles is secret. The CLI
still keeps `hand-over confirm` to a strict terminal, because recording
`handed` is the operator's final decision. A clone of the whole host
(same host id, same path, same files) is the same machine to this check.

Lows:

- **L1 (retire between confirm and fence).** Gone by order: the target
  installs everything before the source is asked, and the go-live needs
  only the code. `retire` refuses until the code was signed, and the code
  stays printable from the receipt after it. A confirm stopped between its
  record and its signature is finished by running it again (Ed25519 is
  deterministic, so a second signature is the same code).
- **L2 (empty `decision.json`).** `decide_once` and the signature are
  published with `publish_once`: a private temporary file, synced, then
  hard-linked into place (`link` fails when the name exists). Exactly one
  writer wins and the file is never seen empty or partial.
- **L3 (per-machine databases travelled).** `session_index.db` is in
  `LOCAL_FILES`. The backup's and vault sync's watermarks (keys `backup.`,
  `vault-sync.`, `chore_state::MACHINE_KEY_PREFIXES`) live in
  `memory/machine_state.db`, also local and on the node list;
  `chore_state.db` keeps the control plane's keys and moves. No fallback to
  the old rows: the first scheduled backup after the upgrade runs once more
  than needed (losing chore state is cheap, by its own contract).
- **L4 (engineer hook silent on a node).** Decided: the engineers'
  knowledge lives with the control plane. The SessionStart hook script
  prints one line of context on a retired machine instead of nothing
  (reinstall it with `nucleus engineers install-hook`).

M3 (node jobs on a retired machine):

- **The command allow list is generated from `tools/jobs.toml`.** Each job
  has a gate command (`gate =`, default the word after `{bin}` or another
  `nucleus` binary path; a node job without one is refused by the manifest
  check). `nucleus deploy units write` renders
  `core/src/restore_gate_node_jobs.rs` (`NODE_JOB_COMMANDS`), which
  `restore_gate` includes; `units check` and `cargo test -p deploy` fail on
  drift. The operator's node tools are `NODE_TOOL_COMMANDS`. A test runs
  every node-role job's command through the gate of a retired fixture.
- **Alerts.** `restore_gate::alert_channels_here` turns `whatsapp-dm` into
  `ntfy` on a retired machine. The backup has `[backup] alert_channels`
  (default `["whatsapp-dm"]`) and sends ntfy alerts once per source (a
  `backup.ntfy_sent:<source>` watermark); a channel that fails is logged and
  never replaces the run's own reason. The update window supervisor routes
  its channels the same way. `nucleus.mac.toml.example` sets both to
  `["ntfy"]`.

### Review r5: recovery paths (fail closed)

The hand-over design is unchanged. Review r5 found no path to two live
machines; these are the recovery fixes.

- **M1 (a discarded returning import unfenced the Mac).** A returning
  import replaces the machine's own `out` fence with its `in` fence. Chosen:
  the import keeps the replaced fence, byte for byte as JSON, in
  `memory/moved-in/<id>.prev-fence` (written and synced before the `in`
  fence; a resumed import under its own `in` fence keeps the first copy; an
  import onto an unfenced machine removes a stale copy of the same id).
  `discard` puts it back with one rename over the `in` fence, so the machine
  is never unfenced in between, then moves the copy into the discarded
  folder; `live` deletes it. The alternative, deriving the fence again from
  the last `out` record that was not reopened, was rejected: it would also
  fence a machine whose `out` record was retired (no fence before the
  import), and it rebuilds a fence the code never saw. A copy that cannot
  be parsed, is not an `out` fence, or names the discarded move refuses the
  discard (fail closed: the machine stays fenced `in`, and the refusal
  names the file). `discard --dry-run` says which fence comes back.
- **M2 (the manual recovery of a lost target).** Runbook only, as the
  review verified: without `retire`, remove only `decision.json` and run
  `reopen` (it brings the login back, records the reopen and lifts the
  fence); after `retire`, the state back from `moved-out/<id>/state/`, the
  login from the bundle or a new pairing, `reopened_at` in `move.json`, and
  the retired marker removed last. No command was added: a command that
  reopens a handed-over export would be the one primitive that makes two
  live machines, and the manual steps keep that decision with the
  operator's own terminal (the ADR-040 hook refuses sessions under
  `memory/moved-out/`). The runbook now keeps the bundle until the target
  runs `live`, since after `retire` it holds the only login copy.
- **L1.** `discard` (its output and its dry run) and the runbook say that a
  target discarded after the source confirmed its receipt imports the same
  bundle again: the same receipt, and the code still fits.
- **L2.** `status` prints `machine_id()` (seed, host id, path), the id a
  receipt names, not the seed; it never creates the seed.
- **L3.** The runbook's abort paragraph: for an export stopped before its
  fence, `abort` also deletes `memory/moved-out/<id>/`.

Tests (`r5_*` in `move_it.rs`): the review's s1 as a test (a returning
import rolled back by `reopen` and `discard`: the Mac is fenced by A again,
its control-plane commands and databases refused, `retire A` works, and a
later reverse move still goes live); a damaged fence copy refusing the
discard; s6/s7 as the runbook's recovery steps for a Mac not retired and a
retired one; s2 (discard after the confirm, the same receipt and code); the
status machine id.

### The dashboard on the homelab

ADR-011 is unchanged: the dashboard has no public route. It moves with the
control plane by three steps: the homelab's Caddy serves the hostname on the
homelab's tailnet address (`tools/caddy/install.sh` on Linux renders the
Caddyfile and `nucleus-caddy.service`, a system unit with a dynamic user,
`CAP_NET_BIND_SERVICE` only and the token in a root-only environment file;
`--apply` installs it with sudo); `tools/caddy/dns-point.sh --to <homelab
address>` points the DNS record there (dry run by default; refuses an
address outside 100.64.0.0/10; prints the rollback); on the Mac with
`NUCLEUS_MACHINE_ROLE=node`, `tools/caddy/install.sh` leaves the dashboard
out and exits 3 when nothing else is served, and `tools/launchd/install.sh`
then boots out and deletes the Mac's Caddy daemon. `remove-route.sh` removes
the dashboard's rule from a cloudflared config if one is left (backup copy,
`ingress validate`, restore on failure). The homelab's tunnel starts from
`homelab.yaml.example`, which has no Nucleus route; `install.sh --homelab`
refuses to render one that names the dashboard's hostname.

### Machine configurations

`tools/deploy/nucleus.homelab.toml.example` and `nucleus.mac.toml.example`
hold the tables that differ from `nucleus.toml.example` on each machine:
`[nodes]` on with each machine's capabilities (the homelab: toolchains,
repos, `gh`, no Mac apps, the signer socket, the Mac as its peer; the Mac:
`identity = "cli"`, Mail/Calendar/Hammerspoon, `login:browser`,
`max_sessions = 2`, the homelab as its caller), `[vault_sync]` on with the
homelab as primary, `[news] widget_feed_dir` on the synced folder,
`[backup]` per machine, `[generations] service_check` per platform. Their
`.env` lines are in the headers. A core test merges each over the base
example and loads the result.

### Signer broker user

`tools/deploy/setup-signer-user.sh` (dry run unless `--apply`): Linux — a
system user `nucleus-signer` (no login, no home), a root-owned binary in
`/usr/local/lib/nucleus-signer`, a root-owned `/etc/nucleus-signer` with
copies of `nucleus.toml` and `.env` (group-readable by the signer), the key
directory `/var/lib/nucleus-signer` (0700, the unit's `StateDirectory`), the
socket in `/run/nucleus-signer` (`RuntimeDirectory`), ACLs giving the signer
search on the directories down to `memory/` and read on `tasks.db` and its
sidecars, and `nucleus-signer.service`. macOS — a hidden user
`_nucleussigner` (`dscl`, first free id from 250), the same layout under
`/usr/local/etc` and `/var/db`, the socket in `/var/db/nucleus-signer-run`
(outside the 0700 key folder), `chmod +a` ACLs and a LaunchDaemon with
`UserName`. It refuses to run as root or as the signer user, prints the
`[nodes]` lines and the `keygen` command. The broker runs on the control
plane; the Mac variant is for a Mac that is the control plane (before the
move, or after a rollback).

### Syncthing

`tools/syncthing/setup.sh` (dry run unless `--apply`) configures a running
Syncthing through its REST API on loopback: the GUI on 127.0.0.1:8384;
listening on this machine's tailnet address only, no discovery, relays,
NAT traversal, usage or crash reporting; the peer at its tailnet address
(no auto-accept, no introducer); `nucleus vault-sync stignore` before the
vault folder is shared (and a refusal when the block is not there); the
folders `nucleus-vault` and `nucleus-news-feed` (send-receive, trash-can
versions for 30 days). It refuses addresses outside 100.64.0.0/10 and a
non-loopback API URL. Installing Syncthing and its service stays the
operator's (the commands are in the header).

### Heartbeat and backups of the homelab

- **Heartbeat.** A second system seed, `homelab-services`: a `--body`
  reminder every 5 minutes gated by `tools/systemd/check.sh --alert` in
  `change` mode (ADR-024), so it fires once when a service goes down, with
  the failing checks as evidence, and again only after a passing check. To
  WhatsApp, and to ntfy when it is configured (an alert about the WhatsApp
  bot must not need it). No claude session. On a machine without systemd
  the check exits 1 and nothing fires. The ADR-026 sweep is unchanged.
- **Backups.** `NUCLEUS_BACKUP_REPOSITORY` may be an absolute local path
  (the homelab backs itself up to its own HDD); the HDD guard then runs the
  same `findmnt` probe locally. `[backup] password_file` (owner-only,
  absolute, not a link) replaces the Keychain on a machine without one; on
  Linux it is required. The off-site report reads a local status file there
  (`ssh:` with a local repository is refused). The homelab's paths include
  the moved state, the WhatsApp login, the vault and its user units; the
  Mac's keep what only it holds, under a separate `snapshot_host`. The
  off-site copy (ADR-039 amendment) already runs on the homelab.

### Tailnet policy

Add to the tailnet policy file (HuJSON). The addresses are the machines'
tailnet addresses (placeholders here; the real ones stay in the admin
console); the ports are the node daemon's (`[nodes] bind`) and Syncthing's.

```jsonc
{
  "hosts": {
    "homelab": "100.64.0.20",
    "mac":     "100.64.0.10",
  },
  "acls": [
    // ADR-047: the control plane calls the Mac's node daemon. The daemon
    // also checks the caller's tailnet identity and a signed request.
    {"action": "accept", "src": ["homelab"], "dst": ["mac:7787"]},
    // Syncthing between the two machines, both directions (TCP and QUIC/UDP).
    {"action": "accept", "src": ["homelab"], "dst": ["mac:22000"]},
    {"action": "accept", "src": ["mac"],     "dst": ["homelab:22000"]},
  ],
  "tests": [
    {"src": "homelab", "accept": ["mac:7787", "mac:22000"]},
    {"src": "mac",     "accept": ["homelab:22000", "homelab:443"], "deny": ["homelab:7787"]},
  ],
}
```

No other device reaches either port: no rule names them. The homelab does
not serve a node daemon in this layout, so nothing opens 7787 towards it.

### Tests

- `chores/deploy` (Rust): the committed templates equal the manifest's
  output; every launchd job has a systemd unit; rendering of each schedule
  kind and of the shell, quoting and escaping cases; refused manifests;
  drift detection (missing, differing, stale) and repair; the open-file
  finder against a child process holding a file; the CLI's authorization.
  The move against temporary workspaces with SQLite databases made in the
  test (WhatsApp in WAL mode with uncheckpointed rows) and a fake login
  state folder: dry runs change nothing; every outbound row arrives once
  with pending ones still pending; the source is fenced (gate, early check,
  login state aside) and a second export refused; machine-local files stay;
  refusals for an in-flight message, a running turn, a claimed inbox row, a
  running task, a reminders tick, a link, a bundle inside the workspace, and
  a process holding a database open on the source or a file on the target;
  a damaged bundle, a crafted manifest path and a missing manifest refused;
  a target with its own state refused, then set aside; `reopen`; the
  reverse move bringing the target's newer rows and login state back; an
  interrupted import finished by running it again (its first set-aside
  kept); `retire` setting the stale state aside, deleting the stale login
  copy and lifting the fence (no `reopen` after it), refused for role
  `control` or an installed control job, and the reverse move into a
  retired machine with `--set-aside-existing`. Review r1: the fence
  surviving a rollback's take-over and `open()`, and the move refused while
  an update window or transaction is open (H1); an older, already imported
  or unrelated bundle refused, the import without `--move-id` refused (H2);
  `live` following the records (H4); a row written during the copy failing
  the export (M1); a failure while fencing putting the login back (M3); no
  database opened while the gate is closed (M4); per-machine databases
  staying, delivery claims refusing, a WAL-only database moving (M6, L2,
  L3); the stop list, the installed-job detection, the role reader;
  `Persistent=false` (L11); the open-file scan failing closed (L4). Core:
  the gate's owner checks and the fence (`restore_gate` tests). generations:
  `restart()` leaving a disabled unit down. Review r2 (`r2_*` in
  `move_it.rs`): a reopened export's bundle never imported, the hand-over
  refused after a reopen and a reopen refused after the hand-over, the
  `--after-hand-over` override destroying the token (N-H1); the three live
  states after a reopen, a retire, a closed gate and an unreadable fence
  (N-M2); a retired machine refusing the control commands and databases
  until the reverse import (N-M4); `abort` of an interrupted export and
  import, refused while fresh or while the import's fence remains (N-L1); a
  concurrent import caught by the sequence check under the lock (N-L2);
  retire and reopen waiting for an update window, shown by the retire dry
  run (N-L3, N-L8); the returning import deleting the stale login copy
  (N-L7). Core: the retired marker (`restore_gate` test), `open()` with a
  gate held and a fence present. The `nucleus` binary: `deploy --root X
  move` found as a move (N-L5). Review r3 (`r3_*`): only the live control
  plane exports, never an empty bundle, a live one refuses every import,
  and the genesis record's refusals (M-A); a refused import (missing
  `--set-aside-existing`, a mistyped move id or confirmation) records
  nothing on the source and the plain reopen still works (M-C); the token
  outside the workspace and a copied token refused after a reopen (L-1); a
  confirmed import resuming after the source retired, and a changed
  manifest not resuming that way (L-4); a login left in the workspace
  refused by the hand-over, moved aside by `abort` and taken by `retire`
  (L-2); the stuck-export message naming `abort` (L-3); every `memory/*.db`
  the code names refused on a retired node unless on the node list, the
  node and other commands, and a scan for direct SQLite opens (M-D). The
  CLI's strict-terminal rule (L-1, `lib.rs`). Review r5 (`r5_*`): see "Review r5" above.
- `tools/tests/test-deploy-scripts.sh` (fakes for systemctl, loginctl,
  launchctl, curl, sudo, tailscale and nucleus, a copy of the repository and
  a fake home): the systemd installer per role, the switch to role node,
  dry run (no directory created) and linger; standby of the control units
  before the import (no flag skips it, review r3), and their enabling once live
  (systemd and launchd); the service check passing, failing, warning on a
  unit in standby, and in `--alert` mode; the launchd role filter and its
  dry run listing the Caddy removal; Caddy on a node (exit 3, `--dry-run`)
  and on Linux (no token in the workspace); `dns-point.sh` refusing a
  public address, a CGNAT address that is no tailnet device and an AAAA
  record, patching only with `--apply`, the token never in curl's argv;
  `remove-route.sh`; the signer set-up's dry run and minimal `.env`;
  Syncthing's dry run, the feed folder outside `~/Sync`, the key never in
  curl's argv, and the order "stignore, then share". Review r2: the
  install scripts refusing (and changing nothing) in standby with a
  running control job and on an unknown state, and refusing role node on a
  live machine (N-M2); `check.sh` failing a disabled control unit on the
  live machine, an unknown state, and an enabled control unit in standby
  (N-M3); `restart-bots.sh` starting no standby bot and skipping a
  disabled one on the live machine (N-M1); the macOS Caddy plist rendered
  without the token on a command line (N-L9). Review r3: both installers
  with `NUCLEUS_MACHINE_ROLE` unset read the live state and enable no
  control job in standby (M-B).
- Core: the two machine examples load over the base example. Backup: local
  repositories, the password file checks and arguments, the local probe on
  the root filesystem. Reminders: the two system seeds. WhatsApp: the gate,
  fence and retired-marker reader and `openGatedDb` (the package's
  `npm test`).

### Open

- Nothing is installed: the §8 order is the operator's, step by step.
- The skill-gap learner and session search on the homelab see the
  homelab's sessions; the operator's sessions on the Mac keep their
  transcripts there.
- The ADR-041 delete guard and sandbox on the homelab follow their own
  rollout.
- `tools/healthcheck.sh` is still the Mac's; on Linux,
  `tools/systemd/check.sh` is the check.
- The move needs the operator to copy the bundle (it holds the login state:
  copy it over the tailnet, delete it after the import).
