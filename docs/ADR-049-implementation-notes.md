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

A folder is a live instance only when its `nucleus.toml` is missing, or is
valid TOML whose `instance.test` is `false` or absent. Everything else
counts as a test instance: `test = true` in any TOML spelling, a file that
cannot be read or parsed, an `instance` that is not a table, a `test` that
is not a boolean (`core/src/instance.rs` `marked_test`,
`messaging/whatsapp/src/instance.ts` `markedTest`, both with a TOML 1.0
parser). Both test suites read the same cases from
`core/fixtures/instance-marker-cases.json`.

A process uses one workspace root, resolved before it runs: the command's
workspace option (`--workspace-root`, `--workspace`, `--root`), else
`NUCLEUS_WORKSPACE_ROOT` from the environment, else from the first `.env` at
or above the working folder, else the working folder (Rust, `roots_for`);
`NUCLEUS_WORKSPACE_ROOT`, else the script's checkout (TypeScript,
`rootsFor`). The roots it was started in are the nearest `nucleus.toml`
folder at or above the working folder and the checkout of the binary or
script. A process whose start roots differ in kind from its resolved root
does not run. The session deny rule also applies when the session's working
folder or Nucleus state folder is marked.

Every machine-wide name of a test instance comes from one prefix,
`NUCLEUS_LAUNCHD_PREFIX` (in `.env`; unset or `dev.nucleus` is the live
instance). A test instance must set its own; one that is unset, equal to
the default, or that starts with `dev.nucleus` or `nucleus` is refused.

### What the switch does, and where each guard is

