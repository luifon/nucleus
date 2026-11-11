# ADR-047 — implementation notes (stage 2: the node daemon)

Date: 2026-11-11
Scope: the stage-2 build of [[ADR-047-multi-machine-nodes]]: `nucleus node`,
caller authentication, capabilities, placement and the task `host`. The sync
gate and Syncthing (§5) are not part of this build.

## Switch

Everything sits behind `[nodes] enabled` in `nucleus.toml`, default `false`.
While it is off:

- no task is placed; `host` stays NULL and every task runs on this machine
  exactly as before (the worker code path is the old one);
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
| Capability report and health | `core/src/node/capabilities.rs` |
| Placement (requirements + free capacity + pin) | `core/src/node/placement.rs` |
| Daemon (axum on the tailnet address) | `core/src/node/server.rs` |
| Client (control plane) | `core/src/node/client.rs` |
| CLI `nucleus node serve|keygen|pubkey|caps|check` | `core/src/cmd/node.rs` |
| Task `host`, `host_pin`, `requirements` (tasks.db v7), placement, remote drive | `core/src/tasks.rs` |
| `tasks start --host --requires` | `core/src/cmd/tasks.rs` |
| systemd user unit template | `tools/systemd/nucleus-node.service.example` |

## Authentication

Every daemon request is checked twice before a handler runs:

1. **Tailnet identity.** The connection's source address goes to tailscaled
   (`whois`). The peer must be the `tailscale_node` of the `[[nodes.callers]]`
   entry named by the request's `x-nucleus-caller` header (and its login, when
   `tailscale_login` is set). An address tailscaled does not know is refused.
2. **Signature.** Ed25519 over `nucleus-node-v1`, target node, caller,
   method, path with query, unix time, nonce and SHA-256 of the body. The
   target node's name is inside, so a request for one node is refused by
   another. A time outside `clock_skew_secs` (default 60 s), a time from
   before the daemon started, and a nonce already seen are refused.

Refusals answer 401 with a generic body; the reason is logged on the node.
The client checks the node the same way before sending: the peer URL must be
an `http://` IP literal on the tailnet (no DNS), and tailscaled must say the
address is the configured `tailscale_node`.

Keys: `nucleus node keygen` writes the PKCS#8 private key with mode 0600
(`[nodes] key_file`, default `~/.config/nucleus/node-key.pk8`) and prints the
public key for the nodes' `[[nodes.callers]]`. A key file other users can read
is refused. Nodes hold only public keys.

The daemon binds only a Tailscale address (100.64.0.0/10 or
fd7a:115c:a1e0::/48); a wildcard, LAN or loopback bind is refused.

## Daemon sessions

`POST /v1/sessions` takes a task id, a worker profile and an optional working
directory. The node builds the session itself with
`tasks::worker_profile` — the same function the local worker uses — so a
remote session has the local posture: the worker prompt, the worker and
profile denylists on top of the node's own Settings denylist, and
`NUCLEUS_SESSION=worker` + `NUCLEUS_TASK_WORKER=<id>` in the `claude` start
environment, which the process-tree caller checks on the node read (the
node's tasks CLI and session-send refuse the session). The caller cannot pass
a prompt, tools or environment. A working directory must exist inside
`[nodes] workdir_roots` after symlinks are resolved; none means the node's
workspace root.

A session belongs to the caller that started it (others get 404), counts
against `max_sessions` (503 when full; slots are reserved under a lock), is
closed when its owner closes it, when nobody read it for `orphan_after_mins`
(its control-plane worker died), and when the daemon stops.

`serve` runs only from the operator's terminal or detached (systemd/launchd):
never from a Nucleus session, and not inside the operator's own Claude Code
session (its variables would reach every worker through the tmux server).
`keygen`, `pubkey`, `caps` and `check` are the operator's. All decided from
the process tree (`proc_tree::origin`), per Rule 13.

## Placement and the remote worker

The control-plane worker (`nucleus tasks run`) claims its slot as before, then
places the task:

- nodes off → here, nothing recorded;
- a task with a working directory (the ADR-036 pipeline) → here: its clone
  lives on this machine. A pin elsewhere fails;
- otherwise the local report (running local tasks against `max_sessions`) and
  the report of every peer that answers go to `placement::place`: the pin if
  any (it must meet the requirements and have a free slot, or the task fails),
  else the matching node with a free slot and the most free capacity (free
  slots, then available RAM, then lower load per CPU, then name). Peers that
  do not answer are skipped and named in the error when nothing fits.

`host` is recorded with a `placed` event. A remote task is driven through the
client: the node starts the session, the brief is typed through
`/submit`, and the worker polls `/transcript` every second, appends each chunk
to `memory/logs/tasks/<id>.transcript.jsonl` (recorded as the task's
`transcript_path`, so the transcript is on the control plane) and feeds the
same `TurnTracker` as a local task. Cancel, the runtime limit and the
heartbeat work unchanged; the worker closes the remote session when it stops.
A node that does not answer for 2 minutes, a closed remote window or a
replaced transcript fails the task. `tmux_window` reads `<node>:<window>`,
which the local window cleanup ignores.

## Linux

The process-tree reader already had a `/proc` backend (`/proc/<pid>/stat`,
`cmdline`, `environ`, `exe`). This build adds a Linux test that a process
below a marked ancestor is classified as that ancestor's session even when its
own environment drops the marker, and the live-ancestry test passes on Linux.
Memory comes from `/proc/meminfo`, load from `getloadavg`. The systemd user
unit template is `tools/systemd/nucleus-node.service.example`; no launchd
template was added for the daemon, because `tools/launchd/install.sh`
installs every template it finds and the Mac does not need a daemon in
stage 2.

## Tests

Fake tailnet identities (`identity::Fixed`) and a fake session backend
(`server::tests::FakeHost`) on 127.0.0.1; no real daemon, no tailnet, no
`memory/*.db`. Covered: whois parsing and the LocalAPI socket protocol; tailnet
address and bind checks; signature, tamper, replay, staleness and wrong-target
refusals; an unknown key, an unknown caller, a connection from another tailnet
node, an address tailscaled does not know, and a client refusing an imposter
node; a full session round trip (spawn, full node, submit, transcript chunks,
ask, close); working-directory confinement; orphan reaping; capability
detection with missing toolchains and repos; placement (Mac-only app → Mac,
two matching nodes → more free capacity, pin honoured or failing closed, a
silent node skipped); nodes-off behaviour; a pinned task driven end to end on
the fake node with its transcript copied back; CLI authorization.

## Not in this build / open

- Sync gate, Syncthing, the conflict resolver and the vault history (§5).
- Per-machine `git`/`gh` pins (§3) and pipeline tasks on the homelab: a
  pipeline task runs where its clone is, which is still the control plane.
  Moving clones to nodes is the next step for "pipeline → homelab".
- The tailnet ACL rules for the daemon port (§7) are not changed here.
- The macOS Tailscale app has no plain LocalAPI socket; use
  `identity = "cli"` there. The `tailscale` binary is not hash-pinned.
- The dashboard shows `host` only through the wire type; no UI change.
- The signing key is a file of the operator's user: a session running as that
  user can read it (the ADR-033 "not isolation" limit applies).
- A daemon restart closes its sessions; their tasks fail (no resume, as for
  interrupted local tasks).
