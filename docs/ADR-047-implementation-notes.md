# ADR-047 — implementation notes (stage 2: the node daemon)

Date: 2026-11-11 (review fixes the same day: see "Review fixes")
Scope: the stage-2 build of [[ADR-047-multi-machine-nodes]]: `nucleus node`,
caller authentication, capabilities, placement and the task `host`. The sync
gate and Syncthing (§5) are not part of this build.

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
| Task `host`, `host_pin`, `requirements` (tasks.db v7), placement, remote drive | `core/src/tasks.rs` |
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

- Sync gate, Syncthing, the conflict resolver and the vault history (§5).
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