| Guard | File and function |
|---|---|
| The WhatsApp bot opens no connection. The outbound queue is still drained: each message is appended once as one JSON line (`time`, `id`, `target`, `jid`, `kind`, `source`, `body`, `msgId`, and `mediaPath` for media) to `memory/whatsapp-outbound.jsonl`, and the row is marked sent. The target policy and the secret filter run as for a real send. A media file is neither read nor deleted. | `messaging/whatsapp/src/index.ts` `main`, `messaging/whatsapp/src/file_transport.ts` `botTransport`, `fileSender`; `messaging/whatsapp/src/outbound_drain.ts` (`fileMode`) |
| The start-up step that leaves old work groups (`groupLeave`) never runs: it runs only on an open connection, and its condition also checks the setting. | `messaging/whatsapp/src/index.ts` `connect` (`legacyGroupCleanupStarted && !config.testInstance`) |
| Every WhatsApp script resolves its root through one function and refuses a mix of kinds (exit 78); the scripts that open their own WhatsApp connection refuse to run in a test instance. | `messaging/whatsapp/src/instance.ts` `enterInstance`, `resolveInstance`, `exitIfTestInstance`; called by `index.ts`, `send.ts`, `list-groups.ts`, `check.ts`, `ack.ts`, `enqueue-media.ts`, `docs.ts`, `reset-chat-state.ts` |
| Every session starts with `--disallowed-tools mcp__claude_ai_*` added to its deny rules. One place per language builds every session's arguments. | Rust: `core/src/claude_session.rs` `build_claude_args` (calls `core/src/instance.rs` `session_deny_rules`). TypeScript: `messaging/whatsapp/src/claude_session.ts` `buildClaudeArgs` (calls `instance.ts` `sessionDenyRules`) |
| `nucleus instance check` prints every outward action as `off`, `file` or `ON`, and the path rules. In a test instance it exits 1 when an action is ON or a path rule fails. | `core/src/cmd/instance.rs` `run`, `core/src/instance.rs` `check`, `report` |
| Every command of the `nucleus` binary is gated, except `instance`, `help`, `--version`, `schema-versions` and any call with `--help`/`-h`. The gate refuses a mix of root kinds; in a test instance it runs the check and refuses when it fails, and the command's settings must name the resolved root. | `nucleus/src/main.rs` `main` → `core/src/instance.rs` `start_gate`, `gate`, `exempt`, `roots_for`, `kind_conflict` |
| A test instance's machine-wide names: its own tmux server (`TMUX_TMPDIR=/tmp/<prefix>.tmux`, `TMUX` removed, set by the Rust gate and by `enterInstance`), launchd labels `<prefix>.<job>`, systemd user units `<prefix with . as ->-<job>`, login-broker socket `/var/run/<prefix>-broker/broker.sock`. The check refuses the default prefix, the live broker socket, a backup staging folder outside the root, and a node signer socket or key file without the prefix. | `core/src/instance.rs` `prefix_problem`, `enter_tmux_namespace`, `systemd_unit_prefix`, `broker_socket_of_this_process`, `report`; `messaging/whatsapp/src/instance.ts` `resolveInstance`; `chores/deploy/src/services.rs` `for_this_machine`; `tools/systemd/install.sh`; `tools/restart-bots.sh` `unit_of` |
| `gmail-metabolism` and `backup offsite run` never run in a test instance, whatever the check says. | `core/src/instance.rs` `refused_in_test` |
| The WhatsApp bot runs `nucleus instance check` at start and exits (78) when it fails or the binary is not built. | `messaging/whatsapp/src/instance.ts` `requireInstanceCheck`, called in `index.ts` `main` |
| The Tier-2 memory folder: refused when `NUCLEUS_TIER2_DIR` is unset, or is not strictly inside `NUCLEUS_WORKSPACE_ROOT`. Paths are resolved in file-system order (each existing component's links followed before the next `..`); a path whose existing part cannot be resolved is refused. | `core/src/instance.rs` `report` (path rule "Tier-2 memory"), `inside`, `resolve` |
| The vault: refused when `[obsidian] vault_path` is not strictly inside `NUCLEUS_WORKSPACE_ROOT`. | `core/src/instance.rs` `report` (path rule "Vault"), `inside` |
| The workspace root: refused when the nearest `nucleus.toml` folder of the working folder is not `NUCLEUS_WORKSPACE_ROOT`, so a test instance cannot read the settings of one folder and the databases of another. `node serve` is exempt from this one rule (it runs from its root-owned configuration folder, ADR-047), but not from the kind rule: its configuration folder and its workspace must both be test instances. | `core/src/instance.rs` `report` (path rule "Workspace root"), `gate`, `runs_from_its_own_folder` |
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
- **Per-user security state shared with the live instance on one machine.**
  `~/.config/nucleus/` (the approvals key, the sealed settings, the approved
  file copies, the TOTP secret, the passkeys, the sandbox's interactive
  settings) and `~/.claude` (the login and the global hooks: the approvals
  hook and the delete guard) belong to the OS user. The approvals hook is
  one global hook for every session of the user, so it cannot be split per
  instance. A test instance on the same machine as a live one shares them;
  run it as another OS user to separate them.
- **The node daemon's install paths.** `tools/jobs.toml` runs the daemon
  from `/usr/local/lib/nucleus-node/nucleus` with `/etc/nucleus-node` as its
  configuration folder. A test node daemon on a machine that also runs a
  live one needs its own install path and configuration folder, by hand;
  the gate refuses it when its configuration folder and workspace differ in
  kind, and its sessions are on its own tmux server.
- **The tailscaled socket.** Shared and read-only (identity lookups).
- **The news fetcher.** It reads public feeds and sends nothing.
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
- **A re-copied database with an old outbound file.** The file's lines are
  keyed by row id and message id; a new copy of the databases needs a new
  file.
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

## Review fixes (test instance, review of ca202ddc and 1e7677f5)

Each high finding has a test that fails without its fix. Checked by
reverting each fix and running the test: the TypeScript fixes one at a time
(each test failed), the Rust fixes F2, F3, F4, F5, F7 and F8 in one build
(their six tests failed), the systemd and restart-script fix with the
previous scripts (the shell test failed). For F1 the previous TypeScript
marker was also run against the shared cases: it disagreed on 10 of them.

- **F1 (high).** TypeScript read the marker with the bot's minimal TOML
  parser: quoted table names, dotted keys and inline tables were not seen,
  and malformed files counted as live. Fix: `markedTestText` parses with
  smol-toml (TOML 1.0) and fails closed; `loadConfig` takes `testInstance`
  from `markedTest`; Rust also fails closed when `instance` is not a table.
  Tests: `instance_marker_cases_shared_with_typescript` (Rust), "F1: the
  marker cases shared with Rust…" and "F1: the bot's config decides like
  the marker" (TypeScript), all over `core/fixtures/instance-marker-cases.json`.
- **F2 (high).** A WhatsApp script checked only the root it loaded, so a
  test checkout with `NUCLEUS_WORKSPACE_ROOT` naming a live workspace sent
  from the live login. Fix: every script resolves its root with
  `enterInstance`, which refuses start and resolved roots of different
  kinds; the Rust gate does the same. Tests: "F2: a script started in a
  test checkout refuses…" (TypeScript), `instance_gate_refuses_a_test_start_with_a_live_root` (Rust).
- **F3 (high).** Only long-running commands were gated, so `nucleus tasks
  list` in a misconfigured test instance could retry a Discord delivery.
  Fix: every command is gated; only `instance`, help, version and
  `schema-versions` are exempt. Tests:
  `instance_gate_covers_every_command_but_the_exempt_ones`,
  `instance_gate_checks_inspection_commands`.
- **F4 (high).** `work --workspace-root T tick` was not classified as an
  entry point (the option's value was read as the subcommand). Fix: no
  classification is needed any more, and the gate resolves the root from
  the workspace option. Test: `instance_gate_reads_the_workspace_option`.
- **F5 (high).** `..` was removed before links were resolved, so
  `T/link/../vault` passed while the file system reached the link target's
  parent. Fix: `resolve` follows each existing component before the next
  `..`, and refuses a path whose existing part cannot be resolved. Test:
  `instance_check_resolves_links_before_dot_dot`.
- **F6 (high).** In file mode the drain still deleted a row's staged media
  file, at whatever absolute path a copied row named. Fix: the drain's file
  mode never reads or deletes a media file; the line records the path.
  Test: "F6: file mode never deletes or reads a copied row's media file
  outside the root".
- **F7 (high).** Test and live processes on one machine shared tmux
  sessions, launchd and systemd names and the broker socket; a test node
  daemon's start-up cleanup could end live workers. Fix: the one prefix
  `NUCLEUS_LAUNCHD_PREFIX`, required in a test instance; its own tmux
  server, systemd unit names and broker socket; check rules for the backup
  staging folder and the node signer. Machine-wide names found: the tmux
  sessions (`nucleus-discord`, `nucleus-whatsapp`, `nucleus-whatsapp-dm`,
  `nucleus-whatsapp-braindump`, `nucleus-reminders-fire`, `[tasks]
  tmux_session`, `[nodes] tmux_session` = `nucleus-node`, and the other
  `nucleus-*` sessions of the chores), launchd labels `dev.nucleus.*`,
  systemd units `nucleus-*`, the broker socket
  `/var/run/nucleus-broker/broker.sock`, `[nodes] signer_socket` and
  `key_file`, `[backup] staging_dir`, `[work] clones_dir` (work is off in a
  test instance), `~/.config/nucleus/`, `~/.claude`, the node install paths
  (the last three are listed under "not guarded"). Tests:
  `instance_test_needs_its_own_prefix` (Rust), "F7: a test instance needs
  its own prefix and gets its own tmux server" (TypeScript), "systemd
  install of a test instance (ADR-049 review F7)…" (`tools/tests/test-deploy-scripts.sh`).
- **F8 (high).** The `node serve` exception skipped the folder rule without
  checking that the workspace its configuration names is a test instance.
  Fix: the kind rule applies to `node serve` too (configuration folder and
  workspace). Test: `instance_gate_refuses_a_test_node_daemon_on_a_live_workspace`.
- **F9 (medium).** A row appended to the file but not marked sent was
  appended again at its retry. Fix: each line's key is the row id and its
  message id; the sender reads the keys in the file at start and skips a
  written key. Test: "F9: a row appended but not marked sent is not
  appended again at its retry".
- **F10 (low).** The no-connection test called a helper with a boolean.
  Fix: the bot takes its sender, file mode and start from `botTransport`,
  which reads the config; the test builds the config with `loadConfig` from
  a real `nucleus.toml`. Test: "F10: the bot's transport comes from its
  config…" (fails when the selection is forced to live).

## Found by the first install

The first install of the test instance on a Linux server (ADR-049 §6 step 2,
checks C1, C2, C4, C5) found four problems.

- **C5: the backup guard refused the scratch repository.** The ADR-039 guard
  (`chores/backup/src/guard.rs`) refuses a repository on the filesystem of
  `/`, so that real backups land on a separate disk. A test instance's
  scratch repository must be inside its workspace root, which on that server
  is the same filesystem as `/`. Fix: `guard::policy_for` gives
  `Policy::Scratch` when the instance is a test instance and the repository
  is a scratch repository by `nucleus_core::instance::scratch_repository`;
  that policy skips the separate-disk rule and the HDD-UUID requirement and
  keeps the rest of the guard (the path must exist; a probed path that is
  not a scratch path is refused). Every other case gets `Policy::Hdd`, the
  ADR-039 rule, unchanged. Tests (`chores/backup/src/guard.rs`):
  `test_instance_scratch_repository_passes_on_the_root_filesystem`,
  `test_instance_other_repository_keeps_the_hdd_rule` (and the instance
  check still refuses such a repository:
  `instance_check_fails_for_each_action_on`),
  `live_instance_is_refused_on_the_root_filesystem`,
  `live_instance_on_the_hdd_passes`.
- **The needs-you reader warned at every tick about skill_learner.db.** The
  reader opens the store read-only on purpose (it is also the dashboard's
  read path) and never migrates it; the store is migrated by the commands
  that write it (`skill_learner::open`). A copied store at an older version
  lacks the tables of newer migrations, and nothing was written to them,
  because every writer migrates first. Fix
  (`core/src/needs_you/sources.rs` `skill_learner_store`,
  `behind_is_empty`): when the store is behind this build's schema, a "no
  such table" or "no such column" error reads as an empty list; a warning
  is logged once per pair of versions (recorded in chore_state under
  `needs-you:not-migrated:skill_learner.db`), then at debug level. The same
  error in a current store is still an error. The daily message no longer
  waits for it. Test:
  `a_skill_learner_store_not_migrated_yet_reads_as_empty_and_is_noted_once`
  (fails when the empty read is removed).
- **The WhatsApp unit ended "failed (143)" on every stop.** The cause is in
  the bot: it had no SIGTERM handler, so node ended by the signal, and npm,
  which runs it, then exited 143. When the child handles SIGTERM and exits
  0, npm exits 0 too (tried with npm and a two-line script). Fix:
  `messaging/whatsapp/src/stop.ts` `exitCleanlyOnStop`, called in
  `index.ts` `main`: on SIGTERM or SIGINT the bot ends its connection (never
  a logout, Rule 8) and exits 0. The unit template and the job manifest are
  unchanged. launchd stops the bot with SIGTERM too, so the same fix ends
  the "last exit code 143" there. Tests (`src/stop.test.ts`): the bot's
  process group, run through tsx and stopped with SIGTERM, exits 0 after the
  cleanup; without the handler the same stop does not exit 0.
- **Personas.** `.env.example` names the persona `assistant`, but only
  `personas/assistant.md.example` was committed, while `robot` has both
  `robot.md` and `robot.md.example`. A `.env` made from the example failed
  at the bot's start. Fix: `personas/assistant.md` is committed, a copy of
  its template, as for `robot`.
- **The dashboard's chat surface stayed off.** The cause is not the start
  order: the chat surface resolves the persona of the venue `chat`
  (`nucleus-dashboard/api/src/lib.rs` `init_chat`), which needs
  `NUCLEUS_PERSONA_CHAT`. The test instance's `.env` did not set it, so a
  restart would not have turned it on. `.env.example` lacked the variable
  (ADR-009 lists it). Fix: `.env.example` sets `NUCLEUS_PERSONA_CHAT=assistant`.
  That the dashboard reads `.env` only at start, and needs a restart after
  a change, is expected behaviour.
