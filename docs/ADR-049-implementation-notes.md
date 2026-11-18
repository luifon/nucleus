# ADR-049 implementation notes

## The test instance (§6 step 2)

A test instance is a second, complete Nucleus instance on another machine,
started with a copy of the live databases. It must act on nothing real.

### The switch

```toml
# nucleus.toml
[instance]
test = true
```

The setting is in `nucleus.toml` because it is a behaviour toggle that means
the same for every operator, not a value that identifies one (CLAUDE.md Rule
1), and because both the Rust settings (`core/src/config.rs`, `Settings::instance`)
and the WhatsApp bot (`messaging/whatsapp/src/config.ts`, `Config.testInstance`)
already read that file. The default is false. Without the setting no
behaviour changes; `nucleus instance check` only prints its report.

A folder is a test instance when its `nucleus.toml` sets `test = true`, or
when the file exists but cannot be read or parsed, or `test` holds a value
that is not a boolean (`core/src/instance.rs` `marked_test`,
`messaging/whatsapp/src/instance.ts` `markedTest`). The guards that decide
per process look at several folders and apply when any of them is marked:
the current folder, `NUCLEUS_WORKSPACE_ROOT` (from the environment or the
current folder's `.env`), the checkout of the running binary, and for a
session its working folder and its Nucleus state folder.

### What the switch does, and where each guard is

| Guard | File and function |
|---|---|
| The WhatsApp bot opens no connection. The outbound queue is still drained: each message is appended as one JSON line (`time`, `id`, `target`, `jid`, `kind`, `source`, `body`, `msgId`, and `mediaPath` for media) to `memory/whatsapp-outbound.jsonl`, and the row is marked sent. The target policy and the secret filter run as for a real send. | `messaging/whatsapp/src/index.ts` `main` (calls `startTransport`), `messaging/whatsapp/src/instance.ts` `startTransport`, `messaging/whatsapp/src/file_transport.ts` `fileSender` |
| The start-up step that leaves old work groups (`groupLeave`) never runs: it runs only on an open connection, and its condition also checks the setting. | `messaging/whatsapp/src/index.ts` `connect` (`legacyGroupCleanupStarted && !config.testInstance`) |
| The scripts that open their own WhatsApp connection refuse to run (exit 78). | `messaging/whatsapp/src/instance.ts` `exitIfTestInstance`, called by `send.ts`, `list-groups.ts`, `check.ts` |
| Every session starts with `--disallowed-tools mcp__claude_ai_*` added to its deny rules. One place per language builds every session's arguments. | Rust: `core/src/claude_session.rs` `build_claude_args` (calls `core/src/instance.rs` `session_deny_rules`). TypeScript: `messaging/whatsapp/src/claude_session.ts` `buildClaudeArgs` (calls `instance.ts` `sessionDenyRules`) |
| `nucleus instance check` prints every outward action as `off`, `file` or `ON`, and the path rules. In a test instance it exits 1 when an action is ON or a path rule fails. | `core/src/cmd/instance.rs` `run`, `core/src/instance.rs` `check`, `report` |
| Every long-running entry point of the `nucleus` binary runs the check at start and refuses to start when it fails: `discord`, `dashboard`, `distiller`, `news-fetcher`, `skill-gap-learner`, `vault-check`, `reminders due`, `work tick`, `backup run`, `vault-sync run`, `node serve`, `broker serve`. | `nucleus/src/main.rs` `main` (calls `core/src/instance.rs` `start_gate`, `is_entry_point`) |
| `gmail-metabolism` and `backup offsite run` never run in a test instance, whatever the check says. | `core/src/instance.rs` `refused_in_test` |
| The WhatsApp bot runs `nucleus instance check` at start and exits (78) when it fails or the binary is not built. | `messaging/whatsapp/src/instance.ts` `requireInstanceCheck`, called in `index.ts` `main` |
| The Tier-2 memory folder: refused when `NUCLEUS_TIER2_DIR` is unset, or is not strictly inside `NUCLEUS_WORKSPACE_ROOT` (after links are resolved as far as the path exists, and after `..`). | `core/src/instance.rs` `report` (path rule "Tier-2 memory"), `inside` |
| The vault: refused when `[obsidian] vault_path` is not strictly inside `NUCLEUS_WORKSPACE_ROOT`. | `core/src/instance.rs` `report` (path rule "Vault"), `inside` |
| The workspace root: refused when `NUCLEUS_WORKSPACE_ROOT` is not the folder the command runs in, so a test instance cannot read the settings of one folder and the databases of another. `node serve` is exempt: it runs from its root-owned configuration folder, whose `.env` names the workspace (ADR-047). | `core/src/instance.rs` `report` (path rule "Workspace root"), `start_gate`, `runs_from_its_own_folder` |
| Backup: in a test instance a repository is allowed ("scratch") only when it is an absolute local path, without `..`, strictly inside `NUCLEUS_WORKSPACE_ROOT`. An `sftp:` repository, a path outside the root and a relative path are ON. The off-site copy stays refused. | `core/src/instance.rs` `report` (row "Backup"), `scratch_repository` |
| Nodes: a test instance may have `[nodes] enabled` ("test peers only"). A test instance and a live instance never work together, in either direction: see the next section. | `core/src/instance.rs` `report` (row "Nodes") |

### Nodes in a test instance

`[instance] test` is copied into `NodesConfig::test_instance` by
`Settings::load` (`core/src/config.rs`), so every node component reads the
same value.

| Rule | File and function |
|---|---|
| The daemon states its kind in its capability report (`test_instance`, default false, so a report from an older build counts as a live instance). | `core/src/node/capabilities.rs` `Capabilities::test_instance`, `detect` |
| Every request states the caller's kind: a test instance sends `x-nucleus-instance: test`, and its signature covers the string `nucleus-node-v1-test` instead of `nucleus-node-v1`. | `core/src/node/sign.rs` `canonical_for`, `HEADER_INSTANCE`; `core/src/node/client.rs` `NodeClient::call` |
| The daemon refuses every request (all routes, before the body is read) whose statement differs from its own kind, and checks the signature over its own kind's string. A daemon of an older build checks `nucleus-node-v1` and so refuses a test caller's signature; a request without the header (a live instance or an older build) is refused by a test daemon. | `core/src/node/server.rs` `pre_authenticate` → `check_instance`, `check_signature` |
| The signer broker signs only requests whose statement equals its own instance's kind. | `core/src/node/signer.rs` `BrokerPolicy::handle` |
| Placement uses only nodes whose report states the control plane's kind; another node is recorded as not usable. | `core/src/tasks.rs` `place_with` (calls `client::check_same_instance`) |
| Before the first request that is not a capability or health read, the client reads the node's report and refuses a node of the other kind (or a report without the field, from a test instance). Every session request of a task (start, type, ask, transcript, approvals, close) goes through it. | `core/src/node/client.rs` `require_same_instance`, `check_same_instance` |
| `nucleus node signer` and `nucleus node serve` take the kind from the settings they load. | `core/src/cmd/node.rs` `run` |

The capability and health reads themselves are sent before the client knows
the node's kind. They carry the caller's statement, so a daemon of the other
kind refuses them; they change nothing on the node.

The deny rule is `mcp__claude_ai_*`. Claude Code names the tools of the
connectors it fetches itself `mcp__claude_ai_<server>__<tool>` ("Configure
permissions", section MCP: "Tools from connectors Claude Code fetches itself
appear as `mcp__claude_ai_<server>__<tool>`"), and deny rules accept a glob
in the tool-name position ("Tool name wildcards": "Deny and ask rules also
accept glob patterns in the tool-name position. The pattern must match the
full tool name"). The CLI reference describes `--disallowedTools` as deny
rules, where a bare tool name removes the matching tools from Claude's
context. One rule therefore removes the tools of every connector of the
login, including a connector added later; a server-level name such as
`mcp__claude_ai_Gmail` would cover one connector only.

### The outward actions the check reports

| Action | ON when | In a test instance |
|---|---|---|
| WhatsApp | always on the live instance | `file` |
| Claude account connectors | always on the live instance | `off` (deny rule) |
| Mail sweep (`gmail-metabolism`) | `NUCLEUS_GMAIL_ACCOUNT` set | `off` (refused at start) |
| Discord | `DISCORD_BOT_TOKEN` set | must be unset |
| ntfy | `NUCLEUS_NTFY_URL`, `_TOPIC`, `_TOKEN` all set | must not be |
| Work pipeline (GitHub) | `[work] enabled = true` or any `[[work.repos]]` | must be neither |
| Engineer pull requests | an engineer with `output = "draft-pr"`, or the agent registry cannot be read | must be none |
| Nodes | `[nodes] enabled = true` | `test peers only` (allowed) |
| Vault sync | `[vault_sync] enabled = true` | must be false |
| Backup | `NUCLEUS_BACKUP_REPOSITORY` set (the HDD UUID alone runs nothing) | `scratch` (allowed) for a local path inside the workspace root; ON for any other repository |
| Off-site copy | its root-owned configuration exists on this machine | `off` (`backup offsite run` refused) |
| DNS update script | `CF_API_TOKEN` set in the environment or the workspace `.env` | must be unset |

### What is not guarded, and why

- **Tool calls of a session other than the connectors.** Bash, other MCP
  servers (the Playwright browser), Apple Mail through AppleScript, HTTP
  requests. These are limited by the ADR-040 approvals hook and the ADR-041
  sandbox, not by this switch.
- **`git push` by a session.** Held by the approvals hook and git's pre-push
  hook, as on the live instance.
- **The Claude login and the global hooks.** `~/.claude` (login,
  `settings.json` hooks) belongs to the OS user, not to the instance. The
  deny rule removes the login's connectors from sessions Nucleus starts; a
  session the operator starts by hand in the test workspace does not get it.
- **The off-site copy's own timer.** It runs a root-owned binary with a
  root-owned configuration and reads no instance setting, so the instance
  cannot switch it off. In a test instance, `backup offsite run` from the
  instance is refused; a timer installed on the machine belongs to the
  machine's live setup and the check only reports whether its configuration
  exists.
- **Operator commands that are not entry points.** For example `nucleus
  engineers publish`, `nucleus tasks start`, `nucleus reminders add`. They
  are not gated at start; the outward parts they reach are off by the checked
  settings (no GitHub repositories or engineer output, WhatsApp to the file,
  connectors denied).
- **`nucleus generations supervise`.** It is started with `--root` from a
  supervisor copy outside the workspace and does no outward action; gating
  it would read the settings of whatever folder it runs in.
- **The news fetcher.** It reads public feeds and sends nothing; it is gated
  only as an entry point.
- **The Codex reviewer.** A model call for reviews; it sends nothing to a
  third party.
- **Caddy and the Cloudflare tunnel.** Manual installs, not driven by a
  setting. `NUCLEUS_PUBLIC_URL` is used only for links inside messages, which
  in a test instance go to the file.
- **Group targets by name in the file transport.** A group name needs the
  group list of a connection. In a test instance a row addressed to a group
  by name fails as an unknown target; rows to the operator's DM (`dm`, his
  number) and to group JIDs are written to the file.
- **Media files.** The line records the staged file's path; the drain
  deletes the staged file after it marks the row sent, as after a real send.
- **The node's kind is read once per client.** A node that changes its kind
  after the client read its report is still refused, by the node itself
  (the statement check on every request); an older build cannot change its
  kind.
- **Vault sync to peers.** Syncthing is not the node daemon; `[vault_sync]
  enabled` stays refused in a test instance.

### §6 step 2 checks that use nodes and backups

"A backup and a restore into a scratch folder work" needs
`NUCLEUS_BACKUP_REPOSITORY` set to a local folder inside the test
instance's workspace root (and `NUCLEUS_BACKUP_HDD_UUID` of the disk that
holds it, as the job requires). "The node daemon gives a task to the Mac and
gets the result" needs a node daemon on the Mac that is itself a test
instance (its own configuration folder and workspace with `[instance] test =
true`); the Mac's live node daemon refuses the test control plane.
