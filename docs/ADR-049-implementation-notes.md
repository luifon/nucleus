# ADR-049 implementation notes

## Rules for builders

- One cargo target folder per checkout (`CARGO_TARGET_DIR`). Cargo names a
  workspace's build units by paths relative to the workspace root and
  decides freshness by file times, so two checkouts of this workspace that
  share a target folder can each run the other's test binaries. Found
  during package C2 (2026-11-19): a test run in one worktree listed the
  other worktree's tests. Results produced with a shared folder are run
  again in a folder of their own.
- One heavy build at a time on a machine; every test run has a time limit.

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

## Package 2: before checks C3, C6, C7 and C8

Five changes from the plan for the remaining checks (change 6, the trust
screen, is not built: Nucleus still answers it as today). Each claim of the
plan was checked against the code first; the corrections are noted below.

### 1. The signer and keygen run in a test instance

`nucleus node signer` and `nucleus node keygen` run from the signer's
root-owned configuration folder, whose `.env` names the workspace. The gate
refused them in a test instance by the working-folder rule (the plan's
claim is right). `core/src/instance.rs` `runs_from_its_own_folder` now
covers `serve`, `signer` and `keygen`; the kind rule still applies (the
configuration folder and the workspace must both be test instances), and in
a test instance the configuration folder's path must carry the instance
prefix (`gate`). They run as the signer's own OS user and start no session,
so they do not move to the instance's tmux folder (`runs_as_its_own_user`).
Test: `package2_signer_runs_from_its_test_configuration_folder`.

### 2. The signer's machine-wide names come from the prefix

`tools/deploy/instance-names.sh` (new, sourced by every install script)
reads `NUCLEUS_LAUNCHD_PREFIX` (environment, else the workspace `.env`).
With the default prefix nothing changes. With another prefix
`tools/deploy/setup-signer-user.sh` derives every name: the user
(`<unit prefix>-signer`, `_<prefix without dots and dashes>signer` on
macOS), `/usr/local/lib/<prefix>-signer`, `/etc/<prefix>-signer`
(`/usr/local/etc/…` on macOS), `/var/lib/<prefix>-signer`
(`/var/db/…`), the socket `/run/<prefix>-signer/signer.sock`
(`/var/db/<prefix>-signer-run/…`), the key `<state>/node-key.pk8`, the
systemd unit `<unit prefix>-signer.service`, the LaunchDaemon label
`<prefix>.signer`. The unit and the plist are rendered from the same
templates with `nucleus-signer` and `dev.nucleus.signer` replaced, which
covers `RuntimeDirectory`, `StateDirectory`, `ReadWritePaths`,
`WorkingDirectory`, `ExecStart` and the log path. The signer's `.env`
also gets `NUCLEUS_LAUNCHD_PREFIX`, so its own gate checks the prefix. The
socket and the key file carry the prefix, which the check's "Node signer"
rule requires. Test: "test-instance prefix: the node job's paths and the
signer's names come from the prefix" (`tools/tests/test-deploy-scripts.sh`).

### 3. The node job's install paths come from the prefix

The plan's claim is right: the node job ran `/usr/local/lib/nucleus-node/nucleus`
from `/etc/nucleus-node` for any prefix. `tools/systemd/install.sh` and
`tools/launchd/install.sh` now render the node template with
`/usr/local/lib/<prefix>-node` and `/etc/<prefix>-node`, and
`tools/deploy/install-node-binary.sh` installs there (and names the
`<unit prefix>-node.service` to restart). A test node daemon and a live one
can then exist on one machine. The job manifest and the generated templates
are unchanged (`cargo test -p deploy` passes its drift check), so nothing was
regenerated. Test: the same shell test.

Default prefix: the rendered node unit and plist, the node binary install's
dry run, and the signer setup's dry runs (Linux as the workspace user, Linux
as root, macOS) were recorded from the scripts before this change in
`tools/tests/golden/` (with the machine's box folder, user, group, uid and
binary replaced by placeholders), together with the two signer templates.
The test "default prefix: node units, node binary install and signer setup
are byte-identical to before" compares every one; it passes.

### 4. No MCP tool in a test instance's sessions

In a test instance every session gets `--disallowed-tools … mcp__*` next to
`mcp__claude_ai_*`, and its `--allowed-tools` loses every `mcp__` entry
(`core/src/instance.rs` `with_connector_deny`, `session_allowed_tools`;
`messaging/whatsapp/src/instance.ts` `withConnectorDeny`,
`sessionAllowedTools`). Claude Code's documentation, "Configure
permissions": "Rules are evaluated in order: deny, then ask, then allow. The
first match in that order determines the outcome, and rule specificity
doesn't change the order." and "Deny and ask rules also accept glob patterns
in the tool-name position. The pattern must match the full tool name: `"*"`
matches every tool, and `"mcp__*"` matches every MCP tool across all
servers." The CLI reference: `--disallowedTools` "Deny rules. … `"mcp__*"`
removes every MCP tool". A project's `.mcp.json` server is an MCP server
like any other (its tools are `mcp__<server>__<tool>`), so the rule removes
its tools too, whatever `.claude/settings.json` enables. Tests:
`test_instance_sessions_deny_every_mcp_tool` (Rust), "package 2, change 4: …"
(TypeScript).

### 5. A separate Claude Code configuration folder

`CLAUDE_CONFIG_DIR` is documented. The environment-variable reference:
"Override the configuration directory (default: `~/.claude`). All settings,
session history, and plugins are stored under this path." The `.claude`
directory page: "If you set `CLAUDE_CONFIG_DIR`, every `~/.claude` path on
this page lives under that directory instead. The same applies to
`.claude.json`, which otherwise sits at `~/.claude.json`." That page lists
`~/.claude/CLAUDE.md`, `~/.claude/settings.json` (permissions, hooks),
`~/.claude/skills/`, `~/.claude/projects/` (transcripts and auto memory)
and `.claude.json` ("account details, MCP server configurations, per-project
state such as trust decisions"). The authentication page: Claude Code
"keeps the `.credentials.json` file under that directory instead … and keys
the macOS Keychain entry to that directory too". So the folder moves the
settings and hooks, the login, the transcripts, the user skills, the user
`CLAUDE.md`, the user MCP servers and the trust decisions.

In a test instance every session Nucleus starts gets
`CLAUDE_CONFIG_DIR=<root>/claude-config` (created, mode 0700): Rust
`core/src/claude_session.rs` `launch_window` → `session_config_dir`
(control side and the node daemon's worker sessions, which use the same
Session code), TypeScript `messaging/whatsapp/src/claude_session.ts`
`launchWindow` → `sessionConfigEnv`. A live instance gets nothing. The
readers that follow the same folder (`core/src/instance.rs` `claude_home`,
`claude_projects_dir`, `claude_home_of_this_process`):

- the transcript path: `claude_session::transcript_path_for`, TypeScript
  `transcriptPathFor` (the chat engine uses it);
- the session search index: `session_index::transcripts_dir`, also used by
  the agent-message reader (`agent_msg`), the knowledge review and the
  skill-gap learner's transcript sweep;
- the usage refresh: `usage::claude_projects_dir` (for the sources and the
  orphan project mapping);
- the operator-session readers of ADR-042: `agents::repo_sessions::projects_root`,
  `agents::evidence::find_transcript`;
- `nucleus sandbox collect`'s default transcripts folder;
- the user skills: `skills::global_skills_root`, `global_archive_root`,
  `LibraryRoots::for_workspace`;
- the skill-use hook `tools/stamp-skill-last-used.py`: it reads
  `CLAUDE_CONFIG_DIR` from the session's environment.

The trust state is in `.claude.json` inside the folder; Nucleus reads no
trust state, it answers the trust screen as before. `nucleus instance check`
has the row "Claude config": in a test instance the folder must be inside
the workspace root (a link out of it is refused). Cost: the operator logs in
once into that folder on each machine. Tests:
`test_instance_sessions_use_their_own_claude_config_folder`,
`package2_claude_config_folder_inside_the_root` (Rust), "package 2, change
5: …" (TypeScript), "skill-use hook: a session with CLAUDE_CONFIG_DIR stamps
the skill in that folder" (shell).

Not changed, and why:

- The credential scan (`nucleus secrets scan`) reads the OS user's
  `~/.claude` (history, transcripts). It only reads, and its subject is the
  user's own files.
- The write sandbox's protected list (ADR-041) names `~/.claude/settings.json`;
  with the sandbox on in a test instance it does not also name the test
  folder's `settings.json`. The sandbox is off by default.

Every new test fails without its change: the Rust ones in one build with
the changes reverted, the TypeScript ones with each change reverted, the
shell ones against the previous scripts.

## Package 2, fix round

The review of fc99cb68 found ten problems; each was confirmed against the
code. Every high finding has a test that fails without its fix: the shell
tests were run against a checkout of fc99cb68 (each fix-round test failed
there), the Rust tests in one build with the fixes reverted (each failed).

### The one prefix rule (P2-01, P2-03)

`core/src/instance_names.rs` is the only place that derives a machine-wide
name from `NUCLEUS_LAUNCHD_PREFIX` and decides whether a test prefix is
acceptable. The Rust gate calls it (`instance::prefix_problem`, the exact
configuration folder of `node serve`, `node signer` and `node keygen`, and
the exact signer socket and key, checked also with `[nodes] enabled =
false`), and every install script calls it through
`nucleus instance names --workspace-root <root> --os <linux|macos>`
(`tools/deploy/instance-names.sh`), which prints the 16 names as
`KEY=value` lines or refuses (exit 2).

- Pattern for any non-default prefix: `^[a-z][a-z0-9]*([.-][a-z0-9]+)*$`,
  at most 24 characters (so `<prefix>-signer` fits a Linux user name).
- A test prefix must also not be missing, `dev.nucleus`, a part or an
  extension of it (`dev`, `dev.nucleus.x`), equal to it ignoring case, start
  with `nucleus`, or give a derived name (user, folder, socket, unit, label)
  equal to the live one ignoring case and, for account names, the dropped
  separators (`n.uc.leus` → `_nucleussigner`).
- On the machine (`machine_collisions`): a derived folder, unit file, plist
  or account that already exists must carry this prefix's install marker
  (`.nucleus-instance` in a folder, a `nucleus-instance: <prefix>` line in a
  unit or plist, the marker in the signer's state folder for the account);
  a link or a foreign one is refused, never adopted.
- A test instance with a missing or invalid prefix is refused; nothing
  falls back to the live names. Only when the binary gives no answer, the
  workspace's `nucleus.toml` cannot mark a test instance and the prefix is
  the default, do the scripts use the live names without it (a live checkout
  that was not rebuilt).
- No script builds a shell program from a name: the signer manifest is
  rendered by the script (`render_manifest`, sed with fixed patterns and
  checked values) and installed from a temporary file; every use is quoted.
- Pruning and uninstalling (`tools/launchd/install.sh`, `tools/systemd/install.sh`)
  touch, for a non-default prefix, only units and plists whose name is
  `<prefix>.<job>` and that carry this prefix's marker line. A test instance
  never installs or removes the Caddy perimeter or the newsyslog policy.
- The live instance's names and every default-prefix output are unchanged
  (the golden comparisons pass unchanged).

Tests: `instance_names::tests` (3), `package2_signer_runs_from_its_test_configuration_folder`,
`instance_test_needs_its_own_prefix`; shell "P2-01: …", "P2-03: …".

### Root destinations (P2-02)

`tools/deploy/install-node-binary.sh` and `tools/deploy/setup-signer-user.sh`
check every destination before any root step (`check_dest` in
`tools/deploy/instance-names.sh`): no component below the top-level system
folder may be a symbolic link, an existing folder or file must be owned by
root (or the signer user for its state folder), and for a non-default prefix
an existing folder must carry the marker. The ownership and marker rules
are the ones of `tools/broker/deploy-logins-dashboard.sh` (its `owner_of`
helper and its owned-folder marker), reused as the same functions. The
checks run before the steps; shell steps cannot be made atomic against a
change between the check and `install`, which the root-owned system folders
(writable only by root) exclude. The scripts accept a scratch system root
for the tests (`NUCLEUS_FAKE_SYSROOT`; the printed steps keep the real
paths). Test: shell "P2-02: …".

### Settings installers (P2-04)

`tools/hooks/install-approvals-hook.sh`, `tools/hooks/install-delete-guard.sh`
and `tools/sandbox/install-sandbox-settings.sh` ask `instance_claude_home`
whether the workspace is a test instance. In a test instance the settings,
hooks, guard configuration and sandbox files default to
`<root>/claude-config/…` and any destination outside that folder (or a
symbolic link) is refused; a script run from a checkout of the other kind
than the workspace it resolves is refused. A live workspace keeps every
default. Test: shell "P2-04: …"; the installers' own suites pass (9, 13, 17).

### Readers of the Claude tree and private skills (P2-05, P2-06)

- Backup: `ExpandContext::claude_home`; in a test instance `~/.claude/…`
  entries and `{claude_project}` come from `<root>/claude-config`. Other `~/`
  entries are not the Claude tree and are unchanged. Test:
  `test_instance_claude_entries_come_from_its_own_folder`.
- `tools/check-secrets.sh`: in a test instance it reads the skill names of
  `<root>/claude-config/skills` and `<root>/.nucleus/.claude/skills`, never
  `~/.claude/skills` or a main checkout's. Test: shell "P2-05: …".
- `tools/stamp-skill-last-used.py`: when the worktree or its main checkout
  is a test instance (`marked_test`, fail closed), the private-skill
  candidate is the worktree's own `.nucleus`; a live worktree keeps the main
  checkout's. Test: shell "P2-06: …".

### Live session environment (P2-07)

`claude_session::session_env` (used by the launcher) removes and replaces a
caller's `CLAUDE_CONFIG_DIR` only in the test branch. Test:
`live_session_arguments_and_environment_are_unchanged` compares the live
argument and environment vectors with copies of the code before package 2
for representative options (deny and allow lists, an MCP allow entry,
no-tools, a state root, a caller's `CLAUDE_CONFIG_DIR`).

### Signers of both kinds under one OS user (P2-08)

No peer-process attribution is attempted. The signer setup and the node
binary install refuse to install when a signer of the other kind (the live
default names, or a folder with another prefix's marker) is installed
whose configuration names the same workspace uid, or cannot be read
(`check_other_kind_signer`); the message says to use a separate OS user or
to remove the other instance first. Test: shell "P2-08: …".

The limit, stated plainly: under one OS user, a process can state the
other kind to a signer of that kind and obtain a signature for the two
read-only diagnostic routes (`GET /v1/capabilities`, `GET /v1/health`).
The session-changing routes keep their own checks (the task's worker pid,
host and session). Running the test instance as its own OS user removes it.

### Sandbox protection of the instance's Claude folder (P2-09)

In a test instance every profile's `denyWrite` names
`<root>/claude-config/settings.json`, `settings.local.json`, `hooks`,
`.credentials.json`, `.claude.json` and the installers' files there,
whether or not they exist; an agentic session gets the whole folder denied
before it exists; `agentic_workspace_write` and an agentic `extra_write`
cannot name it; the approval hook's settings detector
(`approvals::seal::is_claude_settings`) recognizes `claude-config/settings*.json`.
A live workspace's lists are unchanged. Test:
`test_instance_claude_folder_is_protected`.

### Coverage (P2-10)

The launch environment is tested through the function the launcher uses
(`session_env`, TypeScript `launchEnv`):
`test_instance_launch_environment_carries_its_config_folder` and
"package 2 fix round, P2-10". The default signer manifests are rendered by
the script (`--print-manifest`) and compared with the recorded
`tools/tests/golden/signer.service` and `signer.plist` (shell "P2-10: …").

### Notes from the runs

- The shell deploy tests need a built binary for `instance names`
  (`NUCLEUS_TEST_REAL_BIN`).
- `approvals::hook::tests::expanded_words_that_can_reach_protected_files_are_refused`
  fails on this machine because its temp folder holds more than 20 000
  entries (a limit of the hook's glob reader); it passes with a clean
  `TMPDIR` and is not affected by these changes.
- `deploy` `the_reverse_move_rolls_back_with_the_targets_new_state` failed
  once under load and passed alone and in two further full runs.

### The Claude folder before the first session

- `nucleus instance check` in a test instance whose other rows pass, and the
  start gate of every test-instance command (except the signer and keygen,
  which run as their own OS user), create `<root>/claude-config` with mode
  0700 when it does not exist (`instance::ensure_claude_config`,
  `prepare_after_check`), so the operator can log in into it before any
  session starts. An existing link or non-folder there is refused. Test:
  `instance_check_creates_the_claude_config_folder`.
- `.gitignore` lists `/claude-config/`, so its login file never shows as
  untracked. Before this change a force-staged `claude-config/.credentials.json`
  passed `tools/check-secrets.sh` (no layer matched its path or a login
  token); the guard's path layer E now refuses any staged path under
  `claude-config/`, as it does for `.nucleus/`, so the repository's
  pre-commit hook (which pipes the staged diff into the guard) refuses the
  commit with exit 2. The per-clone pre-push hook in `.git/hooks/` checks
  only `.nucleus/` and is not part of the repository. Test (shell): "a test
  instance's Claude folder is ignored by git, and a force-staged login file
  is refused by the secret guard".

## Package: runner

Sessions start through one runner interface per language (ADR-049 §4.2).
The runner id and the model are parameters of the start; no model table and
no configuration key were added, and every caller passes the runner
`claude-code` and no model, so today's model source (Claude Code's own
configured default, with the fallback-model retry) is unchanged.

### The interface

Rust, `core/src/runner/mod.rs`: `RunnerId` (`claude-code`, `codex`),
`Operation`, the trait `AgentRun`, and the named start failures
`StartError`. `claude_session::SpawnOptions` and `PoolConfig` carry
`runner` and `model`; `SpawnOptions::program` names a binary with the
SHA-256 it must have right before the start (`None`: the runner's default).
`Session::spawn` selects the implementation by `runner`; a `Session` holds
one of the two implementations and keeps Nucleus's own bookkeeping (run-log,
daily session, ADR-044 turn start). TypeScript,
`messaging/whatsapp/src/claude_session.ts`: `RunnerId`, `AgentRun`,
`Runner`, the table `RUNNERS`; `Session.spawn` looks the runner up there and
`Session` is the Claude Code implementation.

| Operation | Meaning | Claude Code | Codex (Rust only) |
|---|---|---|---|
| start | start the program with the session's options | tmux window, `claude` | `codex exec … -`, waits for stdin |
| ready | wait until the first prompt can go in, or fail with a named reason | the start-screen table below | the process runs (hash checked before the start) |
| submit | give the session its first prompt | typed, verified against the transcript | written to stdin, then stdin closed |
| submit a further prompt | another prompt into the running session | yes | unsupported |
| turn end | wait for the end of the turn | transcript `stop_reason` / quiet | process exit, bounded by `max_wait` (killed after it) |
| read result | the final text of the turn | last assistant text | the `-o` file |
| stop | stop the program | kill the window | kill the process |
| resume | start again from an earlier session id | `--resume` | unsupported (`--ephemeral`) |
| interrupt, compact | stop a turn, `/compact` | yes | unsupported |
| window and transcript | for callers that follow them (task worker, node daemon, `run_one_shot`) | yes | unsupported |

An unsupported operation is the error `RunnerError::Unsupported { runner,
op }`. A pool refuses a runner without "submit a further prompt"; the task
worker, the node daemon and `SessionProfile::run_one_shot` refuse a session
without a window (`Session::require_window`). `Session::tmux_target` and
`transcript_path` return `Option`.

### Claude Code: no change for a live instance

The argument vector, the start environment and the `tmux new-window`
arguments of a live session are compared with copies of the code at
bb0b84fd for representative options (deny and allow lists, an MCP allow
entry, permission mode, persona, agent label, a caller's
`CLAUDE_CONFIG_DIR`, no-tools, a state root, resume, a fallback model):
Rust `live_session_arguments_and_environment_are_unchanged` (extended with
`previous_new_window_args`), TypeScript "runner: a live session's
arguments, environment and tmux new-window are byte-identical to before".
Both compare for a process that has `USER` and `LOGNAME`, as launchd and
systemd jobs have. What a live start does differently:

- one more tmux command per start, `tmux show-environment -g` (read only),
  and `tmux set-environment -g USER|LOGNAME` only when the server lacks them;
- the bounded wait for the auto-mode notice, only when the configuration
  folder's `.claude.json` does not record `hasSeenAutoModeEntryWarning:
  true` and the mode is auto or unset;
- a failing start screen fails at once instead of at the timeout.

### Codex

The conventions are the second reviewer's (`skill_learner::auto_edit`):
`codex exec --sandbox <mode> --skip-git-repo-check --ephemeral
--ignore-rules --color never [-m <model>] -C <working folder> -o <file> -`,
the system prompt and the prompt on stdin as `"{system}\n\n{prompt}"`, the
binary's hash checked immediately before the start. `CodexReviewer` now runs
through this runner; its results and texts are unchanged (spawn failure →
unreachable, timeout → unreachable, exit or empty answer → unreachable when
the output names a limit, else failed, changed binary → failed). One
difference: the `-o` file is in the run's own temporary folder, not inside
the `-C` folder. Permission profile: the `code` write profile is
`workspace-write`; every other profile and a no-tools session are
`read-only` (agentic profiles write outside the working folder, which Codex
cannot express). The run gets the session's `env` and the missing account
variables. No run-log row is written (it needs a window and a transcript).
Tests use a fake `codex` script; no real Codex run was started.

### Start screens

One table per language: `core/src/runner/start_screens.rs`,
`messaging/whatsapp/src/start_screens.ts`, with shared fixtures in
`core/testdata/start_screens.json`. Checked in this order, failing screens
first, on every poll of the trust dismisser, the readiness wait and the
notice wait:

| Screen | Marker | Action | Source of the marker |
|---|---|---|---|
| not logged in | a line starting "Not logged in" that contains "Please run /login" | fail at once, `not-logged-in` | the macOS report; string table of Claude Code 2.1.327 |
| login picker | a line starting "Select login method:" | fail at once, `login-picker` | string table 2.1.327 |
| added directory confirmation | a line starting "Adding a new directory:" | fail at once, `added-folder-confirmation` | string table 2.1.327 (`AddedFolderTrustPrompt`, options "Yes, add it" / "No, leave it out") |
| folder trust | "trust this folder" anywhere | answer as before: highlight "Yes", Enter once visible | existing rule |
| resume from summary | "Resume from summary" anywhere | answer as before: `1` + Enter, at most twice, then `resume-from-summary-stuck` | existing rule |
| auto-mode notice | "Auto mode lets Claude handle permission prompts automatically" anywhere | wait it out: until it rendered and the screen was still for 1 s; 8 s for it to appear, 15 s in all; no key | fourth-run evidence; string table 2.1.327 |
| any other screen without the input prompt | — | fail at the readiness timeout, `not-ready`, with the first 8 lines (600 characters) of the screen | — |

Line-start markers ignore a line's leading spaces and glyphs, so a resumed
conversation that quotes "Not logged in · Please run /login" inside a
sentence is not that screen. The auto-mode notice: in 2.1.327 Claude Code
appends it as a notice message 800 ms after its screen starts, records
`hasSeenAutoModeEntryWarning: true` in `.claude.json`, and takes no key, so
it is waited out, not dismissed. That a prompt typed while it renders is lost
is inferred from the evidence (the first fire's transcript holds only the
notice, "typed input never appeared in the input row"), not reproduced.

A failed start closes its window (or kills its process) before the error
returns, so no prompt is typed into a waiting session. Operator messages
show the named reason in code-owned English (`StartError::notice`, the
TypeScript `StartError` message): the reminder fire's ⚠️ alert
(`fire_failure_reason`, instead of the first 200 characters of the error
chain), the task's error text (`failure_text`, the notice first), and in the
bot every path that shows the error message (chat `submitFailed`, jobs,
brain-dump planning).

### Environment

Every start sets `USER` and `LOGNAME` from the account database
(`getpwuid_r`; TypeScript `os.userInfo()`) when the starting process lacks
them, never over a value the caller set: in the session's start
environment, in the environment of a tmux server the start creates, and
with `tmux set-environment -g` in a server that lacks them. CLAUDE.md Rule 5
documents it.

### Tests

Rust (24 new, 1 extended): `runner::tests` (2), `runner::account` (3),
`runner::start_screens` (5, including the shared fixtures), `runner::codex`
(5, fake binary: arguments and stdin, one prompt only, exit state, missing
answer, timeout kill, changed or missing binary, resume refused, profile and
model), `claude_session` (7: model parameter, USER rule, not logged in fails
at once and closes the window, unknown screen fails at the timeout with its
lines, added directory fails at once, the auto-mode notice waited out and not
waited when recorded, a tmux server started without USER gets it and a later
window carries it; the start-screen tests start a fake `claude` script in a
real tmux window), `reminders` (1), `tasks` (1). TypeScript: `runner.test.ts`
(11). Runs: `nucleus-core` lib filtered to `claude_session`, `runner`,
`skill_learner::auto_edit`, `session_profile`, `tasks`, `node` (189 passed),
`reminders` lib (67 passed), the workspace `cargo check --tests`, and the
TypeScript suites `runner`, `claude_session`, `instance`, `chat_engine`,
`jobs`, `model_fallback`, `braindump` (137 passed). The new tests were not
run against the code with the changes reverted.

### Not covered

- An account picker: no such screen text was found in the binary or the
  evidence, so it has no row; it fails at the timeout as `not-ready` with
  its first lines.
- The line order of the login picker and the added-directory fixtures is
  assumed; the marker lines are the binary's strings.
- No real Claude Code or Codex session was started; the screens were not
  captured from a live window except those in the evidence.
- The TypeScript bot has one implementation; its failure path of
  `launchWindow` (window closed) is covered through `waitForTuiReady` and
  the code path, the end-to-end window check only in Rust.

## Package: runner, fix round

The fixes of the one review of the runner commit (R1 to R5). Where this
section and "Package: runner" differ, this section holds.

### R1: start-screen rules bound to their screen

A rule now matches only where its screen appears. Each language decides a
captured screen with one function (`start_screens::assess`, TypeScript
`assess`) that returns `ready`, a screen of the table, or `unknown`. The
layout it reads: the input row is the last line that starts with `❯` and is
not an option row (`[❯] <n>. <text>`); the footer is the lines below it; the
input box is complete when the footer holds no conversation line (one that
starts with `●`, `⏺`, `⎿`, `❯`, `>` or a quote mark) and shows a ready marker
("Try " in the input row or "auto mode" in the footer).

| Screen | Rule |
|---|---|
| not logged in | a footer line of a complete input box contains "Not logged in" and "Please run /login" |
| login picker | a line that starts with "Select login method:" after spaces only, directly followed by at least two option rows that include "Claude account with subscription" and "Anthropic Console account", one highlighted |
| added directory confirmation | the same with the heading "Adding a new directory:" and the rows "Yes, add it" and "No, leave it out" |
| folder trust | a run of at least two option rows, one containing "trust this folder", one starting "No, exit", one highlighted |
| resume from summary | a run of at least two option rows, one starting "Resume from summary" |
| auto-mode notice | the message directly above the input row (its last block of non-blank lines, joined) contains the notice text |

Below a dialog's option rows there may be no input row and no conversation
line. The order: the status rule (not logged in) first, then a ready input
prompt, then the dialogs, which are never evaluated on a ready screen. Once
a start has seen a ready input prompt, no failure rule runs again: the trust
dismisser returns as soon as it sees one and the readiness wait is skipped,
and the auto-mode notice wait no longer evaluates the failure rules. The
login and added-directory rows are the binary's strings; their line order
is still assumed.

The shared fixture file `core/testdata/start_screens.json` now records, per
screen, the decision (`ready`, a screen id, `unknown`) and whether the notice
shows. It has 22 screens, among them 12 healthy screens with each marker text
inside conversation content (at the start of an assistant line, an echoed
input line, a quoted line, a wrapped line, a quoted whole dialog) beside a
ready input prompt, all `ready`, and a resumed conversation drawn before its
input box, `unknown`. Rust and TypeScript assert the same decision and notice
value for every fixture.

### R2: no screen text outside the local log

`StartError::NotReady` carries only the wait (`waited`); the TypeScript
`not-ready` error carries only the seconds. The operator text for an unknown
screen is "the session did not become ready within N s; its screen,
redacted, is in the local log of the process that started it". The screen
goes only to that log (Rust `tracing::warn!`, TypeScript `console.error`),
through `screen_for_log` / `screenForLog`: credential shapes and URL queries
redacted (`broker::service::redact_for_log`; the TypeScript credential
shapes of `secret_filter` and the same URL rule), identifiers and home
folders redacted (`diary::redact`), then cut to 8 lines and 600 characters.
The callers the review names (reminder fire alert and reminders.db, task
error and digest, node daemon HTTP error, daily-session resume log, WhatsApp
chat, jobs and brain-dump paths) receive the error or its message, so none
of them gets screen text any more; none needed a change.

### R3: one environment builder

`runner::session_env(opts, runner_vars, account)` builds the start
environment of every Rust runner: the caller's `env`, `NUCLEUS_AGENT` from
the agent label and `NUCLEUS_SESSION=agent` unless the caller set them, the
runner's own variables (Claude Code: `CLAUDE_CONFIG_DIR` of a test
instance), then `USER` and `LOGNAME` from the account database only when the
caller did not supply them and the starting process lacks them. The Claude
Code runner and the Codex runner both use it, so a Codex run keeps a
caller's `USER` and now carries the session marker and agent name. The
TypeScript bot has one runner; its builder is `launchEnvWith`, with the same
precedence. CLAUDE.md Rule 5 states it.

### R4: TypeScript starts name the runner and the model

`Session.spawn` and `Runner.start` take `StartOptions` (`SpawnOptions` with
required `runner` and `model: string | undefined`). The chat options builder,
the job start, and the brain-dump planner, its retry and the interpreter pass
`runner: "claude-code", model: undefined`.

### R5: tests that guard what they claim

- Codex timeout: the fake process's pid is gone after the timeout.
- Codex profile: the code profile with tools is `workspace-write`; no tools,
  the utility profile and no sandbox are `read-only`.
- Account name: compared with `id -un`, given misleading `USER` and `LOGNAME`.
- TypeScript runner table: `Session.spawn` dispatches to a substituted entry
  with the caller's options.
- Notice wait: TypeScript, a notice screen that keeps changing ends at the
  whole bound; Rust, the recorded notice adds no wait (under 3 s), an awaited
  notice ends between 4 and 8 s (3 s to appear, 1 s still), and the fake
  `claude` records every key typed into its window, which must be none.
- Rust unknown screen: fails no earlier than the readiness timeout; added
  directory: fails within 10 s.

### Tests

New or changed for R1 and R2, each run once against the unfixed code (the
commit's implementation with only the new tests added, not committed), where
each failed: Rust `claude_session::a_resumed_conversation_quoting_failing_screens_starts`
(R1) and `an_unknown_screen_fails_at_the_timeout_with_its_first_lines`
(R2, a sentinel on the screen); TypeScript, the same checks in a temporary
file (two R1 checks, one R2 check), all three failed. The fixed suites:
`runner.test.ts` "conversation text with a marker is never a failing
screen", "a resumed conversation quoting failing screens is ready", "an
unknown screen fails at the timeout as not-ready, without its screen text".

Runs: `nucleus-core` lib filtered to `runner::`, `claude_session::`,
`skill_learner::auto_edit`, `session_profile`, `tasks::`, `node::` (192
passed, including the byte-identical comparison of a live start and the
tmux start-screen tests), `reminders` lib (67 passed), `cargo check
--workspace --tests`, TypeScript `runner` (13 passed) and `claude_session`,
`instance`, `chat_engine`, `jobs`, `model_fallback`, `braindump` (126
passed). No real agent session was started.

## Package P1: items become runs

What ADR-036 calls a work item is a run in `memory/work.db` and in the Rust
code (ADR-049 §1.1, plan section 2.2). No behaviour changes. The word "item"
stays where the plan's P1 forbids a change: the `[work.texts]` texts and
keys, the dashboard's wire types, routes and web code, the WhatsApp bot,
and every name that exists on GitHub.

### Migration 16 ("items become runs")

`core/src/work/store.rs`, `SCHEMA_V16`, one transaction (the migration
runner's `BEGIN IMMEDIATE`):

| Before | After |
|---|---|
| table `items` | `runs` |
| `item_messages`, `item_transitions`, `item_comments`, `item_tasks` | `run_messages`, `run_transitions`, `run_comments`, `run_tasks` |
| column `item_id` in those four, `plan_versions`, `confirmations` | `run_id` |
| indexes `idx_items_stage`, `idx_items_open_event`, `idx_items_gate`, `idx_item_messages_item` | `idx_runs_stage`, `idx_runs_open_event`, `idx_runs_gate`, `idx_run_messages_run` (dropped and created with the same columns and conditions) |

Every row and id is kept; `#n` of an item is `#n` of its run. SQLite
rewrites the foreign keys. `SCHEMA_VERSION` is 16; `schema_ready` checks
the new table names. The SQL of migrations 1 to 15 is unchanged.

Test `work::store::tests::items_become_runs_with_every_row_and_number_kept`:
a database built by the real migrations 1 to 15, with rows in every renamed
table (`events`, `items`, `item_messages`, `item_transitions`,
`item_comments`, `item_tasks`, `plan_versions`, `confirmations` with and
without an item, `inbound_commands`), opened by the new code. It checks that
no old table, column or index name is left, that every foreign key points at
`runs(run_id → id)` and `pragma_foreign_key_check` is empty, that every row
reads through the store functions with its ids and values, that one open run
per event still holds, and that the next run takes id 13 after the kept 12.
The older migration tests insert with the old names before they open the
database. Two tests re-run an old migration after version 16
(`the_migrations_keep_every_known_plan_…`, `a_closed_run_with_a_pull_request_…`);
they first undo version 16 with the test helper `store::tests::undo_v16`.

### Code

- Types: `Item` → `Run`, `NewItem` → `NewRun`, `ItemMessage` →
  `RunMessage`, `ItemTransition` → `RunTransition`, `ItemTask` → `RunTask`,
  `Stage` → `RunState`, `StageEvent` → `RunEvent`. Functions: `create_run`,
  `run`, `runs_for_event`, `open_run_for_event`, `active_run_ids`,
  `list_runs`, `add_run_task`, `run_tasks`, `runs_in_operator_stages`,
  `step_run`, and the other `*_item*` names of `core/src/work/`. The
  needs-you source `WorkItems` is `WorkRuns`.
- The rename was made by a script that changes identifiers and comments
  and, inside string literals, only SQL table and column names. A check
  over every string literal of the changed files found no other changed
  literal, so stored texts (notes, transition reasons, notices, task titles,
  briefs, error messages) are unchanged.
- `git::run`, `git::mirror_git` and `git::mirror_ok` are `pub(super)`; no
  other change in `git.rs`.
- Readers outside `core/src/work/`: `cmd/work.rs` (calls only),
  `needs_you/sources.rs`, `checked_output/actions.rs`,
  `agents/track_record.rs` (SQL), the dashboard handler (types, calls and
  SQL), `nucleus/tests/work_pipeline_it.rs`, and
  `chores/generations/src/reconcile.rs`: its work-notice rule names
  `run_messages`, and a new `former` field lets a rule name a table's
  earlier names. Each side of a restore (the restored and the saved
  database) uses the name it has, so this code carries the notices queued
  after the snapshot from a saved `run_messages` into a restored
  `item_messages` (test
  `a_work_notice_queued_after_the_snapshot_is_carried_across_the_table_rename`).
  An automatic rollback does not run this code, see "Where behaviour can
  differ".
- CLAUDE.md Rule 14 gets one line that says what is a run in the code and
  what still says item. ADR-036: the table and column names in its text
  (`runs`, `run_*`, `runs.<column>`, `plan_versions (run_id, …)`); the
  migration history in it keeps the names of its time.

### Kept under the old name, and the package that changes it

| Name | Why kept | Changed by |
|---|---|---|
| Branch `nucleus/item-<n>` (`stage::branch_name`, `git::check_push_target`) | exists on GitHub | P10 publishes new runs on `nucleus/run-<r>`; migrated runs keep their branch |
| PR body marker `<!-- nucleus-work:item-<n> -->`, comment marker `nucleus-work:item-<n>:comment:<op>`, commit trailer `Nucleus-Item: <n>`, commit subject `Implement Nucleus item <n>` | exist on GitHub; the markers find earlier posts | P10 |
| The tick's lock file `memory/work-locks/item-<n>` (`pipeline::run_lock_name`) | a name on disk that a process of an older build takes too (review P1-01) | not assigned by the plan; it can change only when no older process can run |
| Mirror ref `refs/nucleus/item-<n>`, clone folder `<clones_dir>/<owner>__<name>/item-<n>` (`git.rs`) | the P2 migration reads this ref name; they become the names of one item's ref and clone | P2, P5, P7 |
| Wire types `WorkItem`, `WorkItemTask`, `WorkListItem`, … , their JSON fields (`item`, `item_id`), their doc comments (copied into the generated TypeScript), the routes `/work/api/*`, the dashboard web code, the link `/work?item=<n>` | the plan's P1: no wire change; `RunMessage`, `RunTransition`, `RunTask` serialize `run_id` as `item_id` (`#[serde(rename)]`) | P12 |
| `[work.texts]` keys (`item_cancelled`, `options_item`, `which_item`, …) and every text ("Item #n …") | the plan's P1: no text change | P13 for the notices; the other texts are not assigned by the plan |
| The interpreter's JSON key `item` (`decide::Raw`, `#[serde(rename = "item")]`) and its prompt | it is the format the prompt asks for | not assigned by the plan (P3 changes `decide.rs`) |
| `inbound_commands.item_key` and the bot's `work_inbound.item_key` | the bot is outside P1 | not assigned by the plan |
| The CLI: argument names, help, output lines (`new item #n`, `item #n cancelled`), `show --json` key `item` | operator-facing wording | not assigned by the plan |
| `WorkLogEntry.item` and its key `item-<n>-<result>` (`agents/worklog.rs`) | stored JSON and the key that de-duplicates stored entries; a wire type | not assigned by the plan |
| Needs-you `Pending::Work*{ item }`, `TrackRecord.items`, action ids `item #n` in checked output | other features' wire types and texts | not assigned by the plan |

### Where behaviour can differ

- **Older processes during the upgrade.** The per-run lock file keeps the
  name `item-<n>`, so a tick of an older build and a tick of this build
  never step the same run at once (test `run_locks_keep_two_ticks_apart`
  holds the old name and shows that a new tick skips the run). The
  migration itself does not take that lock, and an older process can still
  act after it: a step that already made its last live read can push, open
  a pull request or post a comment, and an older tick that starts after the
  migration still writes `events` and `meta` and processes engineer output
  before it fails on the missing `items` table. **Older processes must be
  stopped before a build with this migration starts.** No mechanism does
  that at an install: `generations install` takes the snapshots, replaces
  the installed binary and then restarts the resident jobs
  (`Services::restart`, `launchctl kickstart -k` on macOS); it does not
  stop the jobs that run at intervals, such as `work-tick`, and does not
  wait for a running one. `Services::stop_writers` exists and is used only
  by a rollback.
- **Read-only readers before the first writer.** The dashboard's work
  pages, the needs-you work source (`schema_ready` requires version 16),
  the checked-output action list and check (`runs` missing: not checkable)
  and the engineer track record read work.db without migrating it. After
  the new binary is installed they show nothing for work until a writer
  opens the database (the next `work-tick`, at most a minute, or any
  dashboard action).
- **A rollback to a build before version 16** needs the database snapshot
  of that build (ADR-043 restores it); the old code cannot read a version-16
  database. An automatic rollback runs in the rollback target's executable
  (install copies it to the supervisor location). For a target before this
  migration, that executable's restore rule knows only `item_messages` and
  finds no such table in the saved database, so it does not carry the
  receipt fields of work notices (`wa_state`, `wa_outbound`, `wa_hold`)
  across this migration. A notice queued after the snapshot is then
  unsent again in the restored database; when the older pipeline visits it,
  the outbound queue's dedup key (`work:<n>:m<message id>`,
  `whatsapp_queue::enqueue_text_once`) refuses a second row, so it is not
  transmitted twice.
- **Wire and stored data.** `npm run check:api` regenerates the types with
  no diff. JSON field names of the API, the CLI's `--json` output, the
  interpreter's answer format, routes and stored texts are unchanged.
  `TickReport.new_items` is `new_runs` (in-process only).

### Tests

- `nucleus-core` lib filtered to `work::`, `needs_you::`,
  `checked_output::`, `agents::track_record`, `cmd::work`: 298 passed
  (one new: the migration test).
- `nucleus-dashboard` lib: 177 passed. `npm run check:api`: no diff.
- `generations` lib filtered to `reconcile`: 5 passed (one new).
- `nucleus` bin filtered to `schemas`: 2 passed; `work_pipeline_it`
  compiles (its one test drives real sessions and stays ignored).
- WhatsApp bot `src/work.test.ts`: 18 passed (bot code unchanged).
- The dashboard web tests were not run: this worktree has no
  `node_modules` for the web app, and no web file changed.
- Not done: the plan's acceptance step (a copy of the live work.db
  migrated on the test instance and `nucleus work list --all --json`
  compared before and after) belongs to the acceptance test on the test
  instance.

## Package P2: the run data model

The schema for runs and their items, the two state machines as code, the
read output of `nucleus work show`, the run settings, and the instance-check
rule for scratch work repositories. Nothing in P2 dispatches, starts a
session, joins or publishes: `git.rs`, `github.rs` and `publish.rs` are
unchanged, and the only change in `pipeline.rs` moves one cleanup query into
the store (it named `runs.worktree`).

### Migration 17 ("run data model")

A Rust step (`core/src/work/store/items.rs`, `schema_v17`), one transaction;
a second run after a crash before the version row finds the new columns and
does nothing.

- `runs`: new `result_mode`, `result_applied`, `forced_reason`,
  `integration_ref`, `integration_sha`, `tested_sha`, `fix_rounds`,
  `merged_sha`, `merged_at`; `worktree` and `head_sha` move to the item
  (`items.clone_path`, `items.head_sha`) and are dropped.
- New tables: `items` (plan §2.2; `kind` and `level` checked), `item_deps`,
  `item_transitions` (with a `who` column: code, lead or operator),
  `run_reviews` (with a `runner` column, ruling Q16).
- `run_tasks.item_id`, `run_tasks.role`, `plan_versions.plan_json`,
  `run_messages.notice_kind`, `run_messages.notice_key` and the unique index
  `idx_run_notice` (one notice per run, kind and key).

Every existing run gets one item: seq 1, key `item-1`, kind `plan`, the
run's title, `goal` = the approved plan (empty when none), level `simple`
for an eval class simple and `hard` otherwise, `plan_version` = the approved
version, no host (the control plane), its clone path, base and imported
commit, `commit_ref` = `refs/nucleus/item-<n>` (the ref the mirror holds),
`build_status` = the run's `tests_status`, `join_sha` = the commit when the
item is joined, the run's task when the stage is implementation. The run
gets `result_mode` = `result_applied` = `draft_pr`, `integration_ref` =
`refs/nucleus/item-<n>`, `integration_sha` = the imported commit,
`tested_sha` = that commit when tests ran. The run's tasks name the item,
role `lead` (eval, refinement) or `builder` (implementation). Each item's
first transition is logged with the reason `migrated: one-item run`.

Item state from the old stage (`item_state_for_old_stage`, total over the
old stages; a new stage does not compile until it is mapped):

| Old stage | Item state |
|---|---|
| queued, eval, refinement | waiting |
| implementation with a task / without | building / ready |
| pr, in_review, merged, not_merged | joined |
| failed, blocked | by the stage it stopped in, with no task (a stopped run runs none) |
| held | by the stage it was held in (a hold comes before an agent starts) |
| closed, cancelled, stale | joined when a commit was imported, else cancelled |

### Two representations of progress until P11

Between P2 and P11 the issue pipeline still moves runs through the old
stages (`stage::RunState`), and each run has exactly one item whose state is
derived from the stage. The derivation is one store function,
`follow_old_stage_for_one_item_run` (`core/src/work/store/items.rs`), called
in the same transaction as every write of the old path to a run:
`create_run` (the run and its item exist together or not at all),
`advance_where` (every stage change), `update_caused`, `record_turn` and
`add_run_task`. It writes the clone path and commit to the item, derives
the item's state and fields, logs a state change in `item_transitions`
(reason `one-item run: stage <stage>`), sets the run's `integration_sha`
and `tested_sha`, and names the item and role on the run's tasks. It
refuses a run with more than one item, and its error rolls back the run's
change. It does not use the item state machine: the events of that machine
(build check, join) never happen in the old path.

Who reads which: the pipeline, the dashboard, the needs-you list, the
checked-output check and the WhatsApp notices read the run's stage;
`nucleus work show` prints the stage and the items with their states. The
run reads `worktree` and `head_sha` through its one item (a run with more
than one item shows neither).

**P11 deletes the bridge function and every call of it.** The test
`the_bridge_has_exactly_the_listed_callers` lists the five callers;
P11's acceptance includes the removal of the function, its callers and that
test. `insert_first_item` and `item_state_for_old_stage` stay as long as
migration 17 needs them.

**Over since P11.** The two-representation period ended with package P11:
the bridge, its callers and its test are gone, migration 17's derivation is
SQL over the stage names that existed then, and every run's progress is its
run state and its items' states. See "Package P11: the issue pipeline on
runs".

### State machines (`core/src/work/run_state.rs`)

Pure functions over two tables. Each row names who may cause it; an event
no row allows, a state named in an event that the row does not accept, or
an actor the row does not list, is an error (`Refusal`), never a silent
no-op.

Runs: queued, planning, building, testing, reviewing, publishing,
in_review, held, blocked, failed, cancelled, closed, stale, merged,
not_merged, finished. Terminal: cancelled, closed, stale, merged, finished,
and not_merged (which still follows its pull request).

| From | Event | To | Who |
|---|---|---|---|
| queued | prepared (hidden check passed, mirror fetched, read-only clone made) | planning | code |
| queued, planning, building | hidden_found | held | code |
| held | released (bound to the hold hash) | the state it was held in (queued, planning, building) | operator |
| planning | plan_proposed (valid plan vN) | planning | lead |
| planning | lead_replied (question or text) | planning | lead |
| planning | operator_wrote | planning | operator |
| planning | plan_refused (MAX_PLAN_RETRIES times) | planning | code |
| planning | plan_approved (bound to the version; items inserted in the same transaction) | building | operator, or code under the auto-start rule (Q5) |
| building | all_items_joined | testing | code |
| building | item_failed | blocked | code |
| building | lead_blocked | blocked | lead |
| testing | tests_passed | reviewing | code |
| testing | tests_failed_round_left (a fix item is added) | building | code |
| testing | tests_failed_no_round | blocked | code |
| reviewing | review_clean | publishing | code |
| reviewing | review_high_round_left (a fix item is added) | building | code |
| reviewing | review_high_no_round | blocked | code |
| publishing | secrets_found | blocked | code |
| publishing | default_branch_moved (mode merge; rejoin) | building | code |
| publishing | branch_pushed (mode branch) | finished | code |
| publishing | draft_pr_opened (mode draft_pr) | in_review | code |
| publishing | merge_pushed (mode merge) | merged | code |
| in_review, not_merged | pr_merged | merged | code |
| in_review | pr_closed | not_merged | code |
| not_merged | pr_reopened | in_review | code |
| every state that is not terminal | cancel | cancelled | operator |
| queued, planning, building, testing, reviewing, held, blocked, failed | source_closed / label_removed / text_changed | closed / cancelled / stale | code |
| failed | retry | the state it stopped in (queued, planning, building, testing, reviewing, publishing) | operator |
| blocked | retry (its failed items back to ready) | the state it stopped in (building, testing, reviewing, publishing) | operator |
| queued, planning, building, testing, reviewing, publishing | step_failed (3 times) | failed | code |

Items: waiting, ready, building, collected, built, joined, conflict,
failed, cancelled. Terminal: cancelled.

| From | Event | To | Who |
|---|---|---|---|
| waiting | dependencies_joined (and the run building) | ready | code |
| ready | builder_started (clone prepared on the chosen node) | building | code |
| building | task_done (commit imported into the mirror) | collected | code |
| building | task_ended_attempts_left | ready | code |
| building, collected | gave_up (attempts used up, or import refused) | failed | code |
| collected | build_passed | built | code |
| collected | build_failed_attempts_left (next turn gets the output) | ready | code |
| built | joined_clean (merge-tree clean, ref moved by compare-and-swap) | joined | code |
| built | join_conflict | conflict | code |
| conflict | resolution_joined (code checks that it builds and moves the ref) | joined | lead |
| conflict | cannot_resolve | failed | lead |
| every state but cancelled | run_cancelled | cancelled | operator |
| failed | run_retried (attempts reset) | ready | operator |

Tests: `every_run_state_event_and_actor_is_a_listed_transition_or_a_refusal`
and the item counterpart enumerate every (state, event with every named
state, actor) and compare the allowed set with the plan's transitions
written out in the test, independently of the tables; the reachability tests
walk both machines from queued and from waiting and check that every state
and every row's starting states can be reached; `each_state_and_event_has_at_most_one_row`;
`refusals_say_why`.

### Store functions

`items`, `item`, `item_deps`, `item_transitions`, `integration` (the new run
columns), `insert_plan_items` (in the caller's transaction: refused when the
run has items, a key is not `[a-z0-9-]{1,32}` or repeats, a level is not
hard or simple, the plan is longer than `max_items_per_run`, or a
dependency is unknown, the item itself, or makes a cycle), `check_plan`,
`advance_item` (through the item table, guarded on the old state, logged
with its actor), `add_review`, `reviews`, `cleanup_candidates`.

### `nucleus work show <n>`

After the run's own lines (unchanged), it prints the run's result mode
(and the applied one with its reason when code forced another), the
integration ref and commit, the tested commit and the fix rounds, then each
item: seq, key, state, level, kind, title, its dependencies (by key), node
(`control plane` when none), commit, build status, attempts, running task
and error. `--json` adds `integration`, `items`, `item_deps` and
`item_transitions` (by item id); `item` still holds the run (P1).
`nucleus work list` is unchanged: one line per run.

### Settings

`[work] max_items_per_run` (default 8; the plan gives no number),
`max_parallel_items` (3, ruling Q14), `max_fix_rounds` (2, Q8);
`[[work.repos]] build_command` (the per-item build check; absent: the test
command; both absent: `allows_multi_item_plans()` is false, so plans with
more than one item are refused for that repository, Q4), `install_paths`
(default empty: the plan's Q7 defaults name this repository's files, and a
committed default would apply them to every repository), `allow_merge`
(default false). P2 reads them; their use comes in later packages.

### Instance check

"Work pipeline (GitHub)" is `scratch` (allowed) in a test instance when
`[work] enabled = false` (the work tick returns at once, so nothing polls
GitHub) and every `[[work.repos]]` entry's remote (`[work.github]
remote_url` with `{repo}` replaced) is a scratch repository: an absolute
local path strictly inside the workspace root, with links resolved first
and no `..` (`scratch_repository`, the rule of the scratch backup
repository). Any other configuration with work is ON and refused in a test
instance, as before; outside a test instance it is only printed.

**Replaced in P3:** the condition `[work] enabled = false` is gone. A test
instance may run the work pipeline with scratch repositories, because the
work context enters a spawn guard that refuses every gh start and every git
command to another remote (see "Package P3", "The test-instance guard").

### Decided beyond the plan and the rulings

- The bridge for one-item runs of the old stages (confirmed by the
  coordinator with its conditions).
- A failed or blocked run that stopped in implementation maps to `ready`,
  not `building`: no task runs for a stopped run.
- Source events (issue closed, label removed, text changed) apply to
  blocked and failed runs too, as the issue pipeline does today; never to
  publishing or in_review. Label removed leads to cancelled.
- `step_failed` applies only in the states in which a step runs (not held,
  blocked, failed or in_review: a poll failure in review never fails a run,
  Rule 14).
- Retry targets: a failed run returns to any state a step runs in; a
  blocked run to building, testing, reviewing or publishing (the states
  that block).
- The item row `failed → ready` on `run_retried` comes from the plan's text
  under its item table. `resolution_joined` is caused by the lead (code
  checks the build and moves the ref).
- The new state machine's types are `run_state::RunState`,
  `run_state::RunEvent`, `run_state::ItemState`, `run_state::ItemEvent`;
  `stage::RunState` still names the old stages until P11.

### Tests

- `nucleus-core` lib filtered to `work::`, `needs_you::`,
  `checked_output::`, `agents::track_record`, `cmd::work`, `instance::`,
  `work_run_settings`: 341 passed. New: 7 state machine tests, 10 store
  tests (`every_run_of_every_old_state_becomes_a_run_with_one_item` from a
  version-16 database made by the real migrations with 30 runs covering
  every old stage, stopped-in stage, hold stage, task and commit
  combination the old code produces; the repeat of migration 17; the
  mapping's totality; the bridge's callers; no SQL outside the store on the
  moved columns; a crash on either side of run creation; the item following
  the stages and rolling back with the run; the refusal for two items;
  plan checks; plan items, dependencies, transitions and reviews), 1
  instance test, 1 settings test, the extended `show_json_is_valid_json`.
- `nucleus-dashboard` lib: 177 passed; `npm run check:api`: no diff.
- `generations` lib filtered to `reconcile`: 5 passed. `nucleus` bin
  filtered to `schemas`: 2 passed; `work_pipeline_it` compiles.
- Not done: the plan's acceptance on the test instance (`nucleus instance
  check` with a scratch remote shows `Work pipeline: scratch`; the migrated
  copy of the live work.db shows every old item as a run with one item).

## Package P3: the lead's plan and its approval

`nucleus work start --repo owner/repo --goal -` starts a run for the
operator's goal. The lead, a read-only session with the repository
engineer's profile, proposes a plan as data; code checks it; the operator
approves it once, from the terminal, the dashboard or WhatsApp words (or
code does, under the auto-start rule). The approval moves the run to
building with its items in `waiting`. Nothing in P3 starts a builder, joins
or publishes; P5 dispatches from building.

### Which runs use the run states

Migration 18 adds `runs.machine`: `issue_stages` for every existing run
(the issue pipeline, ADR-036, unchanged) and `run_states` for runs `work
start` creates. Until P11 moves the issue path, the two kinds live side by
side: the tick, the operator actions (`approve_plan`, `cancel`, `retry`,
`release`, `reply`), the interpreter's pending list, the WhatsApp
discussion path, the needs-you source and the dashboard branch on
`Run::on_run_states()`. The store's issue-stage writes (`advance_where`,
`update_caused`, `record_turn`) add `machine = 'issue_stages'` to their
`WHERE`, the bridge refuses a run on the run states, and every run-state
write (`store/runs.rs`) adds `machine = 'run_states'`, so neither path can
move the other's runs. `stage::RunState::terminal_sql()` includes the run
states' `finished`.

### The plan's data format

The lead writes one JSON object between `===PLAN===` and `===END PLAN===`:

```json
{"result_mode": "draft_pr",
 "criteria": {"change_size": "small", "schema_impact": false, "security_impact": false,
              "public_api_impact": false, "confidence": 0.9},
 "items": [{"key": "a", "title": "...", "goal": "...", "level": "hard", "depends_on": []},
           {"key": "b", "title": "...", "goal": "...", "level": "simple", "depends_on": ["a"]}]}
```

- `result_mode`: `merge`, `branch` or `draft_pr`; `merge` only where the
  repository has `allow_merge = true`.
- `criteria`: the eval's risk criteria (`stage::Criteria`): change size
  small/medium/large, schema, security and public-API impact, confidence
  0 to 1. The auto-start rule reads them.
- `items`, in plan order: 1 to `[work] max_items_per_run`; more than one
  only when the repository has a build check (`build_command`, else
  `test_command`; ruling Q4). `key`: 1 to 32 characters of a-z, 0-9 and
  `-`, unique. `title`: one line, 1 to 120 characters. `goal`: the
  builder's brief, 1 to 4 000 characters. `level`: `hard` or `simple`
  (`lead` is refused, ruling Q12). `depends_on`: keys of the same plan, at
  most 16, no repeat, not itself, no cycle.
- Unknown keys anywhere are refused; the whole block is at most
  `briefs::PLAN_LIMIT` (20 000) characters.

A valid plan becomes the next version: `plan_versions.plan_json` holds the
validated JSON, `plan_versions.text` and `runs.plan_draft` the text code
renders from it (`planning::render`). The plan names no paths, so forcing
result mode `branch` for a run that touches installation (`install_paths`)
is decided by the package that knows the changed files (P10); P3 records
`result_applied = result_mode`.

### Where each rule is enforced

| Rule | Where |
|---|---|
| The lead: engineer profile, read-only, read-only clone, code-owned title | `pipeline/run_states.rs` `start_lead_task` (`WorkerProfile::ReadOnly`, `engineer_agent`, title `Run #n — plan`), `step_queued` (`git::prepare_clone` without a branch) |
| The plan is data that code checks; every limit | `planning.rs` `parse_plan`, `check` (with `store::check_plan` for keys, levels, count and cycles) |
| An invalid plan never becomes a version; returned with the reason; bounded; then blocked | `run_states.rs` `finish_lead_turn` (no `plan_versions` row; a Nucleus note with the reason for the lead's next turn, `MAX_PLAN_RETRIES` = 2), `store::record_lead_turn` with `plan_refused` / `plan_refused_no_retry_left` |
| No lead text as an option or command | `run_states.rs` `pending` (the interpreter's list: `wait_run_plan` with version, item count and result mode), web `boardFor` (approve plan vN, continue discussing, cancel; request a change, cancel) |
| The interpreter gets no plan, issue or agent text | `decide::Request` unchanged; the P3 test asserts the exact request |
| Approval bound to the shown version, no running turn | `store::approve_run_plan` (`WHERE stage = 'planning' AND plan_version = ?v AND current_task_id IS NULL`), `run_states::approve` |
| One approval for the whole plan; items and dependencies in the same transaction | `store::approve_run_plan` → `insert_plan_items` |
| Merge always needs the operator's explicit approval; fixed question on words | `planning::approved_by_code` (never for merge), `Pending::confirm_always` → `pipeline::decided`, `[work.texts] confirm_approve_merge_plan`; dashboard `approve_merge` second step (`mergeStep`) |
| Auto-start (ruling Q5): one item, simple, draft_pr, no risk criterion | `planning::approved_by_code` (`stage::decide`, the issue pipeline's own rule), applied in `finish_lead_turn` with `Who::Code` |
| After approval the lead cannot change items; a change request plans again (ruling Q10) | `store::request_change` (only while every item waits: the approved version's items are removed, the approval cleared, back to planning), `run_states::message` |
| One short plan-ready notice with the link, no plan text | `finish_lead_turn` → existing `notice_plan_ready` through `run_messages.notice` and `flush_whatsapp` |
| Nothing is dispatched | `run_states::step_run` does nothing in building |
| Two processes never both start a lead turn | `store::claim_task_slot` (claim before the task is created; see the P2 review fixes) |

### Changes to the P2 run table

- `planning | plan_refused_no_retry_left | blocked | code`: a run whose
  lead produced no valid plan would otherwise wait in planning and never
  tell the operator, who hears of a run only through "plan ready",
  "blocked" and "finished" (coordinator's ruling). `plan_refused` (code,
  stays in planning) is the refusal with a retry left.
- `blocked | retry` may return to `planning`; a retry returns to the state
  the run was blocked in, never a later one. The retry adds a Nucleus note
  for the lead's next turn.
- `building | change_requested | planning | operator` (ruling Q10).

The exhaustive and reachability tests in `run_state/tests.rs` list the new
rows.

### The test-instance guard

A test instance may run the work pipeline when every `[[work.repos]]`
remote is a scratch repository inside the workspace root (instance check,
row `scratch`). `pipeline::work_tools` (used by `Ctx::open` and the
dashboard's work context) enters `tools::TestInstanceGuard` for the
process: `Pin::start`, the only function through which work starts git
(`git::git_command`) and gh (`github::GhCli::run`), refuses every gh start
(`TestInstanceRefused`) and every git `fetch`, `push`, `ls-remote`, `clone`
or `pull` whose remote is not a scratch remote or a path inside the work
clones folder (the mirror), and git `remote`, `submodule` and other network
subcommands outright. Every start or refusal is logged (`spawn_log`). The
one clone fetch that named the remote `origin` now names the mirror's path
(same repository). On top of the guard, a test-instance tick skips the
GitHub poll, admission, revert polls and engineer outputs, and steps only
runs on the run states. `tools::tests::work_starts_processes_only_at_the_listed_places`
fails when a new process command appears in `core/src/work`.

### Other decisions

- The goal is the operator's own text, so a run started from the terminal
  gets no hidden-content check; the run table's `queued → held` row is not
  used in P3.
- A changed git or gh before the first fetch fails the run at once (the run
  table has no blocked state before planning).
- The lead's clone is `git::worktree_path(clones_dir, repo, n)` (the issue
  pipeline's clone path); `runs` has no column for it. Cancel removes it.
- A change request removes the withdrawn version's items (with their
  dependencies and state logs); the version stays in `plan_versions`. It is
  refused once an item has left `waiting`.
- New texts follow `#n` without a noun ("#3: plan v2 is waiting …"), so
  they do not say "item" for a run; the existing texts keep their wording
  (P13).
- The dashboard reads `machine` and `plan_result_mode` (new `WorkItem` and
  `WorkListItem` fields; `npm run check:api` regenerated them). The web
  stage union has the run states.

### Tests

- `nucleus-core` lib filtered to `work::`, `needs_you::`,
  `checked_output::`, `agents::track_record`, `cmd::work`, `instance::`,
  `work_run_settings`: 321 passed. New: 4 plan-format tests
  (`planning/tests.rs`, every refusal), 8 run-state pipeline tests
  (`pipeline/tests/run_states.rs`: work start, the lead's task and brief,
  the plan as a version with one notice and no plan text, the terminal
  approval bound to the version, nothing dispatched; refusals, the block
  and the retry to planning; the auto-start rule and the plans it refuses;
  WhatsApp words with the exact interpreter request and the merge question;
  dashboard words; a change request after the approval; the task slot;
  cancel and the needs-you entry), 2 guard tests (`tools.rs`), the updated
  run-table and instance tests.
- `core/tests/work_test_instance_it.rs` (separate process): a test
  instance with a scratch repository and the pipeline on plans a started
  run; the spawn log shows no gh start and git only against the scratch
  remote and the clones folder; a direct gh call is refused.
- `nucleus-dashboard` lib: 178 passed (new: the approve route on a run).
- Web (`npm ci --ignore-scripts`, then vitest): 272 passed (new: the
  planning and building boards, the merge step). `npm run check:api`:
  WorkItem and WorkListItem regenerated.
- WhatsApp bot `src/work.test.ts`: 18 passed (bot unchanged).
- Not done: the plan's acceptance on the test instance.

## P2 review fixes

### P2-01: a disabled pipeline could still call GitHub

`work release` (and a DM decision read through the approvals-only route
`pipeline::tick_inbound`) reached `live_gate`, which reads the issue with
gh, although `[work] enabled = false`; a gh pin existed whenever gh was
installed.

- Every instance: with the pipeline off, `pipeline::work_tools` builds no gh
  client (`NoGh`, no gh pin) whether or not gh is installed; every command
  or route that changes a run (`start_run`, `approve_plan`, `reply`,
  `cancel`, `retry`, `release`, `dashboard_message`, `dashboard_answer`)
  answers `PIPELINE_OFF` ("The work pipeline is off ([work] enabled =
  false); nothing was changed."); the interpreter's pending list offers no
  run decision (approval answers still use that path). Reading runs keeps
  working. Test `with_the_pipeline_off_no_gh_is_started_and_every_change_is_refused`
  (a held run, a recording gh executable, every change and the inbound
  route: zero gh starts).
- Test instance: the P3 spawn guard covers the path. Test
  `work_test_instance_it` releases a copied held issue run from the
  terminal and through the inbound route (a release decision and its
  confirmation): the spawn function refuses the gh start, the run stays
  held, the gh executable never ran.

### P2-02: two processes could start two tasks for one run

The cause was that a step recorded its task with a condition on the stage
only. Now a step claims the run's task slot before it creates the task
(`store::claim_task_slot`: `UPDATE … SET current_task_id = 'claim:<time>:<random>'
WHERE stage = ? AND current_task_id IS NULL`), then replaces the claim with
the task id (`bind_claimed_task`). The process whose claim fails creates and
launches nothing (`SlotTaken`, not a step error). A claim left by a crash
between the claim and the task's creation is cleared after
`CLAIM_STALE_SECS` (600 s), and the step starts again. Both the issue
pipeline's `start_task` and the lead's `start_lead_task` use it. Tests:
`two_contexts_without_a_shared_lock_start_exactly_one_task` (two contexts
step the same run from the same snapshot, at the same time, on the eval
step and on the lead's step: one task created, one launched) and
`a_claim_left_by_a_crash_is_cleared_and_the_step_starts_again`.

Commit `b02681ba` (P1 before its fix) is an intermediate commit that takes
the lock `run-<n>`; it must never be installed. No second lock was added
for it.

**OPEN (install path, not this package):** an install does not stop older
interval jobs and wait for them before it replaces the binary and a new
build migrates the database (`generations install` restarts only resident
jobs, after the binary is replaced; macOS `launchctl kickstart -k`, systemd
the same). The claim makes a lost lock unable to start two tasks, but an
older process can still act on a migrated database until it ends.

### P2-03: the writer's checks were tested only separately

Test `insert_plan_items_refuses_every_invalid_plan_and_writes_nothing`
sends every invalid plan (empty, too many items, bad key, long key,
duplicate key, level lead, self dependency, unknown dependency, cycle)
through `insert_plan_items` inside a transaction and checks the refusal and
unchanged item, dependency and transition counts. With the call to
`check_plan` removed from the writer, the test fails.

## Package P5: dispatch of items

### Merged tree (runner fix round 78638aee on top of P3)

Before P5 the merged tree was built and tested as it was: `cargo check
--workspace --tests` clean; `nucleus-core` lib filtered to the runner and
the work filters (`claude_session`, `runner`, `skill_learner::auto_edit`,
`session_profile`, `tasks::`, `node::`, `work::`, `needs_you::`,
`checked_output::`, `agents::track_record`, `cmd::work`, `instance::`,
`work_run_settings`): 551 passed; `work_test_instance_it` and
`work_git_pin` passed; `reminders` lib 67 passed; TypeScript `runner` 13,
`claude_session` 27, `instance` 14, `chat_engine` 67, `jobs` 8,
`model_fallback` 5, `braindump` 5, `work` 18. No merge fix was needed.

### The run driver

`core/src/work/pipeline/run.rs` (a child of `pipeline`, because it uses the
pipeline's task and notice helpers; the plan named `core/src/work/run.rs`).
`run_states::step_run` calls `run::step_building` for a run in building,
under the run's lock. Each tick:

1. Follow every building item's task. Done: the existing import
   (`git::import_to`, the same walk, limits, one commit with one parent and
   the configured identity) collects the clone with parent = the item's base
   into `refs/nucleus/run-<r>-items/<key>`; message `Run <r> item <seq>` with
   `Nucleus-Run:` and `Nucleus-Item:` trailers; the item goes to
   `collected` (`task_done`). A builder that changed nothing, or an import
   refused (limits, submodule), fails the item (`gave_up`). An ended or
   failed task returns the item to `ready` while attempts are left
   (`task_ended_attempts_left`, at most `MAX_ITEM_ATTEMPTS` = 2 tasks per
   item), else fails it (`gave_up`).
2. A failed item blocks the run (`item_failed`), with the existing blocked
   notice. The operator's retry returns the run to building and the failed
   items to `ready` with their attempts reset (`run_retried`).
3. A waiting item whose dependencies are all `joined` becomes ready
   (`dependencies_joined`).
4. Ready items start in plan order while fewer than `[work]
   max_parallel_items` (default 3, ruling Q14) of the run's items are
   building or claimed, and while the control plane's active tasks
   (`queued` or `running`) are fewer than `[tasks] max_concurrent` (the
   node's session limit on the control plane).

P5 stops at `collected`: no build check (P6), no join (P7), nothing
published. Every item change goes through `store::start_item` or
`store::advance_item` (the P2 item table), every run change through
`store::advance_run`.

### The base of an item's clone

As plan §3.2 says: an item with no dependency starts at `runs.base_sha`
(the default branch tip the lead's clone was made at); a dependent item
starts at the run's `integration_sha`, which contains its joined
dependencies, and becomes ready only when every dependency is `joined`. No
merge is built in P5. Before P7 a dependent item therefore stays `waiting`
while the items it depends on reach `collected`. **P7 picks this up:** its
acceptance includes the dependent item reaching `collected` from the
integration commit.

The clone is `git::prepare_clone_at` (new, next to `prepare_clone`): the
base commit is pinned in the mirror under `refs/nucleus/run-<r>-bases/<key>`,
the mirror is cloned, the pinned ref fetched from the mirror by its path,
and the clone checked out detached at the base. Folder:
`<clones_dir>/<owner>__<name>/run-<r>-item-<seq>`. The item refs are
`refs/nucleus/run-<r>-items/<key>` and `…-bases/<key>`, not the plan's
`refs/nucleus/run-<r>/item-<k>`: git cannot keep both a ref
`refs/nucleus/run-<r>` (the integration ref of plan §3.2) and refs below it.

### The builder task

Engineer profile (ADR-042), worker profile `code`, the item's clone as its
working folder, kind `work-build`, code-owned title `Run #<r> item <seq> —
build` (the plan position, not the lead's key), links `work`, `event`,
`item:<seq>`, `level:<level>` and `claim:<claim>`. The brief
(`briefs::builder_brief`) carries the item's title and goal and the titles
of its dependencies inside the data fence (lead text), the operator's goal,
the level, the test command, and the rule that Nucleus collects the folder
and publishes nothing from it. Runs that `work start` creates have no
issue, so the live issue read before a builder start (Rule 14) has nothing
to read; it returns with issue-driven runs in P11.

### The level and the session start

`core/src/work/levels.rs` `session_for_level(level) -> (RunnerId, Option<model>)`
is the one function that maps a level to a runner and model. The task
worker (`tasks::run_session`) reads the task's `level` link and passes the
result to the session start through `SessionProfile::runner_and_model`.
Today the function returns Claude Code and no model for every level; the
model-table package replaces its body. No configuration key was added.

### Two ticks at once, and a crash

An item's builder is started claim-first, as the P2 fix does for a run's
task: `store::claim_item_slot` writes a claim into `items.current_task_id`
only while the item is `ready` with no task; the clone and the task are
made after it; `store::start_item` replaces the claim with the task id in
the same statement as `ready → building`. The process that loses the claim
starts nothing. A claim left by a crash between the task's creation and its
recording is cleared after `CLAIM_STALE_SECS`; the task created under it
(found by its `claim` link) is cancelled before it ever ran, and the item
starts again.

### Cancel

Cancelling the run cancels every running builder task, removes every item
clone, and moves every item that is not cancelled to `cancelled`
(`run_cancelled`, operator).

### Decided beyond the plan and the rulings

- The run driver lives in `pipeline/run.rs`; the plan's refs are renamed as
  above.
- `MAX_ITEM_ATTEMPTS` = 2 (the plan names attempts and gives no number).
- The task title uses the plan position, not the key (lead text never goes
  into a task title).
- The node limit on the control plane is `[tasks] max_concurrent` counted
  over queued and running tasks.
- `tasks.rs` and `session_profile.rs` changed by a few lines (the level
  reaches the session start), although the plan listed `tasks.rs` as not
  to change; the brief requires the level at the session start.
- The dashboard has no run page with items yet (P12); `work show` already
  prints every field P5 writes (state, clone's node, commit, attempts,
  task, error). Nothing changed there; no wire type changed.

### Tests

- `pipeline/tests/run.rs` (5): dispatch in plan order within the parallel
  limit, each builder's title, profile, level link, fenced goal, clone at the
  base, the collected commit with one parent under its ref, the dependent
  item still waiting; two ticks at once start each item once; a failed
  item (one retry, then failed, the run blocked, the operator's retry, a
  builder that changed nothing); cancel stops the builders and removes the
  clones; a crash between creating a builder and recording it.
- `levels::tests` (1).
- `core/tests/work_test_instance_dispatch_it.rs` (separate process): a test
  instance with a scratch repository: `work start`, a lead plan with three
  items (two independent, one on both), the terminal approval, the two
  independent builders at the same time and collected under their refs, the
  third waiting, no gh start, git only against the scratch remote and the
  clones folder.
- `nucleus-core` lib filtered to the work, tasks and session-profile
  filters: 413 passed; `work_test_instance_it`, `work_git_pin` pass;
  `nucleus-dashboard` lib 178 passed; `npm run check:api` no diff.
- Not done: P5's acceptance on the test instance.

## Package P3, fix round

Review of `ec7fc61a` and `6d2208fd`: all ten findings confirmed against the
code and fixed. Each high and medium finding has a test that was run once
with its fix reverted, where it failed.

- **P3-01 (high), git started by the secret-check script.** The pipeline
  runs `tools/check-secrets.sh` in no-git mode (`NUCLEUS_GUARD_NO_GIT=1`):
  the values it would read with git (top folder, main checkout, committed
  skill names) are read by `git::secret_guard_inputs` through the pinned,
  guarded start function and handed to it, and its PATH starts with a git
  that refuses, so neither the script nor the commit-guard scanner it runs
  can start one (the scanner's two git reads reach the refusing program and
  it works without them; it then reads no per-repository allow list). Every
  git the work code starts now also runs with `GIT_NO_LAZY_FETCH=1`,
  `fetch.recurseSubmodules=false`, `submodule.recurse=false`, and, for a
  command that is not a network command, `protocol.allow=never`; the
  credential helper stays reset except the documented gh helper. Tests:
  `publish::tests::the_secret_guard_starts_no_git_and_triggers_no_fetch`
  (the review's promisor reproduction with the real script; fails with the
  old start), `a_local_git_read_never_becomes_a_fetch`,
  `the_script_in_no_git_mode_never_starts_git`; the spawn-site test checks
  the script's mode.
- **P3-02 (high), approval without a version.** Every approval names the
  version; `approve_plan` without one is refused with the latest version and
  the commands to read and approve it (both machines). Test
  `an_approval_names_its_version_and_a_newer_plan_is_never_approved_by_default`.
- **P3-03 (high), lead canvas options.** A lead's reply is stored with its
  option blocks removed and every other `<canvas` made inert
  (`run_states::inert_lead_text`); the dashboard shows a run's lead text as
  plain text, never as Markdown or canvas blocks. Tests
  `lead_option_blocks_are_removed_and_canvas_responses_stay_discussion`
  (also: a canvas response on a run's page is discussion and the interpreter
  is not asked) and the web test "P3-03".
- **P3-04 (medium), web production build.** `approve_merge` is in
  `BoardOptionKey` and `nextStep` covers the run states; `npm run build`
  passes and is now run for every package that touches web code. Test: web
  "P3-04" (every run state has a next step).
- **P3-05 (medium), withdrawn plan approvable.** A change request clears
  `plan_draft` in its transaction; the approval statement requires a draft.
  Test `a_withdrawn_plan_is_not_approvable_after_the_change_request`
  (before any tick, and after a lead question).
- **P3-06 (medium), inbound discussion with the pipeline off.** The
  inbound discussion path and `run_states::message` refuse with
  `PIPELINE_OFF`. Test `with_the_pipeline_off_no_inbound_route_changes_a_run`
  (DM discussion and DM yes with a question open, interpret-latest, the
  dashboard).
- **P3-07 (medium), control sequences and Markdown.** Every plan text field
  refuses control characters (a goal keeps newline and tab) and the
  direction and hidden-text characters; the dashboard shows a run's plan as
  literal text. Tests in `planning::tests::every_refusal_says_why` (ESC,
  BEL, CR, U+202E, U+2066) and the web test "P3-07".
- **P3-08 (medium), refusal text to the lead.** A refusal's code-owned
  rule names the item by position and never quotes the lead
  (`planning::PlanRefusal`); the parser's detail is the note's details, and
  the lead brief puts every Nucleus note inside the data fence. Tests
  `planning::tests::a_refusal_rule_never_quotes_the_lead` and
  `a_refused_plans_detail_reaches_the_lead_only_inside_the_fence`.
- **P3-09 (low), unknown criteria fields.** `PlanCriteria` refuses unknown
  fields. Test: a nested case in `every_refusal_says_why`.
- **P3-10 (low), tests that survive removal of a guard.** The test-instance
  integration test now starts forbidden git commands (an HTTPS fetch, an
  `ls-remote` to an unlisted path, `git remote add`) through the real path
  and checks the refusal in the spawn log; the board's choices are a pure
  function (`boardChoice`) and the web test checks that "approve (merge)"
  asks once more and that its yes submits the version the board showed.

Tests: `nucleus-core` lib filtered to the work, tasks and session-profile
filters, 422 passed; `work_test_instance_it`, `work_test_instance_dispatch_it`
and `work_git_pin` pass; `nucleus-dashboard` lib 178; web 276 and `npm run
build`; bot `work` 18; `npm run check:api` no diff.

## Package P6: the build check

After an item is `collected`, the run driver (`core/src/work/pipeline/run.rs`,
`check_item`) runs the repository's build check in the item's clone and moves
the item by the P2 item table.

### The command and how it starts

- The command is `[[work.repos]] build_command`, else `test_command`
  (`WorkRepo::build_check_command`, ruling Q4). Nothing from a plan, an issue
  or a builder's output is part of the command line or its environment.
  With neither command, a plan of more than one item was already refused at
  planning (P3); a one-item run has nothing to check and goes to `built` with
  `build_status = not_run`.
- `git::run_tests` is generalized to `git::run_command` (the issue
  pipeline's test run uses it too): `sh -c <command>` in the clone, in its
  own process group, with today's time limit (`[work] test_timeout_minutes`)
  and output limits (the last 256 KiB read, the last 4 000 characters kept);
  on timeout the group is killed.
- **Environment.** Before P6 the test run inherited Nucleus's whole
  environment minus the session variables (`proc_tree::SESSION_VARS`). Now
  the environment is cleared and only `git::COMMAND_ENV` is passed on:
  `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `LANG`, `LC_ALL`,
  `LC_CTYPE`, `TZ`. This also applies to the issue pipeline's test run (one
  function).
- **Node path.** `build_check` is the one place where a check on a node is
  added (P8, through P4's `run` endpoint, which is on another branch); until
  then an item with a host is refused there with a named error.

### Outcomes and the attempts rule

- passed → `built` (`build_passed`); failed or timed out → `ready`
  (`build_failed_attempts_left`) while attempts remain, else `failed`
  (`gave_up`), which blocks the run (P5).
- One counter, one limit: `items.attempts` counts every builder turn that did
  not end in a built item, whatever ended it (a task that ended without a
  result, or a failed build check), against `MAX_ITEM_ATTEMPTS` = 2. So an
  item gets at most two builder turns between operator retries; the
  operator's retry resets the counter (P5).
- The next turn continues in the item's clone (the builder's work is kept);
  a first turn, or a changed base, gets a fresh clone.
- The build output returns to the builder inside the data fence, at most
  4 000 characters. Before it is stored it passes the credential filter
  (`secret_filter::CredentialRules`, the filter of outbound texts); session
  briefs had no filter of their own before.

### Two ticks at once

The check claims the item (`store::claim_item_check`, a compare-and-set on
`collected` with no current task); the collection now claims too
(`store::claim_item_collect`: the done task's id becomes a claim, kept in
`last_task_id`), so two ticks never import one item twice or check it twice.
A check claim older than the check's time limit plus a minute, or a
collection claim older than `CLAIM_STALE_SECS`, is left by a crash and given
back.

### Decided beyond the plan and the rulings

- A one-item run of a repository with no build and no test command is
  `built` without a check (`not_run`).
- The command's environment is reduced for every command run in a clone,
  the issue pipeline's tests included.
- A further turn reuses the item's clone.
- The collection got a claim (the P5 collection had none).
- The check holds the tick while it runs (as today's test run does).
- A command that writes files the repository does not ignore leaves them
  in the clone, and a later turn's import would collect them; the import's
  limits bound it. P9 runs the tests in a Nucleus-made checkout instead
  (plan Q3).

### Tests

- `pipeline/tests/run.rs` (6 new): an item that builds goes to `built` (the
  build command, not the test command); one that does not build gets one
  more turn with the output (fenced, same clone) and then fails and blocks
  the run, with no third turn; a check that times out counts as a failure;
  very large output is kept bounded; no build and no test command (one item
  built, a two-item plan refused); two ticks at once run one check and one
  import.
- `git::tests`: the command's environment holds only the listed variables.
- `work_test_instance_dispatch_it`: both independent items reach `built`, no
  gh start.
- `nucleus-core` lib filtered to the work, tasks and session-profile
  filters: 428 passed; the three integration tests pass; `npm run check:api`
  no diff. No web code changed.

## Package P5, fix round

Review of P5 and the P3 fixes (commits 458fc385, c4a035c6): 3 high, 2
medium, 2 low, and the tests that passed with a guard removed. Every finding
was confirmed against the code. Each high and medium test was run once
against the unfixed code and failed there.

### P5-01: the environment of a work git command

`git_command` (`core/src/work/git.rs`) builds the environment in this order:
every inherited `GIT_*` variable is removed first, then the final values are
set (`GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL=/dev/null`,
`GIT_ATTR_NOSYSTEM`, `GIT_TERMINAL_PROMPT=0`, `GIT_LFS_SKIP_SMUDGE=1`,
`GIT_NO_LAZY_FETCH=1`). Before, an inherited `GIT_NO_LAZY_FETCH` removed the
value just set. Every command also gets `--no-lazy-fetch`. A command that is
not a network command gets `git::LOCAL_ONLY` on its command line: the
general `protocol.allow=never` and `protocol.<name>.allow=never` for `file`,
`http`, `https`, `ssh`, `git` and `ext`.

This relies on the precedence git documents for `-c` (git 2.55.0,
`git(1)`): "Pass a configuration parameter to the command. The value given
will override values from configuration files." So a repository's own
`protocol.file.allow=always` does not apply. `git-config(1)` on
`protocol.<name>.allow`: "Set a policy to be used by protocol <name> with
clone/fetch/push commands." On `--no-lazy-fetch` (`git(1)`): "Do not fetch
missing objects from the promisor remote on demand. … This is equivalent to
setting the GIT_NO_LAZY_FETCH environment variable to 1."

Test: `publish::tests::an_inherited_variable_and_a_per_protocol_allowance_start_no_transport`
(a partial repository with `protocol.file.allow=always` and
`protocol.allow=always`, `GIT_NO_LAZY_FETCH` inherited: the promisor's
upload-pack recorder does not run). `git::tests` checks that each protocol
is named in `LOCAL_ONLY`.

### P5-03: partial and shallow repositories

Automatic fetches stay off for every instance; this is deliberate. There is
no hydration step.

- A failed read of the secret check's inputs is an error with a named reason
  (`secret-guard-input-unreadable: …`); the check then reports
  `guard-unavailable` and refuses. The listing of committed skills fails
  closed: only an unborn HEAD gives an empty list.
- Every mirror Nucleus creates is a complete clone: `reset_mirror` makes it
  with `git init --bare`, and `sync_mirror` fetches with no `--filter`, no
  `--depth` and no `--shallow-*` option (no such option exists in
  `git.rs`). `git::refuse_partial` refuses a git folder with a `shallow`
  file, a `.promisor` pack or a partial-clone setting
  (`partial-or-shallow-repository: …`, type `git::PartialRepository`). It
  runs when a mirror is prepared (`reset_mirror`) and when the workspace
  repository is opened for the secret check (`secret_guard_inputs`, both the
  repository's git folder and its common folder).

Tests: `a_partial_workspace_is_refused_with_the_named_error` (partial and
shallow), `a_complete_workspace_reads_without_a_transport` (a complete
repository whose configuration allows the file protocol is read, its skill
names listed and scanned, and no transport starts),
`git::tests::a_partial_or_shallow_mirror_is_refused`. They replace the test
that asserted a failed read.

### P5-02: the secret check in the pipeline's mode

The pipeline's mode (`NUCLEUS_GUARD_NO_GIT=1`) now decides what the normal
mode decides for the same change. The predicates are unchanged; their
inputs are supplied:

- The paths of the scanned change: `SecretGuard::scan_change(text, paths)`.
  The publish step and the engineer's pull request pass the change's paths,
  read with `git::changed_files` (the guarded git, in the mirror). The script
  takes them from `NUCLEUS_GUARD_STAGED_PATHS` and applies its structural
  rules (`.nucleus/`, `claude-config/`, repository skill names) to them, as
  the normal mode applies them to the staged paths. Texts that are not a
  change (comments, replies) have no paths, as a commit with nothing staged.
- The commit-guard scanner's three repository reads (`rev-parse --git-dir`,
  `commit-guard.enabled`, `commit-guard.allow`) are read by
  `secret_guard_inputs` through the guarded git and passed as
  `NUCLEUS_GUARD_GIT_DIR`, `NUCLEUS_GUARD_GUARD_ENABLED`,
  `NUCLEUS_GUARD_GUARD_ALLOW` (each set only when the value exists). In this
  mode the script puts a small `git` in front of the scanner's PATH that
  answers exactly those three queries from these values (after the
  scanner's own leading `-c core.quotePath=false`) and refuses everything
  else. `run_script` removes inherited `NUCLEUS_GUARD_*` variables first.
- With `NUCLEUS_GUARD_NO_GIT` unset nothing changes: every change in the
  script is inside a branch of that mode. The script's own tests
  (`tools/tests/test-deploy-scripts.sh`) are unchanged and pass: 48 of 48
  with `NUCLEUS_TEST_REAL_BIN` set (without it, 35 fail the same way with
  the committed script, because they need a built `nucleus`).

Test: `publish::tests::both_modes_of_the_secret_check_decide_the_same` runs a
clean change, a `.nucleus/` path, a `claude-config/` path, a denylist term,
an allowed term and a disabled scanner through both modes (the normal mode
as a commit hook runs it, the pipeline's mode through `run_script`) and
asserts equal exit codes.

### P5-04: reconcile of a finished run

`run::reconcile_finished` is idempotent. The cancel runs it, and every tick
runs it first for each run in a terminal state, until each of its items is
marked reconciled (`items.cleaned_at`, migration 19). For each item:

- every builder task still queued or running, found by the task's `work` and
  `item` links (not only the one the item row records), is cancelled;
- the clone is removed: the recorded path and the code-derived path (a clone
  made before its task was bound is not recorded);
- the item's two mirror refs, `refs/nucleus/run-<r>-items/<key>` and
  `refs/nucleus/run-<r>-bases/<key>`, by these exact names from the item
  row, each deleted only while it points to the recorded commit
  (`head_sha`, `base_sha`; `git::delete_ref` uses `update-ref -d <ref>
  <old>`); no pattern is used;
- in a cancelled run, an item that is not cancelled or failed moves to
  cancelled.

An item is marked only when none of its tasks is queued or running, so a
cancel request that has not yet stopped a worker is repeated by the next
tick. Migration 19 marks the items of issue-stage runs at once (they have
nothing to reconcile). `cleanup_candidates` includes a terminal run-states
run with an unmarked item.

Tests: `a_crash_after_the_cancel_transition_is_reconciled_by_the_next_tick`
(exactly the durable transition, then a tick: tasks stopped, clones and the
three refs removed, items cancelled and marked; a further tick changes
nothing) and `a_builder_bound_or_finishing_after_the_cancel_is_stopped_and_not_collected`.

### P5-07: lead text in the plan view

On a run (the run state machine) the lead's message is shown whole and
literally, and its plan version comes only from the message's code-owned
`plan_version` (`runReplyParts` in `lib/work.ts`). The old `── plan vN ──`
marker parser is used only for issue-stage messages. Test (`ItemPage.test`):
the old plan markers with no accepted plan, a canvas block, a canvas
response, a Markdown link and raw HTML each produce no button, link, input,
select or text area in the agent row, no "Plan v999" line, and the marked
text stays visible.

### Low findings

- P5-05: `DecisionBoard`'s option handler is the exported `selectOption`,
  which the component calls. The test chooses the first merge-approval
  option (the step becomes `merge`), renders the confirmation step, chooses
  yes and checks the approved version. The web project has no DOM library
  and `package.json` may not change, so the click itself is not simulated.
- P5-06: the unfenced "Depends on:" line names items by their sequence
  numbers only; the keys are inside the dependency data fence. Test:
  `dependency_keys_and_goals_stay_inside_the_builder_brief_fence`.

### Tests that passed with a guard removed

- Level mapping: the level lookup of `tasks.rs` is `with_task_level`, which
  `drive_session` calls. `tasks::tests::the_level_mapping_reaches_the_session_start`
  injects a distinct mapping (`levels::OVERRIDE`, test-only) and checks
  that the session options carry its runner and model, and that a task
  without a level keeps its runner. A Settings value cannot be built in a
  unit test, so `drive_session`'s one call line is not covered by it.
- The approval's SQL guard alone:
  `an_approval_paused_across_a_withdrawal_is_refused_by_the_store` (an
  approval that read version 1 before a withdrawal writes after it).
- Each pipeline-off check alone:
  `with_the_pipeline_off_a_direct_run_message_is_refused_on_its_own` (the
  run-states check, called directly) and
  `with_the_pipeline_off_an_inbound_discussion_is_refused_on_its_own` (the
  inbound route's check, on an issue-stage run, where the run-states check
  is not reached).
- The real-path P5-01 test above covers the lazy-fetch case.

### Behaviour changes for a live instance

- A workspace repository or a mirror that is a partial or shallow clone is
  not supported: the secret check refuses (`partial-or-shallow-repository`,
  the guard reports `guard-unavailable`), and preparing a mirror fails with
  the same error. Make it a complete clone.
- No work git command fetches a missing object automatically, and a
  repository's own `protocol.*.allow` setting cannot allow a transport for
  a local command.
- A read of the secret check's inputs that fails stops the check (it was an
  empty value before); in particular a failed listing of committed skills.
- In the pipeline the secret check now applies the `.nucleus/` and
  `claude-config/` path rules to the paths of the published change, and the
  repository's `commit-guard.allow` and `commit-guard.enabled` apply again.
- A finished run's leftover builders are cancelled, and its item clones and
  item refs are removed, on every tick until done; item refs of finished
  runs are no longer kept.
- Migration 19 adds `items.cleaned_at`.

## Package P6, fix round

Review of 0cd67d80: 0 high, 2 medium, 1 low. Each finding was confirmed
against the code, and each new test was run once against the unfixed code
and failed there.

- **P6-01 (the reduced environment).** The reduced environment and its
  default list stay. A repository may add `[[work.repos]] env_pass`: a list
  of variable names also passed to its build and test commands, each value
  taken from the Nucleus process's environment when the command starts.
  Names only, never values. `config::env_pass_refusal` refuses a name that is
  not a variable name, that starts with `NUCLEUS_`, `WHATSAPP_`, `DISCORD_`,
  `CLAUDE_`, `ANTHROPIC_`, `GH_` or `GITHUB_`, or that the credential rule of
  the secret filter matches (`secret_filter::is_credential_key`, the rule
  used for `.env` keys: TOKEN, SECRET, PASSWORD, KEY, AUTH, …). The settings
  load (`WorkConfig::validate`) refuses such a name; `run_command` checks
  each name again and never passes a refused one. Documented in
  `nucleus.toml.example`. Tests:
  `config::work_run_settings_tests::env_pass_refuses_reserved_and_credential_names`,
  and the environment test in `git::tests` (a listed name arrives with its
  value, `HOME` arrives, an unlisted name and a listed credential name do
  not).
- **P6-02 (a blank build command).** `WorkRepo::build_check_command` trims
  each setting and treats a blank one as absent before the fallback, so a
  blank `build_command` selects `test_command`. Tests:
  `a_blank_build_command_falls_back_to_the_test_command` (absent, empty and
  whitespace build settings; both blank gives none) and
  `a_blank_build_command_runs_the_test_command_as_the_check` (the fallback
  command runs in the clone and the item is built with `passed`).
- **P6-03 (tests).** `a_credential_in_build_output_is_redacted_before_storage_and_the_next_brief`
  (a `.env` credential value and a credential-shaped token are absent from
  the stored output and from the next builder brief; other output stays);
  the environment sentinels above; the two-tick test counts imports at the
  import boundary (`git::IMPORTS`, test-only) and requires exactly one. The
  production tick still holds the per-run lock; the claims protect callers
  that step a run directly.

### OPEN for P9: build files in the next import

A file that a failed build check leaves in the item's clone, and that no
ignore rule matches, is part of the item's next import when the builder's
next turn ends (the clone is reused). It is bounded only by the import
limits: `[work] import_max_files` (20 000), `import_max_file_bytes`
(10 MiB), `import_max_total_bytes` (200 MiB) and `import_max_entries`
(1 000 000). P9 runs the tests in a checkout Nucleus makes; it must also
decide how such files are kept out of an item's commit, because an imported
file is part of the commit P9 tests.

### Behaviour changes for a live instance

- A repository whose build or test command needs a variable outside the
  default list (`PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`,
  `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ`) must list its name in `env_pass`
  (for example `CARGO_HOME`, `SSL_CERT_FILE`, `HTTPS_PROXY`). This also
  applies to the issue pipeline's test run.
- A settings file with a refused `env_pass` name is refused at load.
- A blank `build_command` now means the test command is the build check.

## Package P7: the join

The join of a run's built items (plan §3, rulings Q12 and Q13). The git
steps are in `core/src/work/join.rs`; the driver step is `join_items` in
`core/src/work/pipeline/run.rs`; the resolve brief is
`briefs::resolve_brief`; the clone step that writes a conflicted tree is
`git::write_tree_into_clone`.

### Where git runs

Every git command of the join runs in Nucleus's mirror through
`git::mirror_git`, so through the pinned git, `Pin::start` and the P5
fix-round settings (inherited `GIT_*` removed, `GIT_NO_LAZY_FETCH=1`,
`--no-lazy-fetch`, and for a local command every transport denied on the
command line). No join command talks to a remote. The only git commands in
a clone are those of the resolve item's preparation, before its lead
starts: `prepare_clone_at` (as for every item), then `fetch` from the mirror
of the conflict commit and `read-tree -u --reset` of its tree (plan §3.3,
§3.4). HEAD stays at the integration commit.

### The commands of one join

1. `git version`: at least 2.40, else the run is blocked with
   `git-too-old: …` (`join::GitTooOld`).
2. `git config --get-regexp '^(filter|diff|merge)\.[^.]+\.'`: the mirror
   defines no driver (the import's check, applied again).
3. `rev-parse -q --verify <item ref>^{commit}`, `rev-parse <head>^@`,
   `merge-base --is-ancestor <base> <integration>`: the item's commit is the
   one under this run's item ref (`refs/nucleus/run-<r>-items/<key>`, a name
   code derives from the item row), its only parent is the item's recorded
   base, and that base is in the run's integration history. A builder or a
   lead chooses none of these values.
4. `merge-tree --write-tree --name-only -z --no-messages
   --merge-base=<base> <integration> <head>`.
5. Clean: `ls-tree -r -z` of the tree and of the run's base, and
   `rev-parse <x>:.gitmodules` of both: the submodule entries and
   `.gitmodules` must be equal.
6. `commit-tree <tree> -p <integration>` with the configured identity and
   the code-owned message `Join item <seq> of run <r>` and the trailer
   `Nucleus-Run: <r>`.
7. `update-ref refs/nucleus/run-<r> <commit> <integration>`
   (compare-and-swap), then one work.db transaction (`store::record_join`):
   the run's `integration_sha` moves only while it is the old value, the
   item moves `built → joined` with `join_sha`, and for a resolve item the
   conflicted item moves `conflict → joined` with the same commit.

The first join of a run records the integration ref at the run's base
(`update-ref <ref> <base> ""`, create only) and `integration_sha = base`.
The joined branch is linear: one single-parent commit per joined item, a
resolve item's commit covering the conflicted item (ruling Q13). Items are
joined in plan order among the built items; when every item is joined the
run moves to testing (`all_items_joined`).

### What git's documentation says (git 2.55.0, `git-merge-tree(1)`)

- `--write-tree` "Performs a merge, but does not make any new commits and
  does not read from or write to either the working tree or index."
- Output: "For a successful merge, the output from git-merge-tree is simply
  one line: <OID of toplevel tree>". For a conflict: "<OID of toplevel
  tree> <Conflicted file info> <Informational messages>". The tree "represents
  what would be checked out in the working tree at the end of git merge. If
  there were conflicts, then files within this tree may have embedded
  conflict markers."
- `--name-only`: "just provide a list of filenames with conflicts"; `-z`:
  "end each filename with a NUL character"; `--no-messages` omits the
  informational messages.
- Exit status: "For a successful, non-conflicted merge, the exit status is
  0. When the merge has conflicts, the exit status is 1. If the merge is not
  able to complete (or start) due to some kind of error, the exit status is
  something other than 0 or 1 (and the output is unspecified)." Nucleus
  accepts exit 0 or 1 only with a commit id as the first field and treats
  every other result as an error.
- `git-update-ref(1)`: with three arguments it stores the new value "after
  verifying that the current value of the <ref> matches <old-oid>"; an empty
  old value makes "sure that the ref you are creating does not exist".

### A conflict

A conflict never makes an integration commit. Nucleus writes the tree with
conflict markers into a mirror commit (`Conflict of item <seq> of run <r>`,
parent the integration commit) under
`refs/nucleus/run-<r>-conflicts/<key>`, and in one transaction
(`store::record_conflict`) moves the item `built → conflict` with
`conflict_json` (paths, integration commit, tree, commit, ref) and inserts a
`resolve` item: after the last item, `ready`, level `lead` (ruling Q12),
depending on nothing, key `resolve_<seq>` (an underscore, which plan keys
cannot have), code-owned title and goal. The resolve item's clone is made
at the integration commit and gets the conflicted tree before its lead
starts. Its brief (`resolve_brief`) gives the conflicted paths, the
conflicted item's title and goal and the joined items' titles and goals
inside the data fence. The lead's work is collected by the existing import
with the integration commit as its parent, passes the build check, and is
joined; a resolution whose conflicted paths still have a conflict marker
line blocks the run. While an item is in conflict only resolve items are
joined, so the integration commit stays the one the conflict was computed
on.

### Two ticks and crash points

The production tick holds the run's lock. Without it, the compare-and-swap
of the ref and the compare-and-set of `integration_sha` and the item state
let one join win; when the work.db write loses after the ref moved, the ref
is moved back (only while it still points to that commit). Crash points:

- After `merge-tree` or `commit-tree`, before the ref moves: only objects in
  the mirror; the next tick joins again with a new commit; the earlier one
  is never referenced.
- After the ref moved, before work.db: the next tick (`settle_ref`) finds
  the ref one commit ahead of `integration_sha`; when that commit's only
  parent is the recorded commit, its message is the join message of a built
  item of this run, and the join computed again gives its tree, it is
  recorded as that item's join; nothing else is created.
- A ref that points anywhere else blocks the run ("does not point to the
  recorded integration commit").
- After the conflict commit and its ref, before work.db: the next tick
  computes the conflict again, moves the conflict ref to the new commit and
  records it.
- After work.db: done.

### Tests

`pipeline/tests/run.rs` (14 new for P7): the three acceptance cases (two
items on different files make a linear branch of two commits whose tree has
both; a same-line conflict makes a resolve item whose resolution builds and
is joined, with the conflicted tree in its clone before it starts; a
concurrent second join cannot move the ref), a rename against an edit
(clean, the edit in the renamed file), a delete against an edit (conflict),
a binary file changed by two items (conflict), a submodule entry in the
joined tree, an item commit whose parent is not its base, an item ref that
points elsewhere, git older than 2.40, the crash points, a ref moved by
something else, a conflict whose record was lost, and a resolution with
conflict markers. The plan-order test now builds and joins the dependent
item on the integration commit. `work_test_instance_dispatch_it`: the third
item, which depends on the other two, is built on the integration commit
and joined, the run goes to testing, no gh start.

### Decided beyond the plan and the rulings

- The integration ref is recorded at the first join step of the run (under
  the run's lock), not in the approval transaction, at the run's base from
  planning (P5's base choice); the approval stays a database transaction
  with no git.
- While an item is in conflict, only resolve items are joined.
- A resolution that still has conflict marker lines in its conflicted paths
  blocks the run.
- Every joined item gets a join commit, a resolve item too (its tree is the
  resolution's tree); the conflicted item has no commit of its own.
- The item event `cannot_resolve` (the lead declares it cannot resolve) is
  not reached: there is no code-owned way yet for a lead to declare it. A
  resolve item that uses up its attempts fails and blocks the run.
- The reconcile of a finished run (P5 fix round) also removes the conflict
  refs; the integration ref is kept for publishing.

## Package P4: node clones

An item's clone can be made on a node, its work collected back into the
control plane's mirror, and the clone deleted (§3.2, step 3). Nothing in
this package pushes, opens a pull request, comments or merges, and nothing
calls the routes yet: the run driver uses them in the package for items on
nodes (P8).

### Routes of the node daemon

| Route | Does |
|---|---|
| `POST /v1/clones` | reserve a clone of `owner/name` at a base commit; the node chooses the id and the folder, and answers which of the offered commits (the base and its first-parent ancestors at distances 1, 2, 4, …) its own mirror already has |
| `POST /v1/clones/{id}/bundle` | one part (128 KiB, base64) of the bundle of the base; parts arrive in order |
| `POST /v1/clones/{id}/prepare` | check the bundle's length and SHA-256, read it into the node's mirror (`index-pack`), make the clone with `git::prepare_clone_at`; once per clone |
| `POST /v1/clones/{id}/run` | run the build or test command of the clone's repository, read from the node's own settings |
| `POST /v1/clones/{id}/collect` | import the clone with `git::import` into the node's mirror as one commit on the base, with the identity, message and limits of the request, and keep a bundle of that one commit |
| `GET /v1/clones/{id}/bundle?offset=N` | one part (4 MiB, base64) of the collected bundle |
| `DELETE /v1/clones/{id}` | delete the clone of this record |

Bundles travel in parts because a request body is limited to
`server::MAX_BODY_BYTES` and an answer to `client::MAX_RESPONSE_BYTES`;
the signature check and its body limit stay as they are.

### Where each rule is enforced

| Rule | File and function |
|---|---|
| Every clone route passes the tailnet peer, caller, machine and instance-kind checks before its body is read, then the signature check (a test node only with test peers, both directions). The routes are in the same router behind the same layer. | `core/src/node/server.rs` `router`, `auth_layer` → `pre_authenticate`, `check_instance`, `check_signature` |
| A clone belongs to the caller that reserved it; another caller gets 404. | `core/src/node/clones.rs` `load` |
| A clone lives only in the node's first `[nodes] workdir_roots` entry (canonical, outside the node's workspace root), at `<root>/<owner>__<name>/clone-<id>`, a path the daemon derives from the id. Before every use: the path resolves to itself (no symlink in any component), lies inside the root, and after prepare is the folder prepare made (device and inode). The repository folder must not be a symlink at reserve and prepare. | `core/src/node/clones.rs` `clones_root`, `check_clone_path`, `checked_ready`, `create_in`, `prepare_in` |
| Git runs in a clone only at prepare, before any agent; prepare is refused once the clone exists. Collect reads the clone only through `git::import` (the same walk, snapshot, `.gitignore` handling and limits, no link followed, special files refused); the node writes no second walk. | `core/src/node/clones.rs` `prepare_in`, `collect_in`; `core/src/work/git.rs` `prepare_clone_at`, `import` |
| Collect, run and delete are refused while a session of the daemon works in the clone (sessions now record their working folder). | `core/src/node/clones.rs` `not_busy`; `core/src/node/server.rs` `Entry::workdir`, `SessionRecord::workdir` |
| The control plane trusts nothing the node returns. The bundle's digest must match; its header is parsed by Nucleus (v2/v3, the mirror's object format, exactly one ref at the reported commit, exactly one prerequisite, the expected base); objects are unpacked with `--strict` into a quarantine object folder (the mirror's objects only as an alternate); the commit has exactly the headers tree, one parent (the base), author and committer (the configured identity) and the code-owned message; the tree is within `[work] import_max_*` (file count, each file, total); its submodule entries, `.gitmodules` and `CLAUDE.local.md` files equal the base's; every object the commit needs is present. Only then are those objects (no other object of the bundle) packed into the mirror, and the target ref is set by compare-and-swap. A failed check removes the quarantine and adds no object and no ref. | `core/src/work/bundle.rs` `collect_clone`, `verify_and_install`, `verify_in`, `parse_header`, `check_commit`, `check_tree`, `drop_unneeded` |
| The command a clone runs is the node's own configured command: the request names only the repository (it must be the clone's) and the kind (`build` or `tests`); the node reads the command from its own `[[work.repos]]` and refuses when it has none; a request with any other field (a command text) is refused. It runs as `sh -c` of that one string with `git::run_command`'s rules (own process group, the environment of `git::COMMAND_ENV` plus the repository's `env_pass`, time limit, output tail); nothing from the request is in it. `build` is `WorkRepo::build_check_command`, `tests` is `test_command`. | `core/src/node/mod.rs` `CloneRun` (`deny_unknown_fields`), `configured_command`; `core/src/node/clones.rs` `run_in`; `core/src/node/server.rs` `NodeState::with_repo_commands`; `core/src/cmd/node.rs` (`serve`) |
| Delete removes only the folder of the clone's record (the marker in `memory/node/clones/<id>.json`, mode 0600, outside the roots, completed at prepare with device and inode), and only while it is still that folder; a symlink or another folder at the path is left and the delete refused. Nothing is removed by a name pattern. | `core/src/node/clones.rs` `delete_in`, `CloneRecord` |
| A task may have a working folder on a node: a working directory with a pin to another node. It is created without a local folder (absolute, no `..`), placed on that node only (never here), and started there with that folder, which the node checks against its roots. | `core/src/tasks.rs` `validate`, `remote_workdir`, `place_task`, `place_with`, `drive_remote` |

### Every node that builds needs the repository's commands

`build` reads `WorkRepo::build_check_command` (`build_command`, else
`test_command`, ruling Q4), `tests` reads `test_command`, and the command
gets the repository's `env_pass` names. So every node that builds or tests
a repository needs that repository's `[[work.repos]]` entry with these
commands in its own `nucleus.toml`; on an installed node that file is a
root-owned copy the workspace user cannot change. A node without it refuses
the run. In a test instance the entry must name a scratch remote (the P2
instance check, "Instance check" above), or the node's instance check fails.

### Open: the signer broker

**Decided in P8** (see "Package P8: items on nodes", "The signer rule").
Until P8 the broker (`core/src/node/signer.rs`) was unchanged: it signs only the routes
of a task's own worker, so it refuses every clone route, and in production no
clone request can be signed yet. The callers of the clone routes are the
pipeline's tick (P8), which the broker, running as another OS user, cannot
tell from an agent session. The candidate for P8: a clone request names a
task, and the broker signs it only when tasks.db holds that task with
origin `pipeline`, placed on the target node and not finished (a delete also
when finished). Its residual: a process of the workspace user can have clone
requests signed for a live pipeline task without forging tasks.db, one step
less than the ADR-047 residual (which needs a forged running task row). With
the command read from the node's settings, such a request can at most start
the configured build or test command in a clone the node prepared.

### Other decisions

- The node keeps its own mirror per repository next to its clones (the
  control plane's layout), fed only by bundles; its recorded remote is
  itself and it never fetches from a network.
- `git.rs` changed in visibility only: `git_command`, `run`, `mirror_git`,
  `mirror_ok`, `run_capped`, `gitlinks` and `install_pack` are `pub(super)`
  so `work/bundle.rs` reuses them.
- The node keeps at most 64 clones; a reserved clone never prepared is
  removed after 6 hours; a base bundle is at most 4 GiB; a collected bundle
  is read only up to `import_max_total_bytes` plus 64 MiB.

### Tests

`core/src/work/bundle/tests.rs` (12): the two-daemon integration test of a
test instance (prepare from a bundle, a thin bundle on a second base, run,
collect, verify, delete, the remote unchanged); forged commits (second
commit, other parent, identity, message, submodule, `CLAUDE.local.md`, extra
header, extra ref, extra objects, limits, malformed bytes) refused with the
mirror unchanged; the node's import (hooks and git config never run, links
stored, FIFO refused, limits); paths through links; delete of its own clone
only; prepare once and a working session blocking the clone; the configured
command only (command text, unknown kind, other repository, no command
refused); every clone route refused before its body for the other instance
kind, an unknown caller and a bad signature. `core/src/tasks.rs`
`a_remote_workdir_runs_on_its_node_in_that_folder`, and the changed
`a_task_with_a_workdir_stays_on_this_machine`.

## Package P4, fix round

The review of 42c2e18b (2 high, 2 medium, 4 low). Every finding was
confirmed against the code; none was wrong.

### Two folder settings and the records folder (H1, M2)

| Setting | Holds |
|---|---|
| `[nodes] clone_roots` | the item clones (the first entry is used): `<root>/<owner>__<name>/mirror.git` and `…/clone-<id>` |
| `[nodes] workdir_roots` | other session work, as before |
| `[nodes] clone_records_dir` | the clone records (the markers), created by the daemon with mode 0700; required when `clone_roots` is set |

`clones::check_folders` refuses, at the daemon's start (`cmd/node.rs`,
`server::serve`) and before every clone route (`clones::clones_root`): a
clone root and a session root that contain one another (or are equal); any
root that contains the workspace root or the records folder; a records
folder inside the workspace; a clone root inside the workspace; clone roots
without a records folder. Existing node settings whose `workdir_roots`
contain the workspace root (for example `~`) are now refused at start.

- A session's folder inside a clone root must be exactly the folder of a
  prepared clone of the same caller, recomputed and checked with its device
  and inode, and no run of it may be going on (`clones::session_folder`,
  called by `server::spawn_session`; the clone's lock is held until the
  session is recorded). The mirror, the repository folder, the root, a
  folder inside a clone and a reserved clone are refused. Any other folder
  must be inside a session root (`server::resolve_workdir`, unchanged).
- The busy check of collect, run and delete refuses a session whose folder
  is the clone, is inside it or contains it (`clones::overlaps`,
  `clones::not_busy`), and a clone whose run is going on.
- A record holds no path. Every route recomputes the clone's folder from the
  configured root, the checked repository name and the id at the time of
  its action (`clones::clone_path`, `clones::checked_ready`), then checks it
  (no symlink, inside the root, device and inode).

### The local import's rules on a returned commit (H2)

The rules that can be checked on a tree are one function,
`git::check_tree_rules`, with the path-name rule `git::check_path_name`
and the limit counters `snapshot::Budget::count_file`, `Budget::add_known`
and `snapshot::EntryBudget::charge`. The local import calls them on the tree
it wrote (`git::import_in`; the walk and the snapshot copy call
`check_path_name` and the counters too), and the control plane calls the
same function on a returned commit's tree (`bundle::verify_in`). What the
local path accepts did not change: the existing import tests pass
unchanged.

| Local import rule (CLAUDE.md Rule 14) | Local path | Returned commit |
|---|---|---|
| No link followed; symlinks stored as their target text | `snapshot::copy_path` (no-follow, `readlinkat`) | a tree holds a symlink only as a blob of mode 120000, which the control plane never checks out; its length counts against the per-file and total limits (`check_tree_rules`) |
| Special files (FIFO, socket, device) refused | `walk_clone`, `snapshot::copy_path` | modes other than 100644, 100755, 120000, 040000, 160000 refused (`check_tree_rules`; also `index-pack --strict`) |
| Hard links refused | `snapshot::copy_path` (`st_nlink > 1`) | not applicable: a tree has no hard links; a blob used at two paths is counted at each path |
| Submodules: none added, moved or deleted | `check_tree_rules` (was the staged-index check) | `check_tree_rules` |
| `.gitmodules` byte-identical to the base | `check_tree_rules` | `check_tree_rules` |
| `.gitmodules` in any other letter case refused, at any depth | `walk_clone` → `check_path_name` | `check_tree_rules` → `check_path_name` (was missing: H2) |
| `.git` in any letter case, `.`, `..`, empty components | `snapshot::read_entries`, `copy_path` → `check_path_name` | `check_tree_rules` → `check_path_name` (also `index-pack --strict`) |
| Nested repositories refused | `walk_clone`, `copy_path` | covered by the `.git` name rule: a tree cannot hold a repository |
| Ignore rules (`.gitignore`, `check-ignore --no-index`) | `walk_clone` | not applicable: they choose which files of a work tree are imported; a tree has only imported files, and the agent controls `.gitignore` in both cases |
| `CLAUDE.local.md` keeps the base's version | `keep_base_local_md`, then `check_tree_rules` | `check_tree_rules` |
| Entry limit (`import_max_entries`) | `snapshot::read_entries` → `EntryBudget::charge` | `check_tree_rules` → `EntryBudget::charge`, one per tree entry (was missing) |
| File count, per-file and total bytes | `snapshot::copy_path`, `copy_limited` → `Budget` | `check_tree_rules` → `Budget::count_file`, `add_known`; before that, every object's size from the pack index (M1) |
| Ignore-file limit (`import_max_ignore_bytes`) | `snapshot::copy_ignore_file` | not applicable (no ignore files are read) |

### Inflated size and object count (M1)

`bundle::verify_in` reads the object count from the pack header and refuses
more than `bundle::max_objects` (two per file plus 16) before git reads the
pack. The pack is then indexed into the quarantine with `git index-pack
--stdin --fix-thin --strict --max-input-size=<limit>` and `-c
core.bigFileThreshold=<import_max_file_bytes>`: git writes the pack itself
(its compressed bytes) and an index, no loose objects. git's documentation:
`--max-input-size=<size>` "Die, if the pack is larger than <size>"
(git-index-pack(1)); `--strict` "Die, if the pack contains broken objects or
links"; objects above `core.bigFileThreshold` "will generally be streamed
when written … Commands that make use of this include … git-index-pack"
(git-config(1)). git has no option for an inflated-size limit, so the size
of every object is then read from the index (`git show-index`, `git cat-file
--batch-check='%(objectname) %(objecttype) %(objectsize)'`) before any other
git command reads an object: a blob over `import_max_file_bytes`, blobs over
`import_max_total_bytes` in all, trees and the commit over the listing
limit, or any tag object refuse the bundle; the quarantine is removed and
nothing is installed. Residual: `--fix-thin` copies the delta bases the pack
names from the mirror into the quarantine pack; that is bounded by the
objects the mirror already holds.

### Low findings

- L1: the node's run route uses the main branch's rule for a command's
  environment (`git::run_command`, package P6): `git::COMMAND_ENV` plus the
  repository's `env_pass` names from the node's own settings. The command
  still runs outside the worker sandbox, as the local test run does.
- L2: the ref's current value is compared with the expected old value
  before any object is installed; when the compare-and-swap itself then
  fails, the installed pack files are removed again (index first)
  (`bundle::verify_in`, `git::install_pack_of`).
- L3: `POST /v1/clones/{id}/run` starts the run as a background job and
  answers 202 at once; `GET /v1/clones/{id}/run` reads its state; the
  client polls every 2 seconds (`NodeClient::run_in_clone`). At most
  `[nodes] max_sessions` runs at once (`NodeState::run_slots`); the clone is
  busy while it runs.
- L4: the "extra header" case expects "header lines"; the busy check is
  tested for a parent and a child folder.

### Tests

New in `core/src/work/bundle/tests.rs`:
`a_session_starts_only_at_a_prepared_clone_or_in_a_session_root`,
`the_busy_check_covers_parents_and_children` (H1);
`the_returned_tree_gets_the_local_import_rules`,
`the_shared_tree_rules_refuse_names_and_modes` (H2);
`a_pack_over_the_inflated_limits_is_refused` (M1);
`an_edited_record_cannot_point_a_route_elsewhere`,
`the_folder_rules_are_checked_at_start` (M2);
`the_run_gets_the_command_environment_rule` (L1),
`a_lost_compare_and_swap_installs_nothing` (L2),
`a_long_run_holds_no_connection_permit` (L3). The H1, H2, M1 and M2 start
tests were each run once with their fix turned off and failed; the M2 start
test first hung (the daemon served instead of refusing), so it now fails
after a 10-second limit. `an_edited_record_cannot_point_a_route_elsewhere`
was not run against the unfixed code: the record no longer has a path field,
so the fix cannot be turned off by one change; its scenario is the review's
proof against 42c2e18b.

### Rebase onto d99ed479 (runner, P1–P7 and their fix rounds)

P4 was rebased from bb0b84fd onto d99ed479. Where both lines did the same
thing, the main branch's form was kept and P4 adapted:

- **Command environment.** `git::run_tests` is P6's `git::run_command`; the
  node's run route calls it with the repository's `env_pass` from the
  node's own settings, so a command on a node gets the same environment as
  on the control plane (`git::COMMAND_ENV` plus `env_pass`). P4's second
  list `TEST_ENV_KEPT` is removed. `build` is
  `WorkRepo::build_check_command`.
- **Guarded git starts.** Every git command of `bundle.rs` and the node's
  clone routes goes through `git::git_command`, so through `Pin::start`
  (the test-instance guard) and the P5 fix-round settings: inherited
  `GIT_*` removed, `GIT_NO_LAZY_FETCH=1`, `--no-lazy-fetch`, and
  `git::LOCAL_ONLY` (every transport denied) for every command that is not
  a network command. The node no longer fetches from the base bundle: its
  pack is read with `git index-pack --stdin --fix-thin --strict` into the
  node's mirror, a local command with `LOCAL_ONLY`, and the base is then
  checked complete with `rev-list --objects`. The clone itself is
  `git::prepare_clone_at` (P5), whose `clone` and `fetch` name the node's
  mirror by its absolute path, as on the control plane; under a
  test-instance guard such a path passes only inside the guard's clones
  folder. The node daemon enters no guard today.
- **Automatic maintenance.** `HARDENING` now also sets
  `maintenance.auto=false` and `gc.auto=0`: the `fetch` inside
  `prepare_clone_at` started git's automatic maintenance as a detached
  process that kept writing in the new clone, so deleting a clone right
  after it was made failed with "Directory not empty". This applies to
  every work git command.
- **Tree rules.** `git::check_tree_rules` is called by `import_in`, which
  both `git::import` and P5's `git::import_to` use, so every builder
  item's import and the resolve item's import (P7, `pipeline/run.rs`) pass
  through it, as does a commit returned by a node. P7's clean join imports
  nothing: it checks the merged tree's submodule entries and `.gitmodules`
  against the run's base with `join::check_links` (kept as P7 wrote it).
  Its inputs are the run's base and item commits that each passed the
  import rules, and `merge-tree` adds no path name that neither side has,
  so the name rules hold for the joined tree too.
- **Names.** P4's clone and record code uses no run or item store types;
  the node's import number and `refs/nucleus/base/<id>` are node-local
  names and did not change.

## Package P9: tests, review and the gates

After every item is joined (P7) the run goes through testing, reviewing and
the gates on its integration commit. The steps are `step_testing`,
`step_reviewing` and `step_publishing` in `core/src/work/pipeline/run.rs`;
the gate function is `core/src/work/gates.rs`; the review's format and its
validation are `core/src/work/review.rs`; the briefs are
`briefs::review_brief`, `fix_goal_from_tests` and `fix_goal_from_review`.

### The test checkout (ruling Q3)

The tests run in `<clones_dir>/<owner>__<name>/run-<r>-tests`, a folder next
to the item clones and outside every agent clone. `git::prepare_clone_at`
(the clone function P4 uses on a node, so P8 moves the checkout to a node
without a second path) pins the integration commit under
`refs/nucleus/run-<r>-tests`, clones the mirror into the folder, fetches that
ref and checks the commit out detached. The review clone uses
`refs/nucleus/run-<r>-review`, the build check `refs/nucleus/run-<r>-checks/<key>`.
`git::RemoveOnDrop` removes the folder when the run of the command ends, on
every path; the reconcile of a finished run removes it too. The command is
`test_command` with the P6 rules (`run_command`: `sh -c`, own process group,
`test_timeout_minutes`, the default environment list plus `env_pass`). The
result (`passed`, `failed`, `timeout`, `not_run`) and the credential-filtered
output tail are stored with `tested_sha` = the integration commit, through
`store::record_tests`, only while the run is in testing, its slot holds this
run's claim and the integration commit is unchanged. `tests_on` is the one
place where the tests on a node are added (P8).

**The P6 open item is closed.** The build check now runs the same way, in
`run-<r>-check-<seq>`, a checkout of the item's imported commit
(`head_sha`), made the same way and removed afterwards. Nothing the build
command writes is in the builder's clone, so a later import of that clone
cannot collect it, and the check tests exactly the imported commit. The
tests run on exactly the integration commit, so a file that was never
imported cannot make them pass.

### The review

A reviewer task per integration commit: kind `work-review`, profile
`read-only`, level `hard` (the level link; the session's runner comes from
`levels::session_for_level`, and the stored row records that runner, ruling
Q16), the link `sha` = the commit it reviews. Its folder `run-<r>-review` is
a fresh checkout of the integration commit made like the test checkout;
Nucleus writes the diff `base..integration` (`git::diff_text`, bounded by
`[work] scan_max_bytes`; a larger diff blocks the run) into
`NUCLEUS-REVIEW.diff`. Nothing from that folder is imported. The brief
fences the items' titles and goals.

The reviewer ends its reply with one block:

```text
===REVIEW===
{"findings":[{"severity":"high|medium|low","file":"path","line":12,"summary":"…"}]}
===END REVIEW===
```

`review::parse_review` validates it as the lead's plan is validated: one
block, at most 64 000 characters, a JSON object with only `findings`, each
finding only `severity`, `file`, `line` (optional) and `summary`, at most 50
findings, a file of at most 300 characters on one line, a summary of at most
2 000 characters, no control or direction characters. A refusal names the
rule; the parser's detail goes only fenced into the next brief. A refused
output, or a task that did not end normally, counts as a refusal; after
`review::MAX_REVIEW_RETURNS` (2) in a row the run is blocked (new run event
`review_invalid_no_retry`, reviewing → blocked, code; added to the table
because the plan's table had no row for it). An operator retry resets the
count.

An empty or missing list is stored only for a task that ended `done`, whose
`sha` link is exactly the integration commit, and only while that task is
the run's current task (`store::record_review`, one transaction). The
findings' file and summary are credential-filtered before storage. The
gate reads the stored row, never the session's text.

### The gate function

`gates::evaluate(&GateFacts)` is pure. Its inputs, all stored values:
`integration_sha`; `tested_sha` and `tests_status`; the latest review's `sha`
and `high`; `secrets_sha` and `secrets_status`. Each gate is `Passed` or
`Failed` only for a result about exactly the integration commit, else
`Pending`. Tests pass on `passed`, and on `not_run` (the repository has no
test command; P10 must refuse merge for such a run). The review passes when
its row has `high = 0`. Secrets pass on `clean`. The table test covers all
200 combinations, including a test and a review of another commit.

The secrets gate runs in publishing: `ScriptGuard::scan_change` over the
added lines of `base..integration` (`git::added_text`) and every commit's
header in that range (`git::rev_list`, `commit_header`, the author email
replaced as for pull requests), with the change's paths; stored as `clean`
or `hit: <categories>` bound to the commit (`secrets_sha`, migration 20).

### Fix items (ruling Q8)

A failed test result or a review with a high finding starts a fix round
while `fix_rounds < max_fix_rounds` (default 2): `store::start_fix_round`
moves the run to building and inserts a `fix` item in one transaction
(code-made, level `hard`, key `fix_<round>`, `ready`, depending on nothing,
starting on the integration commit). Its goal is built by code from the
stored test output tail (credential-filtered when stored, at most 4 000
characters) or from the stored findings (each bounded); the builder brief
puts the goal inside the data fence. When no round is left the run is
blocked (`tests_failed_no_round`, `review_high_no_round`). After the fix
item is joined, the run tests and reviews the new integration commit; the
results about the earlier commit no longer count.

### Two ticks, crashes, and where the run stops

The tests and the reviewer start each claim the run's task slot
(compare-and-set). A crash after the tests ran and before the record leaves
the claim; it is released after the test time limit plus a minute and the
tests run again (the lost result is never recorded). Nothing in P9 pushes,
opens a pull request, comments or merges: a run whose three gates passed
stays in `publishing`, where P10 publishes.

### Tests

- `gates::tests`: the table over 200 combinations.
- `review::tests`: valid reviews, and 13 refused forms, each by rule
  without the reviewer's text.
- `pipeline/tests/run.rs` (8 new): failing tests get a fix item and pass
  after it; tests that keep failing block after two rounds; a high finding
  blocks publishing until a review of the new commit reports none (the older
  review does not count); a planted fake token blocks the run at the secrets
  gate; no agent text changes a gate (a failed task with a valid empty
  block, a verdict field, gate words in the text); a reviewer returning
  invalid data is asked again with the rule, then blocked; two ticks at once
  run the tests once and start one reviewer; a crash between the test result
  and its record runs the tests again once.
- `work_test_instance_dispatch_it`: the three-item run passes tests, the
  review (a fake reviewer) and the secrets gate and stops in publishing,
  with no gh start.

### Decided beyond the plan and the rulings

- `not_run` passes the tests gate (a repository without a test command;
  ruling Q4 allows one-item runs there). P10 must refuse merge for it.
- The run event `review_invalid_no_retry` was added to the run table.
- The build check moved into a Nucleus-made checkout of the item's commit
  (the P6 open item).
- A diff larger than `scan_max_bytes` blocks the run in reviewing.

## Package P7, fix round

Review of a7c2cbb1, 1015b02c and d99ed479: 5 high, 3 medium, 1 low. Every
finding was confirmed against the code. Each high and medium finding has a
test that was run once against the unfixed code and failed there; the
review's six regression cases are among them.

- **P7-01 (a resolution lost an added file).** A resolve item's import
  takes its tracked paths from the recorded conflicted tree, which Nucleus
  made (`git::import_tracked`, the `tracked` baseline), never from the
  agent's index or the integration commit alone; its only parent stays the
  integration commit. Before the join, `join::check_unconflicted_kept`
  requires every entry of the recorded merged tree that was not in conflict
  to be present and unchanged (mode and object) in the resolution, else the
  run is blocked ("the resolution changed/removed <path>, which was not in
  conflict"). Tests: an added file that another item's ignore rule matches,
  as a file and inside an ignored folder; a resolution that edits a file not
  in conflict.
- **P7-02 (a matching commit was adopted).** Before the integration ref
  moves, the join writes a **join intent** (table `join_intents`, migration
  21): `run_id` (one per run), `item_id`, `old_sha` (the integration commit
  it moves from), `new_sha` (the exact commit it moves to), `tree` (the
  joined tree), `created_at`. `store::record_join` deletes the intent in the
  same transaction as the item's state change; a ref move that did not
  happen, or was moved back, abandons it. `settle_ref` records only the
  intent's exact `new_sha`, from its `old_sha`, for its built item; any
  other commit under the ref blocks the run with `join-ref-unrecorded: …`.
  Test: a commit with the expected parent, message and tree but another
  author, with an intent for a different commit, is not adopted.
- **P7-03 (late resources after a cancel).** The clean-up of a finished run
  is run-level (`runs.cleanup_state`, `runs.cleanup_passes`; the per-item
  `cleaned_at` of migration 19 is dropped). A pass cancels every task of the
  run still queued or running (by its `work` link), counts a fresh
  preparation claim as alive (the cancel keeps the claim on the item so the
  pass still sees it; a stale one is released and its task cancelled),
  removes every clone and checkout of the run, and deletes the run's refs by
  P7-08's rule. The run is `done` only after a pass that found nothing, once
  it has been terminal for longer than `CLAIM_STALE_SECS`; after 30 passes
  that found something it is `incomplete`, with a note. A builder whose bind
  loses to the cancel removes the clone it made. Tests: the late-builder
  test without the manual reset (one quiet tick before the late task and
  clone appear), and a clean-up that keeps finding something ends
  `incomplete`.
- **P7-04 (complete repositories refused).** `git::refuse_partial` asks git
  through the guarded start: `rev-parse --is-shallow-repository`, `config
  --get-regexp ^extensions\.partialclone$`, `config --type=bool
  --get-regexp ^remote\..*\.promisor$` (a true value), `config
  --get-regexp ^remote\..*\.partialclonefilter$`, and a `.promisor` pack.
  Test: a complete repository with the words in a comment, a section name, a
  URL and another key's value is accepted; a real `--filter=blob:none` clone
  and a real `--depth 1` clone are refused.
- **P7-05 (attributes from the wrong place).** `merge-tree` runs with
  `--attr-source=<integration commit>`. `git(1)`: "--attr-source=<tree-ish>
  Read gitattributes from <tree-ish> instead of the worktree … This is
  equivalent to setting the GIT_ATTR_SOURCE environment variable." The
  refusal of filter, diff and merge drivers stays. Tests: `-merge`,
  `merge=union` and `conflict-marker-size=9`, each committed by an earlier
  joined item.
- **P7-06 (marker spellings, byte paths).** Conflicted paths stay bytes from
  `merge-tree -z` to the checks (`git::mirror_git_raw`; `conflict_json`
  keeps a display form and the hex bytes). The marker check finds each
  path's blob in `ls-tree -r -z` by its bytes (a path the resolution deleted
  is not read; any other read failure is an error) and reads the marker size
  in force from `check-attr -z --stdin conflict-marker-size` at the
  integration commit; a line that starts with at least that many `<` or `>`
  followed by a space or the line end is a marker (git writes exactly that
  many; a longer run is counted too). Tests: lengthened markers; the
  marker size from an earlier join; a path that is not UTF-8 (unit test in
  `join::tests`).
- **P7-07 (credentials in env_pass values).** `run_command` checks the value
  of every passed name before the command starts: a URL with user
  information, a credential shape of the secret filter, or the value of a
  credential-named variable of the process. Such a value stops the command
  (`git::EnvRefused`, `env-pass-credential: …`, naming the variable, never
  the value); the build check fails the item, the tests block the run. Test:
  a proxy URL with user information.
- **P7-08 (deletion without a recorded commit).** `git::delete_ref` deletes
  only with the commit this run recorded (`update-ref -d <ref> <old>`) and
  reports `Kept` otherwise; a kept ref of the run is noted once in the
  thread. Test: an item ref with no recorded commit and one moved elsewhere
  are kept; a base ref with its recorded commit is deleted.
- **P7-09 (low; diffs in the resolve brief).** The brief carries, inside the
  data fence, the conflicted item's diff (its base to its commit), the
  joined work's diff since that base, and each conflicted path's object at
  the base, in the item and in the joined work. A diff over 40 000 bytes
  blocks the run; it is never cut. Test: both sides' sentinels inside the
  fence.

### git options and the lowest supported git

Every work git command: `-c` hardening settings (including
`maintenance.auto=false` and `gc.auto=0` from P4), `--no-lazy-fetch`, and
for a local command `git::LOCAL_ONLY`. The join adds `--attr-source`,
`merge-tree --write-tree --name-only -z --no-messages --merge-base`,
`update-ref` with an old value, `check-attr -z --stdin`, `ls-tree -r -z`,
`rev-parse --is-shallow-repository` and `config --type=bool --get-regexp`.
From git's release notes: `merge-tree --write-tree` with `--merge-base` in
2.40.0, `--attr-source` in 2.41.0, `--no-lazy-fetch` in 2.45.0. The lowest
supported git is therefore **2.45.0**; `join::MIN_GIT` is raised to it and
the join refuses an older git with `git-too-old`.

### Behaviour changes for a live instance

- The lowest supported git for the work pipeline is 2.45.0.
- A complete repository is no longer refused for words in its
  configuration file.
- A value passed through `env_pass` that holds a credential stops the build
  or test command.
- Refs of a finished run with no commit recorded for them are kept and
  reported, not deleted.

## Package P10: result modes

A run whose three gates passed is published from `publishing` by
`publish` in `core/src/work/pipeline/run.rs`; the forcing rule and the rejoin
are `core/src/work/merge.rs`; the push helpers and the live-folder rule are
in `core/src/work/git.rs`.

### The mode and the forcing rule (rulings Q6, Q7)

The requested mode is the approved plan's `result_mode`. Code decides the
applied mode on every publish step, so on every new integration commit
(`decide_mode`), stores it with its reason in `result_applied` and
`forced_reason` (shown by `work show` as `result mode merge (applied:
branch, <reason>)`, and noted once in the thread). A requested `merge`
becomes `branch` when:

- the repository does not allow merge (`allow_merge = false`);
- a changed path of `base..integration` matches one of the repository's
  `install_paths` globs (`**` any parts, `*` within a part), or an added line
  in a `.rs` file defines a migration (`… Migration { version: …` /
  `migrate::Migration {`) — `merge::forced_branch`;
- the tests did not pass by a command that ran (`tests_status` is not
  `passed`; `not_run` is never merged).

Nothing from a plan or a lead switches this off. `branch` and `draft_pr`
are not changed by the forcing rule: neither merges.

### What each mode runs

The commit is the gate's `integration_sha` (from `store::gate_facts`),
never a ref read later. Immediately before each push, in the same step,
`gate_holds` evaluates the gates again on that commit, checks that it is
still the run's integration commit and that the integration ref points to
it, checks the live-folder rule and the pinned executables; any failure
blocks the run (`publish_refused`, a run event added to the table) and
nothing is pushed. Before the push the commit is stored in `push_intent`.

- **branch**: `git ls-remote --symref <url> HEAD` (the default, refused as a
  target), `git ls-remote <url> refs/heads/nucleus/run-<r>`, then `git push
  --quiet --no-verify --no-follow-tags
  --force-with-lease=refs/heads/nucleus/run-<r>:<lease> <url>
  <integration>:refs/heads/nucleus/run-<r>`, where `<lease>` is empty (the
  first push only creates) or the `pushed_sha` this run recorded. The target
  is checked by `check_run_push_target` (exactly `nucleus/run-<r>`, never the
  default or a protected name). Then `branch_pushed` → `finished`.
- **draft_pr**: the same push, then the issue path's `github::find_pr` and
  `github::create_draft_pr` (title and body from `publish::pr_title`/`pr_body`,
  scanned by the secret guard); `draft_pr_opened` → `in_review` with
  `pr_url`. A `work start` run has no issue, so no comment is posted.
- **merge**: `git ls-remote --symref <url> HEAD` (must still be the run's
  `base_ref`), `git ls-remote <url> refs/heads/<default>` (must be the run's
  `base_sha`, the base the gates passed on), then `git push --quiet
  --no-verify --no-follow-tags
  --force-with-lease=refs/heads/<default>:<base_sha> <url>
  <integration>:refs/heads/<default>` — a fast-forward of exactly the tested
  commit, since the integration commit descends from the base. Never `gh pr
  merge`. Then `merge_pushed` → `merged` with `merged_sha`.

### The lease, and a crash between push and record

A remote run branch that this run did not record blocks the run (the first
push never overwrites). A later push is leased on the recorded commit; a
remote that moved refuses it, nothing changes, and the run is blocked. A
merge whose lease is refused (the default moved between the read and the
push) changes nothing and follows ruling Q11. A push that succeeded before
the process stopped leaves `push_intent`: the next tick finds the remote
branch at that recorded commit and records it (`pushed_sha`, or `merged`),
without pushing again. A remote at a matching commit with no recorded
intent is not recognized: the run is blocked.

### The default branch moved (ruling Q11)

When the default is not at the run's base, the run rejoins while
`rejoins < max_fix_rounds`: the mirror fetches, and every commit of
`base..integration` (the join commits, oldest first) is replayed onto the new
tip by `merge-tree` (attributes from the commit it lands on), each as one
single-parent commit with its own code-owned message (ruling Q13). A conflict
blocks the run (`rejoin-conflict`). A rejoin intent (table `rejoin_intents`,
migration 22: old and new integration commit, new base, the items' new join
commits) is stored before the integration ref moves; then one transaction
moves the run `publishing → building` (`default_branch_moved`) with the new
base and integration commit, raises `rejoins` and updates the items' join
commits. Building finds every item joined, so the run is tested and
reviewed again on the new commit. A crash after the ref moved is recorded
from the intent on the next publish step. After `max_fix_rounds` rejoins
the run is blocked.

### The live-folder rule

Live folders are the workspace root, the generation folder (ADR-043,
`[generations] dir`) and every `[[work.repos]] live_paths` entry (new
setting, absolute or `~/`; checked at load), registered with the guarded
start when the pipeline context is built (`register_live_folders`).
- The guarded git start (`git_command`) refuses a command whose working
  folder, `--git-dir`, `--work-tree` or clone destination is inside a live
  folder (links resolved), with `live-folder: …`. The only exception is the
  secret check's reads in the workspace repository (`rev-parse`, `ls-tree`,
  `config` with a `--get` form). A remote named as an argument is not a
  folder git runs in (a test instance's scratch repository is inside its
  workspace by design); the test-instance guard decides it.
- Publishing is refused at its start and immediately before every push
  when the clones folder, the mirror or a recorded clone is inside a live
  folder.

### Existing runs

The issue path (`machine = issue_stages`) keeps its stage `pr` and its
`step_pr` with the branch `nucleus/item-<n>`, `check_push_target`, its
pull request and its comment until P11 moves issue intake onto runs; the
push, pull request and secret-guard code both paths use is the same
(`git::push_leased`/`git::push`, `github::find_pr`, `github::create_draft_pr`,
`ScriptGuard`). A run created before this package with a branch
`nucleus/item-<n>` or an open pull request is an issue-stage run and is
published, polled and finished exactly as before; its names on GitHub stay
valid. Runs on the run state machine created before this package reached
at most `publishing`; they now publish on their next tick.

### Tests

- `work_test_instance_publish_it` (new binary, a test instance with a
  scratch bare remote): merge moves the default branch to exactly the
  tested commit; the default moved by hand between the gates and the push:
  nothing is pushed, the run rejoins, tests and is reviewed again, then
  merges as a fast-forward of the hand commit; a change to `tools/jobs.toml`
  in a merge-mode run ends as branch with the reason; no gh start.
- `work_test_instance_dispatch_it`: mode branch creates
  `nucleus/run-<r>` at the tested commit and nothing else at the remote.
- `pipeline/tests/run.rs` (8 new): the integration ref not at the gated
  commit refuses the push; `not_run` is never merged; an added migration
  forces branch; the first push only creates; a later push is leased on the
  recorded commit (moved: refused); a push before a crash is recognized by
  its recorded id and not by contents; a clone inside a live folder refuses
  publishing and the guarded start refuses git there; draft_pr with the
  fake gh.
- `merge::tests`: globs and the migration rule.

### Decided beyond the plan and the rulings

- The issue path's `step_pr` stays for issue-stage runs until P11 (moving
  it now would break issue intake, which is still on the old stages); both
  paths call the same push, pull-request and guard functions.
- The forcing rule changes only `merge`; `branch` and `draft_pr` do not
  merge.
- A rejoin replays each join commit (one commit per item); a replay
  conflict blocks the run rather than creating a resolve item.
- The run events `publish_refused` (publishing → blocked) was added.
- The secret check's read-only git commands are allowed in the workspace
  root under the live-folder rule.

## Package P9, fix round

Review of d99ed479..844d5865: 2 high, 3 medium, 5 low. Each finding was
confirmed against the code; each high and medium finding has a test that
failed on the unfixed code. P9-01 (commands run outside a sandbox) is the
package "sandboxed commands"; this round adds its precondition.

- **P9-01 precondition.** Each build check and the run's test run store
  whether the command ran sandboxed (`items.build_sandboxed`,
  `runs.tests_sandboxed`, migration 23), from `CommandRun.sandboxed`, which
  only the code that started the sandbox and saw it apply sets. A merge by
  code needs every build check that ran a command and the test run
  recorded as sandboxed; otherwise the run is published as `branch` with the
  reason "the build checks or the test run did not run sandboxed". Test:
  `a_merge_needs_commands_recorded_as_sandboxed`.
- **P9-02 (the review diff through a committed link).** The diff file is
  created with `snapshot::write_new_file_in`: the checkout's folder is opened
  without following a link and the file is created relative to that
  descriptor with create-exclusive and no-follow (`O_CREAT|O_EXCL|
  O_NOFOLLOW`), so an existing entry of any kind refuses the write. When
  the joined work has an entry at the name `NUCLEUS-REVIEW.diff` in any
  letter case, the run is blocked (`review-file-in-tree`). Every file Nucleus
  writes into a clone or a checkout: this diff file is the only one. The
  conflicted tree of a resolve clone is written by `git read-tree -u` from a
  tree Nucleus computed (git refuses to write beyond a symbolic link); the
  mirror's `config` (a Nucleus folder, replaced when it is a link);
  briefs and task results never go into a clone; the import writes only
  into its private snapshot under the mirror's scratch folder; P4's bundle
  files go into Nucleus's own staging folders (`create_new`, `O_NOFOLLOW`).
  Test: `the_review_diff_is_never_written_through_a_committed_name`.
- **P9-05 (`not_run` passed).** The tests gate has a third value,
  `Gate::NotRun`. `Gates::publishable(merge)` takes the mode: `NotRun` is
  publishable as `branch` or `draft_pr`, never as a merge. Test: the gate
  table, now 2 400 combinations of every input.
- **P9-04 (one model review before a merge).** A model's review is not a
  boundary: a diff can contain text that makes a reviewer report nothing.
  For a merge only: (a) the review that counts comes from a runner of another
  vendor than every builder of the run (`run_reviews.runner` against
  `items.builder_runner`, both the runner the session started with); it is
  the Codex runner as a one-shot run (`Ctx.merge_reviewer`, the binary the
  operator recorded with `nucleus agents trust reviewer`), stored with
  `task_id = 'one-shot'`. When it cannot be completed for any reason (no
  recorded reviewer, unreachable, invalid output, a diff over
  `scan_max_bytes`) or reports a high finding, the run is published as
  `branch` with the reason, never blocked and never merged. (b) Its prompt
  carries the diff and the items inside the data fence. The task reviewer's
  gate reads only task reviews. Test:
  `a_merge_needs_an_independent_review_with_the_diff_fenced`.
- **P9-03 (processes outliving a command).** `run_command` kills the
  command's whole process group after every return, not only on a timeout.
  The run's clean-up kills this user's processes whose working folder is one
  of the run's folders (`lsof -a -d cwd` on macOS, `/proc/<pid>/cwd` on
  Linux), and on Linux also those whose environment carries
  `NUCLEUS_WORK_COMMAND`. A process that left the group and changed its
  working folder elsewhere still runs and can do anything the operator's
  user can; the package "sandboxed commands" closes that. Test:
  `no_process_of_a_command_outlives_it`.
- **P9-06 (low).** The worker records the runner a task's session started
  with (`tasks.runner`, tasks.db v10); the review row copies it, and the
  builder's is copied to `items.builder_runner` at collection.
- **P9-07 (low).** `git gc --quiet --prune=2.weeks.ago` on a mirror at most
  once a day when no run of its repository is active.
- **P9-08 (low).** The secrets gate refuses a binary file a run adds or
  changes unless `[[work.repos]] allow_binary_files = true`; then UTF-16
  content is decoded and scanned.
- **P9-09 (low).** A run whose tests or review did not pass on the
  integration commit in publishing is blocked with `publish_refused`.
- **P9-10 (low).** The marker check also reads every file the resolution
  added.

### Behaviour changes for a live instance

- No run is merged by code until commands run sandboxed and a reviewer of
  another vendor is recorded.
- A run that adds or changes a binary file is blocked at the secrets gate
  unless the repository allows binary files.

## Package P8: items on nodes

An item's clone and builder may be placed on a node with free capacity
(plan §4 P8), through P4's clone routes. The code is
`core/src/work/pipeline/remote.rs` (placement, the node side of clone,
collection, build check and deletion), called from the dispatch, collection
and build-check steps and the run-level clean-up in
`core/src/work/pipeline/run.rs`; the signer rule is
`node::signer::decide_clone`. The node server code (P4) and the join are
unchanged.

### Placement

- With `[nodes]` off, no peer, or no node client, every item builds on the
  control plane, as before. A resolve item always builds there: Nucleus
  writes the conflicted tree into its clone and imports it against that
  tree (`git::import_tracked`), which the node routes do not do.
- Otherwise the candidates are the control plane (its report, with the
  tasks queued or running here counted as used session slots,
  `tasks::control_plane_report`) and every node that answers its capability
  read within 20 s and states this instance's kind; a node of the other
  kind counts as not answering and is never chosen. For each node, the
  tasks queued or running on it count as used slots when that is more than
  the sessions it reports (`tasks::tasks_on_node`), so two items of one tick
  do not both take a node's last slot. Nodes the item was moved away from
  are left out (`meta` key `nodeavoid:<item>`).
- `node::placement::place` picks by `[[work.repos]] requires` (new setting,
  requirement keys as `--requires` takes them, checked at load): the most
  free session slots, then RAM, then load per CPU, then the name. A further
  turn of an item keeps the node that holds its clone while that node still
  fits, and continues in that clone.
- **When nothing fits** (every candidate lacks a requirement or is full),
  the item stays ready and is placed again at the next tick. Nothing is
  forced onto a full machine.
- `max_parallel_items` and `[tasks] max_concurrent` still bound the
  builders a run starts per tick.

### A builder on a node

1. The builder task is created with no folder and pinned to the node; its
   host is recorded at once (`tasks::set_queued_remote`), so the signer can
   bind the clone requests to it.
2. The clone is made on the node with `bundle::put_clone` (the base bundle,
   for a dependent item the integration commit), within 540 s, below the
   item claim's stale age; the queued task is marked alive every 30 s
   meanwhile (the task sweep interrupts a queued task without a heartbeat
   after 180 s). Every node clone is recorded in `meta`
   (`nodeclone:<run>:<item>:<clone id>`: node, folder, base, builder task).
3. The task gets the node's folder as its working folder; the task worker
   places it on that node only (P4's remote working folder) and the node
   accepts the session only at exactly that prepared clone (P4 fix round).
4. Collection: the node imports the clone (`git::import` there) and the
   control plane verifies the returned bundle with
   `bundle::verify_and_install` and the shared tree rules
   (`git::check_tree_rules`) before any object enters the mirror, with a
   compare-and-swap on the item ref from its current value. Unchanged from
   P4.
5. (Changed in the fix round, H1: the node checks a fresh checkout of the
   collected commit.) The build check runs on the node in the item's clone, with the node's own
   build command (P4's run route; the window below covers it). **This
   differs from the local check**, which P9 moved into a fresh checkout of
   the imported commit: on a node the check runs in the builder's clone,
   where files the import did not take (ignored files) are present. A fresh
   checkout on the node would need a reserve and prepare after the builder
   finished, which the signer rule does not allow.
6. After the item is joined, its node clone is deleted
   (`remote::drop_finished`, each tick in building); so is an earlier clone
   of an item that moved elsewhere.

### A node that fails

Every node call has a time limit (capability read 20 s, clone 540 s,
collection 1 800 s, build check its limit plus 120 s, deletion 120 s, and
the client's own per-call limits). A builder task whose node stops
answering ends (the task worker gives up after two minutes without an
answer). A failed collection or build check on a node counts as an ended
turn. In each case the node is added to the item's avoided nodes and the
item takes one more attempt by the P5 rule (`MAX_ITEM_ATTEMPTS`) on another
node or on the control plane, in a fresh clone; with no attempt left it
fails and blocks the run. A failure to make the clone avoids the node too
and leaves the item ready.

### Clean-up

The run-level clean-up of a finished run (P7 fix round) deletes every
recorded node clone (`remote::drop_all`); a clone on a node is never removed
on the control plane by its path. A record goes only when the node confirms
the deletion (or answers that the clone does not exist). A node that does
not answer keeps its records; the pass counts each as left over, so the run
is not marked done, and after the clean-up's last pass (30) the run shows
"clean-up incomplete" with the clones named. The signer signs a delete for
7 days after the builder finished; after that a clone left on a node that
was down is removed only by hand on that node (`DELETE /v1/clones/<id>`
needs a signature) or with the node's records folder.

### The signer rule

`node::signer::decide_clone` (the broker reads origin, kind and the finish
time from the task database as well). A clone route is signed only when all
of these hold:

- the request names a task; the task exists, has origin `pipeline` and kind
  `work-build` (a builder; no other task kind uses clone routes in this
  version), and is placed on the request's target node;
- reserve, bundle upload and prepare: the task is queued or running;
- collect, the result fetch, the run (its body must be a build run; a tests
  run is refused) and the run's status: the task is queued or running, or
  finished as `done` within the collect window;
- delete: the task is queued or running, or finished in any state within 7
  days (`CLONE_DELETE_WINDOW`);
- a task that finished in any state other than `done` gets only delete.

The collect window is `signer::clone_collect_window`: 2 hours
(`CLONE_COLLECT_WINDOW_MIN`), or the configured build-check limit (`[work]
test_timeout_minutes`) plus 30 minutes when that is longer, read by the
broker from its settings at start. Everything else is refused as before;
the session routes keep their own rule (`decide`).

**Residual** (updated in "Package P8, fix round"). A process of the workspace user on the control plane that can
reach the signer's socket can have these routes signed for a pipeline
builder task that is live at that moment. It can then put content of its
choice into that task's clone on the node (by uploading a bundle of its own
during reserve and prepare) and start the repository's configured build
command there, which runs code of its choice on the node as the node's
workspace user. What limits it: the command text comes from the node's own
settings, never from the request; the clone and its session stay inside
the node's clone folders (P4 fix round); what such a clone yields enters
the control plane's mirror only after the same checks as a local import
(`bundle::verify_and_install`, `git::check_tree_rules`); and every publish
waits for the gates (P9). The protection against a manipulated session
reaching the socket is the session sandbox, as for the ADR-047 residual.

### Not on nodes in this version

The run's tests and its review still run on the control plane: they are
code steps without a task the signer rule could bind to (and the review's
folder needs a file Nucleus writes, which the node routes cannot). They load
the control plane in this version. The package that creates test or review
tasks on a node adds their routes to the signer rule, with its own review.

### Tests

- `node::signer::tests`: clone routes parse strictly; each route for each
  builder state (queued, running, done within and after the window,
  failed, cancelled, interrupted within and after 7 days); the task
  conditions (no task, unknown task, origin, kind, another node, no host);
  a tests run and a run with a command refused; the window follows a longer
  configured limit; the broker signs by the rule.
- `pipeline::remote::tests::placement_cases`: most free slots, a
  requirement, everything full, only the control plane fits, an avoided
  node, the node that holds the clone, a full preferred node, no node
  answering.
- `pipeline::tests::remote` (two in-process daemons of a test instance):
  a two-item run builds one item on each node at the same time and its
  joined tree equals the tree of the same run built on the control plane;
  the node clones are deleted after the join; the builder task rows satisfy
  the signer rule; no gh start. A node that stops during an item: the
  collection fails, the item moves to the other node with one more attempt,
  and the stopped node's clone stays recorded. A cancelled run's clean-up
  deletes the clone on the answering node and keeps the other as left over.
  A node of the other instance kind is never chosen.

### Decided beyond the plan and the ruling

- Placement and the node side live in a new file `pipeline/remote.rs`
  (the plan named `run.rs`), to keep `run.rs` small for the publishing
  package built at the same time.
- New: `[[work.repos]] requires`; `pipeline::Ctx::nodes`;
  `tasks::control_plane_report`, `tasks_on_node`, `set_queued_remote`,
  `touch_queued`; `store::start_item` takes the host;
  `store::meta_with_prefix`, `delete_meta`.
- Resolve items build on the control plane only.
- The build check on a node runs in the builder's clone (see above).
- When nothing fits, the item waits; it is not built on a full control
  plane.


## Package P8, fix round

Review of 3842f3c7: 1 high, 5 medium, 6 low. Every finding was confirmed
against the code; none was wrong. Each high and medium finding has a test
that was run once with its fix turned off and failed there (the M2 test
first passed that way; it now names the node `node404`, so every error text
about it holds "404", and fails without the fix).

- **H1 (the build check ran in the builder's clone).** The node's run route
  with kind `build` (`node::clones::run_start`, `build_checkout`) refuses a
  clone with no collected commit; otherwise it makes a fresh checkout of
  the collected commit (the node mirror's `git::item_ref` of the clone,
  set by the collect) in `<root>/<owner>__<name>/check-<id>`, a folder
  under the clone root it creates and removes, and runs the configured
  command there. `CloneRan::commit` names that commit; the control plane
  requires it to equal the item's `head_sha` (`remote::build_check`). The
  builder's clone is never where the check runs. The command is still
  started by `git::run_command` at that one call site. Test (the review's
  probe): the builder writes `.gitignore` with `*.local`, `needed.local`
  and a tracked file; the build command is `test -f needed.local`; on the
  nodes and on the control plane both items fail the check and take a
  second turn (`a_file_the_commit_lacks_fails_the_build_check_on_a_node_as_locally`).
- **M1 (clone not bound to the task).** `node::clone_id_for_task` derives a
  clone's id from its task's id: the first 32 hex characters of SHA-256
  over `nucleus-node-clone-v1\n<task id>`. The reserve names the task
  (`CloneCreate::task_id`); the node names the clone by that function and
  refuses a second clone for the same task; `bundle::put_clone` refuses an
  answer with another id. The signer (`decide_clone`) signs a clone route
  only when the route's clone id equals the id derived from the named task,
  and a reserve only when its body names that task. So each builder task
  has its own clone, and a further turn of an item on a node gets a fresh
  clone from the item's base (before, it continued in the earlier turn's
  clone). Tests: `node::signer::tests::the_clone_rule_checks_the_task`
  (another task's clone, a reserve for another task),
  `a_task_gets_one_clone_named_from_its_id`.
- **M2 ("404" as text).** `NodeClient::call` returns a typed
  `node::client::NodeAnswered` (node, status, message) for every error
  answer; `delete_clone` returns `Deleted` on 204 and `Absent` only on a
  404 whose message is the node's "no such clone"; every other answer or
  failure is an error. `remote::drop_one` forgets a record only on
  `Deleted` or `Absent`. Test: `an_unanswered_delete_keeps_the_record_whatever_its_text`.
- **M3 (an item waits forever).** `[work] placement_wait_minutes` (default
  30): the first tick an item cannot be placed records the time
  (`meta nodewait:<item>`); once the item has waited that long the run is
  blocked with "item N waited M minutes and no machine can take it: <the
  placement reason>" (which names the requirement or the missing build
  command), one blocked notice like any other; the operator's retry returns
  the run to building with a new waiting period. A placement clears the
  record. Test: `an_item_no_machine_takes_blocks_the_run_with_the_reason`.
- **M4 (a node without the build command).** A node's capability report
  carries `work_builds`: each repository of its own `[[work.repos]]` with
  a build command, by the command's digest (`node::command_digest`).
  Placement takes a node only when it holds the control plane's build
  command for the item's repository (the same digest); the wait reason
  names the nodes that lack it. Test: `a_node_without_the_build_command_is_not_chosen`
  (a node with no entry and a node with another command are not chosen).
- **M5 (a down node costs every tick).** `remote::node_call` wraps the
  capability reads and the deletions: a node whose call timed out or
  failed in transport is not asked again for a back-off that starts at 60
  s and doubles up to 30 minutes (`meta nodedown:<node>`; any answer of the
  node ends it), and one tick spends at most `TICK_NODE_BUDGET` (60 s)
  waiting for those calls; a call after that is skipped for the tick.
  Moved clones on such a node are left to the next pass. Test:
  `a_down_node_is_backed_off_and_a_tick_bounds_its_node_calls`.
- **L1.** Collect, fetch, the build run and its status are signed only while
  the builder runs or in the window after `done`; a queued builder only
  reserves, uploads, prepares (and may delete). Test: the signer's state
  table.
- **L2.** `nucleus tasks start` refuses origin `pipeline` and every
  `work-*` kind for every caller (`cmd::tasks::refuse_pipeline_task`).
  Test: `the_cli_refuses_pipeline_tasks`.
- **L3.** The clone's record is written before the reserve (the id is
  known from the task), with an empty folder until the prepare answers; a
  preparation cut off by its time limit leaves a record, so the clone is
  deleted. `drop_one` deletes by clone id and does not need the folder.
- **L4.** The tick visits every run with a node clone whose deletion the
  signer still signs (builder not finished, or finished at most 7 days ago,
  `remote::runs_with_node_clones`); a clean-up that ended incomplete keeps
  deleting the clones left on nodes and notes once when they are gone.
  The "incomplete" note names each clone with its node and folder. Test:
  `node_clones_left_by_an_incomplete_clean_up_are_deleted_later` (the pass
  counts the node clones, the 30th pass ends incomplete naming them, the
  restarted nodes' clones are deleted at the next tick).
- **L5.** The node's command must be the control plane's (M4's digest). A
  node with no free run slot (503) is "not now": the check's claim is
  released and the check runs at a later tick, without using an attempt or
  avoiding the node (`remote::NodeBusy`).
- **L6.** Added: `set_queued_remote_needs_the_pin_and_a_queued_task`, the
  M2, L4 and H1 tests above. The flaky oversized-body test
  (`every_clone_route_checks_the_caller_before_the_body`) sends again when
  the daemon closed the connection before the client read its 401.

### The residual, updated

A process of the workspace user on the control plane that can reach the
signer's socket can have the clone routes signed only for the clone of a
pipeline builder task that is live at that moment (or, for collect and the
build run, done within the collect window; for delete, finished within 7
days), on that task's node: it can put content of its choice into that one
clone and start the repository's configured build command on it, which
runs code of its choice on the node as the node's workspace user. It cannot
touch another task's clone. It can create a pipeline builder task only by
writing the task database directly (the tasks CLI refuses pipeline tasks),
which ADR-033 records as outside what the checks prevent. The limits named
in "Package P8" (command text from the node's settings, clones inside the
clone roots, the import checks before the mirror, the gates before any
publish) and the session sandbox as the protection against a manipulated
session reaching the socket are unchanged.
## Package: sandboxed commands

Review P9-01 showed that the build check and the test run execute code a
builder agent wrote, as the operator's user, with that user's whole reach:
such code wrote the review and secrets rows in work.db. They now run
inside the operating system's sandbox (`core/src/sandbox/command.rs`,
called by `git::run_command`, so by the build check, the run's tests, the
issue path's tests and the node's run route).

### Mechanism per platform

- **macOS**: Seatbelt through `/usr/bin/sandbox-exec -p <profile> -D
  key=value … /bin/sh -c <command>`, the facility the session sandbox
  uses. `sandbox-exec(1)` (macOS 27.2): "-p profile-string Specify the
  profile to be used on the command line", "-D key=value Set the profile
  parameter key to value". The tool is marked deprecated by Apple; it is the
  same facility Claude Code's sandbox uses on this Mac. The profile
  (`seatbelt_profile`) starts with `(deny default)` and allows: fork and
  exec; signals only to the same sandbox (`(allow signal (target
  same-sandbox))`); reading the system folders (`/usr`, `/bin`, `/sbin`,
  `/System`, `/Library` without `/Library/Keychains`, `/private/etc`,
  `/dev`, `/opt/homebrew`, `/usr/local`, the time-zone data) and each listed
  path; reading and writing the checkout and the private folder; the
  network only with `(allow network*)` when the repository allows it.
  Apple publishes no reference for the profile language; every rule was
  verified on this Mac by the tests below.
- **Linux**: bubblewrap (`bwrap`), the tool `nucleus sandbox doctor` checks.
  Options, from bubblewrap's manual (bwrap(1), read on manpages.debian.org
  and manpath.be): `--unshare-all` (new namespaces, network included;
  `--share-net` "retains the network namespace" and is added only when the
  repository allows the network), `--die-with-parent` (the sandbox's
  processes get SIGKILL when bwrap's parent dies, `PR_SET_PDEATHSIG`),
  `--new-session` (`setsid`), `--ro-bind`/`--ro-bind-try` of the system
  folders and listed paths, `--bind` of the checkout and the private
  folder, `--proc /proc`, `--dev /dev`, `--chdir`. bubblewrap is not
  installed on this Mac and no Linux machine was used: the Linux path is
  built from the manual and not run.

### Properties

| Property | macOS (Seatbelt) | Linux (bubblewrap) |
|---|---|---|
| Writes only the checkout and a private `tmp`/`cache` folder (removed afterwards) | holds, tested | from the manual, not run |
| Reads only system folders and the listed toolchain paths; nothing else of the home folder | holds, tested | from the manual, not run |
| Workspace root, Claude folders, private skills, mirrors, other clones and checkouts, ssh/git/gh material, keychains, the signer's and broker's sockets, the node daemon's configuration: never readable | holds (default deny), tested for the workspace and the home folder; a setting that would list one is refused at load | the same paths are not bound |
| Network off by default, on by the setting | holds, tested with a local listener | `--unshare-all`, `--share-net`; not run |
| Unix sockets outside unreachable | holds, tested | outside paths not bound, separate network namespace; not run |
| Cannot signal processes outside | holds, tested | PID namespace; not run |
| Cannot outlive the sandbox | **does not hold**: Seatbelt has no process namespace; a process that leaves the process group (`setsid`) keeps running after the command, still inside the sandbox (it can write only the checkout and the private folder, which are removed); the run's clean-up kills processes whose working folder is a run folder | PID namespace with `--die-with-parent`; not run |
| P6 environment rule | holds (`env_clear`, the default list plus `env_pass`, `TMPDIR` and `XDG_CACHE_HOME` set to the private folder) | the same environment is passed to bwrap |

### "Ran sandboxed", fail closed

Before every command the same sandbox runs a probe that tries to create a
file outside the allowed folders; only when that write is refused and the
shell started does the command run sandboxed, and only that code sets
`CommandRun::sandboxed`, which the build check and the tests store
(`items.build_sandboxed`, `runs.tests_sandboxed`). When no sandbox can be
set up: with `[[work.repos]] allow_unsandboxed_commands = true` the command
runs unsandboxed (a branch or draft pull request only; a merge by code needs
every command recorded as sandboxed); otherwise it does not start and the
item fails, or the run is blocked in testing, with `sandbox-unavailable:
…`. The node's run route uses the same wrapper with its default policy
(this package changed only that call site).

### Settings

`[[work.repos]] sandbox_read_paths` (toolchain folders, absolute or `~/`;
an entry that is or contains the workspace root, the clones folder, the home
folder, or that lies inside `~/.claude`, `~/.ssh`, `~/.gitconfig`,
`~/.config/git`, `~/.config/gh`, `~/.config/nucleus`, `~/.gnupg`,
`~/.netrc`, `~/Library/Keychains` and similar is refused at load),
`sandbox_network` (default false), `allow_unsandboxed_commands` (default
false). `nucleus sandbox doctor` reports `command-sandbox`: whether a
command sandbox can be set up and applies on the machine.

### What a command with network and readable paths can send out

A command with `sandbox_network = true` can send anything it can read to
any host: the checkout (the run's code), its environment (the default list
plus `env_pass`) and the listed toolchain paths. That is why the read view
is default-deny: with the network on, every readable file is something the
command can publish, so nothing of the operator's home, workspace or
credentials is readable.

### Rebase onto P8 (luifon/swarm-node-clones, 543fdc36)

This package was replayed on P8 and its fix round. On a node the build check
runs in the fresh checkout of the collected commit (P8's fix) and the
command starts there inside the same sandbox wrapper: one call site in the
node's run route. The node's typed answer (`CloneRan.sandboxed`) carries
whether its own wrapper started the sandbox and saw it apply; the primary
records that value as the node's statement (`remote::build_check`): it
cannot observe a node's sandbox itself.

### Residuals

- macOS: a process can outlive the command (above), inside the sandbox.
- A node's "ran sandboxed" is the node's statement.
- The probe shows the sandbox applies to a write outside; it does not prove
  every rule of the profile.
- Mach services on macOS are denied by the profile's default; a toolchain
  that needs one fails rather than being allowed it.
- Linux: not run on a Linux machine in this package.

### Tests

`sandbox::command::tests` (6): the checkout, the cache and a listed path
are reachable and work.db, the settings, the home folder, another folder
and an unlisted toolchain are not; no unix socket outside, no signal
outside, no process left behind; the network refused by default and allowed
by the setting; without a sandbox the command runs only when allowed and is
not recorded as sandboxed; the doctor line; refused read paths. In
`pipeline/tests/run.rs`: the review's P9-01 reproduction (test code tries to
write the review and secrets rows: nothing is written and the run waits for
a real reviewer) and the fail-closed build check. Tests that need the
sandbox tool are skipped with a stated reason where it is absent; on this
Mac they run.

### Rebase onto 7a11b69b (P10 and the P9 fix round)

- **The run's lock.** P8's dispatch, collection, build check and clean-up
  run only inside the tick's step of a run, which holds that run's lock
  (`try_lock(run_lock_name(id))`), the same lock P10's publishing step runs
  under; the runs the tick visits for node clones (`runs_with_node_clones`)
  are stepped under it too. P8 does not touch the publishing step.
- **"Ran sandboxed" (P9-01).** Superseded by the package "sandboxed
  commands" and its fix round (review S-11): a node runs its build check in
  its own sandbox, and the control plane records the node's statement
  (`CloneRan::sandboxed`) as the item's `build_sandboxed`; the control plane
  cannot observe the node's sandbox, so a merge by code can rest on that
  statement alone. The two-node acceptance test expects the node's
  statement.
- **Files written into a clone or checkout on a node.** None: the node
  makes clones and the build checkout with `git::prepare_clone_at` (a git
  clone into a new folder), and writes its bundle and record files only into
  its records folder (`create_new`, `O_NOFOLLOW`), outside every root. The
  P9 rule (no-follow, create-only, a committed name blocks) has no node
  write to apply to.
- **Live folders on a node.** `nucleus node serve` registers its workspace
  root, its generation folder and its `[[work.repos]] live_paths`
  (`work::pipeline::register_live_folders`) before it serves, so every git
  start of the clone routes (all through the guarded `git::git_command`)
  refuses a folder inside one with `live-folder: …`. Test:
  `a_node_runs_no_git_inside_a_live_folder`.
- **Builder runner.** A collected item on a node gets `builder_runner` from
  its task like a local one (the collection's shared record step).

## Package P10, fix round

Review of d0ce03c9: 8 high, each reproduced by the review. Each finding was
confirmed against the code; each has a test that failed on the unfixed code.

- **P10-01 (a cancel between the read and the push).** The cancel of a run
  on the run state machine takes the run's lock, the one the tick's steps
  hold (it waits up to a minute, else refuses with "cancel it again"). Every
  push needs `store::claim_push_intent` to succeed: a compare-and-set that
  stores the intent only while the run is in publishing, the commit is its
  integration commit, the stored test result (`passed` or `not_run`) and the
  secrets result (`clean`) are about that commit, and no intent is
  outstanding. When it fails the step stops and nothing is pushed. Test:
  `a_cancelled_snapshot_is_never_pushed`.
- **P10-02 (a scratch remote that is a pointer).** A test instance's scratch
  remote is accepted only when git's own answers place it: `git -C <remote>
  rev-parse --path-format=absolute --git-dir --git-common-dir` gives the same
  folder, strictly inside the workspace root (links resolved); no
  `commondir`, no linked worktrees, no `objects/info/alternates`, no
  `include`/`includeIf` (`git config --local --get-regexp ^include`), no
  symbolic ref below `refs/heads`. Checked at the instance check, when the
  pipeline context is built, and in the guarded start immediately before
  every command that names the remote (`tools::verify_local_remote`). The
  backup's scratch repository keeps the path rule (it is not a git
  repository). Test: `a_scratch_remote_must_be_the_repository_it_names`.
- **P10-03 (multi-line migrations).** A changed `.rs` file (from `diff
  --name-only -z`) forces branch when, at the base or at the integration
  commit, its whole text names the type by its path (`migrate::Migration`,
  or `Migration` inside a `migrate::{…}` import) or holds a struct value
  `Migration {` with any whitespace or line breaks before the brace;
  `[[work.repos]] migration_paths` (new, optional) lists folders that hold
  migrations; a file that cannot be read forces branch. Tests:
  `migration_definitions_across_lines`, `a_multiline_migration_forces_branch`.
- **P10-04 (installation inputs).** `allow_merge = true` with an empty
  `install_paths` is refused at load. The example for this repository lists
  `tools/**` (the job manifest, the unit and plist templates, the helpers
  that generate installation names), `chores/deploy/**` (the unit
  generator), `nucleus.toml.example` and `.env.example`. Test:
  `the_installation_inputs_of_this_repository_are_listed` walks every
  `tools/**/install*.sh`, the files they source (`.`/`source` with
  `$WORKSPACE_ROOT/` or `$SCRIPT_DIR/`) and every repository file named as
  `$WORKSPACE_ROOT/<path>`, and fails when one is not covered.
- **P10-05 (the guard's view of git's folders).** The guarded start computes
  what git would use (git(1)): the working folder; `--git-dir=` and
  `--work-tree=` (relative paths resolved against the working folder);
  `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`,
  `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES` set by the
  caller (inherited `GIT_*` are removed before, asserted by the test); a
  `.git` file's `gitdir:` and that folder's `commondir`; the destination of
  `clone` and `init`. `-C` and the separate forms `--git-dir <p>`,
  `--work-tree <p>` are refused (work does not use them). Test:
  `the_guard_sees_every_way_into_a_live_folder`.
- **P10-06 (a live link changed after start).** The configured live paths
  are kept as given and resolved again at every check, with every target
  each was seen to resolve to; a candidate is inside a live folder by path
  prefix or by device and inode of it or one of its parents. Test:
  `a_live_link_changed_after_start_is_resolved_again`.
- **P10-07 (a merge after a stop, then another commit).** The intent stores
  the commit and its target (the remote URL and the full ref,
  `runs.push_target`, migration 24). Before any decision, an outstanding
  intent is settled: the run branch holding the commit records the push; the
  default branch, after a fetch, with the commit as its tip or an ancestor of
  its tip records the merge with that commit (a later commit is left alone);
  the target at its earlier value clears the intent; anything else blocks
  the run as `publication-uncertain` and nothing is replayed. Test:
  `an_outstanding_merge_intent_is_settled_before_any_rejoin`.
- **P10-08 (symbolic refs at the remote).** Every push is `push_checked`:
  for a local remote, `git -C <remote> symbolic-ref -q refs/heads/<branch>`
  (git-symbolic-ref(1): "reads which branch head the given symbolic ref
  refers to"; `-q`: "Do not issue an error message if the <name> is not a
  symbolic ref but a detached HEAD; instead exit with non-zero status
  silently") refuses a symbolic target, dangling or not (`for-each-ref`
  omits a dangling one); for every remote the advertised branches (`git
  ls-remote <url> refs/heads/*`) are read immediately before and after the
  push: when another branch changed or the target does not hold the pushed
  commit, the run is blocked with `push-unverified` listing the refs, and
  nothing is retried. Test:
  `a_symbolic_target_or_an_unintended_ref_change_blocks_the_push`.

### What a client cannot verify on a network remote

- A symbolic ref on the server, dangling or not: git does not advertise a
  dangling one, and the push follows a symbolic ref on the receiving side.
- Server-side hooks and rules that write other refs or rewrite the pushed
  one: only their advertised result after the push is seen, and a change by
  another client in the same moment looks the same.
- Whether the lease compared the server's ref files: `--force-with-lease`
  compares the advertised value.
- What the server stores beyond the advertised branches (other ref
  namespaces, replication to mirrors, deploy triggers on push).

### Behaviour changes for a live instance

- The lowest git stays 2.45.0; nothing here needs a newer one.
- A repository with `allow_merge = true` must list `install_paths`.
- A change to a Rust file that defines or names a migration is never merged
  by code.
- A cancel of a run waits for its running step (up to a minute).

## Package P11: the issue pipeline on runs

One mechanism: an admitted issue (`admit_one`) creates a run in `queued` on
the run states, and the run takes the same steps as a run started from the
terminal (`run_states::step_run`). The issue pipeline's own path is gone.
After this package there is one representation of a run's progress: the run
state (`runs.stage`) and its items' states; the two-representation period of
the P2 section is over.

### Removed

- The old stage machine `core/src/work/stage.rs` (the enum with eval,
  refinement, implementation and pr, its events and `transition`), and the
  file. The plan-marker helpers (`split_plan`, `plan_label`,
  `replace_shown_plan`, …) moved to `planning.rs`; `Criteria` and
  `EvalResult` moved there too (the eval of a run created before migration
  25 is still shown as its history; wire names `WorkEvalCriteria`,
  `WorkEval` unchanged), and the eval escalation `decide` became
  `planning::risk_reasons`, which the auto-start rule reads.
- `step_eval`, `step_refinement`, `finish_refinement_turn`,
  `step_implementation`, the old `step_queued`, `step_pr`, the old
  `step_run`, `fail`, `block`, `block_because`, `tools_unchanged`,
  `start_task`, `commit_spec`, the old `cleanup`; `eval_brief`,
  `refinement_brief`, `implementation_brief`, `parse_eval`; the per-item
  push target `git::push` and `git::check_push_target`
  (`nucleus/item-<n>`).
- The store's old-path writers: `advance`, `advance_caused`, `advance_where`,
  `advance_if_hold`, `advance_if_plan`, `update`, `update_caused`,
  `record_turn` and `TurnRecord`; the bridge
  `follow_old_stage_for_one_item_run`, `item_state_for_old_stage`,
  `OldProgress`, `insert_first_item`, `split_item_set`; the test that listed
  the bridge's callers (its list was empty when it was removed with the
  function).
- The marker of two code paths: `runs.machine` (dropped by migration 25),
  `Run::machine`, `on_run_states`, `MACHINE_ISSUE_STAGES`,
  `MACHINE_RUN_STATES`, the `machine` field of the wire types `WorkItem` and
  `WorkListItem` (the dashboard's two branches on it are gone; lead text is
  literal for every run).
- `[work.texts]` keys of the removed stages: `refinement_opened`,
  `simple_started`, `plan_approved`, `plan_too_long`,
  `plan_too_long_stopped`, `wait_plan` (an operator setting with one of
  them is ignored: the texts table has defaults, no unknown-key refusal).
  `not_in_refinement`, `refinement_busy` and
  `reply_saved_not_in_refinement` are `not_in_planning`, `lead_busy` and
  `reply_saved_not_in_planning`, and the default texts say planning and
  the lead.

`core/src/work/store/items/tests.rs::the_old_issue_stages_are_gone_from_the_code`
searches the repository's Rust sources for these names, so a later change
cannot bring one back.

### The steps of an issue run

- **Queued.** `agent_source`: the issue read live (`live_gate`, unchanged)
  and the hidden-content check (`hold_check`, unchanged) before the clone;
  then the mirror and the lead's read-only clone. Only a goal the operator
  typed (`nucleus work start`, event source `terminal`) skips the check and
  is carried outside the fence; an issue, and an event a script emitted with
  `nucleus events emit --accept`, are checked and fenced, as the old path
  did.
- **Before every lead turn, every builder start and every resolve lead.**
  `agent_source` (live read, hidden-content check), the brief, then
  `source_unchanged` (the second live read, which must see the first one's
  revision: the authorization point) right before the task is created. The
  goal of an issue run is `briefs::Goal::Issue`: the bound title, body and
  collaborator comments inside the data fence, after the released note when
  the operator released hidden content; a typed goal is
  `Goal::Operator`, outside the fence.
- **The reviewer and the independent review of a merge.** `review_source`:
  the live read, and the bound title and body inside the fence without the
  comments. Reviewing and publishing cannot be held: the title and body
  cannot change under a run (a change makes it stale), and their check ran
  before every earlier agent start.
- **Publishing.** The first live read at the start (`first_read!`), then
  `source_unchanged` right before the push (branch and merge), before the
  pull request (after the lookup) and before the issue comment (after the
  comment lookup). The draft-PR path posts the code-owned comment
  (`post_issue_comment`, the old marker `nucleus-work:item-<n>:comment:<op>`
  and the legacy prefix) and moves to `in_review` with the comment recorded
  in the same state change; a run with no reply channel records `skipped`.
  The PR text scan reads the issue's raw title as well.
- **Source changes.** Before every step of a run that is not in review or
  finished, the stored event is checked (`stored_source_moved`): closed,
  label removed or text changed stop the run (closed, cancelled, stale) in
  any state before publishing, and cancel its current task. In publishing
  the change blocks the run (`source-changed: …; nothing more is published`)
  instead: the run table allows source stops only before publishing. A
  blocked run is then stopped by the stored event as before.
- **In review.** `step_in_review` on the run states: the pull request is
  read at the poll interval and settled (merged, not_merged, reopened), by
  `runs.branch`, so a pull request opened on `nucleus/item-<n>` before this
  package is read and settled as before. A `not_merged` run is read for
  `NOT_MERGED_WATCH_DAYS` after it closed.
- **A lead turn that ended without an answer** fails the run in planning at
  once (as a failed eval or refinement worker failed its stage); a retry
  starts the next turn, which reads the same messages. Before, the run
  states counted it as a step error that the next successful start reset, so
  a lead that kept crashing never stopped.
- **Text plans.** A plan version without plan data (written by the
  refinement agent before migration 25) can be approved: it makes a run of
  one item, result mode draft pull request, level hard, whose goal is the
  plan's text whole (`run_states::text_plan`); it is never approved by code.

### Rules kept, each with a test

| Rule | Test |
|---|---|
| Issue text reaches a session only inside the data fence (lead, builder, resolve, review, merge review) | `briefs::tests::an_issue_goal_stays_inside_the_data_fence_in_every_brief`, `pipeline::tests::an_issue_title_reaches_workers_only_inside_the_fence`, the acceptance test |
| The hidden-content check before the clone, before the lead's first turn and every later turn, before each builder; a hold stops the run before any agent runs; a release continues | `an_issue_with_an_html_comment_is_held_before_any_task_starts`, `a_new_comment_with_hidden_content_holds_a_run_in_planning`, `a_hidden_comment_holds_the_run_before_its_builder_starts`, `a_release_continues_to_planning_and_the_brief_says_so` |
| The live read before every write, the last read is the authorization point | `the_live_issue_is_read_before_each_lead_turn`, `the_live_issue_is_read_before_a_builder_starts`, `the_live_issue_is_read_before_push_and_a_failed_read_never_pushes`, `a_change_during_the_scan_stops_the_pull_request`, `a_label_removed_after_the_push_stops_the_pull_request`, `the_comment_is_written_only_after_a_fresh_read_that_follows_the_lookup` |
| Ruling 5: a small plan is approved by code; everything else waits | `simple_issue_goes_from_work_to_a_draft_pr_and_the_pr_link_on_the_issue`, `complex_issue_is_refined_in_the_dm_until_the_operator_approves_the_latest_plan`, `a_simple_plan_with_a_risk_criterion_waits_for_the_operator`, `planning::tests::each_risk_criterion_holds_alone` |
| An issue run never ends in merge unless the repository allows it and every merge condition holds | `an_issue_run_merges_only_when_the_repository_and_every_condition_allow_it` |
| Open pull requests on `nucleus/item-<n>` are read and settled | `an_open_pull_request_of_an_item_branch_is_still_settled` |

### Migration 25

One `BEGIN IMMEDIATE` transaction (`store/v25.rs`), for every run with
`machine = 'issue_stages'`, by the stage it is in, or the stage a failed,
blocked or held run stopped or was held in:

| Old stage | Run state | Its item |
|---|---|---|
| queued | queued | removed (no item exists before an approved plan) |
| eval | planning; the eval task is cancelled | removed |
| refinement | planning; plan versions kept; a running turn is cancelled, the messages it read are unread again | removed |
| implementation | building | kept: building with its task, or ready |
| pr, pull request open | in_review (the comment step is not repeated; the transition says so) | kept, joined |
| pr, no pull request | building; the integration commit cleared | built (its imported commit): joined again, then tests, review and publication on `nucleus/run-<n>` |
| in_review, not_merged, merged, closed, cancelled, stale | unchanged | kept |

A run that failed or was blocked while held is held again (a retry never
passes a hold); a run blocked in `queued` becomes failed in `queued` (a
blocked run resumes only in planning or later); a failed or blocked run
whose pull request is open becomes `in_review`. An unknown stage fails the
migration and changes nothing. The unique index of one open run per event
is created again with `finished` among the closed states. `runs.machine`
is dropped.

**A task alive at migration time.** An eval task or a refinement turn
(the run's `current_task_id` in those stages, a claim included) is written
to the new table `migrated_tasks`; the next tick cancels it
(`pipeline::cancel_migrated_tasks`, which follows a claim to the tasks
created under it) and records `cancelled_at`, once. Its result is never
read. An implementation task is not cancelled: it stays the item's builder
task (migration 17 put it there), and when it ends the run driver collects
its clone's work as that builder's turn, then builds, joins, tests, reviews
and publishes it.

Tests: `store::items::tests::every_old_stage_reaches_the_run_states_at_migration_25`
(a database with runs in every old stage, held, blocked, failed, in review,
not merged and stale ones included, with tasks, plan versions, a
confirmation and a notice; every row checked; counts of messages, plan
versions, confirmations and task records unchanged; run again after a lost
version row: nothing changes), `migration_25_is_one_transaction`,
`the_v25_targets_cover_every_old_stage`,
`pipeline::tests::a_task_running_at_migration_25_is_cancelled_by_the_next_tick`.
The migration-17 tests now stop at version 17.

### Names that remain

| Name | Why |
|---|---|
| Branch `nucleus/item-<n>` (`runs.branch` of runs published before P11) | the branches of pull requests open on GitHub; the poll reads them by `runs.branch` |
| Comment marker `nucleus-work:item-<n>:comment:<op>` and the legacy `nucleus-intake:` prefix | they find comments already posted on GitHub; a retry must not post twice |
| Lock file `memory/work-locks/item-<n>` (`run_lock_name`) | a process of the build before P11 that is in a tick during the upgrade takes the same file, so the two never step one run at once; that build cannot read the migrated database (its queries name `runs.machine`), so the name can change in a later package |
| Mirror refs `refs/nucleus/item-<n>`, clone folders `item-<n>` | the imported commits of migrated runs live under them (a run joined again reads its built item's commit there); the lead's clone path keeps its name |
| `runs.eval_json`, `runs.classification`, the wire `eval` field (`WorkEval`) | the history of runs created before migration 25; nothing writes them |
| The `[work] min_confidence` setting | the auto-start rule reads it (ruling Q5) |
| Wire and text names "item" (`WorkItem`, `/work?item=<n>`, `[work.texts]`, the CLI) | P12 and P13, as the P1 table says |
| The dashboard's canvas rendering of agent replies (`ItemThread`, `CanvasBlock`) | no agent reply reaches it any more (lead text is literal for every run); the run page is package P12 |

### Decisions beyond the plan and the rulings

- The plan maps `pr` to `publishing`. The P9 gates need a review of the
  integration commit, which a run of the old `pr` stage never had, and its
  imported commit is not under the run's integration ref; such a run in
  publishing would block at once. It goes to building with its item
  `built`, so the run driver joins it, tests it, reviews it and publishes it
  on `nucleus/run-<n>`; a `pr` run whose pull request is open goes to
  `in_review`.
- The plan's migration number (v18) is taken; the migration is 25.
- `eval`, `refinement` and `queued` runs lose their synthetic item (no item
  exists in planning on the run states, and approving inserts the items).
- A source change found in publishing blocks the run instead of stopping it
  (the run table allows source stops only before publishing); a blocked run
  is then stopped by the stored event, as before.
- The reviewer's brief carries the issue's title and body inside the fence,
  without the comments, and the reviewing and publishing states are not
  holdable (see above).
- A crashed lead turn fails the run at once (see above).
- The PR body scan reads the issue's raw title too (the old `step_pr` did;
  P10's path did not).
- In publishing the push now precedes the pull request text scan: a title
  the guard refuses leaves the branch pushed and no pull request, where the
  old `step_pr` scanned before the push. The branch holds only code; no
  issue text is published.

### Behaviour changes for a live instance

- work.db moves to version 25 on the first start; a process of the build
  before cannot read it (it names `runs.machine`).
- Every in-flight issue run continues on the run states as the table says;
  an eval or refinement task running at the upgrade is cancelled and its
  reply is not read; the lead's first turn reads the messages instead.
- An issue run now has a lead, builders and a reviewer, runs the tests in
  the sandbox (the sandboxed-commands package), and publishes on
  `nucleus/run-<n>`.
- `[work.texts]` overrides of the removed or renamed keys are ignored.

## Package: sandboxed commands, Linux corrections

The first run of the Linux half on a real machine (kernel 7.2, bubblewrap
0.11.2, unprivileged user namespaces available) found that the probe
refused every repository command there: bubblewrap's root is a tmpfs, and
the probe's "outside" file was created on it (no file reached the host), so
the code concluded that the sandbox did not apply.

### Changes

- **The root is read-only.** `--remount-ro /` after the last `--bind` and
  before `--chdir` (bwrap(1): "--remount-ro DEST  Remount the path DEST as
  readonly. It works only on the specified mount point, without changing
  any other mount point under the specified path"). The checkout, the
  private folder and the extra binds are their own mount points and stay
  writable. Test (every platform, the command line as text):
  `the_bubblewrap_line_makes_the_root_read_only_after_the_last_bind`; Linux:
  `linux_the_root_is_read_only_and_the_binds_writable`.
- **The probe tests what it claims on both platforms.** Inside the sandbox
  it writes two host paths outside every allowed folder: one next to the
  private folder (on Linux its parent is a folder bubblewrap makes for the
  bind) and one in a host folder the probe makes and does not bind. The
  command must refuse both, and afterwards neither may exist on the host,
  checked from outside. A file on the host and a write that succeeded
  inside give separate reasons.
- **The home-folder test reads a planted file.** The test plants a
  temporary file in the real home folder (removed when the test ends) and
  expects reading it to fail; on Linux `ls "$HOME"` succeeds because the
  home folder exists inside as the skeleton of the binds and shows nothing
  of the real folder.
- **Abstract unix sockets with the network on (Linux).** No bubblewrap
  option closes them: they belong to the network namespace that
  `--share-net` keeps (bwrap(1): "Retain the network namespace"). With
  `sandbox_network = true` a command can connect to the host's abstract
  sockets. Stated here, next to the setting in `nucleus.toml.example`, and
  by `nucleus sandbox doctor` (`command-sandbox-network`, a warning naming
  every repository with the setting on, on Linux). Which services listen on
  abstract sockets on a typical machine: not determined (not verified on a
  Linux machine from here). With the network off they are unreachable.
- **`/etc` (decision).** The package's properties say a command reads the
  system paths; `/etc` holds host-specific material (service settings,
  keys readable by the user) that a build does not need. On Linux `/etc` is
  no longer bound whole: only the files and folders a build reads are bound
  read-only (`sandbox::command::ETC_READ`: user and group names, name
  service and resolver settings, the hosts file, the CA certificates of the
  common distributions, the time zone, the dynamic linker's cache and
  settings, Debian's `alternatives` links, the release file, `mime.types`),
  each only when it exists. On macOS the profile still reads `/private/etc`
  whole (residual; the macOS fix round is separate). Linux test:
  `linux_etc_shows_only_what_a_build_reads`.
- **`--disable-userns`.** Added, with `--unshare-user` asked for, not
  tried (bwrap(1), quoted by the run's report: "Prevent the process in the
  sandbox from creating further user namespaces, so that it cannot
  rearrange the filesystem namespace or do other more complex namespace
  modification"). The option exists since bubblewrap 0.8.0; the machine
  has 0.11.2. The code requires no version: a bubblewrap without the option
  or without user namespaces fails the probe, and the command does not run
  (fail closed); the doctor's fix text names both causes.
- **The doctor's fix text.** With no tool it names the package to install;
  with bubblewrap installed and a failed probe it names the user-namespace
  settings, the version and a command line that shows bubblewrap's error.
- **The P9-01 regression asserts that the command ran.** The test command
  prints a marker, runs the attack and prints sqlite3's exit status; the
  test requires the run's tests to be recorded as sandboxed, the marker in
  the output, and a non-zero exit of a started sqlite3 (not 127), besides
  no row written.

### Linux properties: verified by a run, or written from the manual

| Property | Status |
|---|---|
| Probe refused with `--remount-ro /`; checkout and private folder writable; root and bind parents not | verified by a run (the report's `fixed` mode, the same line by hand) |
| Host files outside the binds unreadable (a planted home file, a fake work.db, an unlisted toolchain) | verified by a run |
| A path unix socket outside unreachable; abstract socket unreachable with the network off, reachable with it on | verified by a run |
| Signals to outside processes refused; no process left behind (PID namespace) | verified by a run |
| Network off by default, on with the setting | verified by a run |
| `--disable-userns` with `--unshare-user` | written from the manual |
| `/etc` bound file by file (`ETC_READ`); toolchains run with it | written from the manual and the distributions' file layouts; not run |
| The new probe (two host paths) on Linux | written; not run |

The Linux-only tests are compiled for Linux only and were not compiled or
run here (macOS). On the Linux machine:

```text
cargo test -p nucleus-core --lib -- sandbox::command work::pipeline::tests::run::test_code_cannot_write_the_gate_rows work::pipeline::tests::run::without_a_sandbox_the_build_check_fails_closed work::pipeline::tests::run::a_merge_needs_commands_recorded_as_sandboxed
```

(`sandbox::command` includes `linux_the_root_is_read_only_and_the_binds_writable`,
`linux_etc_shows_only_what_a_build_reads` and
`linux_abstract_sockets_are_closed_without_the_network`, which need
`python3` inside the sandbox.)

## Package: sandboxed commands, fix round

Review of 7a11b69b, 35a7ca08, 541e0bac and c93b807f: 4 high, 7 medium,
7 low. Each finding was confirmed against the code; each high and medium
one has a test that fails without its fix.

| Finding | Fix | Test (where it runs) |
|---|---|---|
| S-01 (high) network on reaches every unix socket | macOS: `(allow network*)` then `(deny network-outbound (remote unix-socket))`: internet connections only. Linux: a repository with the network on does not count as sandboxed (`Mechanism::counts_for_merge`), so it is never merged by code; the doctor and `nucleus.toml.example` say so | `with_the_network_on_no_unix_socket_outside_is_reachable` (every platform), `only_a_closed_linux_sandbox_counts_for_a_merge`, `linux_abstract_sockets_are_closed_without_the_network` (Linux) |
| S-02 (high) links inside a scratch remote's git folder | the whole git folder is walked without following links; the first link refuses; at the instance check, the context, and before every command that names the remote | `a_scratch_remote_must_be_the_repository_it_names` (the review's reproduction) |
| S-03 (high) default-deny view broke existing test commands | (a) developer tools are system paths: macOS `/Applications/Xcode.app` and `/private/var/db/xcode_select_link` (and `/Library/Developer/CommandLineTools` under `/Library`), with the metadata of the folders above them; Linux `/usr`. (b) `nucleus sandbox doctor` starts each program of each repository's build and test commands inside the sandbox (`--version` only) and names the folders to add. (c) the live changes below | `macos_the_developer_tools_compile_and_link` (macOS), `the_doctor_names_the_folder_a_program_needs` |
| S-04 (medium) process list and arguments readable | macOS: `(deny process-info*)`, `(allow process-info* (target self))`, and `sysctl-read` only for a named list (`hw.`, `kern.os`, `machdep.cpu.` prefixes and named values) | `macos_other_processes_are_not_listed` (macOS) |
| S-05 (high) launchd reachable | see "launchd" below: the macOS sandbox does not count for a merge | `macos_the_service_manager_query_fails_inside` (macOS), `only_a_closed_linux_sandbox_counts_for_a_merge` |
| S-06 (medium) leftovers reach later checkouts | every check and test checkout has a random part in its name (the private folder already had one), so no name is used twice; the clean-up matches the run's folder names as text (`<repo>/run-<r>-`) against every process's working folder and open files (`lsof -a -u <uid> -Fpn` names a removed folder; Linux `/proc/<pid>/cwd`, `/fd/*`, the marker), so removed folders are still found | `no_process_of_a_command_outlives_it` (the folder is removed before the clean-up) |
| S-07 (medium) letter case in read paths | compared by device and inode of the path and every folder above it, and without case on macOS; links resolved | `a_protected_folder_in_another_letter_case_or_through_a_link_is_refused` |
| S-08 (medium) bwrap from PATH | `/usr/bin/bwrap` or `/bin/bwrap` only, owned by root with no folder on its path writable by others, pinned by SHA-256 and checked before every start | `a_changed_sandbox_tool_is_never_started` |
| S-09 (medium) one repository's unsandboxed commands reach every run | while any repository allows unsandboxed commands, no repository is merged by code; the doctor (`command-sandbox-unsandboxed`) and `work show` (`merge by code: off — …`) say why | `another_repository_with_unsandboxed_commands_stops_every_merge`, `a_merge_needs_commands_recorded_as_sandboxed`, `cmd::work::tests::show_json_is_valid_json` |
| S-10 (medium) SQL migrations merged | `allow_merge = true` needs `migration_paths` set explicitly (`[]` states none); refused at load otherwise | `config::work_run_settings_tests::env_pass_refuses_reserved_and_credential_names` |
| S-11 (low) node statement | the notes corrected (above); the table below says a merge can rest on a node's statement | — |
| S-12 (low) review errors fail the run | every error inside the independent review makes the run a branch | `an_error_in_the_independent_review_gives_branch` |
| S-13 (low) two git starts bypass the pin | both check the pinned hash right before the start and use the remote as the working folder instead of `-C` | the scratch-remote test; the spawn-site list |
| S-14 (low) three ways git selects folders | the guard also reads `-c core.worktree=`, a `.git` folder's `commondir`, the repository's `core.worktree`, and the first `.git` above the working folder | `the_guard_sees_every_way_into_a_live_folder` |
| S-15 (low) installer walk | `$repo/` and `$here/` references (with `..`) are walked; the hook binary's crate (`tools/hooks/delete-guard`) is under `tools/**`; the `nucleus` binary itself is the product, not an installation input | `the_installation_inputs_of_this_repository_are_listed` |
| S-16 (low) `/opt/homebrew` whole | only `bin`, `sbin`, `lib`, `opt`, `Cellar`, `share`, `include`, `Frameworks` | `macos_homebrew_logs_and_outside_metadata_are_hidden` (macOS) |
| S-17 (low) metadata of every path | `file-read-metadata` only for the readable and writable places, the folders above them, and the aliases `/tmp`, `/var`, `/etc` | the same test |
| S-18 (low) hard links in the builder's clone | the issue path's tests ran in the builder's clone; package P11 removed that path: every test run is in a fresh checkout of the joined commit | — |

### launchd (S-05)

The profile's default already denies every Mach service lookup; the
allowed list (`sandbox::command::MACH_LOOKUPS`) is empty, because a build
was observed to need none (`cargo test` of a crate, a C compile through
`xcrun`). launchd is not reached by a lookup but by the bootstrap port.
Tried, read-only, each added to the generated profile, with `launchctl
print gui/<uid>`: `(deny mach-lookup)`, `(deny mach*)`, `(deny
mach-bootstrap)`, `(deny ipc*)`, `(deny mach-task-special-port*)`, `(deny
mach-host*)`, `(deny system*)`, `(deny iokit*)`, `(deny
mach-priv-host-port)`, `(deny mach-kernel-endpoint)`,
`(deny user-preference*)`: none stopped it. `(deny process-info*)` (the
S-04 fix) does: `launchctl` ends with a trap, and with the process's own
information allowed, launchd answers "Could not print domain: 1: Operation
not permitted". That shows launchd checks the caller for this request; it
does not show that every request (a job submitted, a job started or
stopped) is refused, and that was not tried (no job is registered in the
operator's domain). So the facility cannot be shown to deny the service
manager. The fact is stored as code: on macOS `CommandRun::sandboxed` is
false (`Mechanism::counts_for_merge`) while `inside_sandbox` is true, so
"ran sandboxed" is never recorded on macOS and no merge by code rests on
the macOS sandbox, until the operator decides on a test of it. The doctor
line says the commands run sandboxed; the merge rule is in `work show`'s
forced reason ("did not run sandboxed").

### Properties

macOS (Seatbelt):

| Property | Status |
|---|---|
| Writes only the checkout and the private folder (new names per command) | verified by a run |
| Reads only system paths, the developer tools and listed paths; not Homebrew's `var`/`etc` | verified by a run |
| Metadata only of the readable places and the folders above them | verified by a run |
| A listed path in another letter case or through a link | refused at load (tested); Seatbelt checks the resolved path (the review's run) |
| Process list and arguments of other processes | does not hold any more: refused (verified by a run) |
| Signals to outside processes | verified by a run |
| Unix sockets outside, network off and on | verified by a run (refused in both) |
| Internet connections with the network on | verified by a run |
| launchd | does not hold as proof: the query is refused (verified by a run), other requests not tried; the sandbox does not count for a merge |
| A process outliving the command | does not hold: it can stay (own session) inside the sandbox; its write places are never used again; the clean-up kills it when its working folder or an open file is under the run's folders (verified by a run); one that moved to `/` with no file open there is not found |
| Pasteboard, keychain, Spotlight, notifyd | refused (the review's run, not repeated) |
| Hard link that already exists in a checkout | does not hold (the review's run); checkouts are fresh clones without hard links |

Linux (bubblewrap):

| Property | Status |
|---|---|
| Writes only the checkout and the private folder; root and bind parents read-only | verified by a run (the Linux report, `--remount-ro /`) |
| Reads only system paths and listed paths | verified by a run |
| `/etc` file by file | written from documentation; to run (filter below) |
| Process list of the host | verified by a run (PID namespace) |
| Signals to outside processes | verified by a run |
| Unix path sockets outside | verified by a run |
| Abstract unix sockets with the network off / on | verified by a run: refused / reachable; with the network on the run does not count for a merge |
| No process left behind | verified by a run |
| Nested user namespaces (`--disable-userns`) | written from documentation |
| The pinned bubblewrap | written; the pin test runs on every platform |
| A node's statement | a merge by code can rest on a node's statement alone; the Linux path behind it is the one above |

On the Linux machine, the Linux-only and changed tests:

```text
cargo test -p nucleus-core --lib -- sandbox::command work::pipeline::tests::run::test_code_cannot_write_the_gate_rows work::pipeline::tests::run::a_merge_needs_commands_recorded_as_sandboxed work::pipeline::tests::run::another_repository_with_unsandboxed_commands_stops_every_merge work::git::tests::no_process_of_a_command_outlives_it work::tools::tests::a_scratch_remote_must_be_the_repository_it_names
cargo test -p nucleus-core --test work_test_instance_publish_it
```

### Changes for a live instance

- Every repository command (build checks, test runs) runs in the sandbox
  with a default-deny view. Before its commands run again, an existing
  repository must set, from `nucleus sandbox doctor`'s per-repository lines:
  `sandbox_read_paths` with its toolchains under the home folder (for
  example `~/.cargo`, `~/.rustup`, a Node installation such as `~/.nvm`);
  `sandbox_network = true` when the commands download dependencies (on
  Linux that also exposes the host's abstract unix sockets and ends merges
  by code for the repository); or `allow_unsandboxed_commands = true`,
  which runs them without a sandbox, never merges that repository, and,
  while set on any repository, ends merges by code for every repository of
  the instance.
- The developer tools (Xcode, the Command Line Tools) are readable without
  a setting.
- `TMPDIR` and `XDG_CACHE_HOME` point to a private folder removed after
  each command: tool caches there are not kept between commands.
- On macOS no repository is merged by code (S-05); merge-mode runs are
  published as branches with the reason.
- `allow_merge = true` needs `migration_paths` set (`[]` for none) and
  `install_paths`.
- On Linux bubblewrap must be at `/usr/bin/bwrap` or `/bin/bwrap`, owned by
  root, with unprivileged user namespaces and `--disable-userns` (0.8.0 or
  later).
- A node runs its build check with no read paths and no network, whatever
  the repository's settings (unchanged; the node's statement counts).

## Sandboxed commands: Linux, verified by runs

Two runs on a Linux machine (openSUSE, kernel 7.2.0-1-default, bubblewrap
0.11.2 at `/usr/bin/bwrap`, `/bin/sh` = bash 5.3.15) found that the probe of
the previous section refused every repository command: it wrote with
`: > file`, and bash started as `sh` runs in POSIX mode, where a failed
redirection on a special builtin ends a non-interactive shell (bash's
`POSIX` document, item 34: "If a POSIX special builtin returns an error
status, a non-interactive shell exits. The fatal errors are those listed in
the POSIX standard, and include things like passing incorrect options,
redirection errors, …"). The shell exited with status 1 before the probe's
`exit 0`, and the probe read 1 as "the sandbox did not start". This section
records the corrections and the runs that verified them.

### Changes

- **The probe does not depend on the shell.** Each write is done by the
  program `touch` (`sandbox::command::TOUCH_PATHS`: `/usr/bin/touch`, then
  `/bin/touch`; coreutils on Linux, part of macOS), started with `exec`, so
  the exit status the code reads is `touch`'s own. Three steps, each judged
  by that status and by looking at the host from outside afterwards:
  1. a new file in the checkout: `touch` exits 0 and the file exists on the
     host. A tool that refuses everything, or does not start, fails here, so
     "everything is refused" never passes as "the sandbox applies";
  2. a file next to the private folder (on Linux its parent is a folder
     bubblewrap makes on its read-only root): `touch` exits non-zero (not
     126 or 127, which mean it did not start) and the host path does not
     exist;
  3. a file in a host folder the probe makes and does not bind: the same.
  The failure (`sandbox::command::ProbeFailure`) names the step and what
  was observed (`touch`'s status, whether the file exists on the host).
  Test (every platform, with pinned stand-ins for bubblewrap):
  `the_probe_needs_a_write_inside_and_refusals_outside`.
- **CA certificates.** `sandbox::command::CERT_READ` binds, when it
  exists, the folder the CA files under `/etc` point into:
  `/var/lib/ca-certificates` on openSUSE (`/etc/ssl/ca-bundle.pem` and
  `/etc/ssl/certs` are links there; verified by a run). Debian and Ubuntu:
  `/etc/ssl/certs/ca-certificates.crt` is a regular file in `/etc/ssl/certs`
  and the other files there link into `/usr/share/ca-certificates`, which
  `/usr` covers (`update-ca-certificates(8)`; written from documentation).
  Fedora and RHEL: `/etc/pki/tls/certs/ca-bundle.crt` links into
  `/etc/pki/ca-trust/extracted`, inside the bound `/etc/pki`
  (`update-ca-trust(8)`; written from documentation). Linux test:
  `linux_the_ca_store_resolves_inside` (every bundle path of these layouts
  that exists on the host is readable inside, links followed).
- **Compiler cache wrappers (decision).** A command gets the reduced
  environment of the P6 rule, so `RUSTC_WRAPPER` or
  `CARGO_BUILD_RUSTC_WRAPPER` from the Nucleus process reaches it only when
  the repository lists the name in `env_pass`. A wrapper set in a cargo
  configuration file (`rustc-wrapper` in `~/.cargo/config.toml`) is read
  when `~/.cargo` is in `sandbox_read_paths`; a file under the home folder
  that is not listed is unreadable inside. Either way the wrapper cannot
  work inside the sandbox: `sccache` failed with "path must be shorter than
  SUN_LEN" (its server socket and cache lie outside the allowed folders).
  What an operator with such a setup sets: the repository's commands start
  with the wrapper off, e.g. `build_command = "env RUSTC_WRAPPER=
  CARGO_BUILD_RUSTC_WRAPPER= cargo build"` and the same for
  `test_command` (The Cargo Book, "Environment variables", RUSTC_WRAPPER:
  "Setting this to the empty string overwrites the config and resets cargo
  to not use a wrapper"), or remove `rustc-wrapper` from the file. Stated in
  `nucleus.toml.example`.
- **The doctor.** Its per-repository lines read the `[work]` table of
  `<workspace>/nucleus.toml` of the workspace it runs for (`--workspace`,
  `NUCLEUS_WORKSPACE_ROOT`, or the current folder;
  `sandbox::command::workspace_work_settings`), validated as at start, and
  say which file they read (`command-sandbox-settings`). Each program probe
  runs through `work::git::run_command` (the probe, the P6 environment with
  the repository's `env_pass`, its policy). For a command with a `cargo`
  word, `command-sandbox-compiler` runs the command's words up to `cargo`
  plus `check --offline` on a one-file crate, and when it fails names the
  compiler cache wrapper and the file or variable that sets it, with the fix
  above. The `command-sandbox` line names the probe step that failed and
  what was observed; its fix text depends on the step (the first step: user
  namespaces and the bubblewrap version; the others: a write outside was
  not refused).
- **The P9-01 regression** (`test_code_cannot_write_the_gate_rows`) asserts
  the three parts: the command ran (its marker), it ran inside the sandbox
  (its `TMPDIR` is the private folder, which only a sandboxed run gets; on
  Linux the run is also recorded as sandboxed), and the writes failed
  (sqlite3, which reads the database outside as a control, started and
  exited non-zero; `touch` of a file next to `work.db` failed and the file
  does not exist; no review row, no secrets row; the run waits for a
  reviewer).
- **A path unix socket with the network on (Linux).** bubblewrap has no
  rule for connects: a path socket is a file, reachable only through a
  bound folder, and the only writable binds are the command's own checkout
  and private folder. `with_the_network_on_no_unix_socket_outside_is_reachable`
  therefore makes the socket's folder writable only on macOS (where the
  network rule must refuse the connect by itself); on Linux the socket
  stays outside every bind.

### Linux properties

"Verified by a run" means: on openSUSE, kernel 7.2.0-1-default,
bubblewrap 0.11.2, `/bin/sh` = bash 5.3.15, as an unprivileged user, by the
tests named or by the run's own commands.

| Property | Status |
|---|---|
| The probe applies (write in the checkout succeeds, both writes outside refused, no host file) | verified by a run (every repository command of the filter ran sandboxed; `the_probe_needs_a_write_inside_and_refusals_outside`) |
| The probe on a system whose `/bin/sh` is dash | written from documentation (the probe no longer uses a shell builtin's status) |
| Writable only the checkout and the private folder; root and bind parents read-only | verified by a run (`linux_the_root_is_read_only_and_the_binds_writable`) |
| Host files outside the binds unreadable (planted home file, work.db, settings, unlisted toolchain) | verified by a run (`a_sandboxed_command_reaches_only_its_checkout_its_cache_and_listed_paths`) |
| `/etc` file by file | verified by a run (`linux_etc_shows_only_what_a_build_reads`) |
| CA store, openSUSE layout | verified by a run (`linux_the_ca_store_resolves_inside`) |
| CA store, Debian/Ubuntu and Fedora/RHEL layouts | written from documentation |
| Path unix sockets outside unreachable, network off and on | verified by a run (`a_sandboxed_command_cannot_reach_sockets_signal_outside_or_stay_behind`, `with_the_network_on_no_unix_socket_outside_is_reachable`) |
| Abstract unix sockets: unreachable with the network off | verified by a run (`linux_abstract_sockets_are_closed_without_the_network`) |
| Abstract unix sockets with the network on | does not hold (known limit: reachable); a merge by code is refused for such a repository (`only_a_closed_linux_sandbox_counts_for_a_merge`, verified by a run) and the doctor warns (`command-sandbox-network`, verified by a run) |
| No signal to outside processes; no process left behind | verified by a run (the socket/signal test, `no_process_of_a_command_outlives_it`) |
| Network off by default, on with the setting | verified by a run (`the_network_is_refused_by_default_and_allowed_by_the_setting`) |
| `--unshare-user --disable-userns` | verified by a run (the command line of every test above; inside, a nested `unshare -U` was refused in the second run) |
| Pinned bubblewrap | verified by a run (`a_changed_sandbox_tool_is_never_started`) |
| P9-01: test code cannot write the gate rows | verified by a run (`test_code_cannot_write_the_gate_rows`) |
| A real compile inside the sandbox, no network | verified by a run (the doctor's `cargo check --offline` of a one-file crate, through `run_command`, with the wrapper off) |
| A compiler cache wrapper is named by the doctor | verified by a run (`sccache` set in `~/.cargo/config.toml`, the doctor started from another folder for a test workspace) |
| The publish integration test | verified by a run (`work_test_instance_publish_it`) |

The Linux filter:

```text
cargo test -p nucleus-core --lib -- sandbox::command work::pipeline::tests::run::test_code_cannot_write_the_gate_rows work::pipeline::tests::run::a_merge_needs_commands_recorded_as_sandboxed work::pipeline::tests::run::another_repository_with_unsandboxed_commands_stops_every_merge work::git::tests::no_process_of_a_command_outlives_it work::tools::tests::a_scratch_remote_must_be_the_repository_it_names
cargo test -p nucleus-core --test work_test_instance_publish_it
```

## Package P12: the run page

The dashboard's work page shows runs. The wire types and the page address
say run; the run page shows the plan's items, the join, the gates, the
result, why a run is not merged by code, and the reviews. Every text from a
lead, a builder, a reviewer or the repository is plain text.

### Renamed names

| Before | After | Where |
|---|---|---|
| page `/work?item=<n>` | `/work?run=<n>` | `WorkPage`, `itemHref`, the bot's notice link (`messaging/whatsapp/src/work.ts`) |
| `/intake?item=<n>` → `/work?item=<n>` | `/intake?item=<n>` → `/work?run=<n>` | `App.tsx` `legacyWorkTarget` |
| wire type `WorkItem` | `WorkRun` | `core/src/work/store.rs` derive |
| `WorkItemTask` | `WorkRunTask` | same |
| `WorkListItem` | `WorkListRun` | handler |
| `WorkItemReq` | `WorkRunReq` | handler |
| `WorkDetail.item`, `WorkReplyResult.item` | `.run` | handler |
| `WorkMessage.item_id`, `WorkTransition.item_id`, `WorkRunTask.item_id` | `run_id` (the `#[serde(rename)]` is removed) | store derives |
| web `listWorkItems`, `replyToItem`, `cancelItem`, `retryItem`, `releaseItem`, `canCancelItem` | `listWorkRuns`, `replyToRun`, `cancelRun`, `retryRun`, `releaseRun`, `canCancelRun` | `lib/api/work.ts`, `lib/work.ts` |
| web texts "item #n", "Cancel item", "work items", "back to items" | "run #n", "Cancel run", "runs", "back to runs" | the work components |

New wire types: `WorkRunView` (in `WorkDetail.run_view`), `WorkRunItem`,
`WorkIntegration`, `WorkGate`, `WorkReview`, `WorkFinding`.

An old link `/work?item=<n>` opens run `n` at once and the address is
replaced by `/work?run=<n>`, keeping the rest of the query
(`legacyRunSearch`); a `run` parameter already present wins.

Not renamed:

- The API routes `/work/api/*`: none contains "item".
- Stored keys: none changes. The package may not change Rust outside the
  handler and the DTO derives, so the confirmation scope `dashboard:<n>`,
  the DM rows' `item_key = chat`, the `[work.texts]` keys and the link that
  `pipeline::run_link` writes into WhatsApp notices stay. That link still
  says `/work?item=<n>` until P13 (which changes `pipeline.rs`); the
  redirect opens it. The needs-you routes (`core/src/needs_you`) keep
  `/work?item=<n>` for the same reason, also opened by the redirect.
- Names on GitHub (`nucleus/item-<n>` branches, the comment marker).
- The component file names (`ItemView.tsx`, `ItemThread.tsx`, …) and the
  web code's local variables named `item` that hold a run: renaming them
  changes no behaviour and touches every line of the work components.

### What the run page shows

In the details pane, after a hold's findings (`components/work/RunParts.tsx`):

- **Plan**: the approved (or latest) version, the number of items and the
  result mode; per item its position, title, kind and level, dependencies
  (`after #1, #2`), node (`control plane` when none), runner and model
  (`not recorded` when the store has none; the model is always `not
  recorded` until a model table exists), state, attempts, build status,
  head commit, join commit, and its error.
- **Join**: the integration commit and the fix rounds; per conflicted item
  the integration commit the merge was computed on and every conflicted
  path; each resolve item with its state.
- **Gates**: tests, review and secret scan, and for a merge the independent
  review, each with its state and the commit it is about.
- **Result**: the applied mode, the run branch, the pushed commit, the merge
  commit, the pull request link.
- **Not merged by code**: for a run whose plan asked for a merge, every
  reason from the stored facts and the settings, as code-owned texts:
  a forced mode with its stored cause; the repository no longer configured;
  `allow_merge = false`; another repository allowing unsandboxed commands
  (`merge_blocked_by_unsandboxed`, sandbox fix round S-09); tests failed,
  not run, or not on the current joined work; a command not recorded as
  sandboxed; no command sandbox on the machine; macOS (launchd not shown
  closed, S-05) or Linux with network on (S-01) not counting as sandboxed;
  the independent review missing or with high findings. The handler
  computes these with the same conditions as `decide_mode`
  (`merge_blockers` in the handler, since no Rust outside it may change).
- **Reviews**: newest first, reviewer or independent, runner, high count,
  and at most 30 findings each, every summary cut at 600 characters and
  every path at 300, rendered as plain text.

### Agent text is literal everywhere

The thread's Markdown and canvas branch for agent replies is removed (every
run already set `literalAgent`): `agentReplyParts`, `threadAnsweredIds`,
`PLAN_BLOCK`, the canvas answer path and the `literalAgent` prop are gone.
The builder summary (`impl_summary`) is plain text instead of Markdown.
An older stored canvas answer of the operator is still shown as the option
it chose, as text. The server keeps treating `kind: "canvas"` as discussion
only.

### Decision board

`boardFor` is unchanged except that the non-merge approval names its result
mode (`Approve plan v3 (branch)`, `(draft PR)`); the merge approval keeps
the P3 second step. A test lists the options of every run state.

### Tests

- Web: `components/work/RunParts.test.tsx` — the three-item run (each
  item's node and state, the conflict and its resolve item, the three gates
  with their commits, the result), the pull request link and the merge
  commit, the merge blockers, the board for every run state, every approval
  naming its version and result mode, and literal rendering of item titles,
  conflicted paths, item errors, review findings, the lead's replies, the
  plan, the builder summary and the test output (Markdown, HTML, a link and
  a canvas block stay text). The literal test fails when the builder
  summary is rendered with `Markdown` again. `lib/work.test.ts`: the run
  link and the old-link redirect.
- API: `the_detail_shows_the_run_view_with_run_names_and_why_it_is_not_merged`.
- The acceptance on a running test instance (the page during a real build)
  was not run: the brief allows no service start. The component and API
  tests cover the same fields from stored rows.

## Package P13: the three notices

A run sends at most three kinds of WhatsApp notice. Each is a short
code-owned text with the run's dashboard link (`/work?run=<n>`); none
carries plan, lead, builder, reviewer or issue text.

| Kind | When | Key | `[work.texts]` key | Placeholders |
|---|---|---|---|---|
| `plan_ready` | a lead turn ends with the run waiting for the operator in planning: a plan that code did not approve, or a question | `lead:<task id>`: one per lead turn | `notice_plan_ready` | `{waiting}`: "plan v3 is ready to approve" or "the lead asked you a question" |
| `blocked` | the run stops: held, failed or blocked (`fail`, `block`, the hidden-content hold, the lead's last refused plan) | the id of the run's latest transition to held, failed or blocked, read in the transaction that stores the notice: one per stop | `notice_blocked` | `{state}`: "held", "failed in testing", "blocked in publishing"; `{reason}`: one line, at most 160 characters, scanned by the secret guard (for a hold: the count of hidden pieces) |
| `finished` | a branch pushed (finished), a draft PR opened (in review), or merged by code | `result`: one per run | `notice_finished` | `{result}`: "branch nucleus/run-4 pushed", "draft PR <url> (tests passed)", "merged into main" |

`notice_reason_withheld` and `notice_withheld` stay (the secret guard's
fixed texts). Removed keys: `notice_agent_replied`,
`notice_agent_replied_plain`, `notice_held`, `notice_pr_opened`,
`notice_failed`. `WorkTexts` does not refuse unknown keys (it never did),
so a settings file that still sets them loads and they are ignored.

### At most once, by the database

`NewMessage.notice` is a `Notice { kind, key, text }`. `insert_message`
writes `notice_kind` and `notice_key` with the message (for
`NoticeKey::LatestStop` the key is a subquery on `run_transitions`, with
the fixed value `no-stop` when there is none, so a NULL never escapes the
index). The unique index `idx_run_notice (run_id, notice_kind,
notice_key)` from migration 17 rejects a repeat; the insert is `INSERT OR
IGNORE`, and an ignored row is inserted again without its notice, so the
thread keeps the message and nothing is sent. No code reads first whether
a notice was sent. `record_lead_turn` now logs the stop transition before
it inserts the turn's messages, so the lead's last refused plan's notice
is keyed by that stop.

The viewing delay is unchanged: while the run's page was viewed in the
last two minutes a notice waits (`wa_hold`) and is dropped if the operator
acts on its event.

### Changes in behaviour

- A lead question no longer sends a preview of the lead's text, and the
  rule "once until the operator answers" is replaced by "one per lead
  turn": a lead turn started without an operator message (a refused plan's
  retry) that ends with a question sends one more notice.
- A run published as a branch, and a run merged by code, now send a
  notice (before P13 only a draft PR did), with a thread note
  ("✅ Finished: …" or "✅ Merged: …").
- An in-review run whose pull request is merged later sends nothing more
  (the `finished` key is per run).
- Messages stored before P13 carry no kind; no notice is written for an
  earlier event, since notices are written only where the event happens.
- `run_link` writes `/work?run=<n>` (P12 left it at `?item=` because it is
  outside the handler).
- Removed: `reply_preview`, `without_canvas_blocks`,
  `NOTICE_PREVIEW_CHARS`, `question_notice`, `agent_replied_notice`,
  `store::question_notified`.

Beyond the plan's file list: `core/src/work/store.rs` (the notice type and
the insert) and `core/src/work/store/runs.rs` (the order in
`record_lead_turn`); `messaging/whatsapp/` is unchanged.

### Tests

- `core/tests/work_test_instance_notices_it.rs`,
  `two_notices_for_a_branch_run_and_three_when_blocked_once_merge_by_code_unreachable_here`:
  a test instance with a scratch bare remote, result mode branch. Plan →
  build → join → tests → review → branch: exactly two notices (plan ready,
  finished). A run whose plan is refused until no retry is left (blocked
  once), retried, then the same way: exactly three (blocked, plan ready,
  finished). The test counts the run's rows of the outbound queue: the
  test instance's drain (`messaging/whatsapp/src/file_transport.ts`)
  writes one line of `memory/whatsapp-outbound.jsonl` per row and never
  two for a row (its own tests), and it is TypeScript, which this Rust
  test does not start.
- `work::store::tests::a_notice_kind_and_key_is_sent_at_most_once_by_the_unique_index`:
  a repeated kind and key is stored without a notice; two stops give two
  notices; with the index dropped a repeat goes out.
- The pipeline's notice tests use the three texts; the blocked notice's
  key is the stop's transition id.

## Package P11, fix round

The review of 7a61a1bc, e9e5ce0b and d5598672 (2 high, 3 medium, 6 low).
Every finding was confirmed against the code; none was wrong. Each high
and medium finding has a test that failed when its fix was taken out (one
mutation build: all eight failed).

| Finding | Fix | Test |
|---|---|---|
| P11-01 high: the clean-up ended every process of the user with its working folder or an open file in a run folder | The clean-up signals only what this code started: the command's process group and processes carrying the command's random marker (below) | `work::git::tests::no_process_of_a_command_outlives_it` (a plain process working in a run folder and one with a file open there survive; a marked leftover outside the group is ended), `a_reused_group_number_is_not_signalled` |
| P11-02 high: an old `pr` run without a recorded pull request was published again on a new branch | Migration 26 marks it; the first tick looks the pull request up (below) | `an_earlier_pull_request_is_found_and_nothing_is_published_again`, `no_earlier_pull_request_and_no_old_branch_lets_the_run_continue`, `an_old_branch_without_a_pull_request_or_a_failed_lookup_blocks_the_run` |
| P11-03 medium: stored "ran sandboxed" facts from earlier builds, and older nodes' statements | Migration 26 resets every fact; each fact stores the proof version; a merge accepts only the current one; a node's statement counts only with that version | `a_sandboxed_fact_counts_only_under_the_current_proof_version`, `a_node_statement_counts_only_under_the_current_proof_version`, `migration_26_marks_lookups_resets_sandbox_facts_and_rechecks_migrated_items` |
| P11-04 medium: approval by code on every lead turn | Only the run's first plan, and only while the operator has written nothing in the run | `a_plan_after_the_operator_wrote_waits_for_him`, `a_second_plan_version_waits_for_the_operator` |
| P11-05 medium: setup failures went to builders; failing tests now block | Recognized setup failures block at once with what to set (below); the live list says failing tests block | `a_sandbox_setup_failure_is_recognized_and_a_code_failure_is_not`, `a_sandbox_setup_failure_blocks_the_run_and_reaches_no_builder` |
| P11-06 low: no test of the second live read | A fake `gh` changes the issue right after a step's first read | `a_change_after_the_first_read_stops_the_lead_turn`, `…_the_builder_start`, `…_the_reviewer_start`, `…_the_push` |
| P11-07 low: a text plan could not be approved through WhatsApp | The pending list offers its approval (one draft-PR item) | no new test |
| P11-08 low: no hidden-content check for the reviewers; one read for the independent review | `review_source` runs the check; reviewing and publishing became holdable states (a release returns there); a second read before the independent reviewer | `the_reviewer_input_gets_the_hidden_content_check`, the run-state table test |
| P11-09 low: a migrated item built without a build check; a new clone with a brief about "this folder" | Migration 26 moves such items back to collected; the builder brief says when the folder is a new clone without the earlier work | migration 26 test |
| P11-10 low: refinement rounds no longer counted; empty work-log classification | Lead turns (`planning`) count; a run without a stored classification gets one from its approved plan (`1 item (simple), draft_pr`) | |
| P11-11 low: the text plan skipped the plan checks | Title filtered as `planning::check` does (control and direction characters); a goal over `PLAN_LIMIT` or with such a character is not approvable | |

### P11-01: what the clean-up may end

Each repository command (`git::run_command`) gets a random marker (32
hexadecimal characters) in `NUCLEUS_WORK_COMMAND`, and a record next to its
checkout, `<checkout>.command`: the marker, the process group id (the
command is started as a group leader) and the leader's start time. When
the command returns, its group is signalled; the run's clean-up
(`sandbox::command::end_leftovers`) reads the run's records
(`run-<r>-*.command`), signals each recorded group, and signals every
process of this user whose start environment holds a recorded marker.
Nothing else is signalled; the records are removed.

- A reused group number: a live process whose id is the group id must
  have the recorded start time, otherwise nothing is sent. With no such
  process the id stays reserved for the group while any member lives.
- Reading another process's environment: macOS `sysctl(KERN_PROCARGS2)`
  (a process of the same user), Linux `/proc/<pid>/environ`. Both give the
  environment the process started with.
- Linux: a sandboxed command runs in its own process namespace
  (bubblewrap `--unshare-pid`, `--die-with-parent`); every process inside
  ends with the command. The marker scan matters there only for commands
  run unsandboxed.
- Residual: a process that left the command's group (`setsid`, job
  control) is not found when it was started again (exec) without the
  variable, or, on macOS, when it is an Apple-signed program: macOS does
  not report the start environment of Apple-signed programs to other
  processes (seen in this run for `/bin/sleep`, `/usr/bin/perl` and the
  `/usr/bin/python3` shim; a Homebrew program and an ad-hoc signed copy of
  `sleep` report it). Such a process stays inside the macOS sandbox, which
  lets it write only its own checkout and private folder, whose names are
  not used again. A process that removed the variable after its start is
  still found (the start environment is read).

`core/src/sandbox/command.rs`, for joining with the Linux sandbox branch:
only lines 777–845 of the cherry-picked 69cd53c1 version changed (the
`kill_marked` and `run_prefix` functions and their doc comments, replaced
by `CommandRecord`, `new_token`, `process_start`, `process_env_has`,
`end_group` and `end_leftovers`, now lines 777–1016). The bubblewrap
command line, the probe, the profile and the module's tests are unchanged.

### P11-02: the publication lookup

Migration 26 sets `runs.publication_lookup` to the recorded branch of every
run that is not finished or in review, has no recorded pull request and
records an old `nucleus/item-<n>` branch. Before any step of such a run the
tick looks the pull request up with the existing lookup (configured
repository, authenticated account, the old branch):

- found: the run records it (`pr_url`, `branch`), cancels its running
  tasks, posts the issue comment unless its marker shows it posted, and goes
  to in review (`earlier_pr_found`); nothing is pushed;
- not found and the old branch does not exist at the remote: the mark is
  cleared and the run continues;
- otherwise (the branch exists without a pull request, the lookup or the
  remote read fails): blocked (`publication_unclear`) with the reason;
  nothing is published; a retry looks again.

The column is read with its own query, not as a `Run` field, so that a run
reads at every earlier schema version (the migration tests read runs at
version 24 and 25).

### P11-03: the proof version

`gates::SANDBOX_PROOF_VERSION` (1) is stored with every fact
(`runs.tests_sandbox_rule`, `items.build_sandbox_rule`) and stated by a
node with its build check (`CloneRan.sandbox_rule`). `gate_facts` counts a
fact only with the current version; the node's statement counts only when
it carries it (an older node sends none). Raise the version whenever what
makes a command count as sandboxed changes.

### P11-05: what is recognized as a setup failure

Only in a failed or timed-out command that ran inside the sandbox:

- a line the sandbox tool wrote (`sandbox-exec:`, `bwrap:`);
- the command's first program not found (`<program>: command not found`,
  `<program>: not found`, `<program>: No such file or directory`, naming
  exactly that program; the first word after `NAME=value` assignments and
  `env`);
- `Operation not permitted` or `Permission denied` naming an absolute path
  that is not in a run folder (`/run-`) or under `/dev/`.

The item keeps its state and attempts (no builder turn), the run is
blocked (`sandbox_setup`, from building or testing) with
`sandbox-setup: the build check|test run failed because …; … add the
folders the command needs to sandbox_read_paths of <repo> …, see nucleus
sandbox doctor, then retry`. A missing file reported only as `No such file
or directory` for another path (bubblewrap's view) is not told apart from
a failing test and still goes to a builder. A test that prints such a
refusal about an outside path on purpose is read as a setup failure.

### P11-04 in the notes' terms

Approval by code applies only to a run's first plan and only while the
operator has written nothing in the run. Its inputs are the lead's
assessment of the issue's text (result mode, items, level, criteria), as
the old evaluation step's were, and the result of such a run is a draft
pull request, which a person opens before anything is merged.

### Changes for a live instance

- Failing tests of an issue run now start fix rounds (builder turns) up to
  `max_fix_rounds` and then block the run with the gates' reason; before
  P11 the draft pull request opened with the failure shown.
- A build check or test run that fails because of the sandbox's setup
  blocks the run at once; set the repository's `sandbox_read_paths` (or
  `sandbox_network`) and retry.
- Migration 26 runs at the first start: it resets every stored "ran
  sandboxed" fact (a run in review or publishing with result mode merge is
  not merged by code until its commands run again), marks old pull-request
  runs for the lookup, and sends migrated built items to their build check.
- Nodes must run this build for their build checks to count for a merge.
- A run can now be held in reviewing or publishing.

### Also in this fix round

- The cherry-pick of the Linux sandbox fix (69cd53c1, as 6f2f941c) left
  the spawn-site list naming one start too many; updated in b6fd009b.
- The run-state table test lists the three new events (`sandbox_setup`,
  `earlier_pr_found`, `publication_unclear`) and the two new holdable
  states.

## Package C2: the model table

One table says which runner and model each level uses (ADR-049 §4.1,
§4.2). Built from the capacity plan's C2 with rulings D2.1–D2.4.

### The settings as built

`[models]` in `nucleus.toml` (D2.3), checked at load by
`models::ModelsConfig::validate` (`core/src/models.rs`):

- `claude_code_fallback`: the Claude Code runner's fallback model; must be
  in the `allowed` list of a `claude-code` provider. Unset: no fallback
  retry.
- `[[models.provider]]`: `name`, `runner` (`claude-code`, `codex`),
  `main_vendor`, `no_training = { checked_on, source }` (required),
  `allowed`, `max_sessions` (0 = no limit beyond `[tasks]`).
- `[[models.level]]`: `level` and `use = [{ provider, model?, reason?,
  review_on? }]`, first choice first. An entry that names a model needs
  `reason` and `review_on` (D2.4); one without a model uses the program's
  default.
- Without `[[models.level]]` every level is Claude Code with the program's
  default model (D2.1). The committed example is that table plus the
  fallback model.
- Refusals, each a code-owned text that starts with its rule:
  `models-level-missing`, `-level-unknown`, `-level-twice`,
  `-level-empty`, `-provider-unnamed`, `-provider-twice`,
  `-provider-unknown`, `-runner-unknown`, `-runner-no-tasks` (a runner
  without a window: Codex until C3), `-no-training`, `-bad-date`,
  `-model-not-allowed`, `-pin-without-reason`, `-not-main-vendor` (lead and
  hard only on a main vendor), `-fallback-not-allowed`. Unknown keys in
  `[models]` are refused too. `nucleus instance check` prints a refused
  `nucleus.toml` as `Settings refused: …` and exits 1.
- Removed: `[distiller] model`, `[gmail] classifier_model` (an older file
  that sets them loads; the keys are ignored), `NUCLEUS_CLAUDE_FALLBACK_MODEL`
  and the literal fallback model in `claude_session.rs` and
  `claude_session.ts`, `work::levels::session_for_level` and its test
  override. `work::levels` keeps the level names and the level link.

### Where the choice is made and stored

- Made at dispatch by `pipeline::choose_session(ctx, level)`, which reads
  the workspace's table and the sessions each provider runs now (tasks
  queued or running with its `provider` link) and calls
  `models::choose`: the level's first entry whose provider is under
  `max_sessions`, else the next. When every entry is full the start
  waits for a later tick (the lead through `SlotTaken`, a builder and the
  reviewer by not claiming).
- Callers: the lead task (`run_states::start_lead_task`, level `lead`; the
  lead had no level before), every builder (`run::start_builder`, the
  item's level: plan items `hard`/`simple`, fix items `hard`, resolve items
  `lead`), the reviewer (`run::start_reviewer`, `hard`).
- Stored in the task's links `level`, `runner`, `model` (`default` for the
  program's default), `provider` (absent for the built-in default), in
  tasks.db, which is cloned to workers; and in work.db `level_choices`
  (run, item, task, role, level, provider, runner, model, position, why,
  time) and, for the lead, `runs.lead_runner`, `runs.lead_model`.
- The worker (`tasks::with_recorded_choice`, which replaces
  `with_task_level`) starts exactly the recorded runner and model
  (`models::recorded`). A recorded runner this build does not know, or one
  that cannot run task sessions, fails the task with
  `task-runner-unknown:` / `task-runner-no-tasks:`; nothing is started on
  another runner. A task with only a level link (created before C2) starts
  as before: Claude Code, the default model.
- Recorded after the start: `tasks.model` (the started model), written
  with `tasks.runner`; `tasks.answered_model`, from the first assistant
  record of the transcript; `items.builder_model` and `run_reviews.model`,
  copied from the task as the runner is.
- Shown: `nucleus work show` (lead and per item: runner, model), the run
  page (lead line and per item, plain text), `nucleus models show` (the
  table and the latest choice per level).

### Sessions without a level and the fallback

Bots, reminder fires, learner reviews, interpreters and the second reviewer
keep the program's default model (D2.2). Their only use of the table is
the fallback model: Rust `claude_session::fallback_model(root)` and the
bot's `fallbackModel(workspaceRoot)` read `[models] claude_code_fallback`
of the session's workspace (the state root for task sessions). The bot
reads the key itself and accepts it only when a `claude-code` provider
allows it.

### Tasks on nodes

A node starts its worker with no runner or model in the request
(`node::SpawnWorker`; `node/` is unchanged by this package). The worker
therefore refuses to send a task to a node when its recorded choice is
anything other than Claude Code with the default model
(`task-choice-on-node:`). Before C2 a builder on a node ignored its level
the same way, without a refusal.

### "Nothing else names a model"

`models::tests::no_source_outside_the_table_names_a_model` reads every
Rust and TypeScript file of the repository and refuses a model id
(`claude-<family>-<n>`, `gpt-<n>`, `gemini-<n>`, `o<n>-mini|pro`,
`codex-mini`) and the removed names `session_for_level` and
`NUCLEUS_CLAUDE_FALLBACK_MODEL`. Exempt, and why:

- `core/src/models.rs` and its tests: the table.
- Every test: files named `tests.rs` or `*.test.ts(x)`, folders named
  `tests`, and a Rust file from its first `#[cfg(test)]` on (the test
  module). The Claude Code error banners that tests reproduce name a
  model, and the usage readers' tests read transcripts that name one.
- `core/src/usage/pricing.rs`: prices per model as the vendors publish
  them, not a choice of model.
- Generated files, `target`, `node_modules`, `.nucleus`, `memory`.

The first run found two places: a comment in the bot that quoted an error
banner with a model id, and a doc comment that named the removed function;
both were changed.

### Functions changed in shared files (for the join with C1)

- `core/src/tasks.rs`: `SCHEMA_V11` and its `MIGRATIONS` entry (tasks.db
  version 11: `model`, `answered_model`), `with_task_level` replaced by
  `with_recorded_choice`, new `answered_model` and `node_cannot_start`,
  `drive_session` (the recorded choice and the `model` column at the
  start), `drive_remote` (the node refusal), `follow` (the answered
  model), and the test `the_recorded_choice_reaches_the_session_start…`
  (replaces `the_level_mapping_reaches_the_session_start`).
- `core/src/work/store/items.rs`: `RunReview` (field `model`),
  `ITEM_SETTABLE` (`builder_model`), `record_review` (a `model` argument).
- work.db migration 27 in `core/src/work/store.rs` (with `record_choice`,
  `level_choices`, `latest_choices`, `lead_choice`, `item_sessions`).

### Where the plan differs from the code

- "Without a `[models]` table … a live instance does not change at the
  move": the fallback model does change. The literal fallback is removed,
  so an instance without `[models] claude_code_fallback` has no fallback
  retry. The live list below says to set it.
- The node path: the plan lists `node/` under "must not change" and says
  the worker starts the recorded choice; a node cannot, so such tasks are
  refused for nodes (above).
- The repository-wide test's exemptions: the plan names "the tests and the
  pricing table"; the test modules inside source files had to be exempt
  too, and two non-test lines had to change.
- The model column: the plan's "requested model and the model that
  answered" are two columns (`model`, `answered_model`).
- Migration numbers: work.db 27 (26 is the P11 fix round's), tasks.db 11.
- Every other "exists" statement of the plan that C2 relies on was
  confirmed (the stub, the links at run.rs and run_states.rs, the
  worker's level read, the fallback sites, the two unused settings, the
  run page's `model: None`).

### Decisions beyond the plan

- The table is read from the workspace's `nucleus.toml` at each dispatch
  (`models::table_at`), since the pipeline context carries only `[work]`;
  a refused table makes the dispatch step fail with the rule's text.
- A `provider` link records the provider, for the session counts of
  `max_sessions`.
- When every provider of a level is full the session waits; no new state.
- The reviewer's and the lead's choices are in `level_choices` too (role
  column).

### Tests

`models::tests` (parsing, every refusal, `choose` over cases, links and
the recorded read, the workspace read, the committed example, the
repository-wide test), `tasks::tests::the_recorded_choice_reaches_the_session_start_and_an_unrunnable_runner_is_refused`
(also the node refusal and the answered model),
`claude_session::tests::the_fallback_model_comes_from_the_table`,
`work::pipeline::tests::run::every_run_task_records_the_choice_of_its_level`
(lead, hard and simple builders, resolve, reviewer, `level_choices`, the
lead columns), `…::a_fix_item_records_hard_and_without_a_table_the_default`,
`cmd::instance::settings_tests::a_refused_table_is_reported_with_its_rule`,
the bot's `model_fallback.test.ts` (the fallback from the table) and a web
test of the lead and item lines as plain text. The byte-identical
live-argument tests (Rust and TypeScript) are unchanged and pass.

### Changes for a live instance

- To keep the fallback retry, set `[models] claude_code_fallback` with a
  `claude-code` provider that allows it; `NUCLEUS_CLAUDE_FALLBACK_MODEL` in
  `.env` is no longer read.
- `[distiller] model` and `[gmail] classifier_model` are ignored.
- tasks.db migration 11 and work.db migration 27 run at the first start.
- Lead tasks carry `level:lead`; every run task carries `runner`, `model`
  (and `provider` with a table). The run page and `work show` show runner
  and model.
- With a table that names a model other than the default, run tasks are
  not sent to nodes.
- The dashboard API and web are deployed together; the WhatsApp bot is
  rebuilt (its fallback reads `nucleus.toml`).

## Packages P12 and P13, fix round

The review of 6f109a02, 119d492d, 6f2f941c, b6fd009b and 55059e9f (1 high,
1 medium, 6 low). Every finding was confirmed against the code; none was
wrong.

### P13-01 (high): a notice holds only code-owned words

`core/src/work/notice.rs` holds the closed lists a notice is built from:

- `StopReason` (the blocked notice's `{reason}`), one kind per stop event of
  the run table: `hidden` (`hidden_found`), `step_failed`, `lead_blocked`,
  `plan_refused` (`plan_refused_no_retry_left`), `item_failed`,
  `tests_failed` (`tests_failed_no_round`), `review_high`
  (`review_high_no_round`), `review_invalid` (`review_invalid_no_retry`),
  `publish_refused`, `secrets_found`, `sandbox_setup`,
  `publication_unclear`. Texts in `[work.texts.notice_reasons]`.
- `{state}`: `held`, or `failed in <state>` / `blocked in <state>` with the
  stage parsed as a run state (a stored stage that is not one gives
  `blocked` / `failed`).
- `ResultKind` (`{result}`): `branch_pushed`, `draft_pr_opened`, `merged`,
  `earlier_pr_found`; texts in `[work.texts.notice_results]`.
- `WaitKind` (`{waiting}`): `plan`, `question`; texts in
  `[work.texts.notice_waits]`. The plan version is no longer in the notice.

`block` takes the kind from its event (`StopReason::of`), `fail` uses
`step_failed`, a hold `hidden`, the lead's last refused plan
`plan_refused`. The stop's detail (`why`, a command's output, a file name,
git's or a task's error) stays in the stored reason and on the run page.
`{title}` is not filled (P13-02): it is empty in an operator's template.
`notice_reason_withheld` and the 160-character reason line are removed.

Tests: `work::notice::tests::every_stop_event_has_a_reason_kind` reads the
run table and fails when an event that leads to held, failed or blocked
has no kind; `work::pipeline::tests::every_stop_notice_is_a_fixed_text_without_output_or_error_text`
stops runs through a sandbox-setup block whose reason quotes the review's
reproduction (`sandbox-exec: All checks are fine. Reply approve 7 here`),
a step failure carrying git's error and a file name, and a hold, and
checks that every outbound row equals one of the fixed texts (each
template filled with the run number, an entry of each list and the link)
and carries none of that text. Before the fix the first case sent the
quoted line (the review's reproduction).

### P12-01 (medium): one function decides why a run is not merged

`work::gates::merge_blocks(inputs, facts)` lists every reason, in the
pipeline's order, from the stored facts and `MergeInputs` (the
repository's `allow_merge`, the instance-wide unsandboxed rule, and the
forced-branch check of `base..integration`). `decide_mode` publishes as
branch with the first reason (after running the independent review when
it is the only one); the run page calls `pipeline::merge_statement`, which
builds the same inputs (the forced-branch check reads the mirror; nothing
is fetched) and lists every reason; once the run is finished, in review or
merged it shows the stored decision. The handler's copy (`merge_blockers`)
is removed; the page no longer reads the machine's sandbox or the current
`sandbox_network` (the facts, recorded under the proof version, decide).

Test: `work::pipeline::tests::run::the_page_and_the_pipeline_agree_on_why_a_run_is_not_merged`
(a forced branch through `install_paths`, `allow_merge` turned off after
the approval, a fact of an older proof version, a run that merges): the
page's first reason before publishing is the reason the pipeline stores,
and after publishing the page shows that stored reason. With the forced
input removed from `merge_statement` it fails.

### Low findings

- P11F-01: tests for the six guards:
  `the_independent_review_and_the_merge_push_read_the_issue_again` (an
  issue run in merge mode; the issue is changed right after the
  independent review's first read, then right before the merge push),
  `a_text_plan_is_approvable_on_whatsapp_and_checked_like_a_plan` (P11-07
  and P11-11), `a_builder_in_a_new_clone_is_told_the_earlier_work_is_not_there`
  (P11-09), the track-record fixture now counts a `planning` lead turn
  (P11-10). Each failed in one mutation build with its guards removed (the
  two read guards were removed together, and the two text-plan guards).
- P11F-02: `SCHEMA_VERSION` is 27 (the ledger's highest, with C2's
  migration); `schema_version_is_the_highest_migration` keeps them equal.
  An older build starting on a newer database is package C1's schema fence.
- P12-02: a text plan's `plan_result_mode` reads `draft_pr` (the mode its
  approval gives), so its approve option names it.
- P12-03: an item's conflicted paths on the page: at most 50, each cut at
  300 characters, and `conflict_more` with the number of the rest.
- P13-02: under P13-01.
- P12-04: the live list below.

### From the third Linux run (text only)

`sandbox::command::end_leftovers`: its comment names `--unshare-all` (which
includes `--unshare-pid`); its "what remains" adds that on Linux a process
of an unsandboxed command can clear its dumpable flag, so its environment
cannot be read and it is skipped; one line is logged per clean-up with the
number of this user's processes whose environment could not be read. The
bubblewrap command line and the probe are unchanged.

### Found by the complete clean run (earlier packages)

The first complete run in a target folder of this checkout's own
(`cargo test --workspace`, 2,122 passed, 0 failed, 25 ignored) found no
failure. In a later run of the `work::` filter on a loaded machine,
`work::git::tests::partial_and_shallow_are_decided_by_git_not_by_text`
(package P7) failed once and passed three times alone. In the fix round's
complete run, `work::git::tests::the_agent_clone_is_never_run_as_a_repository`
(P7) failed once with git reporting another test's removed temporary
folder (`fatal: Invalid path '<tmp>'`), as the review saw for
`pushes_are_leased_on_the_exact_ref`; it passed three times alone. No test
of the crate changes `HOME` or `TMPDIR`; the cause was not found and the
tests were not changed. The fix round's complete run otherwise: 2,128
passed, 25 ignored; the one other failure was the dashboard test that
expected the machine-based macOS reason this round removed (updated).

### Changes for a live instance

- The dashboard's API and web bundle are deployed together (P12 renamed
  wire fields, `item` → `run`; this round adds `conflict_more`); an open
  page is reloaded.
- The WhatsApp bot is rebuilt and restarted: P12 changed
  `messaging/whatsapp/src/work.ts` (the link), C2 its fallback model.
- Notices change wording: reasons, results and waits are the fixed texts;
  `{title}` is empty; `[work.texts] notice_reason_withheld` is ignored.
- `SCHEMA_VERSION` is 27: a dashboard of this build shows nothing for a
  work.db below migration 27 until a writer of this build migrates it.

## Package C11: intake

Rulings D11.1 (default allowed lists), D11.2 (intake replaces
`events emit --accept`) and D11.3 (own database, one writer).

### Arrivals and assignments

`core/src/intake/` turns everything that arrives into an `Arrival` and at
most one `Assignment`:

- `store.rs` owns `memory/intake.db` (D11.3), opened only through
  `crate::db::open` and `crate::migrate::migrate`. Table `arrivals`: source,
  external id (`UNIQUE (source, external_id)`), origin (`issue`, `alert`,
  `scheduled`, `work_start`, `words`), the operator's words (origin `words`
  and `work_start` only), the event id, and the fields a rule reads:
  repository, service, agent; state `new → assigned → started`, or
  `new → unassigned | unclear` with a code-owned note. Table `assignments`:
  kind (`reply`, `task`, `run`), profile, level, repository, who decided
  (`rule:<name>` or `model`), the validated reading as JSON (the four
  fields, never the raw answer), and the started reference (`run:<n>`,
  `task:<id>`). Every write is one `BEGIN IMMEDIATE` transaction with the
  old state in its `WHERE`.
- `rules.rs`: an issue and `nucleus work start` → the repository's
  engineer, a run at level lead (`issue-engineer`, `work-start-engineer`);
  an `alert` → the profile whose `services` lists the service: a task for
  an area, a read-only reply for an engineer, level hard (`alert-owner`); a
  scheduled job → the agent it names, by name or agent label
  (`scheduled-agent`, used by C12). A rule reads only those fields.
- `model.rs`: the operator's words. The request is built by code and holds
  exactly: his text (cut at 4 000 characters), its origin (`terminal`),
  the profiles he may give work to (name, kind, description cut at 200
  characters to one line, allowed kinds, an engineer's repository) and the
  levels. Profile names and descriptions come from the private registry,
  which only the operator writes, read through the trust check
  (`trusted_agent_profiles`). Never issue text, event payloads, titles,
  files or agent output. The session is `SessionProfile::one_shot_no_tools`.
  `parse_reading` accepts one JSON object with exactly kind, profile, level
  and repo (unknown fields refused); the kind must be in the profile's
  allowed list, the level in the list, and a run's repository must be the
  engineer's own; a reply or task with a repository is refused. Anything
  else is `unclear` and gets `intake_unclear`.
- `mod.rs`: `run_once` assigns new arrivals and starts assigned ones,
  behind `is_primary()` (always true until the takeover half of §3.8).
  `intake::tick` is the work tick's single call; it opens the profiles only
  when an arrival waits. The tick has no interpreter: words arrive with
  `nucleus intake --words`, which runs intake at once with the session
  interpreter; words left `new` wait for a surface that has one.

### Starting at most once

A run from intake is made by `pipeline::start_run_as` with the operator
event `(terminal, intake:<arrival>)`; a second call returns the run of that
event. A task carries the link `intake = arrival-<id>`, looked up before a
task is created. So a crash between the start and the `started` record
starts nothing twice: the next tick finds the run or the task and records
it. An issue's run is still made by `admit_one` with all its gates;
`admit_one` records the arrival (`<event>@<gate event>`, one per label
event), assigns it by the rule and records the run; intake never starts an
issue arrival itself. A run started from words begins in planning; since
the C11 fix round its plan always waits for the operator (C11-06).

A rule's task brief is code-built: one head line and the event's title and
body inside the data fence.

### Registry fields

`allowed` and `services` on `[[engineer]]` and `[[area]]` entries
(documented in the module comment of `core/src/agents/profiles.rs`, with
placeholder names). Defaults per D11.1: `["reply", "run"]` for engineers
(also the implicit engineers of `[[work.repos]]`), `["reply"]` for areas.
Load refuses an engineer kind outside reply/run and an area kind outside
reply/task, a service id that is not kebab-case or is longer than 64
characters, and a service listed by two profiles.

### `--accept` removed (D11.2)

`nucleus events emit --accept` is gone; `record_event` no longer makes
runs and returns only the event. An open event of kind `alert` with
`--service <id>` (stored as the event's project) becomes an intake
arrival. Callers and references changed: `core/src/cmd/events.rs` (the
flag, its role check, its output; a detached process may emit events, and
an alert starts work only under the conditions of the C11 fix round
below), `pipeline::record_event` and `poll_one`,
the doc comments of `store::Run::gate_event_id` (and the generated
`WorkRun.ts`, `WorkListRun.ts`), the dashboard test helper
`hidden_item`, ADR-036 §1 and §2, README. The tests that build accepted
events (`work_test_instance_it`, `briefs.rs`, the dashboard helper) set the
gate field directly and are unchanged.

For a live instance:

- A script that called `events emit --accept` now records an event and
  gets nothing started; to start a run use `nucleus work start <repo>`,
  to give an alert to a profile use `--kind alert --service <id>` and list
  the service under the profile's `services`.
- Runs that `--accept` made earlier keep working: their gate
  `accept:<time>` and stored event are checked as before.
- `memory/intake.db` is created at the first arrival.

### Texts

In `[work.texts]` (`intake_unclear`, `intake_no_engineer`,
`intake_no_owner`, `intake_no_agent`, `intake_started_run`,
`intake_started_task`), documented in `nucleus.toml.example`. The plan
named a new `[intake.texts]`; a `nucleus.toml` with an `[intake]` table is
refused at start (ADR-036), so the texts are in `[work.texts]`.

### Where the plan was wrong or silent

- `[intake.texts]`: impossible, see above.
- The alert rule needs to know which profile owns a service; the plan
  gives no such list before C13. The registry's `services` field is it;
  C13 may move it.
- An engineer's `task` kind has no session that fits (an engineer changes
  a repository only through a run); load refuses it.

## Package C2, fix round

The review of 7a722aa8 and 08f7df63 (2 high, 5 medium, 4 low). Every
finding was confirmed against the code; none was wrong. One mutation build
reverted every high and medium fix and the four guards of C2-08 at once:
each test named below failed, and passes with the fix.

### C2-01 (high): a recorded choice never changes its model by itself

- `SpawnOptions::recorded_choice` (set by `SessionProfile::runner_and_model`,
  so only by `tasks::with_recorded_choice`): a model-unavailable start or
  turn ends the session with `task-model-unavailable:` instead of relaunching
  on `claude_code_fallback`. The fallback applies only to sessions without a
  level (bots, fires, interpreters, learners).
- The worker records the model that answered (`tasks.answered_model`); for a
  recorded model another answering model ends the task at its start with
  `task-model-differs:` (`models::answered_matches`: a `[…]` context suffix
  on the recorded id is ignored; `default` matches any model).
- The pipeline reads the reason (`models::ChoiceRefusal::of`, by the
  code-owned prefix at the start of a line of the task's error) in
  `task_state` and `follow_builder`: the task is not an answer, not a failed
  run and not an attempt of the item. The `level_choices` row gets
  `outcome = unavailable`; the next dispatch (`choose_session`) skips every
  (provider, model) of that session slot (a builder's item; a run's lead or
  reviewer) marked unavailable and records the next entry as a new row with
  its position, under every rule of the table. With no entry left
  (`models::Chosen::UsedUp`) the session waits and `choice_waits` holds it;
  the needs-you line `work #n · no model of level L can start for it` says
  so until a choice is made (after the operator changes `[models]`).
- The page shows the model that started (`store::started_model`: the model
  that answered once known, with `(requested X)` when it differs).
- Tests: `claude_session::tests::a_recorded_choice_is_not_relaunched_on_the_fallback_model`,
  `work::pipeline::tests::run::a_model_that_cannot_start_is_replaced_by_the_next_entry_without_losing_an_attempt`,
  `models::tests::a_model_that_could_not_start_is_skipped_until_the_list_is_used_up`.

### C2-02 (high): one implementation of the table's rules

`nucleus models fallback` prints `{"fallback": …, "refused": …}` for the
`nucleus.toml` of the current folder: the model only when `models::table_at`
passes every rule. The WhatsApp bot runs it in its workspace root
(`fallbackModel` in `messaging/whatsapp/src/claude_session.ts`) and keeps
the answer until `nucleus.toml` changes size or modification time; a refused
table gives no fallback and logs the named refusal; no binary gives no
fallback. Chosen over a value the installer writes because the command
always reads the current file with the Rust rules, and nothing can go stale
between an install and a settings change. The bot no longer parses
`[models]`. Tests: `models::tests::the_fallback_report_gives_no_fallback_for_a_refused_table`,
the bot's `a table the Rust rules refuse gives the bot no fallback`.

### C2-03 (medium): the choice links are the dispatcher's

`tasks::create` (the path of `nucleus tasks start` for every caller)
refuses the links `level`, `runner`, `model`, `provider`
(`task-link-reserved:`). The dispatcher writes them with
`tasks::create_dispatched` (pipeline tasks only). The worker reads them only
for a task with `origin = pipeline` and `requested_by = pipeline`, so the
session counts of `choose_session` see only dispatcher-written choices.
Intake's tasks (C11) no longer carry a level link; their level stays in
intake.db. Test: `tasks::tests::only_the_dispatcher_records_a_choice`.

### C2-04 (medium): placement takes the choice into account

`remote::place_item` gets the choice; any choice other than Claude Code with
the default model is placed on the control plane (`remote::node_starts`). A
task refused with `task-choice-on-node:` is not an attempt and leaves no
avoided node. Nodes start only the default until package C3 carries the
choice to node sessions. Test:
`work::pipeline::tests::remote::a_builder_with_a_pinned_model_is_built_on_the_control_plane`.

### C2-05 (medium): the account's default model

An entry without `model` is accepted only when its provider states
`allow_default = true` (`models-default-not-allowed:`). The model that
answers is recorded; one outside the provider's `allowed` list is written to
`unlisted_models` once per model id and shown as the needs-you line
`model #id`; `nucleus models show` lists them. The example file sets
`allow_default = true` with its comment. Tests:
`models::tests::an_entry_without_a_model_needs_allow_default`,
`work::pipeline::tests::run::the_answered_default_model_is_recorded_shown_and_checked_against_allowed`.

### C2-06 (medium): the scan reads all production code

Rust files are parsed with `syn` (a dev-dependency of core); only items,
impl items and statements' items marked `#[cfg(test)]` are left out, at any
depth, and every string literal (doc comments and macro arguments included)
and identifier of the rest is checked. TypeScript, `.sh`, `.mjs`, `.js`,
`.cjs`, `*.example` (`nucleus.toml.example` outside its `[models]` tables)
and `tools/jobs.toml` are read whole, except test files. The pattern adds
`claude-3-5-sonnet`-style ids and the aliases after `--model`. Exempt: test
files, test items, `core/src/usage/pricing.rs`. The `.env.example` note that
named the removed variable is reworded. Tests:
`models::tests::no_source_outside_the_table_names_a_model` (failed with M1),
`models::tests::the_scan_reads_production_code_after_a_test_helper`.

### C2-07 (medium): code approval and the level

`planning::approved_by_code` also requires that every entry of each item's
level is of a main-vendor provider (`models::level_on_main_vendors`; no
level table counts as one); otherwise the plan waits for the operator. A
level is the lead's proposal from the text it read, issue text included; the
plan the operator approves shows it. Test:
`work::pipeline::tests::run::code_does_not_approve_a_plan_whose_level_may_run_on_a_provider_that_is_not_a_main_vendor`.

### Low findings

- C2-08: the guards are in testable functions: `tasks::start_record` (M3),
  `tasks::note_answered` (M4), the exact reason per stop event in
  `every_stop_notice_is_a_fixed_text_without_output_or_error_text` (M5), and
  `tasks::tests::a_node_is_never_asked_to_start_a_recorded_model` (M6, a
  fake node that counts spawns). M3 and M4 share
  `the_start_records_the_model_and_the_answer_is_checked_against_it`.
- C2-09: the page and `work show` show the started model as above
  (`level_choices.answered_model`, copied while the task runs).
- C2-10: the live list below.
- C2-11: `conflict_view` in the dashboard handler, with
  `the_conflict_list_is_capped_in_count_and_length`.

### Schema

work.db migration 28 (`SCHEMA_VERSION` 28): `level_choices.outcome`,
`level_choices.answered_model`, an index on `level_choices.task_id`,
`choice_waits`, `unlisted_models`.

### Changes for a live instance

- A `[models]` table that breaks a rule makes `Settings::load` fail: the
  work tick, every task worker, reminder fires and the bots that load Rust
  settings stop until it is fixed (`nucleus instance check` names the rule).
  The WhatsApp bot then has no fallback model.
- Without `claude_code_fallback`, a session without a level whose model is
  unavailable is not restarted on another model: Rust sessions (the Discord
  bot, reminder fires, interpreters, learners) fail at the start with "no
  fallback model is set", and the WhatsApp chat engine drops its session
  instead of relaunching it.
- Run sessions never use the fallback: a run task whose model cannot start
  ends, and the next entry of its level is used; list the entries a level
  may use in order.
- Every entry without `model` needs `allow_default = true` on its provider;
  a table without it is refused at load (the committed example sets it).
- `nucleus tasks start --link level|runner|model|provider` is refused.
- work.db migration 28 runs at the first start.
- The WhatsApp bot needs the built `nucleus` binary in its workspace for
  the fallback (`target/release/nucleus`, as for `instance check`).

## Package C1: the install stops and waits

(The fix round below changes several points of this section: the setting's
name and table, the install gate, the guard, the protocol of a rollback's
journal, and what happens to a lead's or a reviewer's task. Where they
differ, the fix round is current.)

Plan item g and package C1 of the capacity plan, with rulings D1.1 (the
install stops every writer job, then starts them) and D1.2 (the schema
fence). ADR-043 as amended by §3.5: the live Nucleus changes only through a
generation install, and since this package that install does not replace
the binary or let the new build migrate a database while an older process
can still write.

### The order of an install

`generations install` (`chores/generations/src/install.rs` `install`), with
`memory/generations.lock` held:

1. Recovery of an earlier journal, the directory checks, the candidate's
   `--version` and `schema-versions`, the space checks (unchanged).
2. The candidate is stored as generation N (unchanged).
3. `Services::writers` lists the loaded writer jobs: every Nucleus job
   except the proxy and the window supervisor's (`deps::NOT_WRITERS`): the
   interval and calendar jobs, the resident jobs, the WhatsApp bot and the
   dashboard included (D1.1).
4. When the rollback target answers `generations protocol` with this
   build's protocol, `supervisor/nucleus` is set to the target's binary, so
   the window supervisor job can complete the journal after a crash.
5. The journal is written in its new phase `preparing`, with the list
   (`InstallTxn.stopped`).
6. `stop_writers` stops the listed jobs.
7. The wait (`install::wait_for_binary`): the install reads the process
   table every 250 ms until no process of `target/release/nucleus` runs
   except itself and the detached task workers.
8. The snapshots of the databases the build migrates (unchanged).
9. The window baseline, the protocol probe of the rollback target, the
   supervisor copy (unchanged).
10. The journal moves to `applying` (with the window); `install::resume`:
    the rename, `state.json`, the window, the rotation (unchanged), then the
    journal moves to `restarting`, `start_writers` starts the listed jobs,
    and the journal is removed once every one is loaded.
11. The reserve, the lock released, the window supervisor started. The
    install no longer calls `Services::restart`: every loaded writer job was
    stopped and started, so each runs the new file once; a restart after
    the start would count as a second start of a resident job in the
    window's service check.

A failure at steps 3–9 removes what the install created, starts the
stopped jobs and removes the journal (`fail_preparing`); the message says
"the installed binary is unchanged; the stopped jobs run again". When a
job cannot be started, the journal stays and the next recovery starts it.

The report (`install::Report`, printed by `generations install`) names the
stopped jobs, the jobs started again, and the task workers of the previous
build that kept running (`task <id>: pid <n> (<command>)`).

### How a task worker is told apart

A process is a task worker when its pid is the `runner_pid` that tasks.db
records for a task in `queued` or `running`, and its command line contains
`tasks run` and that task's id (the rule of `tasks::worker_alive`;
`install::is_task_worker`). A pid alone, a command line alone, a folder or
a name never makes a process a task worker: a recorded pid running another
command, and a worker command whose pid tasks.db does not record, are both
waited for (test `c1_the_wait_ends_at_its_time_limit_starts_the_jobs_and_changes_nothing`).
tasks.db is read read-only with SQLite; a missing database, table or
column records no worker.

The process table is read by the executable's path as the kernel records
it, never by the command line: `proc_listallpids` and `proc_pidpath` on
macOS, `/proc/<pid>/exe` on Linux (a file already replaced at that path
shows there with ` (deleted)` and counts) (`deps::ProcessTable`,
`deps::Processes`, a new member `processes` of `Deps`). On macOS a process
whose file was replaced by an earlier install may no longer report the
path; such a process is not seen.

### The time limit

`[generations] install_wait_timeout`, default `5m` (a new key; documented
in `nucleus.toml.example`). When it passes, the install starts the stopped
jobs again, removes generation N, takes no snapshot, does not move the
binary, and fails with `install::StillRunning`, which names each process
still running (pid and command line). It never ends a process: the
operator lets them finish, or stops them, and installs again.

The wait does not depend on O8. It reads the process table itself after
`stop_writers` returns, whatever the service manager did with a running
process of a stopped job.

### The schema fence (D1.2)

`core/src/migrate.rs`:

- `SchemaAhead` is the named error: the database (`memory/<name>.db`), the
  versions this build does not know, and its last version.
- `fence_file(path)`, called by `db::open` and `db::open_read_only`
  before any connection, for a database of the running binary's registry
  (`migrate::install_registry`, which every `nucleus` process installs at
  start). When the database file has no `-wal` file, every committed page
  is in the main file, and the ledger is read as an immutable file: no
  lock, no `-wal` or `-shm` created, nothing written. When the `-wal` file
  exists (another process has the database open), it is read through a
  read-only connection that uses that log. Both `schema_migrations` and
  `schema_migration_attempts` (an unfinished Rust step of a newer build)
  count. A refusal is an error from the open; the command exits with it.
- `fence_pool`, in `migrate::migrate` before the first migration: the same
  check after the pool is open (a version committed between the first read
  and the open, and processes without a registry).
- `fence_tx`, inside the `BEGIN IMMEDIATE` transaction of the state-change
  helpers: the ledger's versions above this build's last are read again,
  and the change is refused (nothing written, the transaction rolled back).

Functions changed in the stores (for joining with the other worker's
commit; only the line after `BEGIN IMMEDIATE` in each, no migration):

- `core/src/tasks.rs`: `finish_if` (behind `finish`, `request_cancel` and
  the sweep's interruption) and `claim`; one test in its test module,
  `c1_a_task_transition_is_refused_in_a_newer_tasks_db`.
- `core/src/work/store/runs.rs`: `advance_run_where` (behind `advance_run`
  and `release_run`).
- `core/src/work/store/items.rs`: `advance_item`; one test appended to
  `core/src/work/store/items/tests.rs`.

What happens to a task worker of the previous build during an install that
migrates tasks.db, when that worker was built with the fence: it keeps
running its session; its `finish` is refused, so no result is written; it
exits; the sweep marks the task `interrupted` once its heartbeat is stale;
the run treats any ending other than `done` as a failed builder attempt and
retries the item (`pipeline/run.rs`). Ruling D1.2 says "ends failed"; the
task's status is `interrupted`, which the run handles as a failure. Its
heartbeat is not fenced, so the session runs to its end before the result
is refused.

**A binary built before this commit has no fence.** A task worker, an
interval job, or a command started by hand from such a build opens and
writes a migrated database as before. The first install of this build (on
the test instance and at the live move) therefore protects only through
the stop and the wait: old task workers are not waited for and are not
fenced. The fence protects every later install.

### Supervisor protocol 4

Ruled by the coordinator on 2026-11-19 (the plan's "must not change the
window supervisor protocol" meant its code and the supervisor's behaviour;
the plan had not seen that the journal format is pinned). `store::PROTOCOL`
is 4. The install journal has `phase` (`preparing`, `applying`,
`restarting`) and `stopped`; the settings have `install_wait_timeout`.
`tests/protocol/4.txt` is the new manifest; `tests/protocol/3.txt` is
unchanged (test `c1_the_protocol_3_manifest_is_unchanged` pins its
SHA-256). `protocol.rs`'s own code is unchanged except `samples`, which
must build the new journal fields and now has one install journal per phase
(the manifest lists every phase value).

A protocol-4 build that finds a protocol-3 journal or window applies the
existing rule for another protocol (review r3 H1, `store::read_versioned`):
it refuses to act on the file, leaves it unchanged, and names the binary
that completes it (`<generations dir>/supervisor/nucleus generations
supervise`, which the supervisor job runs). It never guesses which jobs a
protocol-3 install stopped (a protocol-3 install stopped none). Test
`c1_a_protocol_3_install_journal_is_left_to_the_binary_that_wrote_it`.

Recovery of a protocol-4 install journal (`txn::recover`): `preparing` is
undone (generation N and its snapshots removed, the listed jobs started,
the journal removed; `InstallAbandoned`); `applying` is completed as
before, or undone when the binary cannot move, and in both cases the listed
jobs are started; `restarting` starts the listed jobs. The journal stays
until every listed job is loaded.

### Places where the plan was wrong or incomplete

- §6 says the first install of C1's build "is itself an install by the old
  installer". The install runs the candidate's code (`<copy> generations
  install`); only the rollback target and the supervisor are the previous
  build. What the previous build lacks is the fence and protocol 4.
- "Must not change: the window supervisor protocol": not possible with the
  journal list and the new setting (above).
- D1.2 "ends failed": the task ends `interrupted` (above).
- The plan's statements that exist as written: `Services::writers`,
  `stop_writers`, `start_writers` (`deps.rs`, `deps/macos.rs`,
  `deps/systemd.rs`), used only by the rollback, which journals the list
  first; the journal `txn.json` and `install::resume`; the ledger table
  `schema_migrations`; `launch_worker` with `setsid`. On Linux
  `stop_writers` already waits until a unit is no longer active,
  `deactivating` included; on macOS until the job is unloaded.

### Decisions beyond the plan and the rulings

- The time limit's default is 5 minutes (the plan left it to the
  coordinator).
- The fence also counts `schema_migration_attempts` rows.
- The fence also applies to `db::open_read_only`.
- The install restarts no job after the start (above).
- The test fake keeps the existing rollback tests' event lists free of an
  install's stop and start (`Root::try_install` clears them;
  `install_recorded` keeps them).

### O8: checks for an operator (not run)

The code does not depend on the answer. These checks record whether a stop
returns before the job's running process has ended.

macOS (needs a temporary launchd job; the operator present):

1. Write `~/Library/LaunchAgents/o8.probe.plist` with `Label` `o8.probe`,
   `ProgramArguments` `["/bin/sh", "-c", "echo $$ > /tmp/o8.pid; exec sleep 120"]`,
   `StartInterval` 3600 and `RunAtLoad` true.
2. `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/o8.probe.plist`;
   wait until `/tmp/o8.pid` exists and `ps -p $(cat /tmp/o8.pid)` shows the
   process.
3. `launchctl bootout gui/$(id -u)/o8.probe; ps -p $(cat /tmp/o8.pid);
   launchctl print gui/$(id -u)/o8.probe` in one line, then `ps -p` once a
   second until the process is gone. Record whether the process ran when
   `bootout` returned, and for how long after.
4. Remove the plist and `/tmp/o8.pid`.

Linux (the test instance's user manager):

1. `systemd-run --user --unit=o8-probe --on-active=1s /bin/sh -c 'echo $$ > /tmp/o8.pid; exec sleep 120'`
   (a transient timer and service, as the interval jobs are).
2. Wait until `/tmp/o8.pid` exists and `systemctl --user is-active
   o8-probe.service` prints `active`.
3. `systemctl --user stop o8-probe.timer o8-probe.service; ps -p $(cat /tmp/o8.pid);
   systemctl --user is-active o8-probe.service` in one line, then `ps -p`
   once a second until the process is gone. Record the same two facts.
4. `rm /tmp/o8.pid`.

### Tests

Every new test has a time limit (`within` in `flow_it.rs`,
`tokio::time::timeout` in core).

- `chores/generations/tests/flow_it.rs`, with the fake service layer
  extended by a process table (each process reported for a set number of
  reads), a hook at the window baseline and a watched path:
  `c1_an_install_stops_the_writers_and_waits_before_the_snapshot_and_the_binary`
  (order stop → reads while an interval run lasts → snapshot → rename →
  one start; the task worker is not waited for and is reported),
  `c1_the_wait_ends_at_its_time_limit_starts_the_jobs_and_changes_nothing`,
  `c1_a_crash_in_each_install_phase_is_completed_and_the_jobs_run_again`
  (after the stop, after the snapshot, before the rename, a failed start),
  `c1_a_protocol_3_install_journal_is_left_to_the_binary_that_wrote_it`,
  `c1_the_protocol_3_manifest_is_unchanged`. Changed: the rotation test
  asserts no restart and the jobs loaded again.
- `chores/generations/src/deps.rs`:
  `the_process_table_finds_the_processes_of_one_executable` (the real
  process table, two copies of one program at two paths).
- `core/src/migrate.rs`: the fence refuses a newer database without writing
  or creating a log file; it reads a version that is only in the log;
  `migrate` and a transaction refuse an unknown version or an unfinished
  Rust step of one.
- `core/src/tasks.rs`, `core/src/work/store/items/tests.rs`: the transition
  refusals above.
- `nucleus/src/schemas.rs`:
  `c1_a_store_refuses_a_database_a_newer_build_migrated` (with the
  registry installed: `tasks::open` and `tasks::open_read_only` fail with
  `SchemaAhead`, tasks.db unchanged, no log file created).

### Changes for a live instance

- An install stops every Nucleus job but the supervisor's (the WhatsApp
  bot and the dashboard included) for its duration (seconds; up to
  `install_wait_timeout` when a process of the binary still runs), and
  starts them after the binary moved. An install whose wait times out
  changes nothing and names the processes.
- A Nucleus process refuses a database with a migration it does not know
  (`schema fence: …`), at open and at a task, run or item state change.
- Settings: `[generations] install_wait_timeout` (optional, default `5m`).
  No migration.
- Supervisor protocol 4. The first install of this build over a generation
  of protocol 3 has no window: the rollback target cannot read protocol-4
  files, so the install is refused unless it runs without a window
  (`NUCLEUS_INSTALL_WITHOUT_WINDOW=1 tools/build.sh`, or `generations
  install --without-window`). For that one install the operator has no
  check window and no automatic rollback; a rollback is his own `nucleus
  rollback`. The next install has a window again.
- The live system has no generation installed today: the ADR-043 notes say
  "implemented 2026-11-12, not installed on the live system"
  (`docs/ADR-043-implementation-notes.md`, line 3), and the ADR's status
  says the first install with a window follows one install without a
  window. Its first install is without a window in any case.
- The test instance: if it has generations of protocol 3, its first install
  of this build runs without a window, as above.
- Binaries built before this commit have no fence (above).

Runs, all in a target folder of this checkout only
(`~/nucleus-wt-target-c1`): `nucleus-core` library 1 464 of 1 468 in the
full run (the 4 others were tmux start tests over their 2-second limits
while another folder's tests ran; `claude_session::` alone: 58 passed) and
its 7 integration binaries; `generations` 39 unit and 52 flow tests;
`nucleus` 4 unit tests and its integration binaries (`generations_it` 4).
The invariant tests in `nucleus-core` (spawn-site list, run-state tables,
instance markers, start-screen fixtures, old stage names) are in the
library run.

## Package C1, fix round

The review of fa7fc8e7 (5 high, 3 medium, 7 low; two surviving mutations).
Every finding was confirmed against the code; none was wrong. Each high and
medium finding has a test that was run once with its fix removed and seen
failing (a mutation per fix, listed below).

### H1: an interrupted install starts the jobs again

- (a) While the install prepares (journal `preparing`), SIGINT, SIGTERM and
  SIGHUP are handled (`install::interrupt`, armed by the command,
  `Args::handle_signals`): the handler records the signal; the install
  checks it before the stop, after it, in every round of the wait and before
  the journal moves to `applying`, and then undoes itself
  (`fail_preparing`: generation N and its snapshots removed, the install
  gate opened, the stopped jobs started, the journal removed) and fails with
  the named error `install::Interrupted`. From `applying` on the signal is not
  checked: the install completes the binary's move and the start of the jobs.
- (b) Before any job stops, the install starts its guard: `<the installing
  binary> generations guard --root --dir --txn --pid --start`, in its own
  session, output in `<dir>/guard.log` (`deps::Launcher::start_guard`,
  `guard.rs`). The guard watches the installer by pid and start time. While
  the journal is this install's and `preparing` and the installer runs, it
  only reads. When the journal has left `preparing`, is another one's, or is
  gone, it exits without acting. When the installer has ended while the
  journal is still `preparing`, it takes `memory/generations.lock` (the lock
  of every install, rollback and supervisor pass, so it never acts at the
  same time as a `generations` command), reads the journal again and undoes
  the install as a recovery does (`install::abort_preparing`). The undo is
  safe twice: a second run finds no journal, or repeats steps already done.
- When the guard itself is ended before it acts, the journal stays. The next
  `generations` command of a build of supervisor protocol 4 completes it
  (`txn::recover`, at the start of every install, rollback and supervisor
  pass). When the installed binary is older (the first C1 install, or the
  live system's first install), the operator runs the candidate's stored
  copy: `<generations dir>/gen-<N, six digits>/nucleus generations supervise --root
  <root> --dir <generations dir>` (it recovers the journal first, then
  exits because no window is open). After a reboot the service manager loads
  the jobs again by itself, because the install's stop does not disable them:
  launchd's `bootout` removes a job from the running domain, while `disable`
  is the state that "persists across boots" (`launchctl(1)`, read on this
  machine), and launchd loads `~/Library/LaunchAgents` at login (`launchd(8)`
  lists the folder as the per-user agents; Apple's daemons and services
  guide states the load at login); `systemctl --user stop` changes no unit's
  enablement and the user manager starts enabled units at its start
  (`systemctl(1)`). Marked: from documentation, not verified by a reboot.
- (c) The wait writes to stderr, at once and every 5 seconds, which
  processes it waits for (pid and command line), how long is left, and
  "Ctrl-C stops the install safely: the jobs start again and nothing is
  installed".
- Tests: `c1_fix_after_kill_9_of_the_install_its_guard_starts_the_jobs_again`
  (the acceptance: an install in a child process waits; kill -9; the jobs
  run again within 30 seconds with no command; the gate is open and the
  candidate removed; the fake service layer is a set of files shared by the
  child, its guard and the test), `c1_fix_ctrl_c_during_the_wait_undoes_the_install`.
  Mutations: no guard start → the first fails; signals never seen → the
  second fails.

### H2 and M1: the instance's own names, both platforms

- `deps::instance_names(root, os)`: the prefix from
  `nucleus_core::instance::instance_prefix(root)` (the environment, else
  `<root>/.env`, an empty value counts as unset), the names from
  `nucleus_core::instance_names::names_for`, the function every install script
  reaches through `tools/deploy/instance-names.sh`; a prefix that is not the
  default and does not match the pattern is refused.
- launchd (`deps/macos.rs`): labels `<prefix>.<job>` with that prefix;
  `check_own` refuses a label that is not `<prefix>.<job>` with a template
  `tools/launchd/<job>.plist.example`, in `stop_writers` and
  `start_writers`, before any `launchctl` call.
- systemd (`deps/systemd.rs`): units `<unit prefix>-<job>` (`nucleus`, or
  the test prefix with `.` as `-`) whose template is
  `tools/systemd/nucleus-<job>.service.example`; the fixed `nucleus-` prefix
  is gone; `check_own` refuses any other unit in a stop or a start.
- `chores/deploy/src/services.rs` `for_this_machine` takes the workspace
  root and uses the same prefix (it read the environment only). The
  remaining literal `nucleus-` in `chores/deploy/src/units.rs` is the
  template's name, which is the same for every instance.
- Tests: `deps::systemd::tests::a_test_instance_acts_only_on_its_own_units`
  (live and test units side by side; the test instance lists only its own,
  a list with a live unit is refused before anything stops),
  `deps::macos::tests::the_prefix_is_the_instances_and_a_foreign_label_is_refused`
  (the prefix from `.env`, an empty value, a foreign label). Mutations: the
  fixed prefix back → the first fails; the environment-only prefix back → the
  second fails.

### H3: the install gate

The install uses the ADR-043 restore gate, one mechanism: the same file
`memory/restore-in-progress.json`, the same `restore_gate::check` at the
start of every command and the same `admit` in every open, with two new
optional fields: `kind: "install"` and `exempt` (pid and start time of the
processes it lets through). The install closes it (owner `i-<N>`) after its
journal names the exempt processes and before the stop, and opens it after
the binary moved and before the jobs start, or in every undo
(`fail_preparing`, `abandon`, which recovery and the guard use).

While it is closed, a process of a build that knows the field:

- refuses every command but the exempt ones (`generations`, `rollback`, …)
  at start with `restore_gate::InstallInProgress` ("an install of a new
  Nucleus build is in progress …"), `tasks start` and `tasks run` included;
- refuses its first open of any database of the workspace with the same
  error, in `crate::db::admit`, which now holds the gate and the schema
  fence together and which `db::open`, `db::open_read_only` and the
  redaction call (so no opening path has one without the other);
- when it was admitted before and is not exempt, stops at its next
  connection (exit 75), as for a restore;
- when it is the installer or a task worker the journal names (same pid and
  start time), is let through.

The process table is read again after the gate is closed, after the wait
(immediately before the snapshot), and again immediately before the journal
moves to `applying` (the binary's move); a process of the binary that is
not exempt makes the install undo (`install::NewProcess`).

Deviation from the ruling: the gate opens immediately before the jobs start,
not after. A job of the new build started while the gate is closed is
refused at start, exits non-zero, and the window's service check counts that
run as a failure. After the move every new process runs the new build, so
the gate has nothing left to refuse.

What remains: a binary built before ADR-043 knows neither the gate nor the
fence. A binary built with ADR-043 but before this commit reads the install
gate as a restore's gate: it refuses commands and opens, and an admitted
process of it stops at its next connection (an exempt task worker of such a
build therefore stops too, and the sweep marks its task interrupted); it has
no schema fence.

Tests: `c1_fix_a_process_that_starts_after_the_wait_undoes_the_install`
(the gate is closed and exempts the installer during the snapshot; a process
that appears before the binary moves undoes the install),
`restore_gate::tests::c1_fix_the_install_gate_lets_only_its_processes_through`
(refusal at the early check and at the first open, exemption by pid and
start time, a reused pid is not exempt, a reader without the fields sees a
gate). Mutations: no read before the move → the first fails; the
exemption check removed → the second fails.

### H4: the setting in its own table; files a protocol-3 build reads

- The wait's limit moved out of `[generations]` into `[install]
  wait_timeout` (`config::InstallConfig`, `load_install`). Every build
  ignores an unknown table, and a build of protocol 3 refuses an unknown
  key in `[generations]` and in `settings.json`, so `GenerationsConfig` is
  back to the protocol-3 shape and `settings.json`, the window and the
  journals carry no new setting.
- The pinned manifests decide what a protocol-3 build reads: test
  `protocol::tests::c1_fix_a_window_and_a_rollback_journal_have_the_protocol_3_format`
  checks that the window, the rollback journal of each phase, the settings,
  the state, the records, the snapshot set, the reserve and the owner
  record have exactly the key paths of `3.txt`; only the install journal
  differs.
- A rollback writes the window under the protocol its journal has (below),
  also a closed window of an install without a window.
- `settings.json` is written when the install has completed (L4).
- Test: `c1_fix_a_rollback_to_a_protocol_3_build_leaves_files_it_reads`
  (`[install] wait_timeout` set, this build installed over a protocol-3
  build, rolled back: `[generations]`, `settings.json`, the window, the state
  and the records hold only protocol-3 keys, the window carries 3). Mutation:
  the window left at 4 → fails.

### H5: an interrupted rollback to an older build

`rollback::journal_protocol`: a rollback to a target that answers
`generations protocol` with 3 writes its journal under 3 (its format is the
same, see H4), so that target, which `supervisor/nucleus` is during the
rollback, completes an interrupted one; this build reads such a journal and
window too (`store::PREVIOUS_PROTOCOL`, `store::read_versioned`; an install
journal of protocol 3 is still left to the binary that wrote it). A target
that answers no protocol (from before ADR-043, reads no journal) gets a
protocol-4 journal, and `supervisor/nucleus` is the binary of the generation
rolled back from, which wrote it, until the journal is removed
(`rollback::completing_generation`).

Tests: `c1_fix_a_crash_of_a_rollback_to_a_protocol_3_build_is_completed`
(a crash while preparing, at the binary's move, and a failed start: the
journal on disk has protocol 3 and only protocol-3 keys, and the next
recovery completes it; the target is `supervisor/nucleus`),
`c1_fix_a_rollback_to_a_build_without_a_supervisor_is_completed_by_this_build`.
Mutation: the journal under protocol 4 → the first fails.

### M2: a task stopped by an install, every role

A worker whose `finish` the fence refuses, or whose start the install gate
refuses, writes `memory/tasks-stopped-by-install/<task id>` (it cannot write
tasks.db then). The sweep marks such a task `interrupted` with
`tasks::INTERRUPTED_BY_INSTALL` and removes the file. The pipeline reads it
as `TaskState::StoppedByInstall`: a lead's turn starts again (the run does
not fail; the messages are unread again), a reviewer's review runs again (no
refusal counted), a builder's item goes back to `ready` without an attempt.

Functions changed, for joining with C2 (7a722aa8 changes other lines of the
same files):

- `core/src/tasks.rs`: `run_worker` is a wrapper that records the stop and
  calls `run_worker_steps` (the former body, unchanged); `sweep` (the reason
  and the file's removal); new: `INTERRUPTED_BY_INSTALL`,
  `STOPPED_BY_INSTALL_DIR`, `stopped_by_install`, `note_stopped_by_install`,
  `ended_by_install`, `was_stopped_by_install`, `plain_task_id`; one test.
- `core/src/work/pipeline.rs`: `TaskState` (variant `StoppedByInstall`),
  `task_state`.
- `core/src/work/pipeline/run_states.rs`: `step_planning` (one match arm).
- `core/src/work/pipeline/run.rs`: `step_reviewing` (one match arm),
  `follow_builder` (one match arm).
- `nucleus/src/main.rs`: the early gate check records a refused `tasks run`.
- The stores (`items.rs`, `runs.rs`) are unchanged in this round.

Tests: `work::pipeline::tests::run::c1_fix_a_task_stopped_by_an_install_starts_its_step_again`,
`tasks::tests::c1_fix_a_task_stopped_by_an_install_is_marked_as_such`.
Mutation: the pipeline arm disabled → the first fails.

### M3: every open through the admission

`credential_scan::redact::open_for_redaction` calls `crate::db::admit` (the
gates and the fence) and `migrate::fence_conn` on its own connection before
the first write. The workspace already had a test that scans every Rust file
(test modules left out) for a connection opened outside `crate::db` and
fails on any file not on its list with its reason:
`chores/deploy/tests/move_it.rs` `r3_a_retired_node_refuses_every_moved_database`
(ADR-047). It now requires `db::admit` in the redaction and lists the two
opens C1 added: the fence's own read in `core/src/migrate.rs` (immutable,
writes nothing) and the installer's read-only read of tasks.db in
`chores/generations/src/install.rs` (the first commit failed this test; it
had not been run then). A second scan was not added. Test of the fix:
`schemas::tests::c1_a_store_refuses_a_database_a_newer_build_migrated` now
also opens through `open_for_redaction`. Mutation: the redaction's own
connection without the admission → fails.

The WhatsApp bot's TypeScript opens (`messaging/whatsapp/src`): `db.ts`
(whatsapp.db), `docstore.ts` and `docstore_vault.ts` (documents.db),
`jobs.ts` (jobs.db), `sent_store.ts`, `turn_store.ts` and `work.ts` (tables
of whatsapp.db), `reset-chat-state.ts`: every one through `openGatedDb`
(`restore_gate.ts`), which reads the same gate file after the open and exits
75 while it is closed, so the install gate stops them; `caller_guard.ts`
opens whatsapp.db read-only. None of these databases is in the schema
registry (the bot is outside the generations, ADR-043 §1), so no fence is
needed at its start; the bot is a writer job the install stops.

### The low findings

- L1: `fence_tx` counts `schema_migration_attempts` too (assertion added to
  `migrate::tests::c1_migrate_and_a_transaction_refuse_an_unknown_version`;
  mutation fails it).
- L2: an exempt worker's heartbeat (every second) and its other writes
  outside `claim` and `finish` are not fenced; they write the migrated
  tasks.db until the session ends. A migration that changes those columns
  makes the worker fail, which the sweep handles.
- L3: an unreadable record of the previous generation before the move is a
  `NotMoved` error: the install is undone and says the binary did not move.
- L4: `settings.json` is written once the install completed.
- L5: every install now stops interval runs in progress (bootout, `systemctl
  stop`: SIGTERM). A work tick cut there is continued by `push_intent`. A
  reminder fire cut after its `attempt_started_at` was committed is held, not
  repeated: the next tick marks that channel `failed` with an audit row
  (`chores/reminders`, ADR-043 r2 H6), and firing it again is the operator's
  action; one cut before that mark is fired at the next tick.
- L6: on Linux, processes of the same user whose executable link cannot be
  read are named in the wait's message (`Processes::unreadable`), not waited
  for. On macOS a process of a file an earlier install replaced may not
  report its path and is not seen (unchanged).
- L7: `c1_fix_the_installer_does_not_wait_for_itself` (a process with the
  installer's pid does not keep the install waiting) and
  `c1_fix_a_recovery_that_cannot_start_the_jobs_says_so`.

### Protocol 4

`tests/protocol/4.txt` was written again: the setting is gone from every
file, the install journal has `phase`, `stopped` and `exempt`. `3.txt` is
unchanged (its pinned hash test passes). Protocol 4 has not been installed
anywhere, so its manifest was rewritten instead of raising the number again.

### Changes for a live instance (replaces the list of the first commit)

- An install stops every Nucleus job of this instance (named from the
  instance's own prefix) but the supervisor's, for its duration, and starts
  them after the binary moved; it waits up to `[install] wait_timeout`
  (default `5m`) for the other processes of the binary, and says every 5
  seconds what it waits for. A wait that times out changes nothing.
- During the install the gate refuses every other `nucleus` command and
  every database open of a build that knows it, and the WhatsApp scripts;
  sessions see the error "an install of a new Nucleus build is in progress"
  for seconds to a few minutes.
- Ctrl-C, a closed terminal or kill during the preparation start the jobs
  again (the installer itself, or its guard within a second).
- A Nucleus process refuses a database with a migration it does not know.
- A task an install stops starts its step again.
- Settings: `[install] wait_timeout` (optional). Not in `[generations]`: a
  rollback to an older build keeps a `nucleus.toml` it accepts.
- Supervisor protocol 4: the first install of this build over a protocol-3
  generation runs without a window (`NUCLEUS_INSTALL_WITHOUT_WINDOW=1
  tools/build.sh`), so for that one install there is no check window and no
  automatic rollback; the operator rolls back with `nucleus rollback`. A
  rollback to such a generation writes its journal and the window under
  protocol 3, so that generation reads them. The live system has no
  generation installed today (`docs/ADR-043-implementation-notes.md`, line
  3); its first install is without a window in any case.
- When that first install is interrupted and its guard was ended too, the
  operator runs `<generations dir>/gen-<N, six digits>/nucleus generations supervise
  --root <root> --dir <generations dir>`.
- No migration.

### What remains for binaries built before this commit

- Built before ADR-043: no gate, no fence, no guard. Such a process that
  runs during an install can write a database the new build migrates.
- Built with ADR-043, before this commit: it reads the install gate as a
  restore's gate (refuses, and stops at its next connection), but has no
  schema fence, so one started after the install ended can write a database
  the new build migrated. Its task workers are not exempt from the gate: they
  stop when it closes.

### Runs

All in this checkout's own target folder (`~/nucleus-wt-target-c1`), each
with a time limit:

- `generations`: 42 unit and 60 flow tests pass (4 helpers ignored: the
  child install and guard of the H1 tests, and two that existed before).
- `nucleus-core`: the complete library, 1 471 of 1 472; the one failure is
  `claude_session::tests::the_auto_mode_notice_is_waited_out_without_a_key`
  (a tmux start over its time limit while other tests ran), which passes
  alone (`claude_session::` 58 of 58). The 7 integration binaries pass. The
  invariant tests are in the library run.
- `nucleus`: 4 unit tests and every integration binary pass
  (`generations_it` 4).
- `deploy`: 11 unit tests pass; `move_it` passes 41 of 41 in some runs and
  fails one or two tests at line 113 or 124 in others ("a process opened
  the state while it was copied", the test process itself). The same happens
  at 55059e9f (four runs in a separate checkout and target folder: two
  failed the same way), so it is not from this package.
- The mutations named above, each run once with its fix removed: every one
  fails its test.

## Package C3: runners without a window

Codex runs builder and reviewer tasks, locally and on nodes, with ruling
D3.1: a Codex builder runs in Codex's own `workspace-write` sandbox, the
binary's hash checked before every start. **This confinement is the
vendor's**, not ADR-041's session sandbox. The gates do not change: build
and test commands are run by Nucleus in its own sandbox whatever the builder
was, and a run is judged for a merge by the same stored facts.

### How a windowless task is driven

- `tasks::drive_session` reads the recorded choice; a runner without a
  window (`RunnerId::runs_task_sessions` holds, `Operation::Window` does
  not) goes to `drive_windowless`.
- The program is the pinned Codex binary (`runner::codex::pinned`):
  `[agents] codex_bin` at its canonical path with the hash the operator
  recorded (`nucleus agents trust reviewer`, the record the second reviewer
  uses). `Program::checked_path` compares the hash again immediately before
  every start. No recorded hash: nothing starts.
- The brief (`worker_message`, the same text a Claude Code builder gets, with
  issue text inside the data fence; the fence's wording does not depend on
  the runner) goes in as the run's one prompt on the program's **standard
  input**. The program is started from an argument vector, without a shell;
  the brief is never on a command line.
- One `ask` with `max_wait` = what is left of the task's runtime limit. The
  answer is the result, cut at `WINDOWLESS_RESULT_MAX_CHARS` (60 000) with a
  code-owned note, stored as text; the dashboard shows task results as
  text. There is no transcript to follow; the supervisor's heartbeat goes on
  every second while the run works.
- A limit or login message of the program is recognised by code from closed
  lists (`runner::codex::LIMIT_TEXTS`, `LOGIN_TEXTS`) in its output when it
  fails, or in an answer of at most 300 characters, and becomes
  `task-runner-limit:` or `task-runner-login:`, never a result. Both count
  as an attempt of the item (the plan's test). A timeout is
  `task-runner-time-limit:`; another failure `task-runner-failed:`.

### Cancel and the runtime limit

The program starts as a process-group leader with a random marker in
`NUCLEUS_WORK_COMMAND` (the P11 rule); the record (marker, group, leader
start time) is written to `memory/logs/tasks/<task>.command`. Cancel (the
task's status leaves `running`) and the runtime limit stop the run, then
`sandbox::command::end_marked` signals the recorded group (only when the
number is still that group's) and every process of this user whose start
environment carries the marker; nothing else is signalled. A run that ends
normally ends its group too. The sweep ends the group from the record when
the worker died. The runner now waits for the program's own exit, not for
every process holding its output pipes, and keeps at most 256 KiB of each
output stream.

### The Codex process: environment and files

The environment is cleared; the run gets the reduced command environment of
the P6 rule (`git::COMMAND_ENV`: `PATH`, `HOME`, `USER`, `LOGNAME`,
`SHELL`, `TMPDIR`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ`), `CODEX_HOME` when
set, the session variables of every runner (`NUCLEUS_SESSION`,
`NUCLEUS_AGENT`, the caller's `env`, account variables) and the marker. This
applies to every Codex start, the second reviewer's included.

Files the program reads to find its login (written from documentation): the
login is in `auth.json` under `CODEX_HOME`, default `~/.codex` (found
through `HOME`), or in the OS credential store. Quoted from the vendor's
authentication page: "Codex caches login details locally in a plaintext file
at ~/.codex/auth.json or in your OS-specific credential store", and "file
stores credentials in auth.json under CODEX_HOME (defaults to ~/.codex)".
Its configuration is `config.toml` in the same folder.

Whether code a builder runs inside Codex's sandbox can read the login file
(written from documentation): it can. The vendor's sandboxing page says of
`workspace-write`: "The agent can read files, edit within the workspace, and
run routine local commands inside that boundary"; reads are not limited to
the workspace, so `~/.codex/auth.json` is readable by the code the builder
runs, when the login is stored in a file. Keeping the login in the OS
credential store (`cli_auth_credentials_store = "keyring"`) avoids the
plaintext file. This is the cost ruling D3.1 names.

### Usage

Task runs (a recorded choice) start without `--ephemeral`, so Codex writes
its session log and `usage::codex` counts it; the second reviewer's runs
stay ephemeral. Nucleus does not know a Codex run's thread id, so
`usage::attribution::apply` labels Codex sessions whose working folder is a
Codex task's working folder (an item's own clone) with the task's agent
(`label_source = task-workdir`).

### Nodes

- The start request (`node::SpawnWorker`) carries the recorded `runner` and
  `model`. A node of an older build ignores them; so the control plane
  places a non-default choice only on a node whose report
  (`Capabilities::runners`) names the choice's runner
  (`remote::node_starts`). A node reports `claude-code`, and `codex` when its
  own `[agents] codex_bin` has the operator's recorded hash. The C2 fix
  round's rule (every non-default choice on the control plane) is replaced
  by this.
- A node has no model table. It checks (`node::server::check_choice`): the
  runner is one it starts with a pinned binary (Claude Code as its workers
  always start; Codex only with the recorded hash); the model id is passed as
  the primary gave it, at most 100 characters of `A-Z a-z 0-9 . _ - [ ]`,
  starting with a letter or digit. A refusal is `task-choice-on-node:`
  (CONFLICT), which the pipeline does not count as an attempt; nothing
  starts.
- A windowless run on a node: the start answers an empty window; `submit`
  starts the run in the daemon's background with the brief on standard
  input; the control plane reads `GET /v1/sessions/{id}/result` (`running`,
  `done` with the bounded result, `failed` with the named reason) every
  second; cancel and the runtime limit close the session, which aborts the
  run and ends its group on the node. The node writes the group record under
  its own `memory/logs/tasks/`, and ending a recorded session of an earlier
  daemon ends that group. Residual: a daemon killed hard leaves the group
  running until the daemon's next start ends recorded sessions.

### The reviewer rule

`models::choose_reviewer`, called by `choose_session` for the reviewer
role: among the `hard` entries, the first whose runner differs from every
runner of the run's builders, from their recorded choices
(`store::builder_runners`: `level_choices` rows of builders not refused
before they started). While such an entry exists but its provider is at its
session limit, the review waits for it. With none left (none in the table, or
every one's model could not start) the review is by the same vendor, the
choice's reason says it is not independent, and the stored fact
(`gate_facts().independent_high`) stays `None`, as before. The independent
review of a merge is unchanged.

### Tests

Fake `codex` on a pinned test path (no real Codex run):
`tasks::tests::a_windowless_task_runs_to_done_with_the_brief_on_standard_input`,
`program_messages_are_named_reasons_and_results_are_bounded`,
`cancel_and_the_runtime_limit_end_the_whole_process_group` (the program and
the child it started are gone), `a_node_is_never_asked_to_start_a_recorded_model`;
`models::tests::the_reviewer_is_not_the_vendor_that_built_when_the_table_allows_it`;
`node::server::tests::a_node_validates_the_runner_and_bounds_the_model_id`;
`node::client::tests::a_recorded_choice_and_a_windowless_run_through_the_daemon`;
`work::pipeline::tests::run::a_codex_builder_and_a_codex_reviewer_follow_the_table`;
`work::pipeline::tests::remote::a_recorded_choice_goes_only_to_a_node_that_reports_its_runner`.
Tests changed on purpose: Codex is now a task runner (`models` and `tasks`
tests that expected `task-runner-no-tasks` / `models-runner-no-tasks`), and a
pinned Claude Code model may go to a node that reports Claude Code (the C2
fix round's placement test).

### Where the plan was wrong or silent

- "Codex runs are counted by `usage/codex.rs` already": the runner used
  `--ephemeral`, which keeps no session log; see Usage.
- The node's existing `ask` route holds the session lock for the whole run
  (at most one hour) and `close` waits for that lock, so a cancel could not
  reach the run; the windowless node run uses `submit` + `result` instead.
- `codex exec` with a child holding its output pipes made the run wait for
  the child; the runner now waits for the program itself.

### Open fact O9: operator steps on the test instance

1. Install Codex and log in with the operator's account; prefer
   `cli_auth_credentials_store = "keyring"` in `~/.codex/config.toml`.
2. `nucleus agents trust reviewer` from the operator's terminal, to record
   the hash of `[agents] codex_bin`.
3. In the test instance's `nucleus.toml`, a `[[models.provider]]` with
   `runner = "codex"`, its `no_training` record and `main_vendor = true`,
   and `simple = [{ provider = "<it>", model = "<an allowed id>" }]`.
4. `nucleus work start acme/widget "<a small change>"` on a scratch remote;
   approve the one-item simple plan.
5. Check: the builder task's runner is `codex`; the item is collected and
   built; `ps` shows no Codex process after the task ends; repeat with
   `nucleus work cancel` during the build and check the pid is gone.
6. Record the run time and any limit message text; a limit text not in
   `LIMIT_TEXTS` goes into that list.

### Changes for a live instance

- A table may name a `codex` provider for any level (lead and hard only as
  a main vendor). Codex runs need `[agents] codex_bin` recorded on every
  machine that runs them, nodes included.
- Every Codex start, the second reviewer's included, now gets the reduced
  environment above instead of the whole environment of the starting
  process.
- Nodes must run this build to receive a non-default choice; an older node
  keeps getting only default choices.

## Package C11, fix round

The review of a94d5b1e, de70d99e and the join of C1 (1 high, 7 medium,
7 low). Every finding was confirmed against the code; none was wrong. One
mutation build reverted every high and medium fix at once: each test named
below failed, and passes with the fix.

### C11-01 (high): one start per arrival

- Every caller of `intake::run_once` holds intake's lock
  (`intake::lock`, the work lock file `intake`): the work tick (without
  waiting), `nucleus intake --words` and `nucleus work start` (waiting up
  to 120 s). `run_once` takes the lock as an argument, so a caller without
  it does not compile.
- The store refuses a second start: tasks.db migration 12 adds a unique
  index on `task_links (target) WHERE rel = 'intake'`; intake's task is
  created by `tasks::create_for_intake`, which writes the link in the task's
  own transaction with a plain `INSERT` (no `OR IGNORE`), so a second task
  for the same arrival fails in the store; the pass that loses finds the
  winner's task and records it. intake.db migration 2 adds a unique index on
  `assignments (started_ref)`; `started` stays one compare-and-set write. A
  run cannot start twice (the event `(terminal, intake:<id>)` and
  `idx_runs_open_event`).
- Test: `two_concurrent_passes_start_one_task_per_arrival` (two passes at
  once, then a direct second creation refused by the store).

### C11-02 (medium): who may make an alert start work

An open `alert` event becomes work only when all three hold; otherwise the
arrival is stored `unassigned` with a named reason and nothing starts:

1. its emitter may make it start work (`Caller::may_start_alert`, decided by
   `core/src/caller.rs` from the process tree at `nucleus events emit`, as
   for the tasks CLI): the operator at his own terminal (no Claude session
   in the process tree, no agent message read), or one of Nucleus's own jobs
   listed in `caller::ALERT_JOBS` (empty until the service watch adds its
   job). Never a chat session, a worker, another Nucleus session or a turn
   that read an agent message. The answer is stored on the arrival
   (`may_start`);
2. the service id is in the registry's `services` of a profile;
3. that profile's `allowed` list contains the kind the rule starts (`task`
   for an area, `reply` for an engineer).

No other event of a script starts work. As ADR-033 says of every caller
check, this is not isolation: a process of the operator's user can imitate
his terminal or a job. Tests: `an_alert_starts_work_only_from_an_allowed_emitter_and_for_an_allowed_kind`,
`every_rule_assigns_by_the_fields_it_names`,
`intake_and_alerts_need_the_operators_terminal`.

### C11-03 (medium): the intake link is reserved

`tasks::create` refuses the link `intake` (`task-link-reserved:`) from every
caller, as the choice links; only `tasks::create_for_intake` writes it.
Nodes create no tasks. Test: `the_intake_link_is_reserved_for_intakes_start`.

### C11-04 (medium): a failing arrival

`run_once` handles each arrival's error on its own: a failed start is
counted on the arrival (`failures`); after three it goes to the final state
`failed` with `[work.texts] intake_failed`, and the needs-you line
`work #<arrival> · intake could not start this work` lists it. The other
arrivals of the pass go on. Test:
`a_failing_arrival_does_not_block_the_others_and_fails_after_three_tries`.

### C11-05 (medium): words belong to their call

`nucleus intake --words` reads only the arrival it brought
(`run_once(.., Some(id))`); the tick never interprets words. When the
interpreter fails, that call settles the arrival `unclear` with
`intake_retry` ("Please say it again"). Words a crashed call left `new` are
settled `unclear` by the tick after 10 minutes and never read. Test:
`words_belong_to_the_call_that_brought_them`.

### C11-06 (medium): runs the model read wait for the operator

`run_states` sets `code_may_approve` false for a run whose event is
`(terminal, intake:<arrival>)` with an assignment decided by the model
(`pipeline::from_model_reading`); approval by code stays for runs a rule
assigned (`nucleus work start`, issues). Test:
`a_run_from_a_model_reading_waits_for_the_operators_approval`.

### C11-07 (medium): intake wherever the work tick runs

`intake::tick` runs in the work tick outside the poll lock, under its own
lock, on a test instance too (its issue source stays the fake one: no
request to GitHub). With `[work] enabled = false` the tick does not run:
arrivals are stored and wait, and `nucleus intake show` says so
(`intake_pipeline_off`). Test: `the_work_tick_runs_intake_on_a_test_instance`.

### C2F-01 (medium): a model that fails at its first turn

The program's "model unavailable" and "model not allowed for this account"
messages are recognised by code from closed lists: Claude Code's
(`claude_session::reply_is_model_unavailable`, the start screen's list plus
"not available for your account" and "not allowed for this account") and
Codex's (`runner::codex::MODEL_TEXTS`). At the start and in the first turn's
result of a recorded choice, locally and on a node, the task ends with
`task-model-unavailable:`: not an attempt, and the next entry of the level's
list is chosen and recorded. A start failure carries the typed error
`models::RecordedModelUnavailable`, and the worker stores its text first.
Found while confirming: before this, a start failure was stored as
"spawning session (task): task-model-unavailable: …", which
`ChoiceRefusal::of` did not read, and a node's `task-choice-on-node` refusal
reached the control plane inside the client's error text; both are stored
with the reason first now. Test:
`a_first_turn_model_message_ends_a_recorded_choice_as_unavailable`.

### Low findings

- C11-08: `admit_one` records the issue arrival after the run is made
  (assigned and started together); a run made before its arrival (a crash)
  is recorded at the next admission; a run made without an engineer is
  recorded `unassigned` with its run number.
- C11-09: a task intake created but did not launch is launched by the next
  pass while it is queued and unclaimed.
- C11-10: `is_primary` is checked at `pipeline::tick`, `start_work` and
  `record_issue` too.
- C11-11: `nucleus intake show` needs the operator at his own terminal.
- C11-12: tests for the read-only reply
  (`a_reply_runs_read_only_whatever_the_areas_permission`) and the
  terminal check (`intake_and_alerts_need_the_operators_terminal`).
- C2F-02: `ChoiceRefusal::of` reads the prefix only at the start of the
  error.
- C2F-03: the bot keeps an answer of `nucleus models fallback` (a refusal
  included) until `nucleus.toml` changes, and runs a failed command again
  after 60 s (the bot's `a failed nucleus models fallback is run again after
  a while; an answer is kept`).

### Schema

tasks.db migration 12 (the unique intake link; a duplicate a race left keeps
its oldest row); intake.db migration 2 (the tables rebuilt for the state
`failed`; `may_start`, `failures`; the unique `started_ref`).

### Changes for a live instance

- An alert emitted by a script or a session now starts nothing (only the
  operator's terminal may, until the service watch's job is listed); its
  owner's `allowed` must contain `task` (areas) or `reply` (engineers).
- A run the model read from words always waits for plan approval.
- `nucleus intake show` and `--words` refuse every caller but the
  operator's own terminal.
- `tasks start --link intake=…` is refused.

## Package C12: intake from every surface

Rulings D12.1 (the DM chat session calls intake on the stored rows), D12.2
(the dashboard field), D12.3 (reminders' `--agent`). Texts are in
`[work.texts]` (an `[intake]` table is refused at start).

### One command, three surfaces

Every surface calls `intake::surfaces::from_words` with the operator's own
words: one arrival (origin `words`, `UNIQUE (source, external_id)`), read by
intake's model (C11's request and validation), started or held for his
confirmation. The answer to him is a code-owned text with the run or task
number and its dashboard link (`intake_started_run`, `intake_started_task`,
`{link}`); nothing of the model's answer is sent or rendered (C11's reading
has no question field; an unclear reading gets `intake_unclear`).

- **WhatsApp.** The bot adds the code-owned line `intakeInstruction`
  (`messaging/whatsapp/src/texts.ts`) to the block of every operator DM
  message. When he asks for new work the DM chat session runs
  `nucleus intake latest`, which takes no text: it reads the stored
  operator DM rows the session's current turn covers
  (`whatsapp_queue::current_turn_messages`: `work_inbound` rows with
  `sender = operator` as `isOperatorId` decided, stamped before the message
  was handled), each once, in order. Intake's answer goes through the
  outbound queue (`pipeline::intake_reply`); when it took every row the
  command's last line is `[handled by intake]`, and the engine sends no
  reply for a turn that ends with exactly that line.
- **Dashboard.** `POST /work/api/start {text}` (an operator-mutation route:
  JSON only, cross-site refused, as every work route), the field on the work
  page. The text is the operator's, as the reply field's is; a text with a
  canvas-response tag never reaches intake (`decide::is_canvas_discussion`).
  The answer is shown as plain text.
- **Terminal.** `nucleus intake --words -` from the operator's own terminal.

### Who may run each command

- `intake latest`: the WhatsApp DM chat session (a chat session with a
  valid task scope for the operator's DM; its own chat) and the operator's
  own terminal (the newest stored DM message of the last 15 minutes). A turn
  that read an agent message, a worker, any other session, an unscoped chat
  and a detached process are refused (`cmd::intake::latest_caller`).
- `intake --words` and `intake show`: only the operator's own terminal.
- `POST /work/api/start`: the dashboard's existing authorization.
As ADR-033 says of every caller check: these are not isolation.

### The rule that separates intake from the work interpreter

One DM message is taken by at most one of them
(`work::store::claim_for_intake`, one transaction on `inbound_commands`):

- A message the bot routes to the pipeline (a `#n` message, a quote of a
  pipeline message, an answer within 15 minutes of a DM question) never
  reaches the chat session, so never intake.
- A message the work interpreter handled (a decision, an answer, a failure,
  or one it is handling) is never claimed by intake.
- A message the work interpreter read and left to the session ("not a
  decision", `store::FOR_THE_SESSION`) may be claimed by intake.
- A message intake claims is recorded final in `inbound_commands`
  (`applied`, `taken by intake`), so a later `work interpret-latest` finds
  it interpreted and leaves it.

Tests: `a_message_goes_to_the_work_interpreter_or_to_intake_never_both`.

### Voice notes and forwarded messages

A row whose input kind is not `text` (a transcription, a forwarded message)
may not be his words: its reading is stored (intake.db migration 3,
`arrivals.confirm`) and starts nothing until he confirms, with the work
interpreter's confirmation rule: a `confirmations` row in the DM scope for
15 minutes (work.db migration 29, `confirmations.arrival_id`), the
code-owned question `intake_confirm` (the kind and the profile, never the
message's text). His answer within the window goes to the work interpreter
(the bot's answer routing); `settle` calls `intake::surfaces::confirmed`:
yes starts the stored reading, no drops it. Test:
`a_voice_note_is_confirmed_before_it_starts_work`.

### Reminders with an agent (D12.3)

`reminders add --system-prompt … --agent <profile>`: each fire becomes that
agent's task through intake's rule for scheduled jobs (C11), not a
skill-fire session; fires without an agent keep today's path. The existing
rule for reminders lets every caller add a skill-fire reminder (only its
condition and fallback commands need the operator, ADR-041 M7); `--agent`
follows that rule, and reminders.db migration 11 records who wrote the
text: `operator` (his own terminal) or `session` (anyone else). The
operator's text is the agent's request; a session's text reaches the agent
only as data inside the fence. The agent's allowed list must contain the
kind the rule starts (`task` for an area, `reply` for an engineer), as for
alerts. The channels get a code-owned line naming the agent and the
arrival; the task's result is on the dashboard. Test:
`a_reminder_fire_with_an_agent_becomes_its_task`.

### Tests

`a_dm_message_becomes_a_run_with_one_code_owned_answer` (the acceptance:
the stored row only, one run, one code-owned outbound line with the link),
`a_message_goes_to_the_work_interpreter_or_to_intake_never_both`,
`a_voice_note_is_confirmed_before_it_starts_work`,
`intake_latest_has_two_callers_and_no_text`,
`a_reminder_fire_with_an_agent_becomes_its_task`; the dashboard's
`the_new_work_route_refuses_cross_site_canvas_and_empty_text`; the bot's
`a turn intake answered sends no reply` and
`the operator's DM block carries the code-owned intake line`.

### Where the plan was wrong or silent

- "the answer to the operator is code-owned (`[intake.texts]`)": `[work.texts]`.
- The plan names no rule for a message both mechanisms could read; the rule
  above is new.
- The plan's dashboard route is on the work API, whose context needs
  `[work] enabled`; with the pipeline off the field answers that work is
  disabled.
- A reminder fire's channels expect the session's reply; an agent fire
  posts a code-owned line instead, and the task's result stays on the
  dashboard (a task of origin `cli` has no chat to deliver to).

### Changes for a live instance

- The WhatsApp bot is rebuilt: every operator DM message carries the intake
  line; the DM session may run `nucleus intake latest`.
- work.db migration 29, intake.db migration 3, reminders.db migration 11 run
  at the first start.
- The dashboard API and web are deployed together (new route and field).
- `intake_started_run` and `intake_started_task` gained `{link}`; an
  operator override without it keeps working, without the link.

## Package C13: the service watch

Rulings D13.1 (the list in the private registry), D13.2 (the diagnosing
task on the node that hosts the service), D13.3 (3 failed checks 60 s
apart).

### The list

`[[service]]` entries in `.nucleus/agents/registry.toml`, read through the
registry's recorded hash like the profiles (`services::list`); the format
is in the module comment of `core/src/agents/profiles.rs` with invented
names and localhost. Per service: `name` (kebab-case, listed under exactly
one profile's `services`: its owner), `check` (`http` with `url` and
`expect_status`, default 200; or `tcp` with `host` and `port`),
`interval_secs` (default 60), `failures` (default 3), `recover` (default 3),
`node` (D13.2). Only http and https URLs; a URL with user information is
refused at load. No host, address or service name is in a committed file.

### The check (`core/src/services/check.rs`)

Nucleus code with a fixed behaviour, run by the `services-check` job as the
job's user, in no session:

- `http`: one GET of the listed URL with a 10 s limit; no redirect is
  followed (the status is the answer, so no other host is reached); no
  credentials (no cookies, no authorization header, no user information);
  no body; no proxy; at most 2 048 bytes of the response read. Passes when
  the status is the expected one.
- `tcp`: one connection to the listed host and port, closed at once; passes
  when it is accepted within 10 s.

A check can reach anything the machine can reach: the list is written by
the operator, and that is the control. A test instance checks only targets
on localhost (`localhost` or a loopback address), refused by code before
any connection (`services::check_allowed`). The result (a body, an error)
is outside text: at most 1 000 characters, control characters removed.

### Outages and the notice

`memory/services.db` (`services::store`, one writer; registered in
`nucleus/src/schemas.rs`): per service its failures and passes in a row and
its open outage. An outage opens at `failures` failed checks in a row and
ends at `recover` passed checks in a row, so a service that goes up and
down inside an outage stays one outage: one alert and at most one message
per problem (the operator's rule). When an outage opens, the job emits one
event (`source = watch`, `kind = alert`, project = the service, a
code-owned title, the check's result as the body) into intake. The job is
in `caller::ALERT_JOBS` (`services-check`): it is identified from the
process tree as a detached process whose start environment holds
`NUCLEUS_JOB = services-check` (set by its unit, the generator's new
`job_env` key), so its alerts may start work; the rule gives the owner one
task (its profile's permission; a task never runs as root). The task's
brief is code-built from the list entry (operator-written) with the check's
result as data inside the fence. On the node that hosts the service when
the entry names one (D13.2: `host_pin`); otherwise on the control plane.

When that task ends (or when the arrival starts no task), the job checks the
service again: still down, one code-owned notice through the outbound queue
(`services_still_down`: the listed name and the task's dashboard link),
claimed once per outage by the unique index on `notices.outage_id`; back,
no message, history only. Nothing from the check's response or the task's
answer is in the notice.

### The job

`services-check` in `tools/jobs.toml`: `roles = ["control"]`, the marking
every control job has (no separate primary marking exists yet; the takeover
half gates control jobs by role), every 60 s, `job_env = true`; the launchd
and systemd templates are generated.

### Instance check

Row "Service watch": off without services; on a test instance "scratch"
when every target is on localhost, otherwise ON (a test instance does not
start with an ON row).

### Tests

`services::tests::the_list_is_checked_against_the_profiles_and_the_rules`,
`a_test_instance_checks_only_localhost`,
`the_http_check_sends_one_plain_get_follows_no_redirect_and_reads_a_bounded_body`,
`an_outage_opens_after_failures_ends_after_passes_and_has_one_notice`,
`the_watch_job_may_start_work_and_others_may_not`,
`the_instance_row_allows_only_localhost_in_a_test_instance`;
`work::pipeline::tests::intake::a_service_that_stops_answering_gives_one_task_and_at_most_one_notice_per_outage`
(the acceptance with a local HTTP server).

### Where the plan was wrong or silent

- The plan's list fields include an owner profile; C11 already records
  ownership as a profile's `services`, so the entry has no `owner` key and
  load requires exactly one profile to list the name.
- The plan has no rule for a service that goes up and down; `recover`
  passes in a row end an outage.
- When the alert starts no task (no owner, a kind not allowed), the job
  treats the diagnosis as ended and the notice follows the same rule.

### Changes for a live instance

- Install the new job (`services-check`) with the install script; it does
  nothing without `[[service]]` entries.
- `[[service]]` entries go into the private registry; record the registry
  again (`nucleus agents trust …`, as after any hand edit).
- services.db is created at the first pass.

## Package C3, fix round

The review of 9a36736f and c8a810c9 (3 high, 1 medium, 6 low); the C11
findings were closed. Every finding was confirmed against the code; none
was wrong. Ruling D3.1 changed (2026-11-19): every windowless runner
process runs inside Nucleus's own command sandbox. One mutation build
reverted every high and medium fix and the four guards of C3-10 at once:
each test named below failed, and passes with the fix.

### C3-01 (high): the answer passes through no shared place

`codex exec` streams progress to standard error and prints only the final
message to standard output (written from documentation: "While `codex exec`
runs, Codex streams progress to `stderr` and prints only the final agent
message to `stdout`"). The runner reads the answer from standard output, a
pipe only the worker holds; the `-o` file in `$TMPDIR` is gone. Test:
`runner::codex::tests::the_answer_comes_from_standard_output_only` (a
planted file at the old name changes nothing; no `-o`).

### C3-02 (high): who built is every runner of the run

`gate_facts` takes the builders from every builder task's recorded choice
of the run (`store::builder_runners`: every turn, fix and resolve items,
retried and adopted tasks, refused starts left out) together with the items'
`builder_runner`; a review is independent only when its runner is none of
them. Test:
`work::pipeline::tests::run::an_item_built_by_two_runners_in_turn_has_no_independent_review_by_either`.

### C3-03 (high): the runner process inside Nucleus's command sandbox

`sandbox::command::wrapped_program` (separate from `wrapped`, which the
build and test commands use) runs the program and its arguments without a
shell inside the platform sandbox:

- (a) Reads denied by default: the system paths of the command sandbox,
  the program's own folder and the login file only. The workspace, its
  `.env`, `memory/`, the private skill tree, `~/.config/nucleus/`, SSH and
  cloud credentials and other clones stay denied. Writable: the item's
  clone and the run's private folder (`memory/runner-private/<random>`,
  mode 0700, created by Nucleus, in every session profile's `denyWrite`
  list), whose `tmp` is the run's `TMPDIR`; no `/tmp`, no shared `$TMPDIR`.
  Unix sockets: macOS denies outbound unix sockets; Linux shares the
  network namespace, so the host's abstract sockets stay reachable.
- (b) The network is on (the program reaches its provider). macOS's
  profile allows outbound internet and denies unix sockets; Linux shares the
  host's network (the abstract-socket limit already recorded). A builder's
  network access is therefore the same as a build command's with the
  network on.
- (c) `CODEX_HOME` is `<private>/codex-home`, built per run:
  `config.toml` written by Nucleus (`approval_policy = "never"`, the
  recorded model; no MCP servers, no hooks: the operator's own Codex
  configuration is not read) and the login (`auth.json` of the starting
  process's `CODEX_HOME`, default `~/.codex`) made readable without a copy:
  macOS a symbolic link to the file plus a read rule for the file; Linux a
  read-only bind of the file onto `<private>/codex-home/auth.json`. The run
  cannot write the login, so a token refresh inside a run fails; a run with
  an expired token ends as `task-runner-login`. A login kept in the OS
  credential store is not reachable from the sandbox (O9 settles both).
- (d) The vendor's sandbox does not nest on either platform, so the program
  runs with its own sandbox off (`--sandbox danger-full-access`) inside
  Nucleus's: on macOS a Seatbelt profile cannot be applied inside a
  deny-default one (`sandbox-exec: sandbox_apply: Operation not permitted`,
  seen on this Mac with macOS 27); on Linux the command sandbox removes
  user namespaces (`--disable-userns`), which the vendor's bubblewrap needs.
  Written from documentation: the vendor uses Seatbelt on macOS and
  bubblewrap on Linux ("On macOS, sandboxing works out of the box using the
  built-in Seatbelt framework"; "Codex uses the first `bwrap` executable it
  finds on `PATH`"), and "Disable sandboxing entirely (use only if your
  environment already isolates processes): sandbox_mode =
  \"danger-full-access\"". The real program's behaviour inside the sandbox
  is open fact O9.
- (e) The second reviewer's Codex runs (`CodexReviewer`) and node runs use
  the same sandbox.

| | Claude Code builder | Codex builder (after this change) |
| --- | --- | --- |
| ADR-040 approval hook | runs | does not run |
| ADR-041 delete guard | runs | does not run |
| Worker tool denylist | applies | does not apply (no tool list) |
| Reads | not limited by its sandbox; the hook refuses the protected files | default-deny: system paths, its program folder, the login file; nothing of the workspace, `~/.config/nucleus/`, credentials or other clones |
| Writes | the clone, the per-user temp folder, tool folders; `denyWrite` | the clone and its private folder only |
| Network | Claude Code's sandbox rules | on, as a build command with the network on |
| MCP servers | those Claude Code loads | none (`CODEX_HOME` written by Nucleus) |

### C3-04 (medium): the broker signs the result route

`GET /v1/sessions/{id}/result` is a broker route (`Route::Result`), decided
as the transcript route: the task's own running worker, its recorded
session. Test: `node::signer::tests::the_broker_signs_the_result_read_of_the_tasks_own_session`
(over the socket). Node routes a test reaches only with the local key:
`POST /v1/sessions/{id}/ask` (no production caller; the broker refuses it
by design) and, before this fix, the result route.

### Low findings

- C3-05: the run's group record is in the task's row (tasks.db migration
  13, `run_group`, written by the worker); the sweep signals the group only
  when its leader is alive and carries the record's marker
  (`end_marked_stored`), and every process with the marker. The node keeps
  its own record file. Test:
  `sandbox::command::tests::a_stored_record_ends_only_a_group_whose_leader_carries_its_marker`.
- C3-06: the program's messages are read only from a failed run's standard
  error; an answer is a result.
- C3-07: a run's Codex log is in its private folder and removed with it;
  only its usage lines (thread id, working folder, model, token counts) are
  kept in `memory/codex-run-usage/`, which `usage refresh` reads
  (`usage::codex::keep_usage_lines`). The prompt, messages, commands, their
  output and the answer are not kept.
- C3-08: `[agents] codex_env` names extra variables from a closed list
  (`runner::codex::EXTRA_ENV_ALLOWED`: API keys, proxies, certificate
  bundle); any other name is refused. Without it an API-key login or a
  proxy setup fails, as the reduced environment of C3 implies.
- C3-09: a reader still blocked 5 s after the run is aborted; readers read
  to the end and keep the first 256 KiB (the program is not ended by a
  closed pipe).
- C3-10: tests for the four guards: the sweep
  (`tasks::tests::the_sweep_ends_the_group_of_a_run_whose_worker_died`),
  the output bound (`runner::codex::tests::the_output_is_bounded`), the
  stale words (`work::pipeline::tests::intake::the_tick_settles_words_left_unread`),
  the relaunch (`work::pipeline::tests::intake::an_unclaimed_task_of_a_crashed_pass_is_launched_again`).

### Lines of `core/src/sandbox/command.rs` changed

`RunnerSandbox` and `wrapped_program` added (lines 358–438 of this
commit), `CommandRecord::to_line` / `from_line` added (888–899), the one
line of `end_marked` replaced by `end_marked` / `end_marked_stored` /
`end_marked_with` (1059–1072), and the tests
`a_runner_process_gets_its_own_bubblewrap_arguments`,
`linux_a_runner_process_reads_and_writes_only_its_places` and
`a_stored_record_ends_only_a_group_whose_leader_carries_its_marker`. `wrapped`,
`seatbelt_profile`, the probe and the build-and-test path are unchanged.

The Linux filter, added for this fix round (another worker runs it on a
Linux machine):

```text
cargo test -p nucleus-core --lib -- sandbox::command tasks::tests::a_windowless_task_runs_to_done_with_the_brief_on_standard_input tasks::tests::cancel_and_the_runtime_limit_end_the_whole_process_group tasks::tests::the_sweep_ends_the_group_of_a_run_whose_worker_died
```

### Changes for a live instance

- Codex task runs need a command sandbox (macOS sandbox-exec; Linux the
  pinned bubblewrap); without one they do not start (`task-runner-sandbox`).
- Codex runs no longer read the operator's `~/.codex/config.toml`; extra
  variables only through `[agents] codex_env`.
- tasks.db migration 13 runs at the first start.
- Nodes must run this build for windowless runs (the broker route).

# The takeover half

Plan: the takeover plan (packages S1 to S14, S2b, S4b) with the
coordinator's rulings and the settled open facts. Every timing value is a
setting; no wall-clock time decides safety; every package's tests inject
faults; everything runs on test instances only.

## Package S1: the decider

The decider names the primary from the nodes' signed reports (§2.2). It is
its own binary `nucleus-decider` in the crate `decider/` (decision D-S1.1), a
system unit under its own unprivileged user, on a loopback port behind the
public machine's reverse proxy. Nothing is installed by this package:
`tools/decider/install.sh` prints its steps (a test runs the dry run; `--apply`
needs root and is never run by a test), and a test decider is started by tests
in-process or by the operator by hand.

### Crates and dependencies

The wire types, the signatures and the clock are in a small crate
`swarm/proto` (`swarm-proto`), which both nucleus-core and the decider use;
`core/src/swarm/wire.rs` re-exports it. The plan put the wire types in
`core/src/swarm/wire.rs`; a decider that used them from there would depend on
nucleus-core.

| Crate | Dependency | Why |
| --- | --- | --- |
| swarm-proto | serde, serde_json | the wire types are JSON |
| | ring | Ed25519 signatures and key generation, as the node protocol |
| | base64 | keys and signatures as text |
| | sha2 | the list version |
| | libc | `clock_gettime` of the sleep-counting clock, the macOS boot id sysctl |
| nucleus-decider | swarm-proto | the wire types, keys, clock |
| | axum, tokio | the HTTP server |
| | serde, serde_json, toml | the settings file and the state file |

No database module, no session code, no settings loader of the workspace
(`decider/tests/tools.rs` refuses nucleus-core, sqlx, reqwest and reminders
in both manifests). nucleus-core's `parse_duration` is now
`swarm_proto::duration::parse` (one grammar for both settings files).

### The messages

Every message is an envelope `{body, sig}`: `body` is the message's exact
JSON text, `sig` the Ed25519 signature of `<domain>\n<body>`. Domains:
`nucleus-swarm-report-v1`, `nucleus-swarm-answer-v1`,
`nucleus-swarm-history-v1`, `nucleus-swarm-history-answer-v1`, each with a
`-test-v1` form for a test instance. The body also names the instance kind,
checked after the signature. A test node's report does not verify at a live
decider, a live decider's answer does not verify at a test node, and a report
cannot be taken for an answer.

- Report: node, instance kind, `seq` (increasing), `sent_at_wall`,
  self-check (internet, disk, jobs, ticks, whatsapp: ok / failed / not
  checked), state (working, may be primary, code-owned reasons), the highest
  term seen, the list version of the last answer, the clone's last transfer
  times.
- Answer: `to` (the reporting node), `seq` (of the report it answers),
  instance kind, the primary or nobody, the term, `validity_ms`, the newest
  list's version and its nodes with their public keys (while a list change
  waits, the nodes of both lists, so that package S2b asks every node that
  could be named), the decider's wall clock (display only), and a
  code-owned note when it names nobody.
- History: `POST /v1/history` with a signed request (node, instance kind,
  wall time, `since_term`); the answer lists the changes (term, primary,
  wall time, change). The plan said `GET /v1/history?since=` with a signed
  request; a signed body is the same check with one envelope format.

### The rule

`decider/src/rule.rs` `decide(stored, live, seen, configured list, now,
timing) -> Decision`, a pure function. Inputs: the stored state (term,
primary, withdrawn, the list in effect), what this process knows (its start
time, the time of its last answer that named the primary to the primary), the
reports seen by this process (last receipt, working, may be primary, list
version, start of the unbroken working run), the configured list, the
sleep-counting clock, and the settings `validity` (60 s, D-S1.2),
`takeover_after` (2 min, at least validity + grace), `stable_for` (30 min),
`stable_gap` (15 s, new: a gap between two reports longer than this breaks a
working run, so one missed report restarts the stable period), `grace`
(2 s).

- A node works when its last report is younger than `takeover_after` and says
  working. The desired node is the highest working node that may be primary,
  or, when none may, the highest working node (coordinator ruling: "not
  allowed" is a preference).
- A higher node replaces a working primary only after `stable_for` of
  unbroken working reports. A primary that does not work, or that may not be
  primary while an allowed node works, loses the job.
- A new term only when the clock reads at least T + validity + grace, T being
  the last answer that named the primary to itself, or this process's start
  when it has sent none. Until then the answers name nobody ("withdrawn",
  note `handover_waiting` or `restart_waiting`); a withdrawn primary that
  works again before another is named is named again under its term.
- A9: a changed list takes effect only after the last-named primary reported
  the new list's version (or at once before the first term).

### Storage (assumption A3)

The state file (JSON, format 1, mode 0600) holds the term, the primary,
withdrawn, the list in effect (names and public keys), T (boot-clock time,
boot id, wall time), each node's last accepted report number and the last
1000 changes. Every accepted report is applied and the new state is written
to a temporary file, flushed, renamed over the state file and the folder
flushed; only then is the answer signed and sent. When the write fails no
answer is sent. After a restart the decider names no node other than the
stored primary until validity + grace from its start, on its sleep-counting
clock (the start is at least as late as the stored T). A state file that is
missing, damaged or of a newer format makes the decider answer "nobody" with
the reason and write nothing, until the operator restores the file or runs
`init` (which never replaces a file; `--term-floor` after a lost file). The
plan named a SQLite file `decider.db`; one JSON file written whole needs no
database code in the decider.

Contents of the state file and the logs: node names from the decider's own
settings, public keys, terms, report numbers, times, the reason words. The
logs (standard error, the journal) have one line per change of what is named
and one line per refused request with its reason word; no addresses and no
request bodies. Reports stay in memory. S13's fix round below adds durable
minimal notice identities and optional private push material: whoever
controls the public machine can also notify the subscribed phone with any
text and knows its push endpoint, which identifies the browser at the push
vendor; it gains no access to the operator's data. See the disclosed
operator decision in "Packages S13 and S8, fix round".

### Request limits

Body at most `max_body_bytes` (8 KiB, the router's limit). Then, in order: a
known node (configured list or list in effect), the signature with that
node's key under the decider's instance kind, the wall-clock window
`replay_window` (60 s either way), a report number above the node's last
accepted one (kept in the state file, so a replay across a restart is
refused too), and the node's rate `max_reports_per_minute` (60, counted after
the signature so nobody else can use a node's allowance). A refused request
changes nothing. Answers are signed by the decider's key (`key_file`, created
by `nucleus-decider keygen` as the decider's user).

### Tests

The rule over a scripted table on a fake clock (`decider/src/rule.rs`):
none reporting, one, all; a silent primary (takeover after `takeover_after`,
never before the hold); a primary that reports "not working"; "not allowed"
while an allowed node works and when it is the only one; the stable period and
one missed report; a restart at several points, a restart with a dead primary,
and a restart at every 5 s point of a full takeover-and-return run with a
forward clock jump, checked against the safety property (no term's first
answer to its primary within validity + grace of the previous primary's last
one); a forward jump of the decider's clock (its machine slept), short and
long; the list rule. Through the request handling with signed fake reporters
(`decider/src/server/tests.rs`): acceptance cases (1) to (5) in-process; bad
signature, unknown node, the other instance kind both ways, malformed;
replays, the time window, a flood; missing, damaged and newer state files; a
state write that fails (no answer); the history route; a list change through
the decider; the routes and the body limit. Two mutation runs (no hold; no
restart hold) each made 8 and 4 of these tests fail.

### Changes for a live instance

None. Nothing is installed; no Nucleus job or command changes.

## Package S2: the reporter and the permit

Every node stores the decider's last answer and takes a permit from it
before an outward action (§2.3). Until package S3 nothing calls the permit
except tests and `nucleus swarm status`. With `[swarm] enabled = false` (the
default) nothing of S1 and S2 runs or refuses anything: the permit is given
without reading a file, `intake::is_primary` is true, the reporter job stays
idle, no record file is written (tested with a stored answer naming another
node and a damaged promise file present).

### The permit

`swarm::gate::permit(ws, &Action { kind, max }) -> Result<Permit, Refusal>`
(`permit_with` takes the settings and a clock; tests use `FakeClock`).
`Permit { kind, term, deadline }`: the action must end before `deadline` on
the sleep-counting clock (None with `[swarm]` off). Given iff no stored
promise runs, the stored answer's signature verifies with `[swarm]
decider_key` under this instance kind (checked at every read, not only at
receipt), it is for this node, names this node, was stored in this boot, its
term is not below the highest term stored, the clock does not read less than
at sending, and `now + max + send_margin < until`, where `until` is the
clock's reading when the report was SENT plus the answer's validity. No wall
clock takes part.

Refusals (code-owned texts, `Refusal::text`): settings unreadable, no decider
key, no answer, answer unreadable, bad signature (also an answer of the other
instance kind), for another node, boot id unknown, rebooted, clock behind,
lower term, names nobody (with the decider's note), names another node,
expired, too short (remaining and needed), promise running, promise from
another boot, promise unreadable.

The promise (A7): `memory/swarm/promise.json` (`gate::PromiseRecord`:
format, boot id, made at, length) is read first by every permit; a running
promise of this boot, a promise of another boot, or an unreadable file
refuses every permit, whatever the answer. Package S2b adds the writer and
the "full length after a reboot" timing; S2 only reads.

The clock (fact F3): `swarm_proto::clock::boot_now` reads
`clock_gettime(CLOCK_MONOTONIC)` on macOS and `CLOCK_BOOTTIME` on Linux;
`std::time::Instant` is not used for a permit. The boot identity (F15): Linux
`/proc/sys/kernel/random/boot_id`, macOS the `kern.bootsessionuuid` sysctl
(read on this Mac).

### What survives a restart

`memory/swarm/answer.json` holds the signed answer as received, the clock's
reading and the boot id at sending, the wall times (display only) and the
highest term stored; it is written whole (temporary file, flush, rename,
folder flush, mode 0600). A process restart in the same boot keeps the
remaining validity (the clock goes on). After a reboot the boot id differs and
the stored answer gives no permit until a new answer arrives; the highest
term survives, and the reporter refuses to store an answer with a lower term.
`memory/swarm/reporter.json` keeps the last report number (each new number is
above it and at least the wall clock in milliseconds, so it grows across a
restart and a lost file) and the last attempt for the status. `memory/swarm`
is in every session profile's `denyWrite` list and in the move's per-machine
list (`LOCAL_DIRS`), which package S5's clone reuses.

Residual: a process of the workspace user outside the sandbox can rewrite
`answer.json` with another send time, or read the reporter key and sign
reports; the answer's validity and primary are signed by the decider, the
send time is not. This is ADR-033's statement about processes of the same
user.

### The reporter

`nucleus swarm report`, the job `swarm-report` in `tools/jobs.toml`
(resident, `roles = ["control", "node"]`, the same role marking as C13's
job; generated launchd and systemd templates; `swarm` added to the node
role's gate commands). Every `report_every` (5 s): the self-check, one signed
report about this node only (its name from `[nodes] name`), the answer
checked (signature with the decider's key, for this node and this report
number, term not lower) and stored with the send time. A failed request keeps
the stored answer, which expires by itself. With `[swarm]` off, invalid
settings, or a test instance without `NUCLEUS_DECIDER_URL` in its own `.env`,
it prints why once and stays idle (a resident job that exits would be
restarted in a loop). The URL is `NUCLEUS_DECIDER_URL` (`.env`, Rule 1),
`https://` (a test instance may use `http://` to a test decider). The
instance check has a row "Decider": Off with the switch off; a test instance
with the switch on is Scratch with a test decider in its `.env` and ON (which
refuses the test instance) without.

The self-check (D-S2.1), in `report::self_check` (pure, tested per item):

- every node: internet (a TCP connection to `[swarm] internet_probe` within
  `request_timeout`; reaching the decider is the other half), disk
  (`disk_min_free_gb`, 5 GB), its own jobs (the generations supervisor ran
  within `jobs_within`, 3 min);
- a node whose stored answer names it, in addition: the control ticks (the
  reminder tick and the work tick within `ticks_within`, 3 min) and WhatsApp
  (connection up within `whatsapp_within`, 10 min). Each is judged only after
  the node has been named for that long, so a newly named node is not judged
  by jobs that did not run anywhere before.

The evidence did not exist, so S2 adds it: each of those jobs records the
wall time of its last successful run in `memory/swarm/beats/<job>` (the
reminder tick in `reminders due`, the work tick in `nucleus work tick`, the
generations supervisor, and the WhatsApp bot every minute while its
connection is open or its test file transport runs,
`messaging/whatsapp/src/swarm_beat.ts`). A record is written only when the
folder exists, which the reporter creates when it runs; with `[swarm]` off
nothing is written. These are wall-clock ages: they decide what a node
reports, never a permit.

### `nucleus swarm status`

Code-owned lines: whether the swarm is off; the node and its instance kind;
the role (primary, or not primary with the primary the answer names); the
term; the remaining validity or why there is none; the highest term seen; the
answer's age; the last report and its result; whether a permit would be given
and, if not, the refusal's text. `nucleus swarm keygen` creates the reporter
key (`[swarm] key_file`, default `~/.config/nucleus/swarm/report.key`, mode
0600, refuses to replace one) and prints the public key for the decider's
`[[node]]`; `nucleus swarm pubkey` prints it.

### Settings

`[swarm]` in `nucleus.toml.example`: `enabled` (false), `report_every`
(5s), `send_margin` (5s), `request_timeout` (3s), `decider_key`, `key_file`,
`internet_probe` (required when enabled; the example holds a documentation
address), `ticks_within` (3m), `whatsapp_within` (10m), `jobs_within` (3m),
`disk_min_free_gb` (5). Validated only when enabled. `.env.example`:
`NUCLEUS_DECIDER_URL`.

### Tests

The permit at the edges (an action of 54 s at once, not 55; 5.001 s left
gives a 0 s action, 5 s left does not); a stored answer forged in the file, one
signed by another key, a live answer at a test node; wall-clock jumps forward
and back; a sleep longer than the validity (the clock advanced); a reboot (new
boot id) and an unreadable boot id; answers naming another node, nobody, for
another node, with a lower term, unreadable, missing; a stored promise
running, ended, of another boot, unreadable; `[swarm]` off; intake's
`is_primary` with the switch on; each self-check item; the reporter with a
fake decider (the send time, a decider slower than the validity, a bad
signature, an answer for another report, a lower term, an unreachable decider
that keeps the stored answer, the report number across a restart and a lost
record, the report naming this node only); a test instance's URL rule; the
status lines; the instance row; the example settings; two reporters and the
real decider over TCP in-process (same term and primary, the worker refused
with the primary's name, a live node refused by the test decider). The
sleep-counting clock against `Instant` over 2 s on this machine (less than
50 ms apart). Mutations (permit `<=` for `<`, no boot id check, no promise
read, `is_primary` always true; no signature check) each failed tests.

### Operator step: the real sleep test (fact F3)

With a test instance primary on the Mac: note `nucleus swarm status`, close
the lid for two minutes (longer than the validity), open it, and run `nucleus
swarm status` at once: it must say "permit: no (the answer of term N is no
longer valid)" until the next answer arrives. The plain clock comparison:
compile and run the program in the facts file (`clocks.c`), sleep the Mac two
minutes, run it again: `sleep_minus_instant` grows by about 120 s.

### Changes for a live instance

With `[swarm] enabled = false`: none. The new job `swarm-report` is installed
by the install scripts on every role and stays idle; the ticks write no
record (the folder does not exist).

## Packages C12 and C13, fix round

The review of 3678c1ec, ce10d5f7 and fa712c0e (4 high, 2 medium, 7 low;
three surviving mutations). Every finding was confirmed against the code;
none was wrong. Each high and medium finding has a test that fails without
its fix (one mutation build).

### C12-01 (high): forwarded messages and voice transcripts

A forwarded message is another person's text: it never reaches intake's
model and never becomes a request. Its arrival is recorded without the text
(`words` empty) and settled `unassigned`; the operator gets
`[work.texts] intake_forwarded` ("…does not start work. Write what you want
done in your own words."). The forwarded text is not kept, so it cannot go
into a later brief; he writes or quotes what he needs. The bot stores a
forwarded voice note as `forwarded` (before: every audio message was
`voice`; `storedInputKind` in `messaging/whatsapp/src/work.ts`).

A voice note is his words through a transcription that can be wrong. The
confirmation question (`intake_confirm`) shows the transcript as one plain
line, credentials redacted with the `.env` values and the credential shapes
(`secret_filter::CredentialRules`), cut at 300 characters with "… (+N more
characters)", and the reading: kind, profile, repository. The confirmation
row's bound hash (`confirmations.action_hash`) is the SHA-256 of the stored
transcript; `intake::surfaces::confirmed` starts the reading only when the
stored transcript still has that hash, and then it is treated as his typed
words. Tests: `a_voice_note_is_confirmed_before_it_starts_work` (the question
and the bound hash), `a_voice_confirmation_is_bound_to_the_transcript_shown`
(a changed transcript and a missing hash start nothing),
`a_forwarded_message_never_reaches_the_model`,
`the_transcript_preview_is_guarded_and_bounded`, and the bot's
`a forwarded voice note is stored as forwarded`.

### C12-02 (high): the dashboard's mutation routes

The strongest check of any dashboard route today is the ADR-040 §6 operator
gate (`handlers/operator_gate.rs` `OperatorGate::check`): a refusal of
cross-site browser requests, then an unlock cookie (`HttpOnly`,
`SameSite=Strict`) that the dashboard issues after a fresh TOTP code or
passkey assertion and keeps in memory for `unlock_minutes`; with no
confirmation method set up every covered route is refused. A local process
that is not the operator's unlocked browser has no such cookie, so the gate
stops it. The routes that approve a plan, release a hold or answer a
question (`/work/api/approve-plan`, `/release`, `/answer`) check only
`same_origin` (`cross_site_reason`: both headers optional), which a client
that sends no browser headers passes.

`POST /work/api/start` now calls the operator gate (401 when locked; the
page shows "Starting work needs this browser's unlock…", `startErrorText`
in `web/src/lib/work.ts`). The route stayed. Test:
`the_new_work_route_needs_the_operator_unlock`.

`nucleus-dashboard/api/tests/route_checks.rs` reads every handler source
and lists each `post`/`put`/`delete`/`patch` route: it fails when a route
has neither the gate nor an entry in its list, and when a list entry no
longer matches the route's check. Open item for the operator — routes any
local process can call today:

- browser headers only: `/agents/api/knowledge/reject`,
  `/tasks/api/cancel`, `/skills/api/suggestions/reject`,
  `/skills/api/suggestions/edit`, `/work/api/reply`, `/work/api/answer`,
  `/work/api/viewed`, `/work/api/approve-plan`, `/work/api/cancel`,
  `/work/api/retry`, `/work/api/release`;
- no check: `/reminders/api/pause`, `/resume`, `/cancel`, `/set-title`,
  `/skills/api/move`, `/archive`, `/restore`, `/delete`,
  `/news/api/vote`, `/open`, `/usage/api/refresh`, `/chat/api/chats`
  (create), `/chat/api/chats/{id}` (delete), `/chat/api/chats/{id}/messages`.

### C13-01 (high): the watch's alerts

No caller identity is used for the watch. `nucleus services check` runs the
checks in its own process and records each outage and its event through
`services::run_once` (no `may_start` parameter: an event of source `watch`
is created only there, from a check it ran itself that failed).
`caller::ALERT_JOBS` and `ENV_JOB` are removed and `NUCLEUS_JOB` is read
nowhere; the units generator's `job_env` key and the job's `job_env = true`
are removed and the templates regenerated. `nucleus events emit` refuses the
source `watch` for every caller, and its alerts start work only from the
operator's own terminal (`Caller::may_start_alert` = `is_human_terminal`). A
process that runs `nucleus services check` by hand causes only real checks
of the listed services. Test:
`no_caller_may_start_work_with_an_alert_but_the_operators_terminal` (with
`NUCLEUS_JOB=services-check` set) and `events_emit_refuses_the_watch_source`.

### C3F-01 (high): the runner sandbox on macOS, loopback services

(a) On macOS a windowless runner task (Codex) is refused with
`task-runner-platform` unless `[agents] windowless_runners_on_macos = true`
(`tasks::runner_sandbox`; the setting's comment says what such a process
can reach: the service manager through the bootstrap port, not tested by
the operator). The primary by design is the Linux machine, where the run
verified the sandbox (61 of 61). Test:
`a_windowless_runner_on_macos_needs_the_setting`.

(b) Local TCP services. On Linux a runner process and every build or test
command with the network on share the host's network namespace and can open
TCP connections to every local service. On macOS the profile now denies
them (c). The TCP listeners Nucleus itself starts, and what each requires
of a caller:

| Listener | Address | What a caller needs |
| --- | --- | --- |
| The dashboard API (`nucleus-dashboard`) | `127.0.0.1:[ports] nucleus_dashboard` | per route: the operator gate's unlock cookie, or only browser headers, or nothing (the lists above) |
| The node daemon (`nucleus node serve`) | this machine's tailnet address only | every request signed by a key in `[[nodes.callers]]`, instance kind, a time window and a nonce; route rules |
| The login broker's browser proxy | `127.0.0.1:<random>`, only while a login step runs | nothing per connection; it forwards only to the step's permitted HTTPS origins |
| The test decider (package S1) | loopback or a private address, started by tests or by hand | signed reports of a listed node |

The login broker's Chrome uses `--remote-debugging-pipe` (no port); the
signer broker and the dashboard's broker endpoint are unix sockets.
Syncthing's REST interface (loopback, API key) is started by the vault-sync
setup, not by a Nucleus process.

(c) The macOS profile with the network on denies outbound connections to
the loopback addresses while allowing the internet: `(deny network-outbound
(remote ip "localhost:*"))` after `(allow network*)`, for runner processes
and for build and test commands with the network on. Tested with the real
sandbox for IPv4 and IPv6 loopback
(`the_network_is_refused_by_default_and_allowed_by_the_setting`,
`with_the_network_on_no_unix_socket_outside_is_reachable`). Linux cannot
deny it with a shared network namespace.

The confinement table of the C3 fix round, corrected:

| | Claude Code builder | Codex builder |
| --- | --- | --- |
| ADR-040 approval hook | runs | does not run |
| ADR-041 delete guard | runs | does not run |
| Worker tool denylist | applies | does not apply |
| Reads | not limited by its sandbox; the hook refuses the protected files | default-deny: system paths, its program folder (refused when it is the home folder, contains the workspace or a forbidden place), the login file |
| Writes | the clone, temp and tool folders; `denyWrite` | the clone (read-only for a lead or reviewer) and its private folder |
| Network | Claude Code's sandbox rules | on; macOS: internet only, no loopback, no unix sockets; Linux: the host's network namespace, local TCP services reachable |
| Service manager | — | macOS: reachable (launchd bootstrap port); refused unless the setting is on |
| MCP servers, project `.codex/` | those Claude Code loads | none: `CODEX_HOME` written by Nucleus, the working folder `trust_level = "untrusted"` |

### C12-03 (medium): scheduled agent tasks

`reminders add --agent` is accepted only from the operator's own terminal
(`reminders::agent_fire_caller`, checked before anything is written); a
session that wants a scheduled agent task asks him. `text_by` is always
`operator` for new rows. A process that writes `memory/reminders.db`
directly is outside what these checks cover (ADR-033). Test:
`only_the_operators_terminal_adds_an_agent_fire`.

### C13-02 (medium): an outage without its event

Each pass of `services check` records the event of every unchecked outage
that has no arrival (an error or a crash between the outage's commit and
its event); the event and the arrival are unique by `(source, external
id)`, so this happens exactly once. Test:
`an_outage_without_its_event_gets_it_at_the_next_pass_once` (the outage
committed directly, then four passes: one event, one arrival, one task).

### Low findings

- C12-04: the intake tick looks at the rows `intake latest` claimed in the
  last hour; a claim without its arrival gets one, unread (the tick has no
  model), and the operator gets `intake_retry` once. Test:
  `a_claimed_row_without_its_arrival_is_answered_by_the_next_tick`.
- C13-03: the outage's event reference has a random part
  (`watch:<name>:<n>:<uuid>`), and `events emit` refuses the source.
- C3F-02: a lead or reviewer run (not the code profile with tools) gets a
  read-only checkout: Linux `--ro-bind`, macOS a read rule only.
- C3F-03: the readable program folder is refused when it is `/`, the home
  folder, an ancestor of the workspace, or contains a forbidden place
  (`task-runner-program-folder`).
- C3F-04: the written Codex configuration marks the working folder
  `trust_level = "untrusted"` (the vendor documentation: untrusted projects
  skip project-scoped `.codex/` layers, including project-local config,
  hooks and rules); a read-only run cannot read the `AGENTS.md`,
  `AGENTS.override.md` and `.codex/` of its checkout (macOS: a read deny
  after the allows; Linux: `/dev/null` bound over a file, a `tmpfs` over a
  folder). A builder keeps its repository's instructions. Test:
  `the_runner_sandbox_reads_the_login_and_keeps_a_read_only_checkout`
  (real sandbox), `the_runner_sandbox_refuses_wide_program_folders_and_hides_instruction_files`.
- C3F-05: while a run lives, its private folder
  (`memory/runner-private/<run>`, mode 0700) is readable by every other
  process of the same user, including the Codex session log with the brief
  and command output; it is removed at the run's end.
- C3F-06, the surviving mutations: A7
  `a_scheduled_fire_for_an_agent_without_the_kind_starts_nothing`; A10
  `intake_latest_from_the_terminal_takes_only_a_recent_message`; A12 the
  login file read through its path in the private folder (the real-sandbox
  test above).
- The Linux run's leftovers: `fake_bwrap` removes its file at once; the
  tests that ran a command with the temporary folder itself as the checkout
  use a checkout one level inside it (the record `<checkout>.command` is
  removed with the folder); the node daemon does not write its session
  records into a workspace that no longer exists. Counted before and after
  the touched test groups on this Mac: no new entry in `$TMPDIR`.

The Linux filter, with the tests of this round:

```text
cargo test -p nucleus-core --lib -- sandbox::command tasks::tests::a_windowless_task_runs_to_done_with_the_brief_on_standard_input tasks::tests::cancel_and_the_runtime_limit_end_the_whole_process_group tasks::tests::the_sweep_ends_the_group_of_a_run_whose_worker_died tasks::tests::the_runner_sandbox_refuses_wide_program_folders_and_marks_the_project_untrusted tasks::tests::a_windowless_runner_on_macos_needs_the_setting
```

### Changes for a live instance

- Codex task runs on macOS need `[agents] windowless_runners_on_macos =
  true`.
- With the network on, macOS build and test commands can no longer connect
  to local TCP services.
- `POST /work/api/start` needs the browser's operator unlock.
- `reminders add --agent` only from the operator's terminal.
- The `services-check` units no longer set `NUCLEUS_JOB` (regenerate and
  reinstall the units).

## Package C8: the record of skill use

ADR-049 §4.4 first version, ruling D8.1: Nucleus records which profile uses
which skill; the `last_used` frontmatter stamp is no longer written, and the
dashboard and the learner's idle archive read the last use from the record.

### What was built

- **Table** (`memory/skill_learner.db`, migration 12, owner
  `core/src/skill_learner/uses.rs`): `skill_uses (id, skill, tree, agent_label,
  task_id, session_id, source, used_at)`, `tree` in (`personal`, `repo`),
  `source` in (`hook`, `import`); `skill_use_unknown (local_day, uses)`;
  `store_meta` key `skill_uses_since` (when the record started).
- **Commands.** `nucleus skills record-use` (hidden; the hook payload on
  stdin) and `nucleus skills uses [--profile <label>] [--days n] [--json]`
  (per skill and profile: uses, distinct tasks, last use; and the
  unknown-skill count of the window).
- **Hook.** `tools/stamp-skill-last-used.py` keeps its name (the committed
  `.claude/settings.json` calls it by that name and was not changed). For a
  `Skill` call it runs `<workspace>/target/release/nucleus skills record-use`
  from the workspace with the payload on stdin. The workspace is resolved as
  before: the main checkout for a live linked worktree, the worktree itself
  for a test instance. It writes no SKILL.md.
- **Dashboard.** `GET /skills/api/list` fills each personal and repo skill's
  `last_used` and the new `used_by` (`SkillUser { label, uses: number,
  last_used }`) from the record, read-only; a missing or older store leaves
  them empty. The skills page shows "last used <date>" or "no recorded use",
  and "used by <label> ×<n> · …" in the same meta line, as text.
- **Learner.** `apply_auto_transitions` takes the record's activity of the
  personal tree. Activity = max(latest row of the skill, any source; the
  record's start; the SKILL.md mtime). A record that cannot be read or has
  not started archives nothing.

### Where each rule is enforced

- One row per call, nothing else: `uses::record` (one `INSERT`, or one
  `INSERT … ON CONFLICT` on the day's count). Migration 12 runs on the first
  open after install, from whichever program opens the store first.
- Only a real skill is stored: `uses::resolve_skill` accepts a name only if
  it passes `skills::validate_dir_name` and `<tree root>/<name>/SKILL.md`
  exists in the committed or the private tree at record time (repo first,
  Claude Code's precedence). Plugin skills (`plugin:name`), machine-wide
  skills (`~/.claude/skills`, Rule 11: Nucleus tooling does not read that
  tree) and anything else add one to `skill_use_unknown` for the local day;
  their text is not stored.
- Labels and ids: `uses::clean_label` (1–64 of `A-Z a-z 0-9 . _ : -`, else
  `unknown`), `uses::clean_id` (1–64 of `A-Z a-z 0-9 _ -`, else NULL).
- Who: `uses::who` from `proc_tree::origin` — the outermost ancestor that
  carries `NUCLEUS_SESSION` gives `NUCLEUS_AGENT` and `NUCLEUS_TASK_WORKER`
  from its start environment; the operator's terminal or own session is
  `operator`; a detached or unreadable tree is `unknown` (recorded, not
  dropped). The session id is the payload's `session_id`, else the one the
  tree read from the `claude` arguments.
- Bounds: the binary's subcommand stops after 3 s (`RECORD_DEADLINE`,
  `process::exit(0)` if a blocking read is still running) and reads at most
  1 MiB of payload; the script gives git 2 s and the binary 5 s (killed after
  that). The hook returns within about 7 s plus Python's start in the worst
  case; a normal call took under 0.1 s in the test. The script and the
  subcommand print nothing and exit 0 on every failure. The binary's own
  start gates (restore gate, test-instance gate) still apply; when they
  refuse, the script still exits 0.
- Markup: labels are data from a session; the web renders them as React
  text (`usedByText`), never as Markdown or a link.

### The old stamps and the archive rule

Migration 12 imports, once, every `last_used` stamp in a SKILL.md of the two
trees (a date taken as 00:00 UTC, as the old rule read it, or an RFC 3339
time; values that do not parse and dates after the migration are skipped)
as rows with `source = 'import'`, label `unknown`, no task, no session, in
the same `BEGIN IMMEDIATE` transaction that sets `skill_uses_since`; a store
that has `skill_uses_since` is not imported again. Imported rows count for
the last use (dashboard, archive), not for the profiles. A store outside
`<workspace>/memory/` (a dry-run snapshot) imports nothing. The stamp lines
stay in the files and are no longer read (`Frontmatter.last_used` removed).

Archive rule: a skill without a row is never archived before
`archive_after_days` have passed since the record started (the start counts
as a use), so nothing is archived on the day of the install because of the
change of source; after that, the latest row (an imported stamp included)
or the file's mtime decides as before.

### Places where the plan was wrong or incomplete

- The plan has the recorder read `NUCLEUS_AGENT` and
  `crate::caller::ENV_TASK_WORKER` from its environment. Both variables
  exist (`agent_msg::ENV_AGENT`, `caller::ENV_TASK_WORKER`), but a tool
  command can set them; the recorder reads them from the process tree's
  start environment, as the Rule 13 callers do.
- The hook is wired only in this repository's `.claude/settings.json`
  (`cd "$CLAUDE_PROJECT_DIR" && python3 tools/stamp-skill-last-used.py`). A
  task session in an item clone loads the clone repository's project
  settings, so the hook does not run there; and a skill of the clone's
  repository is in neither recorded tree. The acceptance step "a builder
  task that runs a repository skill adds a row with the engineer's label
  and the task id" cannot pass with this package alone. It needs the hook in
  the settings Nucleus passes to the sessions it starts (`--settings`,
  which C4 also changes) and a decision on recording clone-repository
  skills. Sessions whose project is the workspace (reminder fires, bots,
  workspace tasks, the operator's sessions) are recorded.
- The plan names three skill trees; the old hook also stamped the
  machine-wide tree. The record covers the committed and the private tree
  only (the task's rule; Rule 11).
- The plan's `--name <skill>` argument was not built: the recorder takes the
  name and the session id from the payload, so one input is validated in one
  place.
- The plan lists `core/src/skills.rs:322` as a reader of the stamp; it is
  the lenient frontmatter parser. The readers were the dashboard
  (`Skill.last_used`, `SkillRow`) and the learner.
- The payload's `session_id` field was not read by any code before; it is
  the common hook input field of Claude Code. The skill name fields
  (`tool_input.skill`, `tool_response.commandName`) are the ones the old
  script read.

### Tests

- `core/src/skill_learner/uses_tests.rs` (9, each with a 60 s limit where
  async): bounds of labels and ids; tree resolution and refusals; payload
  parsing; `who` with and without each variable and for each origin; one
  row per use and one count per unknown name without its text; the import
  of stamps, marked, once; no import outside a workspace; readers by
  profile without imports; a stamp-only skill.
- `chores/skill-gap-learner` (3 new, 1 changed): the archive reads the
  record; no row on the day the record starts is not archived; an
  agent-created skill used yesterday by its old stamp is not archived after
  the change (with the record's start moved back, so only the imported row
  protects it).
- Dashboard API: `list_shows_the_record_of_skill_use`. Web:
  `usedByText`.
- `tools/tests/test-skill-use-hook.sh` (new, 7 cases; the last runs the
  real recorder with `NUCLEUS_TEST_REAL_BIN`): the recorder call, no call
  for other tools or bad input, exit 0 on a failing, missing or hanging
  recorder (the hang returns within the limit), live and test worktrees,
  one row and one unknown count with the real binary and no SKILL.md
  change. The two stamp cases in `test-deploy-scripts.sh` (package 2 and
  P2-06) moved there; the `CLAUDE_CONFIG_DIR` stamp case was removed with
  the machine-wide stamp.
- Runs: `skill_learner` filter 77 passed, `skills::` 13, learner 36,
  dashboard `skills` 42, web 288 and the build, hook script 7, deploy
  scripts 46. The complete core library: 1,488 passed, 2 failed, 17
  ignored; the two
  (`claude_session::tests::the_auto_mode_notice_is_waited_out_without_a_key`,
  a timing check, and `work::git::tests::the_agent_clone_is_never_run_as_a_repository`,
  recorded above as failing once under load) passed three times alone.
  `npm run check:api` clean.

### Changes for a live instance

- skill_learner.db migration 12 runs on the first open by the new binary
  (the hook, the dashboard or the learner) and imports the current stamps.
- `last_used` is no longer written into SKILL.md files; existing stamp
  lines stay and are not read.
- The learner archives no skill in the first `archive_after_days` (90)
  after the install, because the record's start counts as a use.
- The hook needs `target/release/nucleus` of the workspace to be this
  build; until it is, the old binary refuses `record-use` and the hook does
  nothing (exit 0).
- The dashboard's API and web bundle are deployed together (`Skill.used_by`
  is new).

## Package C8, fix round

The review (0 high, 2 medium, 6 low) was confirmed finding by finding
against d9ffb87a; each is fixed in this commit.

### C8-1 (medium): recorder failures were silent

Confirmed: every failure path of the hook script and of `record-use` ended
in `DEVNULL` or a dropped debug line.

- (a) The hook script appends one line `<UTC time>\t<kind>` to
  `memory/logs/skill-use-failures.log` of the workspace when the recorder is
  missing, cannot start, is killed after 5 s, or exits non-zero. Kinds, a
  closed list: `missing-binary`, `spawn`, `timeout`, `deadline`, `settings`,
  `store`, `write`, `payload`, `failed`. `record-use` exits with a code per
  kind (`uses::EXIT_*`, 10–14), never with text; any other non-zero exit
  (a start gate, a binary without `record-use`) is `failed`. No skill name
  and no payload text is written. At 64 KiB the file is renamed to
  `<log>.1` (one copy kept), so the log uses at most about 128 KiB. A
  folder without `memory/` is not a workspace and gets no log.
- (b) `nucleus skills uses` ends with the time of the last row the hook
  wrote and the number of failures of the last 7 days (also in `--json` as
  `record`); the dashboard's skills page shows the same under the tier hint
  (`SkillLibrary.record`, `RecordHealth { last_hook_use, failures_7d }`).
- (c) The archive does not run at all when the record has not started or
  has no row written by the hook in the last 7 days
  (`Activity::archive_blocked`); the nightly lines say why. For each skill
  it archives only when its idle period (since its evidence of use) holds at
  most 3 failures and, if the log was rotated, the rotated copy reaches back
  before that evidence (`Activity::archivable_since`); otherwise the skill
  is kept. A line of the log that does not parse counts at the time of the
  line before it. Chosen: 7 days of hook silence, 3 failures.
- Tests that fail without the fix (seen failing with the gate replaced by
  `None` and `archivable_since` by `evidence`):
  `the_archive_does_not_run_when_the_hook_wrote_nothing_for_7_days`,
  `recorder_failures_in_the_idle_period_keep_a_skill` (learner); the hook
  script's cases check the log line and its kind for a failing, a missing
  and a hanging recorder and that a success writes no line; core:
  `the_failure_log_is_read_with_its_rotated_copy`,
  `the_archive_is_blocked_without_a_recent_hook_row_and_held_in_doubt`,
  `health_shows_the_last_hook_use_and_failures_of_7_days`,
  `the_hook_script_and_the_reader_name_the_same_failure_log` (the path,
  the size and the kinds of the script and of `uses.rs` agree).

### C8-2 (medium): any session could add unlimited rows

Confirmed: one `INSERT` per call, no key. Migration 13 rebuilds
`skill_uses` (adds `summary` to `source`, for C8-6), keeps the first row of
each key, and adds the unique index `skill_uses_once` on (tree, skill,
agent_label, `COALESCE(session_id, task_id, '')`, UTC day of `used_at`); the
recorder uses `INSERT OR IGNORE`. Readers count distinct sessions
(`COALESCE(session_id, task_id)`) and distinct days, never rows:
`UseLine { sessions, days, tasks }`, `SkillUser { sessions, days }` (the
field `uses` is gone; the dashboard shows `label Nd`).

A session can still record one false use per skill per day under its own
label (the hook and a tool command of the session are both children of its
`claude` process, so the recorder cannot tell them apart), and as
`operator` through the ADR-033 detach. That keeps a skill from the archive.
The per-profile skill lists of a later package must not take one use, or
`operator` or `unknown` rows, as proof that a profile needs a skill.

Tests that fail without the fix (seen failing with the index left out):
`one_row_per_skill_label_session_and_day` (20 calls of one session = 1
row; another session, a task without a session and another day add their
own), `migration_13_removes_repeated_rows_and_adds_the_index`. The hook
script's real-recorder case runs the same payload twice and expects one row.

### Low findings

- C8-3: `resolve_skill` accepts a name only when it equals a directory
  entry of the tree root exactly (letter case included); test
  `a_name_must_match_the_folder_letter_case`.
- C8-4: a name in both trees is stored for the committed tree only:
  Claude Code loads that copy (`repo` over `personal`), so the private copy
  is not in use, and the archive (private tree only) may move it. Rule 11
  forbids the duplicate. Stated in `resolve_skill`; the existing test
  `a_name_is_a_skill_only_when_one_of_the_two_trees_holds_it` covers it.
- C8-5: `main` starts a thread for `skills record-use` before the start
  gates that ends the process after 3 s with `EXIT_DEADLINE`; the deadline
  now covers the gates and every synchronous call. The script's 5 s kill
  stays as the outer bound.
- C8-6: retention, `uses::prune`, run first in the learner's archive step
  each night: rows older than 400 days are removed in one transaction,
  after the latest of them for each tree, skill and label is kept as one
  `summary` row when that key has no newer row (only the newest summary per
  key is kept). Summary rows count for the last use, not for `used_by`.
  Test `retention_folds_old_rows_into_one_summary_per_skill_and_label`.
- C8-7: the label `operator` covers every Claude session Nucleus did not
  start (the operator's own, Orca coordinators and workers, other automated
  sessions in the workspace or its linked worktrees). Documented in
  `uses.rs` and in the `--profile` help. Orca's terminals carry
  `ORCA_AGENT_PANE` in their environment; `proc_tree` keeps only `NUCLEUS_*`
  variables of ancestors, so a separate label would need that module (and
  its TypeScript copy) to keep one more variable. Not done here.
- C8-8: `a_name_that_leaves_the_tree_is_refused_even_when_its_file_exists`
  (`../outside` with a real `SKILL.md` there) and
  `a_store_not_in_memory_imports_nothing_from_the_trees_above_it` (store at
  `ws/other/`, skills under `ws/.nucleus`): each fails with its guard
  removed.

### Tests

`skill_learner` filter 88 passed; learner 38; dashboard API 186; web 289
and the build; hook script 8 cases with the real binary. The complete core
library: 1,500 passed, 1 failed, 17 ignored. The failure is
`claude_session::tests::the_auto_mode_notice_is_waited_out_without_a_key`
("TUI did not become ready within 2 s"). It also failed when run alone at load
average 36 and passed alone at load average 11. It does not touch the
changed code. `npm run check:api` clean.

### Changes for a live instance

- skill_learner.db migration 13 runs on the first open (rebuild of
  `skill_uses`, repeated rows of a day removed).
- `memory/logs/skill-use-failures.log` appears on the first recorder
  failure.
- The learner archives nothing while no hook row is less than 7 days old,
  and prunes rows older than 400 days.
- The dashboard's API and web bundle are deployed together
  (`SkillUser.uses` became `sessions` and `days`; `SkillLibrary.record`).

## Package C4: reading the weekly limit

ADR-049 §4.3 (the measurement), ruling D4.1 as changed by the coordinator,
open fact O1 (`/tmp` report of 2026-11-19: `rate_limits.seven_day` with
`used_percentage` 0–100 and `resets_at` in Unix seconds; `five_hour`
optional; absent before the first reply; the command runs at start, during
a reply and at its end, not while idle).

### What was built

- **The settings every session gets** (`core/src/session_settings.rs`,
  `messaging/whatsapp/src/session_settings.ts`, one shared fixture
  `core/testdata/session_settings.json`). The `--settings` value is the
  sandbox object as before plus, for workspace `W` (the session's
  `state_root`, else its `workspace_root`; only when `W` is absolute):

  ```json
  "statusLine": {"type": "command",
    "command": "cd 'W' && 'W/target/release/nucleus' usage limit-reading --workspace 'W'"},
  "hooks": {"PostToolUse": [{"matcher": "Skill", "hooks": [{"type": "command",
    "command": "python3 'W/tools/stamp-skill-last-used.py' --workspace 'W'"}]}]}
  ```

  A Rust session without a sandbox (the learner's Claude reviewer, literal
  options in tests) now gets `--settings` with these two keys only.
- **`nucleus usage limit-reading --workspace W`** (hidden;
  `usage::limits::status_line`). It reads stdin (at most 1 MiB) and
  parses only `rate_limits.seven_day`, the optional `rate_limits.five_hour`
  and `session_id`. Each value is checked: a share from 0 to 100, a reset
  time from now (60 s slack) to 8 days ahead, a session id of at most 64
  characters of `A-Z a-z 0-9 - _`. When `rate_limits` or `seven_day` is
  missing, or any value that is present fails its check, nothing is
  written. Otherwise one file `memory/usage-limits/<ms>-<pid>-<random>.json`
  is written under a `.tmp-` name and then renamed. It holds `v`,
  `provider` (`claude`), `read_at` (the reading's own time), `seven_day`,
  `five_hour` and `session_id`, and no other field of the input. The
  folder keeps at most 500 files (the oldest are removed); temporary files
  older than a minute are removed.
  The command then reads `statusLine` from `settings.json` in the session's
  Claude folder (`CLAUDE_CONFIG_DIR` of the session, else the workspace's
  `instance::claude_home`: a test instance's own folder or `~/.claude`),
  read-only. When it is a command (and not Nucleus's own), it runs it with
  `sh -c` in its own process group, with the same stdin, for at most 2 s.
  It prints that command's output when the command exits 0 within the
  limit; otherwise it prints `nucleus`. `main` ends the process after 4 s,
  start gates included, printing `nucleus`. A refused start gate also
  prints `nucleus`. No logging reaches stdout, and no settings or database
  are opened.
- **`usage.db` migration 2**: `limit_readings (id, provider, read_at,
  used_percent, resets_at, five_hour_percent, five_hour_resets_at,
  session_id)`, `CHECK` on the shares, unique index on (provider, read_at,
  `COALESCE(session_id, '')`). `usage refresh` (still the one writer) calls
  `limits::ingest`: files in transactions of 200, `INSERT OR IGNORE`, each
  file removed after its transaction committed (a crash stores it again as
  a no-op), invalid files removed and counted as a refresh warning; rows
  older than 90 days removed. `limits::latest(pool, provider)`.
- **`nucleus usage limits [--json]`**: the newest reading (share, reset in
  `NUCLEUS_TZ`, the 5-hour window when present, the reading's age) and the
  number of files waiting for a refresh.
- **Dashboard**: `UsageLimits.claude_weekly: LimitReading | null` (numbers
  typed `number`, no session id); the usage page's limits section has a
  panel "Claude weekly limit, latest reading" in the existing panel style.

### His own status line and double recording

- `--settings` is the command-line level, above user and project files
  (https://code.claude.com/docs/en/settings, "Settings precedence", read
  2026-11-19): Nucleus's `statusLine` replaces his for these sessions, so
  the command runs his own (D4.1 as ruled). His settings file is only
  read.
- Hook entries merge across levels (https://code.claude.com/docs/en/hooks:
  "Hook entries merge across settings levels rather than replacing each
  other"). A session whose project is this repository therefore also runs
  the project's entry of the Skill hook. The script, called without
  `--workspace`, exits when `NUCLEUS_SESSION` is set (every Nucleus session
  has it), so that entry does nothing in Nucleus sessions and still
  records the operator's own sessions. The unique index of C8-2 is the
  second guard. The project entry in a linked worktree records into the
  main checkout, as in C8.
- Both commands run outside the session's sandbox
  (https://code.claude.com/docs/en/sandboxing, "What runs outside the
  sandbox"), so the sandbox write lists need no entry for
  `memory/usage-limits/`.

### Live check (scratch workspace, this worktree's trusted folder)

A Claude 2.1.328 session started with the settings above for a scratch
workspace `W`, with `NUCLEUS_SESSION=agent NUCLEUS_AGENT=live-check`. The
screen showed his own status line, through Nucleus's command, including
"wk 63%". One prompt that loaded a committed skill gave 4 reading files
(`seven_day` 63%, `resets_at` 1795302000; none before the reply) and one
`skill_uses` row (tree `repo`, label `live-check`, source `hook`). No row
or failure-log line came from the project entry. `nucleus usage refresh`
stored the files and removed them; `nucleus usage limits` printed "63%
used, resets 2026-11-21 23:00 UTC, read 1 min ago". One run of
`limit-reading` with the start fixture took 0.17 s, including his status
line command.

### The argument change (changed on purpose)

Functions changed: Rust `claude_session::build_claude_args` (the
`--settings` block only); TypeScript `buildClaudeArgs` (one line, plus one
import). Neither file's fallback-model code (C2) was touched. The tests
`live_session_arguments_and_environment_are_unchanged` (Rust) and
`runner: a live session's arguments, environment and tmux new-window are
byte-identical to before` (TypeScript) now compare with the earlier builder
through `with_c4_settings` / `withC4Settings`. That helper states the only
difference: the `--settings` value gains `statusLine` and `hooks`, and in
Rust a session without a sandbox gets a `--settings` argument after
`--append-system-prompt`. `sandbox::tests` compare the sandbox part of the
value (`sandbox_part`).

### Decisions beyond the plan and the rulings

- The reading file and the table also hold the optional `five_hour`
  window (the ruling names it; the plan's table did not).
- The hook command names the workspace (`--workspace`), and the project
  entry exits in Nucleus sessions (above).
- `limit_readings` keeps 90 days.
- Nodes: the commands use `W/target/release/nucleus`. A node whose
  workspace has no built binary shows no status line and records nothing
  (the same limit as the C8 hook).

### Tests

- `usage::limits::tests` (8): the measured input (fixtures
  `core/testdata/status_line_input*.json`, every identifying value
  invented) gives the weekly reading and no other field; no `rate_limits`,
  no reading; every value validated; the file written whole and the folder
  bounded; his status line read from his settings and run with the same
  input, the fixed text on failure, his own file unchanged; the time limit
  ends the command and a child left holding the output; the refresh stores
  each file once, removes them, gives the newest and removes old rows; an
  older store has no reading.
- `session_settings::tests` (3) and `session_settings.test.ts` (2), both
  against the shared fixture; the live-argument tests in both languages;
  `sandbox::tests`.
- Dashboard API `limits_show_the_newest_weekly_reading`; web
  `weeklyLimitLines` and `readingAge`.
- Hook script: the `--workspace` entry records from any folder, the
  project entry does nothing in a Nucleus session, a relative workspace is
  refused (9 cases with the real binary).
- Runs: complete core library 1,512 passed, 1 failed, 17 ignored. The
  failure, `the_auto_mode_notice_is_waited_out_without_a_key`, is the 2 s
  timing test; it ran at load average 41 and passed alone three times.
  Dashboard API 187; learner 38; `nucleus` binary 3; web 292 and the
  build; bot 326 tests (all pass; one file first failed only because a
  fixture folder was missing from the scratch copy). `npm run check:api`
  clean.

### Changes for a live instance

- Every session Nucleus starts (bots, fires, tasks, pipeline sessions) runs
  `nucleus usage limit-reading` as its status line and shows the
  operator's own status line through it; the bots must be restarted to get
  the new arguments, and `target/release/nucleus` must be this build
  (with an older binary the sessions show an empty status line).
- `memory/usage-limits/` appears with the first reply of such a session;
  `nucleus usage refresh` empties it.
- usage.db migration 2 runs on the next refresh.
- Pipeline clone sessions, engineer sessions and area agents now record
  skill use into the workspace's store.
- The dashboard's API and web bundle are deployed together
  (`UsageLimits.claude_weekly`).

## Package C10: learned changes

ADR-049 §4.4 "Learning", built with the coordinator's rulings of
2026-11-19 ("C10 rulings changed"), which change the plan: the second review
stays for skill changes, and what applies by itself depends on the change's
source.

### Applies or waits (as built, `core/src/skill_learner/apply.rs`)

| change | source kind | result |
|---|---|---|
| knowledge of a profile | its work log (pipeline results) | applies when the code checks pass; no review |
| knowledge of a profile | the operator's own sessions (`learner`) | waits (`operator-sessions`); with `[agents] auto_apply_operator_session_knowledge = true`: code checks + second review |
| knowledge of a profile | first file, size review, `agents knowledge suggest` (session), the operator's filing | waits (`always`) |
| private skill create or patch | every source `operator`, `chat`, `reminder`, `task` or `agent`, none read an agent message | applies when the code checks pass and the second review accepts |
| private skill create or patch | any source `pipeline-lead/-builder/-reviewer/-other` or `unknown`, an agent message read, not checked, or no source | waits (`source`) |
| `nucleus skills suggest` (origin manual) | caller a pipeline worker, unknown, or a turn/session that read an agent message | waits (`caller`) |
| private skill consolidation (retires skills) | any | waits (`always`) |
| any | the target had a change reverted (same text, or within 30 days) | waits (`reverted`) |
| any | a check failed / the review refused, failed, timed out (15 min) | waits (`check` / `review`) |

The code checks: the stores' accept checks (SKILL.md contract with
`# Failure modes`, the knowledge size limit), the evidence resolved by code
(`agents::evidence`), `tools/check-secrets.sh`, the diff-size limit for a
change of an existing file (not for a new skill: it is whole new text), no
heading removed. Over `[agents] auto_daily_limit` a day per target, or
without a trusted reviewer, a suggestion is not decided and is tried again
on the next run. Each suggestion is decided once (`wait_reason` set, or
applied); a revision is a new suggestion.

Writes: only the private tree (`.nucleus/.claude/skills/`, the profiles'
knowledge files), one commit in `.nucleus/` per change; a failed commit
restores the file (a new skill's folder is removed) and the suggestion
waits (`check`). The private repository's git is now the process's pinned
git (`work::tools::git_pin`, hash checked before each start), with no
global or system configuration and no hooks (`agents/private_git.rs`).

### Provenance

Stored when the suggestion is filed (skill_learner.db migration 14):
`suggestion_evidence.session_kind` and `.agent_message` (NULL: not known),
`knowledge_evidence.session_kind`, and on each applied change
`auto_edits.provenance` (JSON of the sources) and `.repository` (knowledge:
the profile's repository). Where the kind comes from:

- the learner's transcript sessions (`provenance::classify_session`): a
  session in `tasks.db` is `pipeline-<role>` (origin `pipeline`; role from
  the task kind) or `task`; otherwise the agent label the learner already
  had (`source::labels`: usage.db, venue stores, run logs, reminder fires)
  decides: none → `operator`, a venue chat → `chat`, a reminder →
  `reminder`, other → `agent`. Before this package the learner had only
  that label and stored it in `suggestion_evidence.agent`; the kind field
  was missing and is added. The agent-message flag reads the session's
  transcript (any turn with an `[agent-msg …]` header,
  `caller::any_turn_hop_of`); an unreadable or index-only transcript is
  "not known".
- `nucleus skills suggest` (`provenance::caller_kind`): the caller's role
  from the process tree (`caller::detect`), a worker's task origin from
  `tasks.db`, the agent-message flag from the current turn's hop and the
  session's transcript.
- evidence without a session (diary gap pass, curator): `unknown`.
- knowledge evidence: by source (work log → `pipeline-other`, transcript and
  the operator's filing → `operator`, repository file and size check →
  `unknown`); the knowledge decision is made by origin.

### The second review

Request built by code (`auto_edit::review_prompt`): target, the proposer's
rationale, the current file, the proposed file and the evidence code
resolved, each inside a `briefs::Fence` data fence. Answer validated as
data (`auto_edit::parse_answer`): exactly one JSON object
`{"verdict": "accept"|"refuse", "checks": {four booleans}, "reason": null |
"contradicts_existing" | "no_evidence" | "one_example" |
"outside_instructions" | "unclear"}`; accept only with every check true and
no reason; refuse only with a reason from the list; anything else (text
around it, unknown fields, the old `reject`/`ask_operator`) is no answer.
No answer, a failure or the 15-minute limit: the change waits (`review`).
Codex first, Claude when Codex cannot be reached (unchanged).

### The revert (rule D10.3)

`apply::revert_on_failure`, called once in `core/src/work/pipeline/run.rs`,
function `step_building`, inside the block `if let Some(f) = items… Failed`
right before `run_states::block(…, RE::ItemFailed, …)`. For the failed item
it reads the builder tasks (`tasks`: kind `work-build`, origin `pipeline`,
`origin_ref = work:<run>`, link `item = <seq>`) and reverts, through
`auto_edit::revert_as` (restore, one commit, `revert_reason = failure`,
`revert_ref = run N item M`):

- each skill change applied in the 14 days before whose skill has a
  `skill_uses` row (tree `personal`, source `hook`, after the change) of at
  least one distinct builder task or session of the item;
- each knowledge change applied in the 14 days before whose profile's
  repository is the run's repository.

A change is reverted once, so a later failure reports nothing more. It is
reported in the needs-you list (one line, 72 hours) and in the digest
(`nucleus agents auto digest`: a revert clears the change's digest mark).
A revert that cannot be done (the file changed by hand) is recorded
(`revert_error`) and listed once. "The same change" later: a target with a
reverted change waits for the operator when the new text equals a reverted
text (the stored text, compared whole) or when the last revert is less than
30 days old (`apply::held_by_revert`).

Until package C9 builders in clones do not load private skills, so the
skill half of the rule has nothing to match yet; the knowledge half works
now.

### Removed (one mechanism)

The per-target automatic mode of ADR-042 §6.5: `auto_targets` (dropped by
migration 14), the decision streak (`record_decision`), the proposal,
`target`/`targets`/`set_mode`/`turn_off_after_revert`, `nucleus agents auto
on|off`, `[agents] auto_after_accepts`, the generated `AutoTarget` type.
`nucleus agents auto list|run|digest` stay. Test
`the_per_target_automatic_mode_is_gone_from_the_code`.

### Needs-you

Shown: a suggestion that waits (any `wait_reason`, with its code-owned
words: a failed check, the review, a pipeline or agent-message source or
caller, a reverted target, operator-session knowledge, a kind that always
waits, filed before C10) and a change reverted after a failed item (or not
revertable). Not shown: a suggestion the learner has not decided yet (it
may apply that night) and changes that applied. The ruling's list names a
failed check, rules 3 and 4, and a revert; the other wait reasons are
listed too, because a waiting suggestion the list does not show would be
seen only on the dashboard. The dashboard's suggestion page shows the wait
reason and each evidence session's stored kind as text.

### Places where the plan or a ruling could not be followed as written

- The plan removes the second review from the learned path; the ruling
  keeps it for skills and operator-session knowledge (done).
- The ruling's needs-you list: see above.
- The skill half of the revert rule depends on C9 (builders do not load
  private skills before it).

### Decisions beyond the plan and the rulings

- A size review, a first knowledge file, a session's or the operator's
  knowledge filing, and a skill consolidation always wait.
- The diff-size limit applies to changes of existing files only.
- A reverted target holds automatic changes for 30 days.
- The review is limited to 15 minutes.
- `get` of skill and knowledge suggestions reads named columns, never
  `SELECT *`: with the columns migration 14 adds, a cached `SELECT *` of a
  long-running reader (the dashboard) would decode rows with the old column
  list (sqlx panicked in tests).

### Tests

`skill_learner::apply::tests` (15): rule 2 applies without a review; a
failed check waits with its reason; rule 5 off, on with a refusing and an
accepting review; first file, size review, session and operator filings
wait; rule 3 applies after the review, as a commit, provenance stored, the
committed tree untouched; rule 3 waits for each pipeline role, unknown,
agent message, not checked, mixed sources and no source, and applies for
each allowed kind; rule 4 waits for a pipeline worker and an
agent-message turn, the operator's terminal filing applies; a refusing,
invalid, failed review waits, no reviewer leaves it undecided; the contract
check runs first, a consolidation waits; a failed commit restores the file;
the daily limit leaves it undecided; a failed item reverts a used skill
once and the same change then waits; knowledge reverts for its repository
within 14 days, reported once in the digest; the nightly pass decides each
suggestion once; the per-target mode is gone. `provenance::tests` (3),
`auto_edit::tests` (answer schema, diff, reordering), needs-you source
tests, web `waitReasonText`/`sourceKindLabel`, the suggestion page and the
reverted-change label. Runs: touched filters 233 passed; complete core
library 1,520 passed, 1 failed, 17 ignored (the 2 s timing test, passing
alone three times); learner 38; dashboard API 187; web 295 and the build;
`npm run check:api` clean.

### Changes for a live instance

- skill_learner.db migration 14: suggestions and knowledge suggestions
  pending at the migration get `wait_reason = earlier` and wait for the
  operator as before (listed in needs-you); `auto_targets` is dropped, so a
  target that was in automatic mode loses that mode: its new suggestions
  follow the rules above; reverted automatic edits get `revert_reason =
  operator`.
- From the next nightly run, new suggestions that qualify apply by
  themselves (commits in `.nucleus/`); the needs-you list shows only the
  ones that wait and the reverts.
- `[agents] auto_after_accepts` is no longer read; `[agents]
  auto_apply_operator_session_knowledge` (default false) is new.
- `nucleus agents auto on|off` are gone.
- The private repository's commits use the pinned git.
- The dashboard's API and web bundle are deployed together
  (`Suggestion.wait_reason`, `Evidence.session_kind`, `AutoEdit.revert_reason`).

## Package C4, fix round

The review of d2dfbd42 and ed98cc0c (4 high, 2 medium, 7 low on C4, 2 low
on C8) was confirmed against the code; every finding holds and is fixed
here, with the coordinator's rulings.

### C4-3 and C4-4 (high): the program and the root of the session commands

- (a) The program is the canonical path of the running executable
  (`session_settings::program`): on the control machine the installed
  binary `<root>/target/release/nucleus` (ADR-043 renames each generation's
  copy there), on a node the node's root-owned binary. Never a path built
  from a session folder, a clone, a profile checkout or the registry. The
  TypeScript bot asks the binary it starts (`findNucleusBin`:
  `target/release/nucleus`, else `target/debug/nucleus` of its workspace)
  with `nucleus sandbox settings --session --profile <p> --workspace <root>`;
  the answer is the whole `--settings` value built by the same Rust function,
  so the program is that binary. Without a binary the bot passes the off
  sandbox settings and no other key (it never builds a path).
  `session_settings.ts` and the shared fixture are removed (one builder).
- (b) No script: the hook is `cd '<root>' && '<program>' skills record-use
  --workspace '<root>'` (the payload on stdin). `tools/stamp-skill-last-used.py`
  stays only the project entry of `.claude/settings.json` (unchanged) for the
  operator's own sessions; it does nothing when `NUCLEUS_SESSION` is set.
  `record-use --workspace` writes its own failure lines (`uses::log_failure`,
  the same closed kinds; the 3 s deadline thread in `main` logs `deadline`).
- (c) `<root>` is the instance root (`instance::current().root`, set by the
  start gate) for every session kind, else the session's state root. The
  knowledge reviews, which had no state root, now get the workspace root
  (`SessionModel.workspace_root`, as the task worker sets it).
- (d) The keys (`statusLine`, `hooks`, and `permissions.deny` with
  `Edit/Write/MultiEdit/NotebookEdit(//<program folder>/**)` and the same
  for `<root>/generations/**`) are added only when the session cannot write
  the program with a shell command (`session_settings::protected`): it has no
  tools, or its sandbox is on and the program is in its `denyWrite` list or
  outside both its `allowWrite` list and its working folder. The deny rules
  bind the file tools, which the sandbox does not cover.

| session kind (profile) | program | writable by the session | status line and hook |
|---|---|---|---|
| WhatsApp, Discord, dashboard chat (`agentic`) | `<root>/target/release/nucleus` | switch on: no (`target/`, `generations/` are root entries in `denyWrite`); switch off: yes | on: added; off: not added |
| reminder fires, workspace tasks (`agentic`, `mcp`) | same | same | same |
| one-shot utility sessions (`utility`: scoring, distiller) | same | on: no (whole workspace denied); off: yes | on: added; off: not added |
| code tasks, pipeline builders in clones (`code`) | same (control) / node binary (node) | on: no; off: yes | on: added; off: not added |
| leads and reviewers (`no-bash`, read-only tools) | same | on: no; off: Bash is denied but the profile's sandbox is off | on: added; off: not added |
| interpreters, the learner's Claude reviewer (no tools) | same | no tool at all | added |
| knowledge reviews (`agentic` with read-only tools, or no tools) | same | as their profile | as their profile |
| the operator's own terminal and Orca sessions (`interactive`) | not started by Nucleus | — | not added (project entry records them) |

  `[sandbox] enabled = false` is the template's value and the live
  instance's today: every session with tools then gets **no reading and no
  skill record** (only no-tools sessions record). That is the stated fact,
  not a defect to work around. Test
  `sandbox::tests::the_program_path_is_not_writable_by_any_session_kind_that_gets_it`
  (each profile, switch on and off, the program at `target/release` and in
  `generations/`, in the workspace and in a clone), plus
  `session_settings::tests::the_program_must_be_out_of_the_sessions_reach`;
  both fail with `protected` returning true.
- (e) Residual: on an instance that runs its binary from the workspace's
  `target/` folder, the operator's own terminal session in automatic mode
  (`interactive` profile, which may write the workspace) can still replace
  that binary, as before this package.

### C4-1 (high): a link in place of the readings folder

`crate::memdir` (new): `memory/` and `memory/usage-limits` are opened with
`O_NOFOLLOW | O_DIRECTORY` relative to their parent's descriptor; the folder
must be a real directory owned by this user. Files are listed, opened
(non-blocking, `fstat`: regular, at most 4 KiB), written (exclusive temporary
name, `renameat`) and removed (`unlinkat`) only through the folder's
descriptor, only names of the reading pattern `<13 digits>-<pid>-<8 hex>.json`.
`ingest` removes only the files it read and stored (or found stored); an
invalid file stays and is counted. A link, a file of another type or
owner refuses with a named error and nothing is deleted. Test
`a_link_in_place_of_the_readings_folder_removes_nothing` (a link to a scratch
folder with `settings.json` and a reading-named file: the refresh reports
"was not read", the status line writes nothing there, the prune removes
nothing); fails with `O_NOFOLLOW` removed.

### C4-2 (high): the failure log follows a link

Rust (`uses::log_failure`, `read_failures`) and the hook script open
`memory/logs` and the log without following a link, relative to the
folder's descriptor; a link or another type at the log or its `.1` copy
writes nothing; the rotation uses `renameat` in the same folder. An
unreadable log counts as a rotation (the archive holds every skill). Tests:
`memdir::tests::a_link_or_a_fifo_is_refused_and_nothing_outside_changes`
(fails with `O_NOFOLLOW` removed), `uses::tests::the_failure_log_never_follows_a_link`,
and the hook script's case "C4-2" (a link at the file and at the folder: the
target is unchanged).

### C4-5 (medium): a FIFO blocks the refresh

Files are opened non-blocking and checked to be regular before any read; all
reading happens before the transaction opens. Test
`a_fifo_in_the_readings_folder_does_not_block_the_refresh` (5 s limit; the
reading is stored, the FIFO stays).

### C4-6 (medium): a future reading, and a false reading

A reading whose own time is more than 2 minutes after the refresh's time is
refused (it stays and is counted); one within the slack is stored at the
refresh's time, so no stored time is later than the refresh. `limits::latest`
is replaced by `limits::current`: the highest share among the stored
readings whose reset is still ahead, with that reading's reset, and the
newest reading's time for the age. A false reading can only name a future
reset, so it can raise the value until that reset passes (which a later
package's guard turns into waiting work), never lower it. `nucleus usage
limits --forget-period` (the operator's terminal only, `caller::detect`, under
the refresh lock, so `usage refresh`'s lock still serializes every write)
removes the readings of the periods not yet over. Test
`a_false_reading_cannot_lower_the_value_and_a_future_one_is_refused`; fails
with the future check removed or the value taken from the newest reading.

### Low findings

- C4-7: the operator command's process group is recorded and ended by the
  4 s deadline thread and by a SIGTERM handler of the status line process
  (`end_operator_group`, `end_group_on_term`). Test
  `the_operators_group_ends_with_the_process`.
- C4-8: `nucleus_own_command_is_not_run_as_the_operators` (a real script in a
  folder named `usage limit-reading`) and
  `a_well_formed_file_with_a_bad_value_is_not_stored` (150 %, a reset 30 days
  after its time, a bad session id).
- C4-9: Nucleus sessions record only through their `--settings` hook; a
  session without it (an older bot build during a move, a session kind that
  could write the program) records nothing and logs nothing. Restart the bots
  in the same step as the install.
- C4-10: `padding` and `refreshInterval` of the operator's `statusLine` are
  copied into the value; his command runs in the session's folder (the
  input's `cwd`). Tests `his_padding_and_refresh_interval_are_copied`,
  `the_operators_command_runs_in_the_sessions_folder`.
- C4-11: no script runs in Nucleus sessions; the program is the running
  binary, so it exists. A node's sessions record into the node's own
  `memory/` (readings and skill uses), which the control plane does not read;
  stated here.
- C8-9: the learner adds one nightly line "N skill(s) kept from the archive:
  recorder failures in their idle period, or a rotated failure log that does
  not cover it" (`held_by_failures`); test extended.
- C8-10: a summary row's session id is the marker `summary`, so the summary
  of an old row without session or task is never dropped. Test
  `retention_keeps_a_summary_of_an_old_imported_row`.

### Tests

Touched filters 284 passed; complete core library 1,528 passed, 5 failed,
17 ignored at load average 67 (four tmux start-screen timing tests and
`work::bundle::tests::two_test_nodes_…`); run again alone at load 17, four
passed and `the_auto_mode_notice_is_waited_out_without_a_key` failed twice
with the others, then passed three times alone. Learner 38; dashboard API
187; `nucleus` 3; web 295 and the build; bot 338 (0 failures); hook script
10 cases with the real binary (4 failed once at load 67 on the 3 s
deadline, then 10/10). `npm run check:api` clean.

### Changes for a live instance

- With `[sandbox] enabled = false` (today) no session with tools gets the
  status line or the skill hook: no readings and no skill records from them
  until the sandbox is turned on.
- The bot must run a build of this commit (`nucleus sandbox settings
  --session`); restart the bots after the install.
- `nucleus usage limits` shows the period's highest share; `--forget-period`
  is new.

## The join of C8, C4 and C10 with the main branch (luifon/swarm-join)

`luifon/swarm-join` starts at c8a810c9 (C11 and its fix round, C2's fix
round, C1 with its fix round, C3) and carries the five commits of
`luifon/swarm-c8` in order, not squashed.

- Resolved by hand: `nucleus/src/main.rs`, where C1's install-gate arm (a
  task worker refused by the install gate records it) and C4's status line
  arm (a refused status line command prints the fixed text) both act on a
  refused start: both are kept, the status line arm after C1's record, for
  the restore gate and for the start gate. `docs/ADR-049-implementation-notes.md`:
  both sides' sections kept, the main branch's first.
- Every database these packages open goes through `db::open` or
  `db::open_read_only`, so C1's install gate and schema fence apply
  (`db::admit`); skill_learner.db (now versions 1–14) and usage.db (1–2) are
  registered in `nucleus/src/schemas.rs` through their `SCHEMA` constants.
  The files in `memory/usage-limits` and `memory/logs` are not databases
  (`crate::memdir`).
- The `--settings` block of `build_claude_args` (`c4_settings`) and the
  TypeScript `sandboxSettings --session` call sit next to C2's
  fallback-model and model-message changes; neither touches the other.
- C10's one call in `run.rs` `step_building` is inside the failed-item
  block. A builder stopped by an install (C1) or refused for its recorded
  model (C2) goes back to `ready` in `follow_builder` before it can be
  failed, so it never reverts a learned change. Test
  `only_a_failed_item_reverts_learned_changes_not_an_install_stop_or_a_model_refusal`.
- Codex sessions (C3, windowless) are started by the Codex runner, not by
  `build_claude_args`: they get no `--settings`, so no status line and no
  Skill hook. A Codex run therefore adds no limit reading (Codex's own
  limits come from its logs through `usage refresh`, ADR-034) and no skill
  record (it loads no Claude Code skills). The guard of C5 counts only the
  Claude Code subscription's reading.

## Package C5: the usage guard

ADR-049 §4.3, rulings D5.1–D5.4. Code: `core/src/usage/guard.rs`, the
guard fact in `models::choose` (`Facts::guard`, `Chosen::Held`), the
decision per dispatch in `work::pipeline::session_guard`, the wait row in
work.db `meta` (`usagewait:<run>`), `Pending::WorkUsageWait`, the run page
(`WorkRunView.usage_wait`), `nucleus usage limits`.

- **The function.** `allowed_share(hours_left)` over `[[usage.guard.point]]`
  (`hours_left`, `share`), listed from the start of the week to the reset;
  a straight line between points, the first point's share before it, the
  last's after it. Two points with the same `hours_left` are a step. The
  defaults quote §4.3 and D5.1: 168 h 30%, 84 h 70%, 12 h 95%, 12 h 100%.
  Refused (named texts `usage-guard-*`): no points, a share outside 0–100 or
  negative hours, hours that increase, a share that decreases over the week,
  `max_reading_age_minutes = 0`. A refused table fails the dispatch, as a
  refused `[models]` table does.
- **The input** is `limits::current` (the highest share among the readings
  whose reset is still ahead, with the newest reading's time), never the
  newest reading. A lower reading in the same period does not lower the
  share used; a new period starts when the stored reset passes. Older than
  `max_reading_age_minutes` (default 60) or none: "no recent reading"
  (D5.2), shown with the newest reading's age by `nucleus usage limits`,
  its `--json` (`guard.text`), the run page and the log.
- **In `choose`.** A provider is guarded by its table entry
  (`usage_guard`, unset = on for `claude-code`, off otherwise; `true` on
  another runner is refused, `models-guard-without-reading`, since no
  reading of its limit exists). The built-in default (no level table) is
  the operator's Claude Code account and is guarded. When the verdict holds
  (over the share, or no recent reading), a guarded entry is passed over as
  one at `max_sessions` is ("held by the usage guard" in `why`) and the
  next entry is taken; with none left the result is `Held(<reason>)`.
- **Which dispatches are guarded** (D5.3, D5.4): only run sessions (origin
  `pipeline`); reminders, the bots, the learner and the operator's own
  sessions never reach `choose_session`. A run is "already going" when it
  has an approved plan. Not guarded: the lead turns of a run already going,
  the reviewer, the builder of a resolve item. Guarded: the builders of plan
  and fix items in every run, and the lead turns of a run not yet approved;
  with no recent reading the first lead turn of a new run (no lead choice
  recorded) starts, so a reading can be produced. Nothing running is
  stopped.
- **The wait.** An item that is held stays `ready` (a waiting lead turn
  keeps the run in planning with no task); no task, no attempt. One `meta`
  row per run keeps the reason and the first time; it is removed at the next
  guarded dispatch of the run that starts. The needs-you list has one line
  per run (`work #n · waits for the weekly usage guard`), not one per item
  or tick. No WhatsApp notice: the run page shows the wait (the reason and
  since when, as plain text). The text on the page is the one of the last
  tick that held the run.
- **Rare readings.** Today only sessions whose settings are protected
  record a reading (no-tools sessions, and sandboxed ones whose program is
  outside the writable folders); Codex sessions record none (see the join
  section). On an instance where readings are rare, run builders on a
  guarded provider wait until a reading at most 60 minutes old exists: a
  table with an entry on an unguarded provider moves them there; raising
  `max_reading_age_minutes` or setting `usage_guard = false` on the provider
  turns the wait off for that instance.
- **Changes for a live instance.** No migration (the wait rows use the
  existing `meta` table). With no `[usage.guard]` the defaults apply, so a
  live instance holds run builders on its Claude Code provider from the
  first dispatch after the upgrade until a recent reading exists and the
  share allows them. Check `nucleus usage limits` after the upgrade; set
  `usage_guard = false` on the provider or a larger
  `max_reading_age_minutes` if the instance has few readings. The dashboard
  web build must be deployed for the run page line (`WorkRunView` has two new
  fields).

## Package C10, fix round

The review of C10 (4 high, 7 low) and the changed rulings of 2026-11-19
("C10 rulings changed again"). The source of a learned change cannot be
proven: provenance is read from transcripts and `memory/skill_learner.db`,
which sessions can write, and every allowed source kind can read text from
outside the operator. So the design now decides by who loads the text.

- **C10-1, C10-2 (skills).** `[agents] auto_apply_private_skills`, default
  false. Off: every skill suggestion waits with reason `setting` before any
  source check or review (`apply::decide_skill`). On: the C10 path (source
  rule, code checks, second review) runs for patches only. A create always
  waits (`always`, "a new skill always waits"); the restore of a create's
  folder after a failed commit is removed with it (a create never reaches
  the commit). The example file states the risk. The stored provenance is
  shown with each suggestion labelled "not verified" (`nucleus skills
  suggestions show`, the dashboard's evidence row). Test
  `by_default_every_learned_skill_change_waits_and_a_create_always_waits`.
- **C10-4 (knowledge).** Automatic knowledge is a separate file,
  `.nucleus/agents/<profile>/knowledge-auto.md`, with its own trust record
  `knowledge-auto:<profile>` (always `auto`). An automatic change writes only
  that file: the draft must keep every line of `knowledge.md` in order and
  unchanged (`knowledge::auto_part`), else it waits (`check`). Drafts are
  written from the accepted text followed by the automatic text
  (`knowledge::combine`, `trust::drafting_base`); the draft's base hash is
  that text's. Loading paths: only `pipeline::engineer_agent` (the lead's
  turns, each builder and the reviewer of that repository's
  runs) reads it, through `trust::pipeline_knowledge` and
  `profiles::pipeline_context`, in its own data fence labelled "automatic
  profile knowledge" and "not reviewed by the operator". `trust::trusted_knowledge`
  (accepted only) stays the source of the SessionStart hook
  (`session_hook::context_for`), `repo_output` (`CLAUDE.local.md`, generated
  `nucleus-*` skills and rules, draft PR proposals through
  `accepted_knowledge`), engineer question tasks (`profile_task`) and the
  knowledge printout. The bots, interpreters and other profiles read no
  profile knowledge. The operator's accept of a knowledge suggestion writes
  the whole draft into `knowledge.md` and empties the automatic file;
  `nucleus agents knowledge accept-auto <profile>` and `POST
  /agents/api/knowledge/accept-auto` (behind the ADR-040 §6 gate) move the
  automatic text to the end of `knowledge.md` as it is. Either marks the
  profile's automatic changes `accepted_at` (skill_learner.db migration 15):
  no revert reaches them. Knowledge from the operator's own sessions with
  `auto_apply_operator_session_knowledge` on goes to the same automatic file.
  Tests: `automatic_knowledge_reaches_only_the_profiles_pipeline_sessions`
  (each path), `knowledge_from_pipeline_results_applies_on_the_code_checks_without_a_review`,
  `the_operators_accept_moves_automatic_knowledge_and_no_revert_reaches_it`,
  the dashboard's `accepting_automatic_knowledge_needs_the_confirmation_and_moves_it`.
- **C10-3 (frontmatter and lines).** `skill_learner::line_check`, a closed
  check with named reasons, from the vendor pages read 2026-11-19
  (code.claude.com/docs/en/skills "Frontmatter reference", "Inject dynamic
  context", the synced-skill section; code.claude.com/docs/en/memory
  "Import additional files"). Refused for every automatic change:
  `frontmatter-changed` (any key added, removed or changed, whatever its
  name: `hooks`, `allowed-tools`, `disallowed-tools`, `model`, `effort`,
  `context`, `agent`, `background`, `shell`, `paths`, `description`,
  `when_to_use`, `arguments`, `argument-hint`, `disable-model-invocation`,
  `user-invocable`, `metadata`, `license`, `compatibility` and unknown keys;
  only the code-set `name`, `flavor`, `created_by`, `pinned` are not
  counted), `frontmatter-unreadable`, `inline-command` (`` !` `` at the start
  of a line or after whitespace), `command-block` (a fence whose info starts
  with `!`), `import` (`@` followed by a non-space at the start or after
  whitespace, outside code spans and fences), `unclassified-line` (an
  unclosed code span with `!` or `@`, a fence info with `!`, `` ` `` or `@`).
  Only added lines are checked. Knowledge drafts get the same line checks
  and may not add a frontmatter block. Test
  `a_patch_that_adds_frontmatter_or_a_command_line_waits` and the module's
  own tests.
- **(c) the needs-you list.** Before C10 it had one line per pending
  suggestion. Now `Pending::SkillSuggestion { waiting, patches }` and
  `Pending::KnowledgeSuggestion { waiting }`: one line per kind with the
  number waiting, dated by the oldest, linking to the page (the daily
  message carries the list once a day).
- **Lows.** C10-5: only rows in `auto_edits` that are not `accepted_at` are
  reverted, so a false skill-use row can revert only an automatic change;
  with the skill setting off there is none (kept as stated otherwise).
  C10-6: reverts run newest first, and a knowledge revert with later
  automatic changes on top removes its own lines
  (`auto_edit::without_own_lines`) or waits; a skill revert writes only when
  the file still has its text. C10-7: a revert records the automatic file
  with `auto`; accepted text is another file. C10-8: a failed commit
  unstages the path (`private_git::unstage`) and sets the suggestions that
  accept marked superseded back to pending. C10-9: before every git command
  `private_git` reads `.nucleus/.git/config` as data (`git config --file …
  --no-includes --list --name-only`) and refuses any key outside
  `ALLOWED_CONFIG` (`core.repositoryformatversion`, `core.filemode`,
  `core.bare`, `core.logallrefupdates`, `core.ignorecase`,
  `core.precomposeunicode`, `core.symlinks`, `extensions.objectformat`,
  `init.defaultbranch`, `user.name`, `user.email`, `branch.*.remote`,
  `branch.*.merge`, `remote.*.url`, `remote.*.fetch`); overridden on the
  command line: `core.hooksPath=/dev/null`, `core.fsmonitor=false`,
  `core.attributesFile=/dev/null`, `commit.gpgsign=false`, `user.name`,
  `user.email`; system and global config off. C10-10: tests for M1
  (`an_old_revert_holds_only_its_own_text`), M2
  (`a_use_before_the_change_does_not_link_a_failure`), M3 is moot (a create
  never applies by itself; the restore code is removed). C4-12: the sandbox
  test now has a program inside the working folder with the sandbox on
  (not protected); with the working-folder clause removed it fails
  (measured).
- **Changes for a live instance.** skill_learner.db migration 15 adds
  `auto_edits.accepted_at`. With the defaults, skill suggestions that the
  C10 path would have applied now wait (`setting`). If `.nucleus/.git/config`
  holds a key outside the list (a remote's `pushurl`, `core.autocrlf`, an
  editor), every commit in `.nucleus/` is refused with the key names until
  it is removed. A profile's automatic knowledge appears only after the
  next automatic change; nothing moves at the upgrade. The dashboard web
  build must be deployed for the "not verified" labels.

## Package C6: upkeep of the model table

ADR-049 §4.2, rulings D6.1 and D6.2. Code: `core/src/models/check.rs` (the
one owner of `memory/models.db`), `core/src/cmd/models.rs`
(`check`, `record`, `due`, `recommendation show|dismiss`),
`needs_you::sources::ModelTable`, the reminders channel
`model-recommendation`, the job `models-check`.

- **Open fact O7, settled 2026-11-19** (one request each, client name
  `model-list-reader/1`, no key, no cookie, no account or project value;
  redirects not followed):
  - Claude subscription (runner `claude-code`): no list without a key from
    the program (`claude --help` has no models command; the API's
    `https://api.anthropic.com/v1/models` answers 401 without a key, and no
    key exists or is created). The public page
    `https://platform.claude.com/docs/en/models/overview.md` (reached from
    `docs.claude.com/en/docs/about-claude/models/overview.md` by two
    redirects) answers 200 `text/markdown` and lists the model ids as code
    spans (`claude-...`). Source: that URL, `format = "markdown-code"`,
    `prefix = "claude-"`.
  - Codex (runner `codex`): `https://api.openai.com/v1/models` answers 401
    without a key. The public page `https://learn.chatgpt.com/docs/models.md`
    (from `developers.openai.com/codex/models.md`) answers 200
    `text/markdown` with the Codex model ids as code spans (`gpt-...`);
    `https://developers.openai.com/api/docs/models.md` lists API models as
    link text, not code spans. Source: the first, `format = "markdown-code"`,
    `prefix = "gpt-"`. `codex debug models --bundled` prints the catalog
    shipped with the installed binary as JSON without a session or a network
    request (without `--bundled` it refreshes from the account, which is an
    authenticated request: not used); it is not a source, because the
    setting is a URL and the catalog changes only with the binary.
  - A provider whose entry names no source has the read "not available",
    stored in `provider_reads` and printed by `nucleus models check`; the rest
    of the package works without it.
- **The reader.** Only the entry's `model_list.url`; https on a live
  instance, a localhost host on a test instance (the instance check has a
  "Model list reader" row); a 20 s limit (10 s to connect); at most 2 MiB;
  redirects only to the same host and scheme, at most 3; no proxy, no
  credential, no cookie. Formats `json`, `lines`, `markdown-code` (code-span
  text that starts with `prefix`). Kept: ids that pass the node's model-id
  rule (≤ 100 characters of `A-Z a-z 0-9 . _ - [ ]`, first a letter or digit)
  and the prefix, without repeats, at most 500. Nothing else of a page is
  stored or shown. A model first seen after the provider's first successful
  read is marked new.
- **`nucleus models record`** opens work.db with the read-only open. Per
  (provider, model; the answered model when recorded): `items_built` (items
  with a builder choice of it that started), `items_joined_clean` (items
  whose last builder it was that are joined and never were in conflict),
  `runs_reviewed` and `runs_review_clean` (runs it built in whose latest
  review of the integration commit exists, and has `high = 0`).
- **The comparison (D6.1).** A reminder skill-fire with the skill in the
  private tree. `nucleus models due` exits 0 when no comparison started this
  month or a provider added a model since the last one; it is the
  reminder's condition. `nucleus models record --for-comparison` prints the
  input (the ids per provider inside a data fence, then the record as JSON)
  and records that a comparison started (clears the new marks). The reply
  goes to the channel `model-recommendation`: `HEARTBEAT_OK` files nothing
  (the reminders crate delivers nothing for it); any other reply is filed as
  the one open recommendation (≤ 2000 characters; an earlier open one is
  closed as replaced); a fire's failure alert is not filed. The needs-you
  line is code-owned; the text is source text, shown on the dashboard only
  (secret filter, 280 characters, plain text), never in the WhatsApp
  message, never applied. `nucleus models recommendation dismiss` (the
  operator's terminal) closes it. C6 never edits `nucleus.toml`.
- **Operator step** (the skill is private; none is committed). Create
  `.nucleus/.claude/skills/<name>/SKILL.md` whose procedure: run
  `nucleus models record --for-comparison`; read the public benchmark pages
  it names; compare with the table (`nucleus models show`); reply exactly
  `HEARTBEAT_OK` when no change of the table is worth making, else one
  recommendation in plain text (which entry of which level to change and
  why, under 2000 characters); never edit `nucleus.toml`. Then, from the
  terminal:
  `./target/release/nucleus reminders add --cron "30 9 * * *" --title "model comparison" --condition "$NUCLEUS_WORKSPACE_ROOT/target/release/nucleus models due" --system-prompt "Run /<name>." --channels model-recommendation`
  (daily check; it fires once a month and after a new model).
- **Needs-you.** `Kind::ModelPin`: one line per pin (an entry with
  `model`) whose `review_on` is today or earlier, naming the default
  period of 90 days (D6.2); gone when `review_on` moves or the pin goes.
  `Kind::ModelFallback`: one line per level whose choices since its last
  first-entry choice are all fallback entries, the oldest more than 7 days
  ago; gone at the next first-entry choice. `Kind::Model` carries the open
  recommendation. D6.2 has no other effect in code: C2's validation already
  requires `review_on` on every pin.
- **Database lists.** `memory/models.db` is registered in
  `nucleus/src/schemas.rs` (and its production-open test). The other lists
  need no entry: backup finds databases by their SQLite header
  (`chores/backup/src/plan.rs` `find_databases`), the credential scan and
  redaction read every `memory/*.db` as `StoreKind::Database`, and the
  deploy move lists only machine-local files (`LOCAL_FILES`), so models.db
  moves with the control plane as usage.db does.
- **The job.** `models-check` in `tools/jobs.toml`, daily 06:20, `roles =
  ["control"]` (the key C13's job uses on the main branch; this branch has
  the `roles` key already), templates generated by `nucleus deploy units
  write`.
- **Changes for a live instance.** A new database `memory/models.db`
  (created at the first `models check`). Install the new templates
  (`models-check`). Add `model_list` to each `[[models.provider]]` (the
  example names the two pages). Create the private skill and the reminder
  above. The dashboard needs the web build for the two new kind labels.

## Package C5, fix round

The review of f6fe2824, ed432796 and the join (4 high, 4 low) and the
coordinator's rulings. Every finding was confirmed against the code.

- **C5-1 (the guard saw no new reading).** (a) Before a guarded dispatch
  `session_guard` calls `usage::ingest_limits`: the refresh lock, then
  `limits::ingest` (the refresh's own function; limit readings only). ADR-034
  is amended. (b) When the reading is still older than
  `max_reading_age_minutes` and the level has a guarded entry, one usage
  probe runs (`usage::guard::probe_if_due`): a one-shot session with
  `SessionProfile::one_shot_no_tools` (those carry the status line), the
  prompt "Reply with the single word ok." and the system prompt "Reply with
  exactly: ok", at most 120 s; its reply is discarded except to classify a
  failure. At most one per `[usage.guard] probe_interval_minutes` (default
  15, a row in usage.db `guard_probes`), never two at once (a lock on
  `memory/usage-probe.lock`). After the reply the reader waits up to 15 s
  for the reading file and stores it. A probe without a reading records its
  cause (`not-logged-in`, `limit-message`, `no-rate-limits`,
  `session-failed`), shown by `nucleus usage limits`, in the verdict's text
  on the run page and (c) in the run's needs-you line ("waits for the weekly
  usage guard, which has no reading: …"), one per run; D5.2 applies as
  written. The first lead turn of a run with no reading starts without a
  probe. Cost at most: 96 probes a day (one per 15 minutes while a guarded
  dispatch waits on a stale reading), each one short session of a few tokens;
  a probe blocks the tick for up to 2 minutes and 15 seconds. The dashboard's
  context has no probe (`NoProbe`): it dispatches no run session. Test
  `a_stale_reading_starts_one_probe_whose_reading_decides`.
- **C5-2 (a forged near reset opened the guard).** usage.db migration 3:
  `limit_periods` (provider, the established reset, readings ignored). The
  first valid reading establishes the period; a reading counts only when its
  reset is within 600 s of the period's; once the period's reset has passed
  on the clock, the next reading whose reset is 6 to 8 days after the old one
  establishes the new period; every other reading is not stored and counted
  ("n reading(s) with a different reset time ignored" in `nucleus usage
  limits`). The share stays the period's highest valid share; the time left
  is the period's. Migration 3 establishes an existing store's period from
  its newest reading. What a session can still do with a forged file: raise
  the share of the current period until its reset, and on a new instance
  establish a wrong first period; both end with `nucleus usage limits
  --forget-period` from the operator's terminal, which now clears the period
  too. When the operator's plan resets the usage inside a week, the stored
  highest share stays until he runs that command. Tests
  `a_forged_near_reset_reading_does_not_open_the_guard`,
  `a_new_period_starts_only_a_week_after_the_old_reset` (the first reading
  establishes the period in both).
- **C10F-1 (the line check could be passed).** `line_check` no longer reads
  Markdown structure. The text is normalised (every Unicode white-space and
  control character other than a line break to a space; a leading byte-order
  mark removed and compared: adding or removing one is refused); an
  automatic change may not increase anywhere in the file the count of `` !` ``,
  of fence lines whose info holds `!`, or of `@` tokens not after a letter or
  digit and followed by a path character; when the live text holds any such
  form, no fence delimiter line may be added, removed or changed. The
  automatic knowledge file is checked against its previous text too. Test
  `the_reviewers_eight_forms_are_refused` (the reviewer's forms 1, 2, 3 ×3,
  4, 5, 6).
- **C10F-2 (the git configuration check could be passed).** Before every git
  command on `.nucleus/`, `private_git::check_repository` requires `.git` to
  be a real directory (not a file, not a link) with no `commondir` and no
  `worktrees`, and applies the allowlist to the effective configuration as
  the pinned git lists it (`config --list --name-only --includes`, global
  and system files off; an include directive is a key outside the list).
  Commands run with `--git-dir` and `--work-tree` set. A failure is a named
  refusal (`private-git-…`); the change waits for the operator. Test
  `a_commondir_or_a_git_file_cannot_bring_another_configuration` (both
  experiments; the filter program never runs).
- **Lows.** C5-3: `the_guard_exemptions_hold_each_alone` calls
  `session_guard` for the resolve builder, the lead of an approved run and
  the first and a later lead turn with no reading. C5-4: a run's state
  change removes its usage wait (`store::advance_run`), and a building step
  with no ready item removes it; test
  `a_run_that_stops_waiting_keeps_no_usage_wait`. C10F-3: the byte-order
  mark (above). C10F-4: drafting and size-review sessions get only the
  accepted knowledge (`trust::drafting_base`, `knowledge::live`); an
  automatic change appends its new lines to the automatic file
  (`knowledge::merge_auto`), and the operator's accept of a suggestion no
  longer empties it (`accept-auto` moves it).
- **Changes for a live instance.** usage.db migration 3. A new setting
  `[usage.guard] probe_interval_minutes` (default 15). Usage probes appear
  as short `usage-probe` windows in the `nucleus-work` tmux session. Commits
  in `.nucleus/` are refused while `.nucleus/.git` is not a plain folder or
  has `commondir` or `worktrees`.

## Dashboard: the operator gate on every state-changing route

Ruling (after review C12-02, revised 2026-11-20): every route of the
dashboard API that changes state requires the operator gate; of the read
routes, only those that return material a local process could not read from
the workspace's files and that is secret in itself are gated; every other
read route is listed with its group and reason. The gate (ADR-040 §6,
`handlers/operator_gate.rs`): an unlock cookie of this browser that the
dashboard issues after a one-time TOTP code or a passkey assertion; a local
process or another device of the tailnet has no such cookie.

What changed:

- `operator_gate::require`, a route layer: a request without the unlock is
  refused before the handler runs (401 when locked, 403 when no
  confirmation method is set up or the request is cross-site). It is on
  every state-changing route: work (reply, start, answer, viewed,
  approve-plan, cancel, retry, release), tasks cancel, reminders (pause,
  resume, cancel, set-title), skills (move, archive, restore, delete,
  suggestions accept, reject, edit), agents (knowledge accept, reject,
  accept-auto), news (vote, open), usage refresh, chat (create, delete, send
  a message). The routes that already checked the gate in the handler
  (approvals decide and revoke, the broker routes) keep it; the
  body-checked ones also got the layer, so a malformed body is refused 401
  before it is read.
- The read routes already gated: the approvals' full request
  (`approvals:/detail`, redacted without the unlock) and the login broker's
  steps and frames. The broker's state route returns status values only.
- `route_policy::OPEN_ROUTES` (`nucleus-dashboard/api/src/route_policy.rs`) is
  the one table of routes without the gate, each with its group and reason:
  the gate's own routes (unlock status and unlock, lock, the passkey
  options, unlock and registration), health (`dashboard:/health`,
  `broker:/state`, `usage:/status`, `chat:/info`), private content (vault,
  diary, chat history, task turns, the documents list and audit: "read-only;
  the same content is readable by any process of the workspace user from the
  workspace files") and operational views (work, tasks, reminders, news,
  usage, skills, needs-you, agents, approvals list and rules, vault checks,
  the home page's tiles: "read-only view of Nucleus's own state; the same
  rows are readable by any process of the workspace user from memory/").
  No state-changing route is in the table except the gate's own.
- `tests/route_checks.rs` reads every `.route(...)` of the handlers, its
  methods and layers: a route that is neither gated nor in the table fails,
  a state-changing method outside the gate's own routes that is not gated
  fails, and a table entry that is no longer a route fails. A second test
  keeps the decision routes out of the table. Behaviour tests: every work
  decision route (approve-plan, release, cancel, retry, answer, reply,
  start, viewed), every skills write (accept included) and the knowledge
  accept, reject and accept-auto, each without the unlock cookie, are
  refused with 401. CLAUDE.md Rule 14's "a chat session never cancels,
  approves or releases" now also holds over loopback.
- The page: a state-changing request that gets 401 opens the unlock step
  (the existing `OperatorConfirm` confirmation, in `UnlockPanel` over the
  page, the existing colours and borders, no browser dialog) and, after the
  unlock, the request is sent once more; "cancel" gives the action its
  error (`lib/gate.ts`, `lib/api/client.ts`). The "page viewed" stamp and
  the news click record are sent without the step (refused quietly when
  locked: the notice then goes to WhatsApp as if the page were closed). An
  unlock lasts `[approvals.dashboard] unlock_minutes` (default 15),
  unchanged.
- The WhatsApp path for decisions is unchanged (it does not use these
  routes).

Open decision for the operator: today every read route, the private-content
group included, can be read by every device of the tailnet and by every
local process without the unlock. The alternative not built: put the unlock
(default 15 minutes) in front of the private-content group.

Also in this commit (the coordinator's ruling at the take-in of the join
branch): a lead or reviewer on a windowless runner reads the whole clone,
read-only. The earlier round made `AGENTS.md`, `AGENTS.override.md` and
`.codex/` unreadable for those runs; that is removed (`RunnerSandbox` has no
hidden list). The written Codex configuration still marks the working folder
`trust_level = "untrusted"`, so the program skips the clone's project
`.codex/` layers; an `AGENTS.md` in the clone is read again as instructions
by a Codex lead or reviewer.

### Changes for a live instance

- Approving a plan, releasing a hold, answering, replying, starting work,
  cancelling, retrying and every other change on the dashboard needs the
  browser's unlock (a one-time code or a passkey; 15 minutes by default).
- Fact for the operator: the live system's current build has these routes
  open to every local process and every tailnet device until the move.

## Package S2b: the decider outage

During an outage of the decider, the primary keeps sending only while every
other node of the list confirms over the private network that it cannot
reach the decider either, holds no answer that names it with an equal or
higher term, and promises to take no permit for a stated time (the
operator's decision D-S1.3; the plan's package with its corrections, the
coordinator's S2b rulings). Everything stays behind `[swarm] enabled =
false` by default. ADR-049 §2.2, §2.3 and §2.7 are amended: this is a lease
renewed by every other node, used only during a decider outage.

### The promise (`core/src/swarm/promise.rs`)

The missing half of what S2 reads. A node Q answers a signed
`PromiseRequest` (the asking node, the node asked, the instance kind, the
asking node's term, its wall time, a nonce; signed with the asking node's
reporter key, verified against the keys in Q's decider-signed answer, a ±60 s
window). Q stores the promise first (`memory/swarm/promise.json`: boot id,
the sleep-counting clock at making, L = `promise_for`, the node and term it
was made to; written whole and flushed, A8; a running promise that ends later
is kept), then checks: (1) its decider probe (one report with
`promise_probe_timeout`; only "the decider could not be reached" counts as
failing) fails, (2) its last answer does not name Q with a term equal to or
higher than the requester's (the term rule, D-S2b.4), (3) Q is not itself on
the outage path. Otherwise the signed `PromiseReply` says why
(`reaches_decider`, `names_me`, `on_path`). The stored promise binds Q in
every case until its end; a node that promises leaves its own path. With
`[swarm]` off the node makes no promise and stores nothing.

Every permit reads the promise first (`promise::check`, A7). A promise of
another boot, or a record that cannot be read, runs a full L from the moment
it is read: the record is rewritten for this boot (F15: the boot id).

### The outage permit (`core/src/swarm/outage.rs`)

P enters the path at the first failed report while its last answer names it
and is valid, and not after a lapse on the same answer. Every
`promise_every` it sends a request to every other node of the list in its
last answer (the decider sends the nodes of both lists while a change waits,
A9 of S1), recording its clock at each send `s_i`. `E = min over peers of
(s_i + L_i - promise_grace)` over each peer's latest promise; the gate gives
an outage permit iff every peer has promised, the path continues the answer
it was entered on, and `n + d + send_margin < E` (`gate::permit_with`, after
the promise check). A peer that refuses or does not answer gives no new
promise; the permit runs out at `E`; then the path lapses and P is in the
strict case until the decider answers again. A report that reaches the
decider ends the path. State: `memory/swarm/outage.json` (denied to
sessions, per machine). `nucleus swarm status` shows the path, each peer's
last answer and the time left to `E`.

### The requests between nodes

`POST /v1/swarm/promise` on the node daemon (decision D-S2b.2), behind the
node protocol's checks (the caller's node signature, the instance kind, the
time window, the nonce, the body limit, the caller list), with the promise
request inside signed by the reporter key. The signer broker signs that
route (`Route::SwarmPromise`) only for a well-formed promise request to the
node it names and for no task. The reporter sends the requests through the
node clients of `[nodes] peers`; without them no peer answers and no outage
permit is held.

### Settings

`[swarm]`: `outage_path = true` (false: the strict case only),
`promise_for = "60s"`, `promise_every = "5s"`, `promise_grace = "2s"`,
`promise_probe_timeout = "3s"`, `outage_notice_after = "30m"`; validated
`promise_every + promise_grace < promise_for`. No upper limit on continuing
(ruling): the plan's `outage_max` is not built.

### The outage's message (D-S2b.1)

After `outage_notice_after` on the path, `outage.json` holds the due message:
the code-owned text `outage::OUTAGE_NOTICE` ("The decider cannot be reached
from any node; Nucleus continues on <primary>."), its dedup key
`swarm:decider-out:<wall time the path started>` and the time it became due.
Package S13 sends it under the outage permit and marks it sent; a path that
ends before it is due drops it.

### Tests

`core/src/swarm/s2b_tests.rs`: the store-before-check order (the probe
finds the promise stored) and a refused promise that binds; the three
refusal reasons and the term rule both ways; a forged request, a request to
another node, another instance kind, and a node with `[swarm]` off store
nothing; the outage permit to `E` with three nodes, a silent peer leaving its
earlier promise, the lapse and no re-entry on the same answer; continuing
past the answer's validity for 31 minutes, the due message, a sleep past
`E`, a report that ends the path. A7 from the permit side
(`every_function_that_returns_a_permit_reads_the_promise`: every function of
the swarm module whose signature returns a permit reads the promise directly
or through a function that does). The daemon route with `[swarm]` off and
behind the node checks; the broker's rule for the route; S2's promise test
with the reboot rule.

The property test (`core/src/swarm/sim_tests.rs`,
`no_two_nodes_ever_hold_overlapping_permits`): three nodes and the real
decider, each on its own fake sleep-counting clock with a rate within
1 ± 0.1 % of real time; random decider outages, per-node link failures,
sleeps, reboots (a new boot id, the clock started again), process and
decider restarts, and message delays on reports, answers and promise
requests; every permit is recorded with its real-time interval and no two
nodes' intervals may overlap. Seeded; a failure prints its seed. The normal
run checks 6 schedules of 1 500 simulated seconds (about 3 minutes, most of
it the flushed state writes); `NUCLEUS_S2B_SCHEDULES=<n>` runs more,
`NUCLEUS_S2B_SEED=<s>` one. A mutation that removes the promise read from
the gate fails it (seed 4).

### Changes for a live instance

With `[swarm] enabled = false`: none.

## Packages S1 and S2, fix round

The review of 8afd892a, cabd21ae and d2196b71 (1 high, 3 medium, 10 low;
two of eight mutations survived). Every finding was confirmed against the
code; none was wrong. One mutation build reverted each high and medium fix
and the two former surviving mutations: each test named below failed.

### S1-01 (high): the waits use the stored validity

The state file (format 2) stores, with T and before the answer is sent, the
validity and the grace that answer was given with (`held_validity_ms`,
`held_grace_ms`). The naming condition in operation waits T + the stored
values; the hold after a start waits the start + the larger of the stored
and the configured validity + the larger of the stored and the configured
grace. Both apply together (the larger end). A state file without the values
(format 1, or one `init` wrote) holds for the larger of the configured
validity and the bound `rule::MAX_VALIDITY` = 300 s, plus the grace, and the
decider says so at start. The settings loader refuses a validity above 300 s.
Test: `a_lower_validity_after_a_restart_waits_for_the_old_permit` (the
reviewer's schedule: 120 s answer, restart with 60 s, the primary silent: the
next node is named only after T + 122 s).

The decider's state fields now: format, term, primary, withdrawn, the list
in effect (names and public keys), T (boot-clock time, boot id, wall time),
the validity and grace of the answer at T, each node's last report number,
the last 1 000 changes.

### S1-02 (medium): every start holds

Before the first term too, the decider names nobody until the start hold
has passed (the note `restart_waiting`). `init --term-floor N` is for a lost
or damaged state file: the new file does not know the last answer's
validity, so the first naming after it waits the bound plus the grace (302 s
with the defaults) from the decider's start, and the first term is above N
(README). Test: `after_init_or_an_older_state_file_the_first_naming_waits_for_the_bound`.

### S2-01 (medium): no yes-or-no "primary"

`role::is_primary`, `role::role` and `intake::is_primary` are removed. A
control tick takes a permit through the one permit function: the action
kind `ControlTick` with `[swarm] control_tick_max` (default 40 s; refused at
load unless `control_tick_max + send_margin < promise_for`) as its maximum
(`gate::control_permit`, `intake::control_permit`), so it reads the answer's
remaining validity and the promise like every other caller. intake's four
entry points and the work tick use it; a tick without a permit does nothing
and logs why (`intake: no control permit: <refusal>`, `work tick: no control
permit: <refusal>`). The role for `nucleus swarm status` is
`gate::role_for_display` only. With `[swarm]` off `gate::permit` answers
"not in a swarm: allowed" (no deadline); that branch is the only place a
permit without a deadline is built, and `permit_with` (the path with
`[swarm]` on) has no `Off` case left. Tests:
`intake_control_permit_follows_the_stored_answer_when_on` (a deadline with
the switch on; a running promise refuses it; another primary refuses it) and
`no_role_answer_without_a_deadline_exists` (no `fn is_primary` anywhere in
core; a swarm function returning a role is named `*_for_display`; one
permit without a deadline, in `permit`'s off branch).

Does S2b depend on it: the outage path reads `gate::evaluate`, not the
removed functions; the property test now gives each schedule's decider the
start hold of a fresh state (the bound), which only delays the first naming.

### C12-02r (medium): already closed

7dd1e901 gates `/work/api/approve-plan`, `/release`, `/answer`, `/retry`
and `/cancel` with the operator gate layer. Tests:
`every_work_decision_without_the_unlock_is_refused` and
`every_route_is_gated_or_listed_with_a_reason` (721b0b6f fixed that test's
reading of test modules).

### Low findings

- S1-03: the loader refuses a grace that does not cover the clock-rate
  difference of A1 (`validity × 1.001 < (validity + grace) × 0.999`,
  `config::drift_covered`); with the 300 s bound and whole seconds every
  grace passes, the check stays for the formula.
- S1-04: the signature is checked outside the decider's lock (the key is
  read under a short one); a refusal word is logged at most once a minute;
  the README asks for a rate limit on the proxy.
- S1-05: the dependency test follows `Cargo.lock` from `nucleus-decider`
  through every dependency (path crates included).
- S1-06: the README asks to turn the proxy's access log off for the
  decider's host.
- S2-02: the time this node has been named is stored with the answer
  (`named_since_boot_ms`, kept through a term and boot), so a reporter
  restart does not reset the tick and WhatsApp checks.
- S2-03: a job record dated more than 5 s after now counts as no record.
- S2-04: `Permit` has private fields and no `Clone`; only the gate builds
  one.
- B-01: `cmd::events::refuse_watch_source`, tested directly and checked to
  run before the event is recorded.
- B-02: `reminders add` takes an `AddRequest`, built only by
  `AddRequest::new`, which refuses an agent fire unless the caller is the
  operator's terminal; tested.
- B-03: the misplaced doc comments are back on their items; `add`'s
  argument list became the request (no `too_many_arguments`).

### The property test

Run once with 60 schedules (ten times the normal 6): see the final report
of this round.

### Changes for a live instance

With `[swarm] enabled = false`: none. A deployed decider: a first start (or
one after `init`) names nobody for 302 s.

## Package C6, fix round

The review of C6 and the C5 fix round (2 high, 4 medium, 4 low, six
surviving mutations). Each high and medium finding has a test that fails
without its fix (one build with all six fixes reverted: the seven tests
failed).

### The findings

- **C5R-1 (high), the next week.** `usage::limits::record_reading` accepts
  a reading of a new period only when its reset is the old reset plus
  exactly 7 days (`WEEK_SECS`), within `PERIOD_TOLERANCE_SECS` (600 s), and
  only after the old reset has passed. Any other reset is ignored and
  counted. Test: `only_the_old_reset_plus_seven_days_starts_the_next_period`
  (resets 6 days, 8 days and 7 days + 601 s are ignored; the real reading
  establishes the week; mutation M3, a next-week reading before the reset,
  is ignored).
- **C5R-2 (medium), period unclear.** `limit_periods.first_ignored_at`
  (usage.db migration 4) records when valid readings started to be ignored;
  a reading of the established period clears it. When it is older than
  `max_reading_age_minutes` (60), the guard's verdict is `PeriodUnclear`,
  which counts as no reading (D5.2). Test:
  `readings_ignored_for_an_hour_make_the_period_unclear`; the dispatch test
  `a_period_unclear_holds_builders_without_a_probe_and_names_the_command`.
- **C10R-1 (high), exact occurrences.** `skill_learner::line_check` collects
  every form (`` !`…` `` with its command, a `` ```! `` block, an `@path`
  import) with its complete content and its line. It refuses
  (`FormChanged`) when the multiset of occurrences differs or a line that
  holds one changes, and (`FenceChanged`) when a fence delimiter line
  changes in any file that has a fence. Fence lines are compared untrimmed
  (C10R-3). Test: `a_form_replaced_by_another_of_the_same_kind_is_refused`
  (the reviewer's three cases); M4 by the NBSP and indented fence tests.
- **C10R-2 (medium), the private repository's git folder.** Every git
  command on `.nucleus/` runs with `GIT_DIR` and `GIT_COMMON_DIR` set to the
  verified `.git`, `GIT_WORK_TREE` and `GIT_INDEX_FILE`, and every other
  `GIT_*` variable removed, so a `commondir` file or a redirect created
  after `check_repository` is not read. The session sandbox denies writes
  to the whole `.nucleus/.git` (it left `AGENTIC_PRIVATE_WRITE`; Nucleus
  commits there itself), and the approvals hook's protected list holds it.
  Test: `a_commondir_written_after_the_check_is_not_read` (a test-only
  injection point between the check and the command writes a `commondir`
  that names a configuration with a filter program; the program does not
  run). M6: `a_worktrees_folder_is_refused`.
- **C6R-1 (medium), first entry.** `levels_on_fallback` counts a
  first-position choice as "the level ran on its first entry" only when its
  task started on that model (`outcome` not `unavailable` or `on_node`,
  and the model answered or the task ended); refused or not yet started
  choices count neither way. Test:
  `a_level_on_its_fallback_for_more_than_seven_days_and_back`.
- **C6R-2 (medium), the model lists.** An id not seen for 90 days
  (`MODEL_KEEP_DAYS`) is removed; `lists()` (the comparison's input) holds
  only ids of each provider's latest successful read; an id is new only
  when two consecutive successful reads show it (`new = 2` marks a
  candidate first seen in a read after an earlier one); new models make a
  comparison due at most once per 7 days (`NEW_MODEL_COMPARISON_DAYS`).
  Tests: `retired_and_one_day_ids_are_not_current_and_new_models_cause_one_comparison_a_week`,
  `the_daily_read_stores_a_local_list_and_marks_a_new_model_once`.

Lows:

- C6R-3: the `model-recommendation` channel is accepted at `reminders add`
  only from the operator's terminal and only with `--system-prompt`; at
  delivery a reminder without a system prompt files nothing.
- C6R-4: `nucleus models record --for-comparison` only prints the input.
  The comparison is recorded (and the new marks cleared) when the channel
  delivers the fire's reply, also for a `HEARTBEAT_OK` reply, which files
  nothing.
- C5R-3: `probe_if_due` counts recent probes again after it takes the lock
  (M2: `two_probes_at_once_run_one`).
- C10R-3: untrimmed fence lines (above).
- M1: `a_reading_file_not_yet_stored_is_read_before_the_guard_decides`.
  M5: the reader follows at most three redirects on the same host, a loop
  stops (`the_reader_refuses_outside_hosts_plain_http_and_large_bodies`).

### The guard's states

| State | Builders and leads on the guarded provider | Probe |
| --- | --- | --- |
| open (share under the allowance) | start | none |
| over (share at or over the allowance) | wait | at most one per hour (`OVER_PROBE_INTERVAL_MINUTES`) |
| no reading (none, too old, or unreadable) | wait | one per `probe_interval_minutes` |
| period unclear | wait | none |

The reviewer of a running run is not guarded. Period unclear gives one
needs-you line that names `nucleus usage limits --forget-period`.

A session can cause "period unclear" by writing forged reading files with
another reset time: work on the guarded provider then waits, and nothing
opens. The operator ends it with `nucleus usage limits --forget-period`
from his terminal; the next valid reading establishes the week again.

### Changes for a live instance

- usage.db migration 4 runs at the next open.
- A Nucleus session can no longer write `.nucleus/.git`; the sandbox
  settings are written again at the next session start.
- A `model-recommendation` reminder added from a session, or with `--body`,
  is refused at add; an existing one with `--body` files nothing.
- Existing `provider_models` rows with `new = 1` stay new; ids last seen
  more than 90 days ago are removed at the next daily read.

## Package S3: the send gate

ADR-049 §2.3: "Every outward action checks, immediately before it acts,
that the stored answer is still valid and names this node. If not, the
action waits. No outward action has a path around the gate." §3.8: "Every
outward step of a task goes through the send gate." Rulings D-S3.1 (the gate
covers Nucleus's own outward code and every session Nucleus starts; the
operator's own interactive sessions stay under the approvals hook only),
D-S3.2 (backups are per machine and not gated) and D-S9.3 (the diagnostic
WhatsApp scripts run only on the primary with the bot stopped), and the
coordinator's answers to four questions of this package (Q1–Q4).

### The permit at a call site

- `swarm::gate::act(ws, &Action { kind, max })` (Rust) and
  `swarm_gate.ts` `permit` / `requirePermit` (TypeScript) are taken
  immediately before the act. A permit is given when `n + max + send_margin
  < until` (S2) or `< E` on the outage path (S2b); the call site runs the act
  with at most `permit.max()`. One permit per act: the outbound drain takes
  one per send, a tick its control permit and each outward act inside it its
  own.
- "Waits": the act is not attempted, its row stays pending and no attempt is
  counted. In Rust a refusal is a `gate::Waits` error that every call site's
  caller recognises with `gate::waits(&e)`; in TypeScript a refused decision
  or a `SendGateWaits` error. A refused permit never becomes a failure, a
  retry count, an alert to the operator or a fix round (per site below).
- `[swarm] enabled = false`: "not in a swarm: allowed", nothing is read.

### Time limits and long acts (Q1)

- `[swarm] act_max` (default 40 s) is the maximum of an ordinary act; the
  settings loader refuses `act_max + send_margin + report_every +
  request_timeout >= validity` (`[swarm] validity`, default 60 s, the
  decider's normal validity), `act_max + send_margin + promise_every +
  promise_grace >= promise_for`, and `control_tick_max > act_max`.
- An act longer than `act_max` is a long act. Its permit is asked with a key
  (`gate::permit_long`, the call site's stable name of the act). When the
  stored answer does not cover it, the gate writes a request in
  `memory/swarm/long-acts/` (`swarm::long_act`) and refuses with
  `long-answer-pending`; the reporter's next report carries
  `want_validity_ms` = the act's maximum + `send_margin` + `report_every` +
  `request_timeout`, at most `MAX_VALIDITY` (300 s). The act starts on a
  later attempt, when the stored answer covers its whole maximum; the permit
  removes the request when the act ends, and a request not renewed ends
  `REQUEST_LIFE` (120 s) after the validity it asked for. The reports then
  return to the normal validity.
- The longest maximum of a long act is `MAX_VALIDITY` minus those margins:
  287 s with the defaults (`SwarmTiming::long_limit`). Code's long acts state
  at most `config::SWARM_LONG_ACT_MAX` = 280 s, and the loader refuses
  settings whose long limit is below it: git push 280 s, a gh write call
  280 s, a WhatsApp media send 90 s. A maximum above the long limit is
  refused (`act-too-long`).
- The protocol: one optional field in the report (`want_validity_ms`,
  absent in older reports); the answer already carries `validity_ms`. The
  decider gives a longer validity only to the node the answer names as
  primary, bounded by `MAX_VALIDITY` and never below its configured
  validity; a request from another node is ignored. It stores the validity
  with the answer before it answers (A3) and its hold uses it (S1-01).
  One change of the decider beyond the field: the stored held validity is at
  least the time to the end of the hold the answer was decided under, so a
  normal answer after a long one does not shorten the hold while the long act
  may still run, also across a restart (tests
  `a_long_validity_goes_only_to_the_named_primary_and_is_bounded`,
  `the_hold_after_a_long_answer_is_the_long_one_also_across_a_restart`).
- The cost: while a long answer is held, a takeover after a failure of the
  primary waits up to that validity instead of the normal one; only when the
  primary fails during a long act. During a decider outage (S2b) the outage
  permit is bounded by the peers' promise length, so a long act waits
  (`long-act-waits-for-decider`) until the decider answers again; the work
  pipeline shows it in `work show` and counts no attempt.

### Reads (Q2)

A read is a call that cannot create or change anything on the remote side.
It takes a permit with maximum 0 ("this node is primary now", refused on a
worker) and keeps its own time limit. Each read and why it sends no state:

| Read | Sends no state because |
|---|---|
| git `fetch` and `ls-remote` of an HTTPS remote (`work::git` `sync_mirror`, `remote_head`, `remote_branch`, `remote_heads`) | git's read protocol: refs and objects are only downloaded |
| `gh pr view`, `gh pr list`, `gh repo view`, `gh issue view` | read commands |
| `gh api` with `-X GET`, or with no method and no fields (gh sends GET) | a GET of the REST API |
| `gh api graphql` whose every `query=` is a `query` (no `mutation`) | a GraphQL query reads |
| the model list reader (`models::check::fetch`) | a GET of a public page |
| the service watch's checks of a target that is not loopback or tailnet | a GET of a health route, or a TCP connect that sends no bytes |
| the dashboard's probe of its own public address | a GET of `/api/health` |
| an approved reminder condition and fallback command | a check whose output Nucleus reads (ADR-041 M7 approves each command) |

Every other gh call is a write (`gh_is_read`): `pr create`, `issue
comment`, an `api` call with another method or with fields and no `-X GET`,
a graphql mutation, `--input`. git `push` is a write.

### Sessions (Q3)

A session Nucleus starts takes a permit for its start and for each prompt
Nucleus types into it later; what the session does inside its own process is
its sandbox's and its profile's matter.

- The start's permit covers the window's creation (`tmux new-window`,
  `SESSION_START_MAX` 10 s, enforced) or a windowless runner's process start.
  The ready check that follows only reads the screen and is not covered (a
  change from my question's wording, which said "through the ready check":
  the ready check has a 60 s limit, longer than `act_max`, and sends
  nothing).
- A prompt takes a permit with maximum 0: typing is local terminal input of
  a size-dependent duration (a long brief can take more than 40 s), and the
  turn it starts runs inside the session's own process. A long-lived session
  on a demoted node gets no new prompt.
- Reason (b): a session the node daemon starts on a worker at the primary's
  signed request (`SpawnOptions.placed_by_primary`, set only by
  `node::server`) takes no permit there; the primary's call to the node is
  the gated act. The daemon accepts a session or clone route only from the
  node its own stored answer names as primary (verified for this node, this
  boot and the highest term seen; its validity is not required, because
  during a decider outage the primary continues on this node's promise):
  `gate::accepts_placement`, 409 otherwise. Prompts typed into that session
  later come from the primary through the same routes and follow the same
  rule.
- What a task session on a worker can still reach by itself: anything its
  sandbox and profile allow inside its own process. For a builder that is
  its program's provider, the network inside its command sandbox (a
  repository's test command can fetch packages) and its own git commands in
  its clone (the clone's remote is the local mirror; the sandbox denies the
  rest). It cannot push, open a pull request, comment or send a message: those
  are Nucleus's steps on the primary. The gate does not cover what a session
  does inside its own process.
- A task whose start or prompt waited ends `interrupted` with
  `tasks::INTERRUPTED_BY_SEND_GATE`; the work pipeline starts its step again
  without counting an attempt or a refusal (as for an install), its level
  choice is recorded `waited` (no model record counts it as a start), and no
  result is delivered.

### The table of sites

Every site in the code as it is now. The Rust list is
`swarm::outward_sites::SITES` and `GATED_CALLS`, the TypeScript list
`outward_sites.test.ts`; both tests fail for a site that is not listed.
Nucleus's own code takes a permit before each outward act. The session
hook takes the permit for connector tools. The Claude Code session sandbox
blocks outward shell traffic, with an empty registry allowlist by default.
A windowless runner can reach the network with only its provider key or
one provider login file.

Reasons not gated: (a) the reporter's and the promise protocol's own
messages; (b) a session Nucleus starts on a worker for the primary; (c)
per-machine actions ruled not gated (backup); (d) reads of local tailnet
peers for health.

| Site | Reaches | Gated | Maximum / reason |
|---|---|---|---|
| `work::git::mirror_git_remote` push (`push_leased`, `push_engineer`) | the configured GitHub remote | yes, long act | 280 s |
| `work::git::mirror_git_remote` fetch, ls-remote | the remote | read | 600 s (own) |
| `work::git::git_command_net` | refuses a network subcommand to a non-local remote without a permit | — | — |
| `work::github::GhCli::run` writes (`pr create`, `issue comment`, `api` POST/PATCH) | GitHub | yes, long act | 280 s |
| `work::github::GhCli::run` reads | GitHub | read | 300 s (own) |
| `ntfy::publish` (reminders, backup and update alerts) | the ntfy server | yes | 20 s |
| `discord_sdk` `send_message`, `send_message_once`, `send_announcement` | Discord | yes | 20 s |
| Discord bot posts (message, interaction response and follow-up, typing, command registration) | Discord | yes | 20 s |
| Discord bot gateway client | Discord | no | S9 (receiving) |
| `node::client::NodeClient::call`, session and clone routes | a worker's daemon | yes, maximum 0 | own limits (placement; reason (b) on the worker) |
| `NodeClient` capabilities, health | a worker's daemon | no | (d) |
| `NodeClient::swarm_promise` | a peer's daemon | no | (a) |
| `claude_session::launch_window` (every Rust session: fires, the calendar channel, the mail sweep, interpreters, reviews, tasks, the usage probe, the bots' pools) | the model provider, from the session's process | yes | 10 s (the window's creation) |
| `runner::codex::CodexRun::start` | the provider | yes | 10 s |
| a prompt typed into a session (Claude Code, Codex) | — | yes, maximum 0 | — |
| `session-send` | a registered session or the WhatsApp inbox | yes | 30 s for tmux, 10 s for the inbox |
| `tasks start`, `tasks cancel` | shared task state and worker start | yes | 10 s |
| reminder schedule mutations and intake | shared work and future sends | yes | 10 s for reminders, `control_tick_max` for intake |
| `ack.ts` and `enqueue-media.ts` | WhatsApp outbound queue | yes | 10 s |
| Claude Code connector calls outside the four named reads | connector provider | yes | `act_max` |
| `cmd::broker` login request | the login broker, which logs into a site | yes | `act_max` |
| `cmd::broker` continued login (the operator's held step) | the broker | yes, maximum 0 | held step not counted |
| `models::check::fetch` | a provider's public page | read | 20 s (own) |
| `services::check` (public target) | a watched service | read | 10 s (own) |
| `services::check` (loopback or tailnet target) | a tailnet peer | no | (d) |
| dashboard probe of its public address | the tunnel | read | 5 s (own) |
| reminder condition and fallback commands | (an approved command) | read | own limit |
| `swarm::report` request and internet probe | the decider; one public address | no | (a) |
| `swarm::promise` requests | peers | no | (a) |
| `node::identity` `tailscale whois`, the tailnet socket | the local tailnet | no | (d) |
| backup: restic, ssh, the off-site object store | this machine's repositories | no | (c) |
| the broker's browser, its egress proxy, its credential store | sites, the store | no | behind the broker request's permit (Q4 i); the operator's unlock is D-S3.1 |
| the file-sync tool's API on localhost; tmux; local git without a network subcommand; ps, lsof; the operator's status-line command; launchd and systemd; this binary as a subprocess | this machine | — | not outward sites (Q4 iii) |
| WhatsApp drain (`outbound_drain.ts`, each send; the test instance's file transport too) | WhatsApp | yes (media: long act) | text 20 s, media 90 s |
| `send.ts`, `check.ts`, `list-groups.ts` (own connection) | WhatsApp | yes, D-S9.3 | `act_max`, only with the bot stopped (no beat within 2 min) |
| the bot's Discord alert (`discord_alert.ts`, one function) | Discord | yes | 5 s |
| `claude_session.ts` `launchWindow`, `submit`, `askOnce` | the provider | yes | 10 s / maximum 0 |
| the bot's own WhatsApp connection | WhatsApp | no | S9 |

Not outward and listed: the Discord bot's reads of the dashboard and the news
API on 127.0.0.1, `claude --version`, the sandbox probes.

### Waits per site (no failure path taken)

- Work pipeline: a step whose outward act waited records the wait
  (`store::set_gate_wait`, shown by `work show` and cleared by the next step
  that goes on), counts no step error and does not fail or block the run. A
  push that waits withdraws its push intent. The engineer's draft pull
  request checks the push's permit before it asks the operator's approval
  (`engineers: waits` instead of a request).
- Reminders: a skill-fire whose session waits withdraws the started attempt
  of every channel (`store::withdraw_attempt`: pending, no attempt, not held
  as interrupted), with no streak, alert or fallback; a channel delivery
  that waits withdraws its attempt; a condition that waits skips the reminder
  this tick (not a broken watcher).
- Tasks: see Sessions; a Discord delivery that waits releases its claim and
  uncounts its outbox attempt.
- Intake and the work interpreter: the arrival or message stays as it was
  and the pass ends with the wait (no start failure, no inbound attempt).
- Usage guard: a probe that cannot start is not recorded.
- Second reviews (learned skills, the independent reviewer): not decided
  this run, nothing recorded.
- Service watch: a check that waits records nothing.
- `nucleus` commands and jobs: a wait is printed and the process exits 0.
- WhatsApp bot: a send that waits goes back to pending with its id and no
  attempt (the link-down rule); a chat payload stays first in the queue
  (no retry, no dropped session, no note) and is typed again after 5 s; a
  job is marked `waits`; braindump planning, media imports and acts send no
  failure reply.
- The dashboard chat answers 409 with the wait.

### The TypeScript gate

`messaging/whatsapp/src/swarm_gate.ts` reads `nucleus.toml` (`[swarm]`,
`[nodes] name`, `[instance] test`), `memory/swarm/answer.json` (its Ed25519
signature checked with `decider_key` over `<domain>\n<body>` on every call,
the domain by instance kind), `memory/swarm/promise.json` (first, A7: a
running promise refuses; one of another boot or unreadable is replaced by a
full promise and refuses) and `memory/swarm/outage.json` (the outage permit
`E`), with the Rust gate's rules in the Rust gate's order. It caches
nothing: every call reads the settings, the files and the clock. A missing,
unreadable or newer-format answer file refuses. The clock is
`nucleus swarm clock` (the sleep-counting clock and the boot identity as
JSON; Node.js has no clock that counts sleep on macOS); a clock that cannot
be read refuses. Both gates decide every case of
`core/fixtures/swarm-permit-cases.json` (27 cases, every refusal code;
`swarm::permit_cases`, `swarm_gate.test.ts`); the file is generated by the
Rust gate and committed.

### The invariant test

`swarm::outward_sites` (Rust) and `outward_sites.test.ts` (TypeScript) scan
the production code. Rust forms: `reqwest::Client::new(`,
`reqwest::Client::builder(`, `reqwest::get(`, `TcpStream::connect(`,
`UdpSocket::bind(`, `UnixStream::connect(`, every `Command::new(…)` keyed by
its program, the Discord client's `.send_message(`, `.say(`,
`.create_response(`, `.create_followup(`, `set_global_commands(`,
`broadcast_typing(`, `start_typing(`, the gateway's `Client::builder(&`, and
tmux's `"new-window"`. TypeScript forms: `fetch(`, `makeWASocket(`,
`.sendMessage(`, `spawn(`, `spawnSync(`, `execFile(`, `execFileSync(`,
`execSync(`, `promisify(exec)`, `net.connect(`, `createConnection(`,
`http(s).request(`, `http(s).get(`, `new WebSocket(`, `"new-window"`. Each site
is listed with its count per file and its class; a gated site must have its
permit call and its limit in its file, a read its permit call; `placed_by_primary`
is set only in `node::server`. A new client, program start or post fails
until it is listed.

### The property

The S2b property test's model has sends: each node sends with ordinary
permits (up to `act_max`) and long acts (up to 280 s) through the long path,
whose permits are dropped at once (the next answers are normal again), so
the decider's hold must cover the long validity it gave. No two nodes ever
send at overlapping real times.

### Changes for a live instance

With `[swarm] enabled = false` the permit is always given, and these limits
change: a git push 600 → 280 s, a gh write call 300 → 280 s, a Discord post
(no limit) → 20 s, the WhatsApp bot's second Discord alert (no limit) → 5 s
(both alerts are one function now), the start of a session's window gets
10 s (`tmux new-window`), and the Discord bot shows one typing indicator per
turn instead of repeating it. Nothing else changes.

With `[swarm]` on: every site above waits on a node without a permit;
`[swarm] validity` and `act_max` must be set consistently with the decider;
the diagnostic WhatsApp scripts need the bot stopped; a long act asks for a
long answer first (a delay of one report interval).

## Package S2b, fix round

The review of 7ccb0998 (S2b) and f786735d (the S1/S2 fix round): 4 high,
1 medium, 7 low, four surviving mutations; and the property test's reach.
Each high and medium finding has a test that fails without its fix, on
fake clocks.

### The findings

- **S2b-01 (high), a node outside the primary's list.** Node side: a
  promise request carries the primary's term and its answer's list version
  (`PromiseRequest.list_version`); a peer refuses when its own stored answer
  has another list version (`OtherList`) or when it has stored an answer of a
  higher term, whoever that answer names (`HigherTerm`); the primary asks
  every node of its answer's list and continues only on promises of all of
  them. Decider side: a node new in a list version is named only after the
  last-named primary reported the new version in a report the decider
  answered (A9, as before), and only after the hold of the last answer given
  under the previous list; until that primary reported the new version, no
  node outside the previous list is named at all. The decider already met
  the second and third conditions: the list applies only on that report, and
  every switch to another node waits for the hold of the last answer to the
  primary, which since package S3 reaches at least as far as every earlier
  answer's hold (and `takeover_after >= validity + grace`). The consequence:
  a list change while the primary is cut off from the decider waits; the
  operator sees it in the decider's history and on the dashboard. Tests:
  `a_promise_is_refused_for_another_list_a_higher_term_and_an_equal_term_naming_it`,
  `a_node_that_knows_a_newer_list_stops_the_path_at_until` (the reviewer's
  timeline: W knows the newer list, P's path ends at its answer's `until`),
  `a_node_new_in_the_list_waits_for_the_previous_lists_hold` (decider; it
  documents the rule, since no separate code path implements it).
- **S2b-02 (high), the round rule.** The path continues only when a
  complete set of promises of a round arrived before the current deadline
  (the stored answer's `until` for the first round, the committed `E`
  after it), on P's own clock; a promise that arrives at or after the
  deadline ends the path, a refusal ends the renewals (the path runs to the
  committed `E` and lapses), and a lapsed path is not entered again until a
  new answer names P. Checked when each promise arrives and again when a
  permit is computed (`permit_end` leaves the path once `n >= E`). Outage
  state format 2 (`until_boot_ms`, `end_ms`, `round`, `renewals_ended`, a
  round per peer). Test:
  `the_path_continues_only_on_a_complete_set_that_arrived_before_the_deadline`.
- **S2b-03 (high), the stored length.** A promise record of this boot binds
  for its own stored length; one of another boot, unreadable or of an
  unknown format binds for `MAX_PROMISE` (300 s) from the moment it is found
  on the new clock; `promise_for` is refused above it. Test:
  `a_stored_promise_refuses_every_permit` (a 300 s record of another boot
  with `promise_for = 60s` refuses for 300 s; a 200 s record of this boot for
  200 s).
- **S2-01r (high), the control tick's permit.** `gate::control_permit`
  returns a `TickPermit` that the tick keeps; before each unit of work (each
  arrival of intake, each step of each run and each phase of the work tick,
  each reminder of the reminders tick, which is now a control tick too) the
  tick asks `covers_unit()` (the permit still covers `TICK_UNIT_MAX`, 5 s)
  and ends when it does not. `control_tick_max` must be at most `act_max`,
  which must fit in a normal answer with the margins. The permit has no
  accessor that answers yes or no. Test:
  `every_control_tick_checks_its_permit_before_each_unit` (every function
  that takes a control permit checks it; the check refuses on a fake clock
  once less than one unit is left).
- **S2b-04 (medium), the grace and the length.** The loader refuses
  `promise_grace < 2ρ·promise_for` and `promise_for > MAX_PROMISE`; the
  primary counts a peer's promise as lasting at most its own `promise_for`
  (the smaller of the stated and the configured length) and treats a stated
  length below what an act needs (`act_max + send_margin + promise_every +
  promise_grace`) as a refusal. Tests:
  `a_peers_promise_counts_for_at_most_the_own_length_and_a_short_one_is_refused`,
  `the_loader_bounds_the_promise_its_grace_and_the_probe` (with
  `MAX_PROMISE` = 300 s and ρ = 0.1 %, 2ρL is at most 0.6 s, below the
  smallest grace the duration grammar allows, so the drift check cannot
  refuse a setting today; it refuses if the bound is raised above 500 s).

Lows: S2b-05 (`role::with_lock`, an `flock` around the load, compare and
store of the promise and of the stored answer, the term compared with the
answer stored at that moment; a temporary file name per writer; test
`two_writers_never_share_a_temporary_file`), S2b-06 (`gate::evaluate` and
`outage::permit_end` are `pub(super)`; the A7 test checks it), S2b-07 (the
decider probe's internet check and report within one
`promise_probe_timeout`, below `promise_every` at load; the peers asked at
the same time, each `s_i` read before its own send; test
`the_peers_are_asked_at_the_same_time`), S2b-08 (`PromiseUnreadable`),
S2b-09 (the property test, below), S2b-10 (the mutations: M3
`e_counts_from_the_send_not_the_reply`, M5 `a_replayed_reply_is_not_counted`,
M7 in the refusals test, M9 `the_path_is_entered_only_while_the_answer_is_valid`),
S1-02r (after a start whose stored T is not of this machine's boot, nobody,
the stored primary included, is named before the start hold; a T of this
boot counts as this process's own; test
`a_restored_state_names_nobody_before_the_start_hold`).

### The conditions, as they are now

A node Q makes a promise to P (it answers "promised") when, in order:
`[swarm]` is on; the request verifies with P's key from Q's own
decider-verified answer, in Q's instance kind, is addressed to Q and is within
60 s of Q's wall clock; Q's boot identity is readable. Q then stores the
promise first (A8: its length is Q's `promise_for`; a running promise of this
boot that ends later is kept; under the promise file's lock) and only then
checks: its probe of the decider fails (within `promise_probe_timeout`); its
stored answer does not name Q at a term equal to or higher than P's; it has
not stored an answer of a higher term than P's; its stored answer has the
same list version as P's request; it is not on its own path. Any failed
check is a refusal; the stored promise binds Q in every case until its end.

P holds an outage permit for an act of duration `d` at time `n` iff: no
promise of its own runs (A7); its normal role is not primary; `outage_path`
is on; `outage.json` is active, of format 2 and of this boot; its stored
answer verifies, names P, has the term and report number the path was
entered on, and the path was entered before that answer's `until`; a
committed `E` exists (the latest round whose complete set of promises of
every other node of P's list arrived before the deadline), `E = min(s_i +
min(L_i, promise_for) - promise_grace)`; `n < E`; and `d + send_margin < E -
n`. A promise that arrives at or after the deadline, `n >= E`, or a refusal
followed by `E` passing ends the path until a new answer names P.

### Constants

- The maximum validity: `MAX_VALIDITY_MS` = 300 000 (300 s), as before.
- The maximum promise length: `MAX_PROMISE_MS` = 300 000 (300 s).
- ρ = 0.1 % (`swarm_proto::wire::RHO`), shared by the decider's and the
  nodes' load checks.

### The property test's reach (S2b-09)

The random generator's model now has: long delays (a promise request
delivered to its peer up to 120 s later, with its reply lost; a report whose
reply is lost after the decider processed it); replays (a peer's earlier
reply and the decider's earlier answer sent back); drift at its maximum in
both directions at once (half of the schedules: one clock at 1 + ρ, another
at 1 − ρ); a partition between two awake nodes that keep their other links;
a process restart that loses memory while the files remain (a new reporter
and outage round per step; decider restarts); a fourth node added to the
decider's list at a random time while answers are lost. A second, directed
generator builds schedules around the end of a permit, the decider's hold and
the end of a promise, with offsets of −5, −2, −1, 0, 1, 2 and 5 ms, for two
and three nodes, at both drift extremes (84 schedules). Counts: see the
final report.

### Changes for a live instance

With `[swarm]` off: none (the reminders tick's control permit is always
given). With `[swarm]` on: the outage state of the earlier build reads as no
path (format 2); `promise_for` above 300 s and `promise_probe_timeout` not
below `promise_every` are refused at load; a promise record from before an
update of this build is read as before (format 1, its stored length).

## Dashboard access, fix round

The review of the dashboard gate and the C5/C10 fix rounds (DG-1 to DG-10:
2 high, 4 medium, 4 low) and the ruling of 2026-11-20 on dashboard access
(two levels: act and read). Each high and medium finding has a test that
fails without its fix (mutations listed below).

### The findings

- **DG-1 (high), the usage period moved by forged readings.** The period no
  longer follows any reading. The first valid reading sets the anchor (its
  reset, column `limit_periods.anchor`, usage.db migration 5, which copies
  the stored reset into it); every later period's reset is the anchor plus a
  whole number of weeks (`usage::limits::computed_reset`), computed at ingest
  time. A reading whose reset is within the tolerance of that computed value
  is stored; when the computed period differs from the stored one, the period
  is established again with the computed reset, never with the reading's.
  `nucleus usage limits --forget-period` now needs `--anchor <reset>` (the
  operator's value from Claude Code's `/status`). Tests:
  `forged_readings_at_two_boundaries_do_not_move_the_period` (the reviewer's
  forgery at two boundaries; real readings are stored after it),
  `the_period_does_not_drift_over_ten_periods` (drift zero). Mutation: the
  period taken from the reading and the stored reset as anchor: both fail.
- **DG-2 (high), `/documents/files` open.** Class act: the identity-document
  files need the short unlock (`Routes::act_service` in `lib.rs`, the gate
  layer in front of the `ServeDir`). The documents page shows previews and
  opens a file only after the unlock (it opens the unlock step on a click).
  Test: `every_route_answers_by_its_class` (mutation MD2, the layer removed:
  fails).
- **DG-3 (medium), the read routes open to every local process.** The ruling's
  read level: every route that returns private or operational content needs
  the device cookie (or the short unlock). Tests:
  `reading_needs_the_device_cookie_and_lists_open_requests`,
  `an_unlock_gives_a_device_cookie_that_reads_and_never_acts`,
  `every_route_answers_by_its_class`. Mutations: the read layer removed (MD3),
  the device check passing everything (MD3b), the device cookie accepted for
  an act (MD3c): each fails at least one of them.
- **DG-4 (medium), the route list.** Axum 0.8 has no public way to list the
  routes of a built router, so the list is not read from the router. Every
  route is added through one helper, `route_policy::Routes`
  (`act`/`read`/`open`, `act_service`), which takes the method, path and
  handler, adds the class's layer (`operator_gate::require` for act,
  `require_device` for read, none for open) and records the route in one
  table (`route_policy::table()`); an open route states why. The static page
  is recorded with `record_static`. `tests/route_checks.rs` fails for any
  `.route(`, `.route_service(`, `.nest_service(`, `.fallback(` or
  `.fallback_service(` outside the helper (the static page's two in
  `lib.rs` excepted), which covers every form of mutation MA4
  (`the_scan_finds_every_form_of_mutation_ma4`; a plain route added to the
  tasks router fails the scan, mutation MD4). `tests/route_classes.rs`
  builds the whole app with `build_app` (split out of `run`) on a test
  workspace from the committed `nucleus.toml.example`, and requests every
  route in the table without a cookie (act and read: 401 before the handler)
  and with only the device cookie (act: 401; read: served at its prefix); the
  open set is fixed in the test. The login broker's act routes answer 403
  from the proxy-peer check first (the test does not come through the proxy
  socket; `handlers::broker::tests` checks the class behind the proxy).
  `GET /vault/api/search` is requested only without a cookie: its handler
  starts the current executable to reindex.
- **DG-5 (medium), page actions outside the unlock step.** Every request of
  the page goes through one function, `send()` in `lib/api/client.ts`: a 401
  opens the existing unlock step (`UnlockPanel`, no native dialog) and the
  request is sent once more after the unlock. `postSkillAction` (the seven
  skills actions) uses it with its own error parsing, `deleteChat` uses
  `jsonDelete`, and the raw text reads (vault file, diary entry, skill body)
  use `textGet`. Reads use it too, so a page opened from a WhatsApp link
  shows the unlock step first. Test (web): `review DG-5: the skills actions
  and the chat delete open the unlock step and are sent once more` (fails
  with `postSkillAction` back on `fetch`).
- **DG-6 (medium), the unlock routes in the unlock step.** The gate's own
  calls (code unlock, lock, passkey options, passkey unlock, passkey
  registration) and the broker unlock (it carries the master password) are
  quiet: a refusal is shown where it was typed and the request is sent once.
  Test (web): `review DG-6: a refused code, passkey or broker unlock is
  shown at once and sent only once` (fails with the code unlock not quiet).
- **DG-7 (low).** `line_check::occurrences` keeps the text's order and tags
  every form and holding line with its place (`fence<n>`, counting every
  fence pair, or `outside`). Test `a_form_moved_or_reordered_is_refused`
  (out of a plain fence, into another fence, two command lines reordered, an
  import and a command reordered).
- **DG-8 (low).** `first_ignored_at` is the ingest time. Test
  `readings_ignored_for_an_hour_make_the_period_unclear` (a 61-minute-old
  `read_at` ingested now does not make the period unclear).
- **DG-9 (low).** `profiles::load_from_text`: a process that cannot read
  `.nucleus/.git` (every sandboxed session) uses new bindings in memory and
  writes nothing; a process that can commit writes and commits, and a failed
  commit restores the earlier file, so the next load binds again. Test
  `a_binding_is_stored_only_with_its_commit`.
- **DG-10 (low).** The side effects of three read routes are named at the
  routes and in the table below: `work:/list` and `work:/detail` rename a
  legacy work database once; `vault:/search` rewrites the search index.

### The device cookie

`nucleus_core::approvals::device`. The cookie `nucleus_device` is
`v1.<epoch>.<expiry>.<mac>`, an HMAC-SHA256 over the instance (the canonical
workspace root), the epoch and the expiry. It is set with every unlock (TOTP
or passkey), next to the unlock cookie: `Path=/; HttpOnly; SameSite=Strict`
(`Secure` with `secure_cookie`), `Max-Age` = `[approvals.dashboard]
device_days` (default 30) days. The gate accepts it only on read routes
(`OperatorGate::check_device`); `check`, the act check, does not read it.

- **Where the key lives.** `dashboard-device-key` (32 random bytes, mode
  0600) in the folder of `totp_secret_file`, by default
  `~/.config/nucleus/dashboard-device-key`; made at the first unlock, read
  at each read check. The logins dashboard has its own, next to its own TOTP
  secret.
- **Who can read it.** The dashboard process and any process of the user
  that is not sandboxed (the same as the TOTP secret, which also unlocks).
  The approvals hook refuses named reads of the key and writes of the key and
  the epoch file (`seal::Protected`, test in `seal.rs`). The Claude sandbox
  profiles deny writing both files (and the whole default folder) for every
  profile (test `r4_a_relocated_totp_secret_and_its_sidecars_are_denied`);
  Nucleus sets no read deny in those profiles, so for a Claude session's own
  Read tool the hook is the read check, as for the TOTP secret today. The
  command sandbox (sandboxed Bash, the runners) denies reading and writing
  `~/.config/nucleus` (`sandbox::command::forbidden_paths`); a secret moved
  elsewhere is covered there only by the hook. Codex runners deny reads by
  default (as for the TOTP secret, per the review).
- **Lock all devices.** `nucleus approvals lock-devices` (the operator's
  terminal) and the page's "lock all devices" (an act route) raise the epoch
  in `dashboard-device-epoch`: every device cookie issued before no longer
  reads.

### Routes by class

**Act: the short unlock** (38 routes)

| method | path | note |
|---|---|---|
| POST | `/agents/api/knowledge/accept` |  |
| POST | `/agents/api/knowledge/accept-auto` |  |
| POST | `/agents/api/knowledge/reject` |  |
| POST | `/approvals/api/decide` |  |
| POST | `/approvals/api/lock-devices` |  |
| POST | `/approvals/api/rules/revoke` |  |
| GET | `/broker/api/live-view/{step}/frame` |  |
| POST | `/broker/api/live-view/{step}/input` |  |
| POST | `/broker/api/lock` |  |
| GET | `/broker/api/steps` |  |
| POST | `/broker/api/unlock` |  |
| POST | `/chat/api/chats` |  |
| DELETE | `/chat/api/chats/{id}` |  |
| POST | `/chat/api/chats/{id}/messages` |  |
| GET | `/documents/files/{file}` | identity-document files (DG-2); `no-store`, `nosniff` |
| POST | `/news/api/open` |  |
| POST | `/news/api/vote` |  |
| POST | `/reminders/api/cancel` |  |
| POST | `/reminders/api/pause` |  |
| POST | `/reminders/api/resume` |  |
| POST | `/reminders/api/set-title` |  |
| POST | `/skills/api/archive` |  |
| POST | `/skills/api/delete` |  |
| POST | `/skills/api/move` |  |
| POST | `/skills/api/restore` |  |
| POST | `/skills/api/suggestions/accept` |  |
| POST | `/skills/api/suggestions/edit` |  |
| POST | `/skills/api/suggestions/reject` |  |
| POST | `/tasks/api/cancel` |  |
| POST | `/usage/api/refresh` |  |
| POST | `/work/api/answer` |  |
| POST | `/work/api/approve-plan` |  |
| POST | `/work/api/cancel` |  |
| POST | `/work/api/release` |  |
| POST | `/work/api/reply` |  |
| POST | `/work/api/retry` |  |
| POST | `/work/api/start` |  |
| POST | `/work/api/viewed` |  |

**Read: the device cookie or the short unlock** (53 routes)

| method | path | note |
|---|---|---|
| GET | `/agents/api/auto-edits` |  |
| GET | `/agents/api/knowledge` |  |
| GET | `/agents/api/knowledge/detail` |  |
| GET | `/agents/api/list` |  |
| GET | `/agents/api/log` |  |
| GET | `/agents/api/profiles` |  |
| GET | `/agents/api/runs` |  |
| GET | `/api/dashboard/docker` |  |
| GET | `/api/dashboard/glances` |  |
| GET | `/api/dashboard/health` |  |
| GET | `/api/dashboard/tunnel` |  |
| GET | `/approvals/api/detail` | the full request only with the short unlock (handler) |
| GET | `/approvals/api/list` |  |
| GET | `/approvals/api/rules` |  |
| GET | `/broker/api/state` |  |
| GET | `/chat/api/chats` |  |
| GET | `/chat/api/chats/{id}` |  |
| GET | `/chat/api/info` |  |
| GET | `/diary/api/agents` |  |
| GET | `/diary/api/entry` |  |
| GET | `/diary/api/recent` |  |
| GET | `/documents/api/audit` |  |
| GET | `/documents/api/list` |  |
| GET | `/needs-you/api/list` |  |
| GET | `/news/api/brief` |  |
| GET | `/news/api/items` |  |
| GET | `/news/api/items/notable` |  |
| GET | `/news/api/runs` |  |
| GET | `/news/api/sources` |  |
| GET | `/reminders/api/history` |  |
| GET | `/reminders/api/list` |  |
| GET | `/skills/api/body` |  |
| GET | `/skills/api/list` |  |
| GET | `/skills/api/suggestions` |  |
| GET | `/skills/api/suggestions/detail` |  |
| GET | `/tasks/api/detail` |  |
| GET | `/tasks/api/list` |  |
| GET | `/tasks/api/turns` |  |
| GET | `/usage/api/limits` |  |
| GET | `/usage/api/nucleus` |  |
| GET | `/usage/api/projects` |  |
| GET | `/usage/api/sessions` |  |
| GET | `/usage/api/status` |  |
| GET | `/usage/api/summary` |  |
| GET | `/vault/api/buckets` |  |
| GET | `/vault/api/check/latest` |  |
| GET | `/vault/api/check/runs` |  |
| GET | `/vault/api/conflicts` |  |
| GET | `/vault/api/file` |  |
| GET | `/vault/api/recent` |  |
| GET | `/vault/api/search` | rewrites the search index (DG-10) |
| GET | `/work/api/detail` | renames a legacy work database once (DG-10) |
| GET | `/work/api/list` | renames a legacy work database once (DG-10) |

**Open: no check** (10 routes)

| method | path | note |
|---|---|---|
| GET | `/api/health` | the process answers; no content |
| POST | `/approvals/api/lock` | the gate's own: ends this browser's unlock; same-site only |
| POST | `/approvals/api/passkey/options` | the gate's own: the passkey challenge, bound to this browser's ceremony cookie |
| POST | `/approvals/api/passkey/register` | the gate's own: registers a passkey with the terminal's enrollment code |
| POST | `/approvals/api/passkey/register/options` | the gate's own: the registration challenge; needs the terminal's enrollment code |
| POST | `/approvals/api/passkey/unlock` | the gate's own: unlocks this browser with a passkey assertion |
| GET | `/approvals/api/unlock` | the gate's own: reports whether this browser is unlocked (GET), unlocks it with a one-time code (POST) |
| POST | `/approvals/api/unlock` | the gate's own: reports whether this browser is unlocked (GET), unlocks it with a one-time code (POST) |
| GET | `/assets/{file}` | the page's built scripts and styles |
| GET | `/{page}` | the fallback: index.html for a page path, a JSON 404 for an unknown API path |

`approvals:/detail` is class read: a device reads the redacted request and
its action hash; the full request (secret material) is given only with the
short unlock, by the handler's own check (test
`an_unlocked_browser_reads_the_full_request`). `broker:/state`,
`usage:/status`, `chat:/info` and `/api/dashboard/health` were open as
"health"; they return operational content, so they are class read. Only
`/api/health` is a health route without content.

### Changes for a live instance

- Before this change every read route could be read by every device of the
  tailnet and by every local process, including sandboxed runners with the
  network on. Now reading the dashboard needs one unlock per device per 30
  days (`device_days`); each device unlocks once after the update.
- With `[approvals.dashboard] confirmation = "none"` (the default) no device
  can read the dashboard any more: no unlock can give the device cookie.
- New files next to the TOTP secret: `dashboard-device-key`,
  `dashboard-device-epoch`. New setting `device_days`; new command
  `nucleus approvals lock-devices`.
- usage.db migration 5 (`anchor`). `nucleus usage limits --forget-period`
  needs `--anchor`.
- The documents page shows previews only after the short unlock.
- A pipeline repository seen first by a sandboxed session gets its binding
  stored at the next load by the dashboard, a tick or the terminal.
## Package S4: shared databases on a worker

§2.3's role switch for writes and §2.4: a worker's copy of a shared
database is overwritten by the clone, so it is not written there.

### The list

`core/src/swarm/shared.rs` `STORES`: every database of the workspace with
its kind. A test in `nucleus/src/schemas.rs` fails when a registered store
has no kind, and one in `shared.rs` when a database path named by the
WhatsApp package has none.

- **shared** (the primary writes them; package S5 clones them; read-only
  on a worker): `agent_messages.db`, `chat.db`, `chore_state.db`,
  `discord.db`, `documents.db`, `gmail.db`, `intake.db`, `jobs.db`,
  `news.db`, `reminders.db`, `services.db`, `skill_learner.db`, `tasks.db`,
  `vault_check.db`, `whatsapp.db`, `work.db`.
- **per machine** (each node writes its own; never cloned), with the reason
  in the list: `approvals.db` and `reminder-commands.db` (MACs under this
  machine's approvals key, ruling D-S5.3), `backup_offsite.db`,
  `broker_waits.db` (the login broker of each machine), `machine_state.db`,
  `session_index.db`, `usage.db` (built from this machine's own transcripts,
  ADR-034), `vault_index.db`, `vault_sync.db`.

When the capacity join is taken in, the main builder classifies the stores
it adds or changes there: `models.db` (package C6: the providers' model
lists; written by the daily job on the primary: shared), `usage.db` (package
C5 stores the weekly limit readings there and the guard reads them on the
primary: the kind above is per machine; with C5 it should be decided again),
and `skill_learner.db` (shared here; its migrations 12 to 15 come with the
join).

### The rule, in one sentence

With `[swarm]` on, a node writes the shared databases only while the
decider's last stored answer (signature checked, for this node, of the
highest term the node has seen) names this node, or names nobody in a term
in which this node was named; in every other case (another node named,
nobody named in a term this node was not named in, no answer, an answer
that cannot be read or verified) they are read-only (`swarm::role::
shared_writes`). The answer's validity takes no part. So a primary whose
validity ended without a newer answer (the strict case: it reaches no
decider) is not a primary for any outward action (the permit, S3) but keeps
writing its own copy of the shared databases: its running task workers'
rows (ruling D-S7.3), the operator's commands on it; these are the
differences package S10 finds at its return, and none reaches another node
(S5's sender needs a permit). Refused for it: nothing in the databases;
every send and every clone (no permit). A node that receives an answer
naming another node becomes a worker at once, whatever its validity.
`memory/swarm/answer.json` gets `named_term` (the latest term in which a
stored answer named this node; the reporter keeps it), read only for the
"names nobody" case; the primary field it is compared with is signed.

### Where the check sits

`crate::db::admit_as` (`db::open`, `db::open_read_only`, `db::admit`), in
the fixed order: the restore and install gate, the schema fence, then the
role (`swarm::role::shared_writes` for a shared database). `db::open` on a
node that may not write opens the shared database read-only and query-only
(reads work; every write fails; `migrate::migrate` skips its steps, the
schema comes with the clone); `db::admit` for a module with its own
connection returns `NotPrimary`. A pool opened writable checks the role at
every connection hand-out (`db::gated`) and sets `PRAGMA query_only` on a
role change, so the next write of a process admitted while primary fails at
once with SQLite's read-only error and a log line naming the reason (an
error from the hook would make the pool retry until its acquire timeout).
The swarm settings are read once per process and workspace; the stored
answer at every check. The WhatsApp package's `openGatedDb` asks the same
rule (`nucleus swarm writes <db>`: exit 0, 75 with the text, 2 for a name
not in the list) before it opens a database, only when `memory/swarm`
exists (the reporter creates it only with the swarm on); a missing binary
or a failed answer refuses. A refused open exits 75 with the text naming
the primary.

### The command refusal (ruling D-S4.1)

`swarm::shared::refuse_writing_command`, called in `nucleus/src/main.rs`
after the restore gate and the instance gate: on a node that may not write,
a command of a family that writes a shared database (`reminders`, `tasks`,
`work`, `intake`, `skills`, `agents`, `events`, `services`) is refused at
start with `NotPrimary` ("this node is a worker; the primary is <name>"),
except its reading subcommands (`reminders list|show|history`, `tasks
list|status|output`, `work list|show`, `intake show|latest`, `events list`,
`services show`, and any `<family> <noun> list|show|status|history`). One
function and one error type; package S4b replaced it with
`swarm::forward::at_start` (see "Package S4b: commands on a worker"). The
control jobs' commands (`reminders due`, `work tick`, `services check`) are
refused the same way on a worker until package S6 makes them exit 0.

### Tests

The rule over its cases (no answer; named and expired; nobody in the named
term; nobody in a later term; another node; a lower term; another node's
answer; another key; the other instance kind; a `named_term` that cannot
override a signed primary); every database kind on a worker and a primary
(read-only reads and failed writes on the shared one, a writable per-machine
one, `admit` refused with `NotPrimary`); a role change between two
transactions of one pool; back to primary; a registered store's own open
and migrate on a worker; the reporter's `named_term`; the swarm off with a
stored answer naming another node (everything writable); the command table;
the list covers every registered store and every WhatsApp database; the
WhatsApp open with no swarm folder, with no binary, with a worker and with a
writer.

### Changes for a live instance

With `[swarm] enabled = false`: none. Every open reads the swarm settings
once per process and workspace; with the swarm off the stored answer is never read.

## Package S5: the data clone

§2.4 "Normal time" and §2.5 "Each node keeps the file of its last completed
clone": the primary clones each shared database (package S4's list) to every
worker with `sqlite3_rsync`. Ruling D-S5.1 with fact F1: the byte stream
goes over a route of the node daemon, not SSH.

### The transport as built

- **The sender** (`nucleus swarm clone run`, job `swarm-clone`, resident,
  `roles = ["control", "node"]` as the reporter; generated templates). Every
  `[swarm] clone_every` (10 s), only while this node holds a permit: for each
  shared database whose file or log changed (size and modification time of
  both) and each worker (the nodes of the stored answer's list other than
  this one that `[nodes] peers` can reach), (1) a local copy with the tool
  into `memory/swarm/sent/<peer>/<db>` (the kept file), (2) a permit for the
  transfer's whole limit `[swarm] clone_timeout` (30 s), taken immediately
  before the transfer (a refused permit ends the cycle; a transfer that
  would outlast the permit is not started: the permit needs `limit +
  send_margin` of validity), (3) the push, killed at its limit, (4) the
  record in the per-machine `memory/swarm.db` (`clones`: peer, database,
  sent/received, time, term).
- **The tool's command line**: run in the kept file's folder as
  `sqlite3_rsync <db> peer:<db> --ssh nucleus-swarm-transport --exe
  sqlite3_rsync`, with `PATH=<ws>/memory/swarm/bin:/usr/bin:/bin`. The tool
  builds its remote command through `/bin/sh`; every word on it is from a
  closed set: the program name (found through `PATH`), the host word
  `peer`, the remote program word `sqlite3_rsync`, the database's name from
  the shared list (as origin and replica), the tool's own `-e none`,
  `--replica`, `2>/dev/null` and its retry's `PATH=` word. The peer's name
  and the term travel in the environment (`NUCLEUS_CLONE_PEER`,
  `NUCLEUS_CLONE_TERM`), never on that line. A test runs the real tool
  through this exact call with a stand-in transport and checks the words and
  that neither the peer's name nor a path is among them.
- **The transport program**: `memory/swarm/bin/nucleus-swarm-transport`, a
  two-line script the sender writes at start that runs this binary's
  `nucleus swarm transport "$@"`. It accepts only the push form `[-p N] -e
  none peer [PATH=…] sqlite3_rsync --replica <db> <db> [2>/dev/null]` with a
  shared database's name (`receive::transport_db`), finds the peer in
  `[nodes] peers`, opens `POST /v1/swarm/clone` with the signed node
  protocol (the peer's tailnet identity checked first, the instance kind in
  the signature and checked by the node), and carries its standard input
  and output over the connection until both close.
- **The route** (`node::server` `swarm_clone`): authenticated and signed as
  every route (the signer broker signs it for a shared database and no
  task: route `SwarmClone`; package S7 adds its refusal while this node is
  not primary). The body is `{db, term}`. The receiver's checks run before
  the connection is taken over; a refusal answers 403 with its text. Then
  the route answers `101 Switching Protocols` (`Upgrade:
  nucleus-swarm-clone`), starts `nucleus swarm receive <db> --sender
  <authenticated caller> --term <t>` with an argument list (no shell; the
  name from this node's own list; no path from the sender) and carries the
  bytes between the connection and its standard input and output, at most
  `[swarm] receive_timeout` (60 s). No SSH, no forced command, no new
  listener, no new tailnet rule: the daemon's own address and identity
  checks.
- **The receiver** (`nucleus swarm receive`): the checks again, then the
  pinned tool's replica side (`sqlite3_rsync --replica <db> <staging>`,
  argument list, its standard input and output the stream) into
  `memory/.swarm-staging-<db>` (the replica's own folder, so the rename is
  atomic), started from a copy of the current replica so only changed pages
  travel (a replica with log content is not copied: the clone sends it
  whole). After a completed sync: `wal_checkpoint(TRUNCATE)`, `journal_mode
  = DELETE` (one file to rename), `quick_check`, flush, rename over the
  replica, flush the folder, and the record in `memory/swarm.db`. Any
  failure (refused, interrupted, killed, the stream cut, a full disk, a file
  that fails the check) removes the staging file and leaves the replica byte
  for byte. The replica is a worker's kept file ("last completed clone …
  received"). Readers of the replica keep their open file across a rename.

### The pin

`[swarm] rsync_bin` (the canonical absolute path) and `rsync_sha256`,
checked when the sender or receiver starts and immediately before every
start of the tool (`work::tools::Pin::pinned`, `Pin::command`), on both
sides. Both sides need 3.50.0 or later: `sqlite3_rsync --version` prints the
check-in's date, which must be on or after 3.50.0's release date
(2025-05-29); an older tool or one without a date is refused
(`rsync-too-old`, `rsync-version-unknown`). Without a pin no clone is sent or
received (`rsync-not-pinned`).

### The receiver's refusals (the safety half)

`receive::check`, on the route and again in the receiver: the swarm off; a
database not in this node's shared list; this node holds a permit (a
primary's copy is never overwritten); no usable stored answer (missing,
unreadable, another signature, for another node); the sender is not the
primary the stored answer names (whatever its validity); the sender's term
is lower than the highest term this node has seen; a return check runs
(`receive::return_check_running`, package S10's hook, false until then).
Approvals key and the stores it protects stay per machine (ruling D-S5.3:
per machine in S4's list, never cloned).

### At promotion (for package S7)

`clone::copy_base` copies every replica to `memory/swarm/base/<db>` (the
file this node took over with); S7 stops the receiver and calls it.

### The state under `memory/` that is not a database (ruling D-S5.2)

As the plan recommends; S5 builds none of it (the operator configures the
file-sync tool):

| Item | What happens |
|---|---|
| `messaging/whatsapp/auth/` (credentials, device and bot ownership locks, weekly schedule and unlink marker) | per machine; never cloned or synced; link each node separately |
| `memory/outbound-staging/` (media of queued messages) | synced by the file-sync tool; a queued media message can fail if the file arrives after its row |
| `memory/documents/` (files `documents.db` names) | synced by the file-sync tool |
| `memory/diaries/` | accepted as lost at a takeover (also in transcripts) |
| `memory/logs/tasks/` | accepted as lost at a takeover (the task rows keep the outcome) |
| `memory/vault_history.git` | stays with the vault-sync resolver's node (ruling D-S7.2) |
| `memory/agent-workdirs/`, `memory/work-locks/`, `memory/tasks-stopped-by-install/` | per machine; recreated or transient |
| `memory/tier2` (when `NUCLEUS_TIER2_DIR` points there) | the file-sync tool, as the Claude memory folder today |
| `memory/swarm/` (answer, promise, beats, sent, base, bin) and the move's `LOCAL_FILES`/`LOCAL_DIRS` | per machine, never cloned |

### Operator step: install and pin the tool (each machine)

From the official source archive (or the official tools archive for the
platform), version 3.50.0 or later. The one used for the tests: download
`https://sqlite.org/2026/sqlite-src-3540100.zip`, check its SHA3-256
(`openssl dgst -sha3-256`) against the download page
(`877c6f4996ce7adb368686bce21638de9e3d91534832ad3d9d119037d1bc22ad`;
SHA-256 `387e7f6cad4797b17848c07d453dc6606917bb356a6cfe5a3abafd38c240c71b`),
unpack, `<src>/configure` in an empty folder, `make sqlite3_rsync`; install
the binary root-owned where the workspace user cannot write it (for example
`/usr/local/lib/nucleus-tools/sqlite3_rsync`); `shasum -a 256` it; set
`[swarm] rsync_bin` and `rsync_sha256` in `nucleus.toml` (a binary built by
another compiler has another hash: pin the hash of the file installed on
that machine). `nucleus swarm clone status` shows the pin.

### Tests, and what is left for the test swarm

On this machine: the transport's closed word form (every refused form); the
receiver's refusals (each case, a promotion between two transfers, a lower
term after a takeover); the route through the signed client with a test
daemon (a refused request starts nothing and returns the reason; an
accepted one takes over the connection and carries 200 KB both ways; the
sender seen is the authenticated caller); the staging (20 cuts at
pseudo-random points, a full disk, a truncated file reported as complete:
the replica is unchanged byte for byte; a completed clone is one file in
rollback-journal mode); the sender (changed databases sent with the permit's
term and the kept file equal to what was sent; unchanged ones skipped; a
database that appears later; a per-machine database never sent; the permit
covers the whole limit; a sender that loses its permit mid-cycle sends
nothing more); the pin (not pinned, wrong hash, not canonical, changed after
pinning) and the version (too old). With the real tool pinned for the tests
(`NUCLEUS_TEST_SQLITE3_RSYNC`, built as above in a scratch folder): the
replica side killed at ten points leaves the replica byte for byte and a
full run gives the origin's rows; the sender's real call through a stand-in
transport passes only the closed words and completes. Without the tool both
are skipped with a message.

Left for the test swarm (two machines): the whole chain over the real daemon
on two tailnet addresses (the tool, the transport program, the route, the
receiver process); the acceptance items (1) a reminder added on the Linux
primary appears on the Mac within two clone intervals, (2) `kill -9` of the
sender at random points ten times, (3) a Mac promoted while the Linux node
keeps its private network: no clone changes a Mac database afterwards, (4)
the cycle time on a copy of the live databases. Steps: install and pin the
tool on both test instances; set `[nodes] peers`/`callers` both ways and
`[swarm]` on both; start `swarm-report`, `swarm-clone` and `node` on both;
then run (1)–(4) and record the times here.

### Changes for a live instance

With `[swarm] enabled = false`: none. The new job `swarm-clone` is installed
on every role and stays idle; `memory/swarm.db` is created only by a clone.

## Package S4b: commands on a worker

Ruling D-S4.1 gives S4b one line; the coordinator's brief of this package
is its specification. After the live move the operator's terminal and
coding sessions run on a machine that is a worker, and CLAUDE.md tells his
sessions to run `nucleus reminders add`, `tasks start`, `work …`, `intake
--words` and `skills suggestions …` directly. S4 refused all of them there.

### What runs where

`core/src/swarm/forward.rs` `TABLE` lists every subcommand of every family
that writes a shared database, each with one class. A test in the nucleus
crate (`forward_table_tests`, which has every family's parser) walks each
family's command tree and fails on a subcommand that is not listed or a
listed one that does not exist; a core test does the same for the core
families.

| Family | Forwarded to the primary | Local, on the replica | Refused on a worker (reason) |
|---|---|---|---|
| reminders | add, set-condition, set-fallback-cmd, set-title, cancel, pause, resume | list, show, history | authorize (records commands under this machine's approvals key after a confirmation typed on its terminal); due (control job, S6) |
| tasks | start, cancel | list, status, output | sweep (checks the control plane's own task processes; control job, S6); run (internal) |
| work | start, reply, approve-plan, cancel, retry, release | list, show | tick (control job, S6); interpret-latest (reads the WhatsApp DM chat session's current turn, which runs only on the primary) |
| intake | `--words` | show, latest | — |
| skills | suggest, revert, suggestions accept, reject, edit | suggestions list, show | — |
| agents | knowledge accept, reject, edit, suggest; auto on, off; review decide | list, knowledge list, show, auto list, track-record, review list, trust list | knowledge draft, size-review (a checkout of this machine); reviews, auto run, auto digest, review run (control jobs, S6); trust knowledge, registry, reviewer (record the SHA-256 of a file on the machine that runs the agents) |
| events | emit | list | — |
| services | — | show | check (control job, S6) |

A reading subcommand prints one code-owned line on standard error, then
runs as usual: "nucleus: this node is a worker; <db> here is a replica of
the primary <name>: its last clone completed at <local time>" (or "no clone
of it has completed yet"), from the worker's own `memory/swarm.db`.

### The request

`Request` (signed JSON): a random id (32 hex), the `Command` (a closed enum,
one value per forwarded subcommand), the argument words after the
subcommand (never a command line), standard input as text when an argument
is `-`, the stated caller, and the highest term the worker has seen.
Arguments are parsed on the worker by the family's own parser (the clap
tree), checked by `forward::check`, and parsed and checked again on the
primary before the command's own parser runs a third time. The check
refuses: `--workspace-root` and `--brief-file` (a folder or file of the
calling machine), `--file`/`--edits` with a path (give `-` and the content
on standard input), an option before the subcommand, a chat role, more than
one argument reading standard input, and (see below) a session setting a
reminder command. Bounds: 64 arguments of 16 KiB, standard input 160 KiB
(the daemon's body limit is 256 KiB); each command keeps its own limits.

### The caller: kind and scope

The worker decides the caller with `caller::detect` (the process tree, as
for every command) and states it (`ForwardedCaller`: role, in-session, hop,
agent; `Unknown` is never forwarded). On the primary the daemon starts
`nucleus swarm-forwarded` with `NUCLEUS_SESSION=forwarded` and
`NUCLEUS_FORWARDED_CALLER` (the request id, a one-time token, the
statement) in its start environment and the job on standard input; that
process checks the job and runs `nucleus <family> <path…> <args…>` as an
argument list. In the command, `caller::caller_for` sees the forwarded
ancestor and returns exactly the statement with `forwarded_from = <node>`
(the new caller kind), never the daemon's own process tree (a daemon
started from a terminal is not the operator for what it runs). The
statement counts only while `memory/swarm.db` holds its request as running
with that token's hash, as a chat scope counts only while whatsapp.db holds
its token; otherwise the caller is unknown. The command's own environment
can only restrict (`NUCLEUS_TASK_WORKER` makes it a worker task).

So every existing check of the command applies the primary's rules to the
stated kind and scope: a worker task's `tasks start` is refused by the
tasks CLI there, an operator session's `intake --words` is refused by
intake's terminal-only rule, another Nucleus session's `work cancel` by the
work CLI. The primary grants no more than the request states and no more
than its own rule allows. The kinds that exist on a worker: the operator's
terminal and his own coding sessions, task workers the node daemon runs,
other Nucleus sessions of that machine, and detached processes (its jobs).
No WhatsApp chat session runs on a worker (the bot is a control job), so a
chat role is refused on both sides.

One extra rule: a reminder condition or fallback command set by a session
waits for an ADR-040 approval on the session's own machine (the request is
routed through that machine's process tree), so from a worker only the
operator's terminal sets one (`reminders add --condition|--fallback-cmd`,
`set-condition`, `set-fallback-cmd`); it records at once, as on the
primary.

### On the primary: the route

`POST /v1/swarm/forward` on the node daemon: the signed node protocol, the
instance-kind rule, the in-flight and body limits of every route. The
signer broker signs it with no task when the body is a bounded request
stating its own node. `swarm::forward::serve` refuses, in order: `[swarm]`
off (403 `swarm-off`); a request out of bounds, stating another node than
the authenticated sender, or with a chat role (403); this node may not
write the shared databases by S4's rule (409 `not-primary primary=<name the
answer names>`); the worker has seen a newer term than this node (409); no
permit for `forward_timeout` (409, `primary=-`). A worker that gets a 409
naming another node retries there once.

### Exactly once

Every request carries a random id. `memory/swarm.db` table `forwarded`
(migration 2) records id, sender, a hash of the request, the token's hash,
running/done and the outcome; `INSERT … ON CONFLICT DO NOTHING` decides the
first. A repeated id from the same sender for the same request gets the
stored outcome (`repeated: true`) without a second run; while it runs, or
when a run ended without an outcome, the answer is 409 `in-progress` and it
is not run again; the same id for another request is refused. Rows are kept
for `[swarm] forward_keep` (default 24 h, at least ten times
`forward_timeout`, default 60 s). The worker sends a request that got no
answer once more with the same id, so a lost answer does not add a second
reminder or start a second task. The record is per machine: after a change
of primary a retry reaches a node without the row (the command's effects,
in the shared databases, reach it with the next clone).

### Nothing is queued

With no usable answer naming a primary, a primary that is not in `[nodes]
peers`, or one that does not answer, the command fails with a named error
(`forward-no-primary`, `forward-unreachable`, `forward-not-primary`,
`forward-in-progress`, `forward-refused`) and runs nowhere. A queued
operator command that ran minutes later, after he had done the same another
way, would act twice. A forwarded command's own process is never forwarded
again.

### Output

The command's standard output and standard error, each up to 64 KiB (cut
with a code-owned note), and its exit status, as text. The worker prints
them and exits with that status; it parses nothing else.

### The residual (trust)

A worker that is compromised can sign requests for every forwarded command
with the operator's kind (its signing key, through its broker, states any
caller): reminders add/set-condition/set-fallback-cmd/set-title/cancel/
pause/resume, tasks start/cancel, work start/reply/approve-plan/cancel/
retry/release, intake `--words`, skills suggest/revert/suggestions
accept/reject/edit, agents knowledge accept/reject/edit/suggest, auto
on/off, review decide, events emit. Before the move this machine (the Mac)
is the primary: everything it runs there today (these commands as the
operator's terminal, every other command, the databases themselves) is
already in reach of a compromised Mac. After the move it is in reach of
these listed commands on the primary, not of the refused ones, the control
jobs, the primary's files or its approvals key. A reminder condition from a
forwarded terminal statement runs on the primary without an approval: the
largest single item of the list.

### Tests

Core (`swarm::tests::s4b`, a test daemon `homelab` and the worker `mac`'s
signed client on localhost, a recording runner): one run per id and the
stored outcome for a repeated id, the token valid only while it runs, the
same id for another request refused; the stated caller cannot be raised
(another node, a chat role, a bad id refused before anything runs; a worker
task's statement reaches the runner as a worker task); the forwarded
process's caller in the process (the statement with `forwarded_from`; a
forged token or no statement: unknown); the primary changed between the
answer and the request (a newer term; an answer naming another node: the
retry at that node); an unreachable primary; `[swarm]` off on both sides;
what a worker refuses before sending; the table against the core parsers.
The nucleus crate (`tests/forward_it.rs`, the real binary): one command of
every forwarded family through `serve` → `nucleus swarm-forwarded` →
`nucleus <family> …` under the stated caller detected from the real
process tree: reminders add (and the repeated id), a session's condition
refused, events emit with the body on standard input, tasks start as a
worker task (refused by the tasks CLI), work cancel as another session
(refused by the work CLI), intake from an operator session (refused by
intake), skills and agents decisions answered by their own code, and a job
the primary's parser refuses. Every test has a time limit.

### Changes for a live instance

With `[swarm] enabled = false`: none (no node is a worker; `at_start`
returns at once). With it on: the two new settings `forward_timeout` and
`forward_keep` (defaults in `nucleus.toml.example`), `memory/swarm.db`
migration 2 on the primary, and the node daemon must run on the primary
(it does for ADR-047). No job, no template and no new listener.

## Package S14, first part: the fault proxy

Only the fault proxy and the first scenarios now; the other scenarios come
with the packages they need (the role switch, WhatsApp, the return of a
node), the runbook last.

### The tool

`tools/swarm-test/fault-proxy`: its own small crate (`swarm-fault-proxy`,
library plus the `fault-proxy` binary), a member of the workspace and never
a dependency of `nucleus`. A test tool carries no product code, and the
product binary carries no fault injection; a separate crate also keeps its
dependencies (tokio, toml) apart from the scenarios' (core, the decider).

`fault-proxy --listen 127.0.0.1:<port> --upstream <addr>:<port> --control
<folder> (--workspace <root> | --unit-test)`. It listens on a loopback
address only (a non-loopback `--listen` is refused) and forwards each
connection to the upstream (the decider; later a fake WhatsApp endpoint or
the peer's node daemon). It refuses to start unless the workspace's
`nucleus.toml` has `[instance] test = true`, or `--unit-test` is given.
After binding it writes the port to `<folder>/fault-proxy.port`.

The control is one file in the test's own folder, `fault-proxy.mode` (one
line, written whole through a rename; absent: `pass`; unreadable: `drop`),
read every 20 ms and applied to every chunk of every connection, open or
new:

| Line | Effect |
|---|---|
| `pass` | bytes go both ways |
| `drop` | bytes are read and discarded both ways; a new connection is held without an upstream connection, so the client ends at its own time limit (a removed network) |
| `delay <ms>` | each chunk is forwarded after `<ms>` |
| `one-way up` / `one-way down` | only the client→upstream (`up`) or upstream→client (`down`) bytes go |
| `cut-after <bytes>` | a connection forwards that many bytes in total and is then closed on both sides (an addition to the plan's four commands: a transfer cut at a chosen byte) |

### The first scenarios (`tests/scenarios.rs`)

Real decider (test kind, in-process, validity 4 s, grace 1 s, takeover
after 6 s), two nodes' real reporters (send margin 1 s, request time limit
1 s), each reaching the decider through its own proxy; every test has a
time limit.

- The decider unreachable from one node (`drop` on node-a's proxy): every
  round of node-a fails; node-a has no permit once 4 s have passed since its
  last answer (refusal `Expired`); node-b's rounds all succeed, its permit
  follows its answer at each round, and it is named in term 2 after the
  takeover time. With `pass` again node-a stores the answer naming node-b.
- The decider unreachable from all (`drop` on node-a's proxy, `one-way up`
  on node-b's: its reports arrive, the answers do not come back): the
  primary keeps its permit while its validity lasts and has none after;
  node-b never has one and stores no answer.
- A clone transfer cut by the proxy at random byte offsets (`cut-after`,
  three fixed and seven random offsets, the seed printed; a fresh listener
  and proxy per attempt): every cut run of `swarm::receive::receive` ends
  within 10 s and the replica is the complete older state or the complete
  new state, never a mix; no staging file is left; a run with `pass` gives
  the origin's rows. With `NUCLEUS_TEST_SQLITE3_RSYNC` the transfer is the
  real `sqlite3_rsync` (the origin's transport script connects to the
  proxy with `nc`, the replica side serves the connection); without it the
  origin file's bytes are streamed through the proxy with their length
  first, and every cut run fails with the older state kept.

What the scenario found in S5:

- `receive::pump` called `shutdown` on the child's standard input, which
  for a pipe only flushes; the pipe closed only when `pump` returned, so
  after a cut connection the replica side waited for more input until the
  receiver's time limit (60 s on the daemon). `pump` now drops the writer
  when the connection ends (test `pump_tests`); the cut runs end in under
  100 ms.
- The real tool's replica side exits with status 0 when its input ends
  early (at a cut after 0 bytes and at every cut offset tried): the replica
  stays the older state, but `receive` returns success, so the cut transfer
  counts as a completed clone. For the fix round of S4 and S5: a receive
  counts as completed only when the sender confirms it.

## Packages S4 and S5, fix round

The one review of S4 and S5 (5 high, 4 medium, 6 low findings, four
mutations not caught) and the clone scenario of the fault proxy. Every
finding was confirmed against the code; all are fixed.

**Who may write and who may be overwritten, after the fixes.** A node
writes the shared databases only while the decider's last stored answer
(signature checked, for this node, of the highest term it has seen) names
it, or names nobody in a term in which it was named; it is overwritten by a
clone only while it holds no permit, is not returning, its stored answer
names the sender and the sender's term is the highest it has seen, checked
again under the role lock immediately before the rename.

### The role lock

`memory/swarm/role.lock`, an exclusive `flock` (`swarm::state::role_lock`).
Taken by:

- storing a decider answer (`swarm::state::store_answer`, the reporter's
  only way to store one; an answer that names this node is the promotion),
  which in the same step enters "returning" and writes the role file
  `memory/swarm/writes.json`;
- the first write open of a shared database in a term
  (`swarm::state::admit_write`, called by `db::admit_as`), which records the
  durable mark "wrote as primary in term t" in `memory/swarm/wrote.json`
  after checking S4's rule again under the lock;
- the receiver's final step (`swarm::receive::install`);
- clearing "returning" (`nucleus swarm discard-local`, test instances only;
  package S10's completed return later).

### High and medium findings

| Finding | Fix | Test (fails without the fix) |
|---|---|---|
| H1 | A node with a write mark that stores an answer that does not let it write is "returning": `memory/swarm/returning.json` is written before the answer, under the role lock. Its receiver refuses every clone (`Refusal::Returning`; an unreadable state refuses too). `nucleus swarm status` shows "returning: local changes not yet compared". Only S10 clears it; until then `nucleus swarm discard-local` clears it on a test instance and is refused on a live one ("discard-refused"). The S5 test that asserted the opposite now states that a node with no write mark is not returning. | `swarm::tests::fix_round::h1_the_review_timeline`, `h1_a_node_never_primary_is_not_returning`, `h1_a_crash_between_the_mark_and_the_answer`, `swarm::receive::tests::a_returning_node_refuses_every_clone` |
| H2 | The final step opens the old replica, folds its log into it (`wal_checkpoint(TRUNCATE)`), switches it to `journal_mode = DELETE`, holds it with `BEGIN EXCLUSIVE`, removes the empty `-wal` and the `-shm`, refuses when a `-wal` with content remains, and only then renames. The new file is installed in rollback-journal mode (no `-wal`); S4's read-only open is `SQLITE_OPEN_READONLY` (`db::connect_read_only`), which cannot create a `-wal` or `-shm`. | `swarm::receive::tests::a_stop_at_every_step_leaves_the_old_or_the_new_state` (a stale non-empty `-wal` planted, a stop at each of five steps; the mutation "skip the log handling" fails it) |
| H3 | The final step takes the role lock and checks again: the restore gate, every refusal of `check` (no permit, not returning, the answer names the sender, the term is the highest), and the receive's time limit on the sleep-counting clock. A promotion stores its answer under the same lock, so a rename and a promotion cannot interleave. `receive_timeout + send_margin <= clone_timeout` is enforced at load (default `receive_timeout` now 25 s). | `swarm::receive::tests::the_final_step_checks_again_under_the_role_lock` (fake clock; an answer stored between the transfer and the rename) |
| H4 | The WhatsApp package: every write (each run of a writing prepared statement, each writing `exec`) asks one function, `sharedWriteRefusal` (`restore_gate.ts`, `guardWrites` applied by `openGatedDb`), which reads the role file written in the same locked step as the answer. **Bound: a write relies on a role read at most 1 s earlier** (`ROLE_STALE_MS`). The Rust side: a pool connection is made query-only at its next hand-out; **the write window after a role change is the time a process holds one connection** (one statement or one transaction for every holder in Nucleus's code; a connection held longer writes until it is returned). | `restore_gate.test.ts` "every write to a shared database checks the role, with a bound of one second"; `swarm::tests::fix_round::h4_a_held_connection_writes_until_it_is_returned` |
| H5 | One receive per database at a time (`memory/swarm/staging/<db>.lock`, a non-blocking `flock` held for the whole receive; a second one is refused with "receive-busy"), and a staging file unique per transfer (`<db>.recv-<random>`, created with `O_EXCL`). | `swarm::receive::tests::a_second_receive_of_one_database_is_refused` |
| M1 | The sender copies into a candidate (`memory/swarm/sent/<peer>/candidate/<db>`) and renames it to the kept file only after the transfer completed; a refused permit or a failed transfer leaves the kept file. | `swarm::clone::tests::the_kept_file_changes_only_after_a_completed_transfer` |
| M2 | The sender records the candidate's content hash in `memory/swarm.db` (`candidates`, migration 3) before the transfer; the clone request carries it; the signer broker signs `SwarmClone` only for a recorded candidate whose file still has that hash (`SqliteLedger::clone_candidate`). The transport refuses a session, a worker task and a turn that read an agent message (`transport_caller_allowed`, from the process tree; ADR-033: not isolation) and runs only with a permit. The receiver installs only a file with that hash. | `node::signer::tests::a_clone_request_only_for_a_recorded_candidate`, `cmd::swarm::transport_tests::the_transport_refuses_sessions_workers_and_agent_turns` |
| M3 | Staging and lock files are under `memory/swarm/staging/`, inside `memory/swarm`, which the sandbox denies for writing to every session kind (`sandbox::mod`'s deny list, `crate::swarm::SWARM_DIR`). The folders are opened one component at a time with `O_NOFOLLOW` (`receive::secure_dir`); the staging file, the lock and the copy of the replica are opened relative to those descriptors; the rename is `renameat`. A link in place of the folder or the replica is refused. Candidate folders are opened the same way. | `swarm::receive::tests::links_in_the_staging_folder_or_the_replica_are_refused` |
| M4 | On a node that may not write the shared databases a rollback restores only per-machine stores (`generations::rollback::left_to_clone`); the shared ones come from the next clone. The receiver checks the restore gate at its start and again in the final locked step. | `generations::rollback::left_to_clone_tests`, `swarm::receive::tests::the_final_step_checks_again_under_the_role_lock` |

**The content hash.** `receive::content_sha256`: SHA-256 of the file with
the header fields that a copy changes zeroed (the change counter, bytes
24–27; the version-valid-for number, 92–95; the version of the last writing
library, 96–99). `sqlite3_rsync` makes the replica equal to the origin in
every other byte (checked with the real tool over its own protocol in
`clone::tests::the_real_tool_passes_only_closed_words_to_the_transport`).
This also closes the case the fault proxy found: the real tool's replica
side ends with status 0 when its input ends early, and the cut transfer is
now refused ("clone-incomplete").

### Low findings

- L1: the tool runs in its own process group and the whole group is killed
  at the limit; the transport has the transfer's limit itself.
- L2: stated above (H4, the Rust side), with its test.
- L3: the fingerprint includes the file's header and the log's header.
- L4: `memory/swarm.db` and its journal files are on the sandbox's deny list.
- L5: with no `[swarm]` table that turns the switch on, settings that
  cannot be parsed leave every database writable (`role::swarm_switch_on`);
  a broken header that names the table counts as on.
- L6, the four mutations: the hash check before the tool starts
  (`the_tool_is_pinned_and_its_version_checked`, a changed binary with a
  valid date), the log handling (H2's test), the migration skip on a
  query-only pool (`fix_round::c_the_migration_skip_on_a_worker`), the
  restore gate in the receiver (H3/M4's test).

Mutations applied after the fixes: removing H1's refusal, H2's log handling,
H3's check in the final step and H5's lock each make their tests fail.

### Changes for a live instance

With `[swarm] enabled = false`: none. With it on: `receive_timeout` must
satisfy `receive_timeout + send_margin <= clone_timeout` (new default 25 s);
`memory/swarm.db` migration 3; new files under `memory/swarm/` (`role.lock`,
`wrote.json`, `returning.json`, `writes.json`, `staging/`); the clone
request and `nucleus swarm receive` carry the content hash, so both nodes
need this build.

## The join of S4, S4b, S5, the fault proxy and their fix round with the main branch

Branch `luifon/swarm-s6`, from the main branch at its C6 fix round; the
five commits cherry-picked in order, then one commit for the join.

### Which function each call site uses

There are two readings of the stored answer, each in one function:
`gate::evaluate` (the validity-based one, inside every permit: `gate::permit`,
`gate::permit_with`, `gate::control_permit`; it reads the promise of S2b and
gives the outage permit) and `role::verified` (the validity-independent one:
signature, this node, the highest term). No other code opens the answer.

| Call site | Function |
|---|---|
| S4's rule: `db::admit_as`, the pool hook, `swarm::forward` (worker side), `nucleus swarm writes`, the role file, the rollback's `left_to_clone` | `role::shared_writes` → `role::writes_with_stored` → `role::verified` (independent of validity on purpose) |
| The write mark (`state::admit_write`), the returning state and the role file (`state::store_answer`, `write_writes`) | `role::writes_with_stored` / `role::verified` |
| The clone receiver's "this node holds a permit" (`receive::check`) | `gate::permit_with` (reads the promise; a node on the outage path holds a permit and refuses clones) |
| The receiver's "names the sender, highest term" (`receive::check`) | `role::verified` |
| The clone sender (`clone::LivePermit`) and the transport | `gate::permit` (`CloneTransfer`) |
| The sender's peer list (`clone::workers`) | `role::verified` (the answer's node list) |
| S4b's route on the primary (`forward::serve`) | `role::shared_writes_with` (S4's rule) and `gate::permit_with` (`ForwardedCommand`) |
| The decider status display | `gate::role_for_display` (the main branch's) |

`role::role` and `role::is_primary` are gone (the main branch removed them);
nothing of S4–S5 used them after the join.

### One lock

`memory/swarm/role.lock` (`state::role_lock`) is held by every writer of
the swarm's state: the answer (`state::store_answer`, the reporter's only
path, including the promotion and entering "returning"), the promise of S2b
(`promise::store`), the outage path's state (`outage::save`), the write mark
(`state::admit_write`), the returning state's clearing (`discard-local`)
and the receiver's final step. No holder takes it twice (each takes it for
one step and releases it).

### The stores the join brings

| Store | Kind | Reason |
|---|---|---|
| `memory/models.db` | shared | the table of models (C6): written by the daily `models check` control job and the recommendation channel of a reminder fire on the primary, read by the dashboard |
| `memory/usage.db` | per machine | built by `usage refresh` from this machine's own session transcripts and logs; its limit readings are about the account, but each is written on the machine where the session ran, and a shared copy would be read-only on a worker and lose the readings of its sessions. The usage guard on the primary reads the primary's readings (its own sessions'); a worker's readings stay on the worker |
| `memory/skill_learner.db` (migrations 12–15 of C8/C4/C5) | shared | the suggestions, the knowledge reviews and the skill-use record are decided on the primary |
| `memory/swarm/*` (answer, promise, outage, reporter, beats, role.lock, wrote, returning, writes, staging, sent, base, bin) | per machine, not databases | this node's own takeover state; in the sandbox's deny list |
| the decider's state and key files | not in a workspace | on the decider's machine only |

### S4b and the main branch's commands

Added to the table: `models show|fallback|record|due|recommendation show`
local; `models recommendation dismiss` and `agents knowledge accept-auto`
forwarded; `agents auto on|off` removed (the main branch removed them); `models check` refused
(the `models-check` control job); `skills uses` local; `skills record-use`
refused (the skill-use hook runs in every tool call of a session; a worker
does not record its sessions' skill use until a later package decides it).
`usage` (including `usage limits --forget-period`) and `swarm` write only
per-machine state and are not families; `intake latest` and `services`
were already in the table. The tests that walk every family's command tree
pass. The dashboard's operator gate concerns the dashboard's own routes; the
routes of S4b and S5 are node daemon routes and do not change.

## Package S6: the role switch for jobs and commands

Ruling D-S6.1: every control job is installed and started on every node
and exits at once (or idles) on a worker; the role switch does not load or
unload jobs. S6 depends on S3 (the send gate at every outward call site),
which this branch does not have: everything of S6 that does not need S3's
call sites is here; the per-unit checks are listed below for the join with
S3.

### The key and the generated list

`tools/jobs.toml`: every job has `swarm = "control" | "every-node"`; the
generator (`chores/deploy/src/units.rs`) refuses a job without it, an
unknown kind, and a control job that starts, runs and ends without running
`{bin} <command>` directly (the gate is at the start of that command). Every
template carries a `nucleus-swarm:` line. `nucleus deploy units write`
generates `core/src/swarm/control_jobs.rs` (`CONTROL_JOB_COMMANDS`, the
command words of every control job that is not `keep_alive`); the existing
drift test (`units check`) covers it. The `roles` key stays until S8.

| Job | Kind | Reason |
|---|---|---|
| discord | control | the Discord bot writes discord.db and sends; resident: stopped and started by package S7 |
| whatsapp | control | the WhatsApp bot (one connected device, the primary's, §2.6); resident: S7 |
| nucleus-dashboard | every-node | D-S7.1's recommendation: the dashboard runs on every node, read-only on a worker with a link to the primary (S7) |
| reminders-tick | control | delivers reminders and writes reminders.db |
| work-tick | control | intake and the work pipeline (work.db, GitHub) |
| services-check | control | the service watch writes services.db and files alerts |
| distiller | control | writes the diary, the vault and T2 memory once per day |
| skill-gap-learner | control | writes skill_learner.db (suggestions) |
| gmail-metabolism | control | acts on mail |
| news-fetcher | control | writes news.db and sends the digest |
| vault-check | control | writes vault_check.db and sends its notice |
| models-check | control | writes models.db (shared) |
| backup | every-node | each machine backs up its own state |
| bot-restart | every-node | restarts this machine's bot processes, whose role S7 governs; a shell job, no gate |
| generations-supervisor | every-node | each machine's own install window (must not change) |
| vault-sync | every-node | each machine's copy of the vault |
| swarm-report | every-node | each node reports about itself |
| swarm-clone | every-node | idles without a permit (S5) |
| node | every-node | the node daemon serves the promise, clone and forward routes on every node |

### The role gate

`swarm::role::control_job_gate`, called in `nucleus/src/main.rs` after the
restore gate and before the instance gate: for a command whose words start
with a control job's words (`role::control_job_command`), it takes
`gate::control_permit` (the answer's validity and the promise of S2b); with
no permit the command prints one line, `worker: not run (<job words>):
<refusal>`, and exits 0 before it opens anything. With `[swarm]` off
`control_permit` gives the permit without a deadline and nothing changes. The
gate applies to commands that start, run and end; the resident processes
(the bots, the dashboard, the reporter, the clone sender) are package S7's.

### The install scripts

`tools/launchd/install.sh` and `tools/systemd/install.sh` ask `nucleus swarm
enabled` (new; exit 0 on, 1 off, 2 settings unreadable). With the swarm on
every job of every node of the list is installed and started whatever
`NUCLEUS_MACHINE_ROLE` says, and the move records' standby path
(`control_state`) is not read; off or unreadable: as before. C1's install
order and `Services::writers` are not changed: an install stops and starts
every writer job, and on a worker the started control jobs then exit at
once.

### What waits for S3

"Interval and calendar control jobs check the permit again before each unit
of work, through S3's call sites." The units of work that need that check,
for the main builder to verify when it takes this branch in:

- `reminders due`: each reminder's delivery (each channel send, each
  skill-fire session start, each condition watcher run, each fallback
  command).
- `work tick`: each run's step (each lead turn, each builder start, the
  reviewer, the push, the PR creation, the issue comment, each PR state
  read) and each intake interpretation.
- `services check`: each probe's alert and each alert event it files.
- `distiller`: each session's distillation and each vault or memory write.
- `skill-gap-learner learn`: each review session and each suggestion filed.
- `gmail-metabolism`: each mail action (move, label, delete, send).
- `news-fetcher`: each source fetch round and the digest's delivery.
- `vault-check --scheduled`: the notice's send.
- `models check`: each provider list read and the notice.

### Tests

- `swarm::tests::s6`: the generated list's words match only the job's
  commands; the gate is inert with `[swarm]` off, gives the line on a
  worker and with no answer, and lets the primary run.
- `deploy::units::tests::the_swarm_key_is_required_and_the_control_list_is_generated`
  (the refusals, the list equals the manifest); the drift test; the golden
  node templates updated for the new line.
- `nucleus/tests/s6_it.rs` (the real binary): a control command on a worker
  workspace exits 0 with the line and leaves every database file byte for
  byte, and runs on the primary workspace; an install's stop and start of
  every job through a fake service layer ends with every job started, every
  control job's line, and nothing written; with the test decider (validity
  8 s) and the fault proxy cutting node-a off, after node-b is named the
  next run acts on node-b and not on node-a, which writes nothing.
- `tools/tests/test-deploy-scripts.sh`: the swarm on (role node gets every
  job and the control state is not read; a standby machine loads every job)
  and off (the role filter as before).

### For the test swarm (two machines)

On the Mac test instance as worker: every control job is loaded
(`launchctl print`), each run logs "worker: not run" and exits 0; on the
Linux node as primary they run; switch the primary through the test decider:
within one interval plus the validity, the reminders tick acts on the new
primary and not on the old.

### Changes for a live instance

With `[swarm] enabled = false`: none (the gate gives the permit, the install
scripts filter by role as before; the templates gain one comment line). With
it on: every job is installed on every node at the next install.

## Package S4b, fix round

The one review of S4b, the fault proxy and the S4/S5 fix round (2 high, 5
medium, 7 low; one of eight mutations not caught). Every finding was
confirmed against the code; all are fixed.

### The record of a forwarded request (F1, F6)

The request id is written in the same shared database and the same
transaction as the command's effect. The daemon starts the forwarded
command with `NUCLEUS_FORWARD_ID` and `NUCLEUS_FORWARD_COMMAND` in its
environment; every writable connection that process opens to a shared
database (`db::gated`, after the role check) creates the table
`swarm_forwarded_requests (id, command, at_wall, outcome)` if it is missing
and a temporary trigger per table and operation that inserts the id with
each write. The id therefore exists exactly where the effect exists: on the
primary that ran it and, after the clone, on every node; a command that
wrote nothing leaves no record. After the run the daemon stores the outcome
on those rows and removes rows older than `forward_keep`.

| Family | Where the id is stored |
|---|---|
| reminders | `reminders.db` (the reminder's row; a condition recorded in the per-machine `reminder-commands.db` stays on the machine that ran it) |
| tasks | `tasks.db` (the task's row; the worker process starts after the commit) |
| work, events | `work.db` |
| intake | `intake.db` |
| skills, agents | `skill_learner.db` (accept, revert and the knowledge decisions also write files) |
| models | `models.db` |

On a request the primary first answers "in-progress" when the same id runs
in its daemon now (an in-process set, nothing stored); then, when the id is
recorded in one of its shared databases, it answers with the stored outcome
(or, when the daemon stopped between the effect and the outcome, that the
request ran earlier and its output was not kept); otherwise it runs it. The
run is a task of its own: a closed connection does not stop it, and its
outcome is stored whether or not the caller still waits. The runner is
started in its own process group and the group is killed at the limit.

Commands whose effect is not one transaction in one store: `tasks start`
(the row, then the worker process; a row whose worker never started is
marked interrupted by the sweep after 3 minutes and reported, and a resend
finds the row and starts nothing), `skills suggestions accept`, `skills
revert`, `agents knowledge accept|edit|accept-auto` (the row, then the
files; a resend finds the row), `reminders add --condition` (the condition
in the per-machine store).

A takeover between the effect and the answer leaves two states: the new
primary has the row (through the clone) and answers from it, or it does not
and runs the command. **For package S10:** two rows with the same request
id in `swarm_forwarded_requests` are one request: keep one (the id is the
table's key in every shared database).

### The rest of the findings

| Finding | Fix | Test (fails without the fix) |
|---|---|---|
| F1 | the record beside the effect (above) | `swarm::tests::s4b::the_new_primary_answers_from_the_cloned_row`; `nucleus/tests/forward_it.rs` (the id beside the reminder; a second primary with a copy answers from it, still one reminder) |
| F2 | the receiver signs a receipt with its reporter key (`swarm_proto::wire::CloneReceipt`: database, content hash, term, installed or the refusal) and keeps it in `memory/swarm.db` (`receipts`, migration 4); the sender reads it over the signed route `POST /v1/swarm/clone/receipt` after the tool exits 0 and renames its candidate only on an installed receipt for that hash, signed with the peer's key from the decider's list | `swarm::clone::tests::a_refusal_after_the_tool_leaves_the_kept_file`, `swarm::receive::tests::the_sender_accepts_only_an_installed_signed_receipt` |
| F3 | `[swarm] act_max` (default 40 s, the same key and default as package S3) is the maximum of an ordinary act and of a forwarded command; refused at load unless `act_max + send_margin < promise_for`; `nucleus swarm status` warns when the stored answer's validity does not exceed `act_max + send_margin + report_every`; `forward_timeout` is removed | `swarm::tests::s4b::the_act_maximum_fits_an_answer`; `forward_it.rs` runs every forwarded family with the default settings and a 60 s answer |
| F4 | a replica is never in write-ahead-log mode: when a node stores an answer that does not let it write (a demotion, or the first answer of a worker), under the role lock, each shared database in that mode is checkpointed and put in `journal_mode = DELETE` (`state::leave_wal`); one that another process still has open is tried again at every later answer, and until then its clones are refused by name. A returning node is converted too (the conversion folds the log into the file; no row is lost). S4's read-only open is `SQLITE_OPEN_READONLY`, which creates no `-wal` or `-shm`. The final step needs no access to the old file: a regular file in rollback mode, no log with content beside it, then the rename; readers that have the old file open finish on it | `swarm::receive::tests::a_clone_installs_while_a_reader_reads`, `a_stale_log_beside_the_replica_refuses_the_clone`, and the H2 stop-point test |
| F5 | every hand-out of a writable pool connection records the mark of the current term (`state::admit_write`, which reads the mark file each time; the lock only to write it); the WhatsApp package records it through its one role function before the first write of each term (`nucleus swarm mark`) and refuses the write when it cannot | `swarm::tests::fix_round::f5_a_pool_reused_across_terms_records_each_term`; `restore_gate.test.ts` |
| F6 | the run in its own task, the runner's process group killed at the limit, no stored "in progress" state | `swarm::tests::s4b::a_closed_connection_keeps_the_run_and_its_outcome` |
| F7 | the operator's own sessions are not sandboxed by Nucleus and count as his terminal: they forward. A session Nucleus starts on a worker is a task placed by the primary (or another Nucleus session); by Rule 13 it may not start, cancel or send, so it forwards nothing: refused on the worker before any connection, and on the primary | `nucleus/tests/caller_it.rs::on_a_worker_the_operators_session_forwards_and_a_nucleus_session_does_not` (a fake operator `claude` and a fake task worker), `swarm::tests::s4b::who_forwards_from_a_worker` |

Low findings: L1 the signer broker signs a forward only when the stated
caller is what the requesting process's tree shows
(`forward::statement_matches_origin`); L2 the running token is bound to the
stated caller's hash; L3 a stopped or failed run says the command may have
had its effect and names the list command to check; L4 the final step
refuses a link or another file type in the replica's place; L5 the cut
scenario's byte-stream side writes what arrived and reports success, so
only the receiver's content hash refuses; L6 a forwarded command has no
session id and runs in the primary's workspace (it loses provenance or
fails closed; no change); L7 a resend while the run lasts answers
"in-progress" (`a_resend_while_the_first_run_lasts_does_not_run_again`;
the mutation "a running id runs again" fails it).

### Changes for a live instance

With `[swarm] enabled = false`: none. With it on: `act_max` replaces
`forward_timeout`; `memory/swarm.db` migration 4; shared databases gain the
table `swarm_forwarded_requests` at the first forwarded write; replicas are
put in rollback-journal mode at the first answer that does not let the node
write; both nodes need this build (the clone receipt and its route).

## Package S10: the return of a node

A node is returning when it wrote the shared databases as primary and then
stored an answer that names another node (package S4). While it is
returning its receiver refuses every clone. S10 adds the comparison, the
per-table rules, the transport of the differences to the current primary
and the end of the return (`core/src/swarm/compare.rs`, `rules.rs`,
`changes.rs`).

### The comparison (D-S10.3, after F2)

Rust code over two files (`swarm::compare`): every ordinary table of the
current file, each row matched by its declared primary key, by the rowid
when the table has none, or by every column of a `WITHOUT ROWID` table
without one. Virtual tables and their shadow tables are not compared (they
index other rows). The result is the inserted, updated and deleted rows
with both versions. `sqldiff` is used only as a cross-check in
`swarm::s10_tests::the_comparison_finds_each_kind_of_change`; where it is
not installed the test prints "skipped: sqldiff is not installed" and the
rest of the test runs. ADR §2.5 step 1 now names this comparison.

### The base per way of becoming returning

The base is the latest file both nodes agreed on (`changes::base_for`),
chosen for the primary the return began with (the returning state names
it) and copied to `memory/swarm/return-base/<db>` at the first comparison,
so a later change of primary does not change it:

| Way | Base |
|---|---|
| Cut off as primary (the other node took over) | the kept file `memory/swarm/sent/<new primary>/<db>`: renamed into place only on that node's signed installed receipt, so it is exactly what the new primary started from |
| Demoted after serving as the node that took over | the promotion copy `memory/swarm/base/<db>`, made under the role lock when an answer first names this node (`state::store_answer_with` calls `clone::copy_base`), when it is newer than the kept file |
| Rebooted | the same files: both are on disk and the returning state is a file |
| The last transfer's receipt was never confirmed | the previous confirmed kept file; the unconfirmed candidate (`sent/<peer>/candidate/`) is never a base |
| None of these | no guess: the next clone of that database is received as the primary's copy into `memory/swarm/compare/` (never over the file); every difference from it is a record that waits for the agent or the operator (package S11) |

A node named again while it is returning makes no promotion copy (the base
of the return in progress stays).

### The records and the transport

Each difference is a record in the per-machine `memory/swarm.db`
(migration 5: `change_records`, `return_dbs`, `id_map`) with both versions,
its table's rule and a state: open (to send), waiting (for the agent or
the operator), closed. The id is a hash of the change, so the same change
has one record.

The reporter runs one step after every stored answer (`report::return_step`):
compare, send the open records one at a time to the current primary over
the signed node route `POST /v1/swarm/changes`, at most `[swarm]
reconcile_rate` records per second (default 5). The route
(`changes::serve`) accepts a record only while this node holds a permit
(`gate::permit_with`, the forwarded-command act), from a node of the
decider's list, for a shared database and a table whose rule sends; the
signer broker checks the same database and table before it signs. The
primary applies the record through the owning module's write function
(`tasks::apply_change`, `whatsapp_queue::apply_change`,
`agent_msg::apply_change`, `work::store::apply_change`,
`models::check::apply_change`, `skill_learner::uses::apply_change`, the
reminders and news stores' `ChangeApplier`, registered by the binary) in one
`BEGIN IMMEDIATE` transaction, with the record id written in the same
transaction (`forward::record_writes`), so a record sent twice has one
effect. The owning module checks the values as it checks any caller's (a
status of the closed list, a task id of the task id form, a target, a
body). The primary signs its answer (`wire::ChangeAnswer`: applied,
already, or refused with the reason, and the new id of D-S10.1); the
returning node closes a record only on that answer, verified with the
primary's key from the decider's list. A refused record stays open with its
reason and is tried again after 10 minutes; the other records go on. No
answer: the record stays open and is sent again at the next step.

D-S10.1: an insert record is a row the base did not have. When the primary
has another row under the same integer id (both nodes took the next id),
the record's row is inserted under a new id by the owning module, the
answer carries the mapping, the returning node stores it in `id_map` and
rewrites the open records of the same database whose foreign keys name the
old id.

### The rules (D-S10.2)

Every shared table has a rule or the agent mark
(`nucleus/src/s10_rules_tests.rs` reads every shared database's schema,
including the bot's tables and the join tables, and fails on a table
without one, on a rule for a table that is gone, and on a rule without a
row below). Rule kinds: "returning wins" (the returning row replaces the
primary's), "primary wins" (not sent), "both kept" (an insert is added; an
update or delete is not sent), "later state" (the state further along a
closed order wins; a new row is added), "agent" (waits for package S11).
Applying a record changes rows only: it starts no session, sends no
message and fires no reminder.

| Database | Table | Rule | Why |
|---|---|---|---|
| reminders.db | `reminders` | later state (reminder) | a fired or cancelled reminder stays so; a new reminder is added (a new id if the primary used its id) |
| reminders.db | `reminder_fires` | both kept | the history of fires of both nodes |
| reminders.db | `reminder_channels` | later state (pending < failed < sent) | a channel sent stays sent |
| tasks.db | `tasks` | later state (queued < running < interrupted < done = failed = cancelled) | a finished task stays finished (it wins over the primary's "interrupted"; between two finished states the primary's stays); a running task arrives interrupted; a new task is added |
| tasks.db | `task_events` | both kept | the events of both nodes |
| tasks.db | `task_links` | both kept | links of both nodes |
| tasks.db | `task_outbox` | later state (pending < failed < delivered) | a delivered result stays delivered |
| whatsapp.db | `outbound_queue` | later state (pending < in_flight < failed < sent) | a sent message stays sent; a row whose send is unknown is added as not sent (ADR §2.4 accepts a rare duplicate) |
| whatsapp.db | `seen_messages` | settled state wins (open: received) | status-aware union: a completed or ignored hand-off stays completed (S9) |
| whatsapp.db | `sent_messages` | both kept | the union of sent message ids |
| whatsapp.db | `whatsapp_backlog` | both kept | expired admitted messages are listed without a turn or reply (S9) |
| whatsapp.db | `whatsapp_pending_inbound` | both kept | durable inbound envelopes await hand-off, with the shared seen ledger suppressing replay after completion (S9) |
| whatsapp.db | `session_inbox` | primary wins | messages typed into the old primary's sessions, which ended |
| whatsapp.db | `chat_turns` | settled state wins (open: running) | turns of the old primary's chat sessions, history of both nodes; a running turn arrives ended (its session ended) |
| whatsapp.db | `chat_state` | primary wins | this node's own view, rebuilt from the primary's clone |
| whatsapp.db | `chat_sessions` | primary wins | the old primary's live sessions, which ended |
| whatsapp.db | `chat_inbound` | settled state wins (open: received, typed, consumed) | messages received on either node, history of both; an unanswered one arrives interrupted, as the bot marks it at a restart, with no note |
| whatsapp.db | `chat_background` | primary wins | background state of the old primary's sessions |
| whatsapp.db | `connection_events` | primary wins | the old primary's own connection log |
| whatsapp.db | `task_scopes` | primary wins | scope tokens of the old primary's sessions, revoked with them |
| whatsapp.db | `operator_lid_verified` | both kept | a verified mapping on either node stays verified |
| whatsapp.db | `work_inbound` | both kept, by chat_id, wa_msg_id | an append-only log of the operator's pipeline messages: one message is one row |
| whatsapp.db | `work_chat_block` | primary wins | derived from other rows or from outside data; the primary computes its own |
| whatsapp.db | `pending_plans` | settled state wins (open: pending) | a plan the operator was asked about on the returning node arrives expired (his answer reaches the primary as a new message); a resolved plan wins over a pending one |
| whatsapp.db | `pending_classifications` | settled state wins (open: pending) | as pending_plans |
| agent_messages.db | `agent_messages` | both kept | messages of both nodes |
| chat.db | `obsidian_chats` | both kept | a chat only the returning node has is added without its Claude session (that session is on the returning node); the primary's chat row stays |
| chat.db | `obsidian_messages` | both kept | an append-only log of chat messages |
| chore_state.db | `daily_sessions` | primary wins | daily session continuity of the old primary's chores |
| chore_state.db | `watermarks` | primary wins | a chore's progress mark; the primary's own runs set it |
| discord.db | `channel_sessions` | primary wins | the old primary's Discord sessions |
| documents.db | `documents` | agent | a row names a file stored only on the node that received it; whether and how the file reaches the primary needs a judgment |
| documents.db | `document_parts` | agent | bounded payload parts follow the returning document head |
| documents.db | `doc_audit` | both kept | the audit of both nodes |
| gmail.db | `killlist_senders` | both kept | the union of the kill list (a sender is the key); a removal on the returning node is not sent |
| gmail.db | `sender_hits` | primary wins | derived from other rows or from outside data; the primary computes its own |
| gmail.db | `watermark` | primary wins | the mail pass's progress mark |
| intake.db | `arrivals` | agent | an arrival that started work on the returning node may have started it on the primary too, or not yet: whether to start it, and which start stands, is a judgment |
| intake.db | `assignments` | agent | decided with its arrival (it names the arrival by its integer id) |
| jobs.db | `jobs` | settled state wins (open: running) | document jobs of both nodes; a running job arrives orphaned, as the bot marks it at a restart |
| models.db | `provider_models` | primary wins | provider lists; the primary's next daily read refreshes them |
| models.db | `provider_reads` | primary wins | the primary's own reads |
| models.db | `comparisons` | both kept | comparisons that ran on either node |
| models.db | `recommendations` | primary wins | derived from the comparisons, which are kept from both; the primary's next monthly comparison files it again |
| news.db | `sources` | primary wins | derived from other rows or from outside data; the primary computes its own |
| news.db | `items` | primary wins | fetched items; the primary's own fetches |
| news.db | `briefs` | primary wins | briefs built by the primary's runs |
| news.db | `fetcher_runs` | primary wins | the primary's own runs |
| news.db | `opens` | both kept | the operator's opens on either node |
| news.db | `votes` | both kept | the operator's votes on either node |
| services.db | `service_state` | primary wins | the watch's current state; the primary's next check sets it |
| services.db | `outages` | primary wins | the watch's view, rebuilt by the primary's next checks |
| services.db | `notices` | primary wins | notices of the primary's own outages (a notice the returning node sent may be sent again, ADR §2.4) |
| chat.db | `venue_turns` | primary wins | turn records of the old primary's own venue sessions |
| discord.db | `venue_turns` | primary wins | turn records of the old primary's own venue sessions |
| skill_learner.db | `suggestions` | both kept, a changed row to the agent | a suggestion waiting for the operator: one only the returning node filed is added; a status the operator changed on the returning node (accepted, rejected) is two versions of one row, for the agent |
| skill_learner.db | `knowledge_suggestions` | both kept, a changed row to the agent | a suggestion waiting for the operator: one only the returning node filed is added; a status the operator changed on the returning node (accepted, rejected) is two versions of one row, for the agent |
| skill_learner.db | `agent_review_items` | both kept by month, profile, a changed row to the agent | a monthly review item waiting for the operator (one per month and profile); a decision made on the returning node is for the agent |
| skill_learner.db | `agent_corrections` | both kept, by profile, session_id, quote | an append-only log of corrections |
| skill_learner.db | `auto_edits` | agent | an automatic change applied to a file on the returning node only; carrying it, or its revert, to the primary needs a judgment |
| skill_learner.db | `auto_reviews` | agent | names a suggestion of either kind by its integer id with no declared reference; decided with its automatic change |
| skill_learner.db | `knowledge_reviews` | primary wins | the review positions in the primary's own work log; the returning node reviewed its own copy (its suggestions are kept) |
| skill_learner.db | `review_runs` | both kept | an append-only log of transcript reviews; each node reviewed its own transcripts |
| skill_learner.db | `trusted_files` | both kept | a path only the returning node recorded is added; for a path both have, the primary's record stays (a record for other content fails the check, which is safe) |
| skill_learner.db | `skill_uses` | both kept | the record of skill use on either node |
| skill_learner.db | `skill_use_unknown` | primary wins | derived from other rows or from outside data; the primary computes its own |
| skill_learner.db | `learner_filing_parts` | primary wins | staged parts of a forwarded learner window |
| skill_learner.db | `learner_filings` | primary wins | the primary's replay journal for forwarded learner windows |
| skill_learner.db | `learner_skipped_windows` | primary wins | forwarded learner windows skipped after repeated refusals |
| skill_learner.db | `reviewed_sessions` | primary wins | the learner's progress over the primary's own transcripts |
| skill_learner.db | `profile_sessions` | primary wins | derived from other rows or from outside data; the primary computes its own |
| skill_learner.db | `candidates` | primary wins | candidate workflows the primary's learner rebuilds |
| skill_learner.db | `candidate_evidence` | primary wins | derived from other rows or from outside data; the primary computes its own |
| skill_learner.db | `suggestion_evidence` | primary wins | derived from other rows or from outside data; the primary computes its own |
| skill_learner.db | `knowledge_evidence` | primary wins | derived from other rows or from outside data; the primary computes its own |
| skill_learner.db | `knowledge_sources` | primary wins | derived from other rows or from outside data; the primary computes its own |
| skill_learner.db | `repo_outputs` | primary wins | derived from other rows or from outside data; the primary computes its own |
| skill_learner.db | `work_log` | primary wins | the learner's own run log |
| skill_learner.db | `store_meta` | primary wins | the store's own settings rows |
| work.db | `events` | both kept | events of both nodes (the store deduplicates by source and id) |
| work.db | `runs` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `run_transitions` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `run_messages` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `run_comments` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `run_reviews` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `run_tasks` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `items` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `item_transitions` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `item_deps` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `plan_versions` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `confirmations` | primary wins | a confirmation expires in 15 minutes; the operator is asked again |
| work.db | `inbound_commands` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `choice_waits` | primary wins | a wait of the primary's own runs, rebuilt by its work tick |
| work.db | `join_intents` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `rejoin_intents` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `level_choices` | agent | a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by the agent, then the operator |
| work.db | `collaborators` | primary wins | read from GitHub by the primary |
| work.db | `unlisted_models` | primary wins | derived from other rows or from outside data; the primary computes its own |
| work.db | `migrated_tasks` | primary wins | a migration's own bookkeeping |
| work.db | `meta` | primary wins | the store's own settings rows |
| vault_check.db | `check_runs` | primary wins | the primary's own checks |
| vault_check.db | `check_findings` | primary wins | derived from other rows or from outside data; the primary computes its own |
| vault_check.db | `scheduled_claims` | primary wins | a schedule claim of the old primary |

(The table as package S11 left it: S11 gave a rule to 21 of the 40 tables S10 marked "agent"; see "Package S11".)

In every shared database: `schema_migrations`, the migration attempts table
and `sqlite_sequence` are "primary wins" (both nodes run the same build's
migrations; a new id is taken on the primary), and `swarm_forwarded_requests`
is "both kept" (two rows with the same request id are one request: keep
one; `forward::apply_request_row`).

"Returning wins" is implemented and tested (`each_rule_applies_as_stated`)
and no table uses it: for every table where the returning node's row could
replace the primary's, the primary's row may carry the operator's later
decisions.

The reminder rule (`reminders::store::ChangeApplier`): a fired or cancelled
reminder stays so; the later `last_fired_at` and the later `next_fire_at`
win, so the primary's tick does not fire again what the returning node
fired; a reminder still due on both is fired by the primary only.

The unknown-send rule (`whatsapp_queue::apply_change`): an outbound row of
the returning node that is pending, or claimed with no recorded send, is
added as pending with its claim cleared, and the primary's drain sends it.
If the returning node's send had in fact reached WhatsApp, the operator
gets the message twice. ADR-049 §2.4: "in rare cases a reminder fires twice
or a message is answered twice"; the rule follows it. A row sent on either
node stays sent.

### While the return runs

- The primary serves: each record is one short transaction; the rate
  setting bounds the load (`the_rate_limit_and_the_primary_serves_meanwhile`:
  ten records at 5 per second while the primary writes its own tasks.db
  every 50 ms; each write took less than half of the reconciliation).
- The primary changes: the frozen base stays, but certainty does not. Open
  records and records acknowledged by the former primary are reoffered by
  origin to the new primary, requiring the operator (the second fix round).
- The node is named primary again while it holds open records: it serves
  (the gate permits it; S4 lets it write), sends nothing while named, keeps
  its serving files and supersedes its pending comparison records. A later
  return computes its new differences; durable origins prevent re-adding
  rows already exchanged.
- The report to the decider: "may not be primary" with the reason
  `reconciling` and the counts (open, waiting, closed), nothing else.

### The end

When no record is open or waiting, under the role lock: the shared files
are moved to `memory/swarm/returned/<time>/` with the records
(`records.json`), the returning state and the write marks are cleared in
the same locked step (`state::end_return_locked`; from then on the
receiver accepts clones), and the moved databases are listed in
`memory/swarm/awaiting-clone.json`. The node reports "may be primary"
only after the next clone of every moved database was installed.
Directories under `returned/` older than `[swarm] keep_returned` (default
168 h) are removed.

### Tests

`core/src/swarm/s10_tests.rs` (each with a time limit): the comparison;
each rule; the base per way; the promotion copy; a full return with a lost
answer and a record applied twice; a refused record; the primary changing
and the node named again; the rate with the primary's writes; the counts
in the report; the route's refusals; the unknown-send rule; and
`cut_off_both_serve_return`: two workspaces, the real decider (validity
4 s), each reporter through its own fault proxy, the node daemon of the
node that takes over; the proxy drops the primary's reports, the other node
takes over and writes, the cut-off node writes its own copy, the proxy
passes again, the cut-off node stores the answer naming the other node, is
returning, refuses a clone, sends its records over the node route and ends
its return; the new primary has both nodes' rows, the finished task
finished and the sent message sent. `reminders::store::s10_tests`: the
reminder rule. `nucleus/src/s10_rules_tests.rs`: the coverage.

### Plan errors and decisions beyond the plan

- Durations are whole seconds, minutes or hours (`parse_duration`), so the
  rate is a count per second and `keep_returned` is in hours.
- The base is fixed per return (`return-base/`) and chosen for the primary
  the return began with; the plan names the kept file only.
- D-S10.1 applies to every rule's insert with an integer key, not only to
  "both kept": both nodes take the next autoincrement id.
- A record refused by the owning module is retried after 10 minutes, not
  at every step.

### Changes for a live instance

With `[swarm] enabled = false`: none (the step runs only while returning,
the route refuses). With it on: `memory/swarm.db` migration 5; the two new
settings; both nodes need this build (the route and the answer kind).

## The join of luifon/swarm-s6 (S4–S6, S4b, S10, the fault proxy) with S3 and the fix rounds

The nine commits of `luifon/swarm-s6` from f54752a4 (S4, S5, S4b, the fault
proxy, the S4/S5 fix round, their join, S6, the S4b fix round, S10) are
cherry-picked in order, not squashed; this commit is what the join needs.

### Resolved by hand

- `cmd/swarm.rs`: both sides' subcommands (`clock` of S3; `writes`,
  `transport`, `receive`, `clone`, `mark`, `enabled` of S4–S6).
- `config.rs`: one `[swarm] act_max` (default 40 s; S3 and S4b defined it
  twice); S3's checks and the fix round's clone check
  (`receive_timeout + send_margin <= clone_timeout`); `nucleus.toml.example`
  has one `act_max` line.
- `wire.rs` and the decider's tests: a report carries both
  `want_validity_ms` (S3) and `reconciling` (S10).
- `gate.rs` (`ActionKind`): S3's kinds and `ForwardedCommand`.
- `report.rs`: the reporter stores through `state::store_answer` (theirs);
  the S2b fix round's lower-term refusal (S2b-05) moved into it, under the
  role lock (`state::LOWER_TERM`).
- Test helpers: `named_term` (S4) in the S3 fixtures, the test permit's new
  fields.
- C1's direct-open test (`move_it.rs` `r3_…`): S10's two read-only opens
  (`swarm/compare.rs`, `swarm/changes.rs`) are listed; test-only files
  (`*_tests.rs`) are not scanned (S10's test file opened SQLite itself).
- The fixtures of `s6_it`, `forward_it`, `caller_it` and the Discord gate
  test are complete test instances (the interlock below): `[instance] test`,
  the answers and the switch test's decider of the test kind, a prefix and a
  test decider URL in the workspace `.env`, the vault inside the workspace.
- The bot's outward-sites table lists S4's two starts of this binary
  (`nucleus swarm writes`, `nucleus swarm mark`, `restore_gate.ts`).

### One reading of the answer and one lock

The two readings stay as their join states: `gate::evaluate` inside every
permit and `role::verified` for the write rule. `memory/swarm/role.lock`
(`state::role_lock`) is the one lock of every writer of the swarm's state:
the answer (with entering "returning" and the role file), the promise (its
load, compare and store: `promise::check`, `promise::answer_request`,
`promise::store`), the outage state (`outage::save`), the write mark
(`state::admit_write`), clearing "returning" (`discard-local`, the end of a
return) and the receiver's final step. The S2b fix round's per-file lock
(`role::with_lock`) is removed. The lock is taken again without a second
`flock` by a thread that already holds it (the receiver's final step checks
the permit, which reads and may rewrite the promise); other threads and
processes wait. No holder waits on the network or on a child process. The
long-act requests (`memory/swarm/long-acts/`) take no lock: a request is a
file of its own, written whole and read by the reporter
(`two_writers_never_share_a_temporary_file` now runs on the one lock, with a
second take on the same thread).

### The outward-sites table: the new rows

| Site | Class |
|---|---|
| `swarm/forward.rs`: the daemon starts `nucleus swarm-forwarded` | local: this binary; its acts take their own permits |
| `swarm/forward.rs`: `swarm-forwarded` runs `nucleus <family> …` | local: this binary |
| node route `/v1/swarm/clone` (the clone transport) | gated: the transport takes a `CloneTransfer` permit for the transfer's whole limit (`cmd::swarm`), the sender too (`clone::LivePermit`) |
| node route `/v1/swarm/clone/receipt` (the sender reads the receipt) | gated: the client's permit (maximum 0) |
| node route `/v1/swarm/forward` (a worker's forwarded command) | reason (e): the worker holds no permit and changes nothing outside its machine; the primary runs the command under its own `ForwardedCommand` permit (`forward::serve`) |
| node route `/v1/swarm/changes` (a returning node's change record) | reason (e): the returning node holds no permit; the primary applies the record under its own permit (`changes::serve`) |

`swarm::outward_sites::NODE_ROUTES` now lists every route of the node daemon
with its class; `every_node_route_has_its_class` checks it against the
router and the client's ungated routes (`node::client::UNGATED_ROUTES`, which
gains the forward and changes routes: before the join the S3 client gate
would have refused both on a worker and a returning node). Reason (e) is new
in the closed list.

### The per-unit checks of S6

Two forms, one function each in `swarm::gate`: a tick of short units keeps
one `TickPermit` and checks `covers_unit` before each unit (the reminders
tick through `TickPermit::units`, the work tick, intake); a job whose units
run longer than one tick permit takes a fresh control permit before each
unit (`gate::control_unit`, `unit_continues`). `covers_unit` now also reads
the stored answer again, so an answer naming another node stops a tick at
its next unit before the permit's deadline. Each job's test sets a test hook
(`gate::unit_hook`) that turns the stored answer to another node after the
first unit and checks that the second does not run; every test fails when
both checks always allow.

| Job | Unit | Test |
|---|---|---|
| reminders due | each reminder (its condition, channel sends, skill-fire, fallback; each send also takes its own permit) | `a_tick_whose_permit_ends_stops_before_its_next_reminder` |
| work tick | polling and admission, intake, mirror maintenance, each step of each run | `a_tick_whose_permit_ends_stops_before_the_run_steps` |
| work tick: intake | each arrival's interpretation and each start | `a_pass_whose_permit_ends_stops_before_its_next_arrival` |
| services check | each check with its alert, each repaired event, each notice | `a_pass_whose_permit_ends_stops_before_its_next_check` |
| distiller | each metabolism window, each contemplation part (ask with its vault and memory writes) | `a_pass_whose_permit_ends_stops_before_its_next_unit` |
| skill-gap-learner learn | each review (one part of one session and its suggestions), each promotion, the gap review, the knowledge reviews, the decision of learned changes | `a_pass_whose_permit_ends_stops_before_its_next_review` |
| gmail-metabolism | the sweep session, each killlist promotion, the watermark, the digest | `a_pass_whose_permit_ends_stops_before_its_next_unit` |
| news-fetcher | each source's fetch, the ranking, the brief and feed | `a_run_whose_permit_ends_stops_before_its_next_source` |
| vault-check --scheduled | the check with its record, the notice | `a_wake_whose_permit_ends_stops_before_the_notice` |
| models check | each provider's read and record | `a_check_whose_permit_ends_stops_before_its_next_provider` |

The mail actions themselves run inside one Claude session; the code cannot
check between them (the session's start and its prompt take their permits,
package S3). `models check` sends no notice (the monthly comparison is a
reminder's skill-fire).

### The bots on a worker, and the interlock

After the join the send gate covers every send. A bot on a worker connects
and receives, and cannot send: the Discord bot's posts and the WhatsApp
drain take a permit, which a worker does not get, and S4 makes the shared
databases read-only there. Connecting and receiving on a worker are closed
by packages S7 (the Discord bot) and S9 (WhatsApp). Until the takeover half
is complete, `config::SWARM_TAKEOVER_COMPLETE` is false and both settings
loaders (`Settings::load`, `load_swarm`) refuse `[swarm] enabled = true` on
a workspace that is not a test instance
(`the_swarm_is_refused_on_a_live_instance_until_the_takeover_half_is_complete`).

### The dashboard

S4 opens shared databases read-only on a worker; the class layers of the
dashboard access fix round stay first on every route. No route of theirs is
a dashboard route.

### Tests

Complete suite once: 2565 passed, 20 failed; the 20 were the per-unit tests
(one hook call too many, fixed), the fixtures above (fixed), C1's open list
(fixed), the Discord gate test (fixed), and the timing tests known to fail
under load (`claude_session` start tests, the migrate fence test), which
pass alone. `forward_it` passed four runs of four after the fixes (its
known intermittent failure, fixed in the S4b fix round of the other branch,
is not fixed here). `the_rate_limit_and_the_primary_serves_meanwhile` (S10)
failed once under the parallel load of the swarm filter ("database is
locked" in the replica conversion's 200 ms wait) and passes alone. The fault
proxy's scenarios ran in their byte-stream form: the real `sqlite3_rsync` is
not on this machine and building it needs a download. Property runs: random
60 schedules, 19075 permits, no overlap; directed 84 schedules, 26982
permits, no overlap.

### Changes for a live instance

`[swarm] enabled = true` is refused at load on a live instance. With it off:
none from the join.

## Package S7: resident processes, promotion and demotion

`core/src/swarm/switch.rs`, with rulings D-S7.1 to D-S7.4.

### The role the resident processes read

One reader, `switch::role_now`, from the stored answer through the gate:
`Off` with `[swarm]` off; `Primary` while this node holds a permit (the
reading every outward act uses since S3); `Worker` otherwise, with the
primary the answer names (`role::verified`). `switch::RoleWatch` reads it
again at most every `[swarm] role_watch_every` (default 2 s): a role change
takes effect in a resident process within that time. No resident process
asks the decider.

| Resident process | On a role change |
|---|---|
| Discord bot | connects only while the node acts (waits on a worker); a connected bot leaves the gateway within one role read when the node becomes a worker, its process ends and the service manager starts it again, where it waits (`wait_until_primary`, `wait_until_worker`) |
| WhatsApp bot | package S9; the one hook is `connectsOnThisNode()` in `messaging/whatsapp/src/swarm_role.ts`, called at `connect`, true until S9 |
| dashboard | every ACT route on a worker answers 409 with the code-owned text "this dashboard is on a worker: act on the primary <name> (<address>)" (`operator_gate::primary_only`, an inner layer: the class's unlock check runs first); READ routes serve from the replica with the device cookie; `/api/role` (read) gives the page the role; the page shows a banner naming the primary with a link and refuses actions before any request (`lib/role.ts`, `RoleBanner`); D-S7.1: each node's address is `dashboard_url` of its `[nodes] peers` entry (one address per node; the untracked settings, Rule 1) |
| vault-sync resolver | a pass on a worker changes nothing (`ResolveReport::not_primary`; D-S7.2) |
| signer broker | signs nothing only the primary may ask for (`Route::primary_only`: session placement and every session route, the build clones, the data clone and its receipt); still signs capabilities and health reads, promise requests, forwarded commands and change records |

The signer broker runs as its own OS user and reads the workspace's
`memory/swarm/answer.json`; when it cannot read it, every primary-only
request is refused (operator step: give the broker's user read access to
`memory/swarm/`, as it has to its tasks database).

### The sequences and their journal

The reporter starts `switch::run` in its own task after each stored answer
and once at start (`switch::kick`, one at a time per process), so the
demotion's wait never holds a report. The direction follows S4's write rule
(`role::writes_with_stored`): an answer that lets the node write promotes,
one that does not demotes; a node that never switched starts no demotion.
The journal (`memory/swarm/switch.json`) records each completed step; a
sequence that stopped at any step is completed at the next start; no step
has its effect twice.

| Promotion step | What it does | Once |
|---|---|---|
| `receiver-stopped` | the marker `memory/swarm/receiver.stopped` (the receiver refuses: `Refusal::Stopped`) | a file |
| `base-copied` | the base copy of every replica is made by `state::store_answer` under the role lock when the answer first names the node (S10); the step records the newest clone's age | read only |
| `database-modes` | every shared database in rollback-journal mode to write-ahead-log mode (one another process holds stays as it is); S4's write mark of the term | idempotent |
| `epoch` | a new authorization epoch (D-S7.4): the epoch before is recorded first; a resumed step that finds a later epoch does not bump | the record |
| `history` | one `switch_history` row (`swarm.db` migration 6, key term and kind) with the clone's age | `INSERT OR IGNORE` |

| Demotion step | What it does |
|---|---|
| `outward-stopped` | the resident processes read the answer (above); the send gate already refuses their sends |
| `waited` | outside the lock: the control jobs' running ticks and the local task workers of this workspace (the process table: this binary with a control job's words or `tasks run`) are waited for, at most `[swarm] demote_wait` (default 2 min); D-S7.3: they continue to their end; what still runs at the limit is recorded |
| `receiver-started` | the marker is removed; a returning node still refuses every clone (S10's rule) |
| `history` | one row |

A node that wrote as primary is "returning" from the stored answer on
(`state::store_answer`, as before). Promotion never checks whether the
clone is complete or recent; it records the clone's age.

**The lock.** The steps that change what the node may do
(`receiver-stopped`, `database-modes`, `epoch`, `receiver-started`) take the
role lock, as storing the answer, entering "returning" and the receiver's
final step do; they exclude each other. Nothing waits on the network or on
a process under it (`the_steps_take_the_role_lock_and_the_wait_holds_none`).

### Tests

`swarm::switch::tests`: a promotion stopped after each step and between the
epoch's record and its bump, completed by the next run (the epoch rises by
one, one history row); a demotion stopped after each step; the wait's limit
and a wait that ends; `[swarm]` off and a first worker answer run nothing;
the role follows the answer and the receiver refuses while stopped; the lock
test. `node::signer::tests::a_worker_signs_nothing_only_the_primary_may_ask_for`
(a task the replica shows running, from its runner pid);
`vault::sync::conflict::tests::the_resolver_runs_only_on_the_primary`;
`discord::role_tests::the_bot_connects_only_on_the_primary`;
`nucleus-dashboard/api/tests/worker_acts.rs` (every act route from the route
table answers the refusal on a worker, a read serves, none is refused on the
primary); the web tests `role.test.ts` and `RoleBanner.test.tsx`;
`nucleus/tests/s7_it.rs`: two workspaces, the test decider (validity 8 s,
takeover 10 s) and a fault proxy per node, the primary switched A → B,
B → A, A → B: after each switch the promotion and the demotion are complete,
the new primary has one more epoch, the roles follow, the old primary's
signer refuses and the new primary's signs. The stops are injected by the
journal's test hook (an error after a step, as a crash leaves it); the
sequence runs in the reporter's process, which a `kill -9` ends at the same
points.

Complete suite once: 2594 passed, 3 failed: C1's open list did not list the
promotion's mode change (listed, `switch.rs` `to_wal`), `r4_l1` (the test
binary's own parallel test held `whatsapp.db`; the binary passes alone,
twice) and `forward_it` (the known intermittent failure of the other
branch).

### Plan errors and decisions beyond the plan

- The plan lets `swarm-report` "tell the resident processes" through the
  answer file; they read the stored answer through the gate, so a primary
  whose validity ended stops its outward parts before any demotion (the
  strict case of S4): the journal's direction follows S4's write rule, the
  resident processes the permit.
- The base copy is made by S10's `store_answer` under the lock; the journal
  records the step instead of copying a second time (a second copy after
  the node wrote as primary would change the base of a later return).
- "Mark this node primary in swarm.db" is the history row; the write mark is
  S4's.
- On a worker the documents' files (class act) are refused like every act.
- The dashboard's role read for the page is a READ route.

### Changes for a live instance

None while `[swarm]` is refused on a live instance (the interlock). With it
on: `swarm.db` migration 6; the settings `role_watch_every`, `demote_wait`
and each peer's `dashboard_url`; the signer broker's user needs read access
to `memory/swarm/`.

## Package S3, fix round

Review of S3, the S2b fix round and the dashboard fix round: 8 high, 6
medium, 7 low findings, plus S3-09 from a review of another branch. Each
finding was first confirmed on the code as a timeline (what runs, then what
the clock or another node does); all were confirmed. Every high and medium
finding has a test that fails without its fix.

| finding | timeline that confirmed it | fix | test |
|---|---|---|---|
| S3-01 | a session's start permit ends 10 s after `tmux new-window`; its tool calls run for minutes after, on any node | the approvals hook takes a permit before an outward tool call of a session Nucleus started (`approvals::outward`); without one: "not the primary now: this action waits"; reads not gated; the operator's own sessions stay under D-S3.1; the hook is one row of `GATED_CALLS` | `an_outward_tool_call_of_a_nucleus_session_takes_a_permit` (with a permit, without, a read, `[swarm]` off) |
| S3-02 | the 280 s timeout drops gh's future; gh and git's helpers keep running | gh and git network commands run in their own process group with the P11 marker (`work::tools::output_in_group`); at the maximum the whole group is ended and waited for; the outcome is `NotCompleted` | `group_tests` (a child that ignores its parent's end), `a_gh_write_runs_at_most_its_permits_maximum` (M3) |
| S3-03 | a send that passes `permit.maxMs` keeps running and is marked sent when it completes | at the maximum the drain closes the connection; it reopens only with a new permit; a late completion is not marked sent | `outbound_drain.test.ts` (the late completion case) |
| S3-04 | `groupLeave`, `sendPresenceUpdate`, `updateMediaMessage` send with no permit | every socket method is called only in `wa_socket.ts`; each sending one is gated there | `every socket method call is in wa_socket.ts and listed there` |
| S2b-01r | with `promise_for` above `validity + 2 × grace` a peer's promise outlasts the decider's hold before a node new in the list is named | the loader refuses `promise_for > validity`; the decider names a node new in the list only after `MAX_PROMISE` from the apply (a stored hold, `new_nodes_until`) | `a_node_new_in_the_list_waits_the_longest_promise_after_the_apply`, the loader test |
| S2b-03r | after a reboot `answer_request` replaced a record of another boot with one of the current `promise_for` | one function (`promise::binding`) for a record of another boot or an unreadable one: the longest binding | `a_promise_request_after_a_reboot_keeps_the_longest_binding` |
| DA-1 | Grep with the secret's parent folder as `path` reads the one-time-code secret | (a) the hook refuses the secret folders and recursive searches of an ancestor of one, per tool; (b) every session's `--settings` denies reading the secret folders | `the_secret_folders_and_their_ancestors_are_not_searched`, `every_session_denies_reading_the_secret_folders` |
| S3-05 | a refused session start was recorded as a failed news run and a failed learner review | a refused permit is "waits" at every site: nothing recorded as failed | `a_run_that_waited_leaves_no_failure_record`, `a_review_that_waited_is_no_failure` (mail, distiller and vault-check only pass the error on) |
| S3-06 | a reminder condition (up to 55 s) or fallback (90 s) ran under a maximum-0 permit; its children survived the timeout | each command is an act with its own limit as maximum (a long act above `act_max`, keyed by reminder and kind), inside the tick's control permit, in its own process group ended at the limit | `a_command_ends_with_its_children_and_needs_a_permit` |
| S3-07 | the broker's login ran on after the client dropped the socket | bounded: the login request carries the act's maximum (`limit_ms`) and the broker ends the login there with `login-past-its-limit`; a held step stays "waits for the operator" (maximum 0, its own 15 min) | `a_login_ends_at_its_limit` |
| S3-08, DG-4r | the scans cut a file at its first test module (reminders scanned to line 1762; `handlers/agents.rs` before its router) | `source_scan::production` blanks test items by the parsed structure (syn) and keeps the rest; the Rust scan reads every source of every workspace member (`source_scan::workspace_sources`), gates are read from code only (comments and tests do not count); the TypeScript scan parses each file with the TypeScript compiler and walks every folder; new forms `reqwest::Client::default(`, `reqwest::ClientBuilder::new(`, `TcpStream::connect_timeout(`, `lookup_host(`, `exec(`, `fork(` | `every_source_file_is_scanned` (lists the files with `--nocapture`), the TS test's file-list check, M9 below |
| DG-11 | a route moved from act to read passed every test (M7) | the committed `tests/route_classes.snapshot` fixes every route's class; a route that is not a GET is never a read | `every_route_answers_by_its_class` |
| S2b-09r | the hold offset lost its sign; no generator varied the settings | the directed generator keeps the sign (each step 1 s ± the offset), changes the list at the boundary (three nodes: the last node leaves at the boundary and returns as a node new in the list), and both generators cycle three settings: the defaults (`promise_for` = `validity` = 60 s), the shortest accepted promise (20 s, `act_max` 5 s) and a middle one (30 s, step 10 s, grace 5 s, `act_max` 8 s) | the two property tests |
| S3-09 | `session_permit` passed a task's clone as the workspace; the gate read no `nucleus.toml` there and treated `[swarm]` as off | the gate always reads the instance: a folder without `nucleus.toml` resolves to `NUCLEUS_WORKSPACE_ROOT`, then the root of the running binary (`gate::instance_root`); every caller goes through `permit_keyed` | `a_clone_without_settings_is_gated_by_its_instance` |

Lows: L-1 the TypeScript gate takes a second clock reading after its
decision (same boot, the act still fits) and gets the Rust loader's check of
the settings from `nucleus swarm clock --workspace`; the Rust gate refuses
settings the loader's checks refuse. L-2 a fallback or an alert that waits
withdraws the channel's attempt and records no alert. L-3 `tmux new-window`
has `kill_on_drop`. L-4 `gh_is_read` fixed. L-6 a name counts as a tailnet
peer only under `NUCLEUS_TAILNET_SUFFIX` (`.env`); without it only tailnet
addresses and loopback. L-7 the device epoch file holds the number and its
MAC under the device key and is written with the key; a missing, unsigned or
forged file refuses every device cookie until the next unlock writes a new
epoch. **L-5 not fixed:** a unit's decisions are written in transactions and
its outward acts take their own permits; a hard limit on a unit would end it
between two writes. It stays as the review states it.

Mutations: M3 (`a_gh_write_runs_at_most_its_permits_maximum`), M7 (the
snapshot), M9 (the session start's permit commented out: the table test
fails, "takes no permit").

The hook's outward classes (S3-01): **connector** (a mail, calendar,
drive, docs, chat or messaging connector tool whose verb is not a read),
**browser** (click, type, fill, select, upload, drag, drop, press, evaluate,
run code, dialog, hover), **send script** (`send.ts`, `ack.ts`,
`enqueue-media.ts` from a shell), **git push** and **gh write** (long acts,
`SWARM_LONG_ACT_MAX`). Ordinary classes take `act_max`.

Windowless runners (Codex): they have no Claude Code hook, so their tool
calls are not gated one by one. They take the start permit and a prompt
permit; what they do inside a turn is bounded by the runner's own runtime
limit, not by a permit.

What remains of DA-1 (c): an unsandboxed process of the user can still read
the secret; the operator's own sessions are covered by (a) only. A relocated
secret makes its ancestor folders unsearchable by recursive tools.

Changes for a live instance: every session's `--settings` gains
`permissions.deny` read rules for the secret folders; the device epoch file
changes format, so the first dashboard visit after the update needs one
unlock; `nucleus.toml` with `promise_for` above `validity` is refused at
load; set `NUCLEUS_TAILNET_SUFFIX` in `.env` for service checks of tailnet
names to run on a worker.

## Package S6, fix round

The one review of the join (f30618f5), package S6 (1195dc4a) and the S4b fix
round (9d99a0ac) found 2 high, 2 medium and 6 low findings. Every one was
confirmed by reading the code at 9d99a0ac; none was wrong. One more defect
was found while running `nucleus/tests/forward_it.rs` for package S10 (below,
"Request ids on a new database").

| Finding | Fix | Test (fails without the fix) |
|---|---|---|
| N1 (high) | `forward::send`: a send whose answer was lost (any failure other than a connection that was never made) is retried only at the node that received it; when that node then answers "not primary", or does not answer, the command ends with `forward-outcome-unknown`: the outcome of request `<id>` is unknown because the primary changed during the request, and the caller is told to look with the family's list command (`Command::list_command`, e.g. `nucleus reminders list`) on the new primary before running it again. The request never moves after a lost answer. A first send refused before any effect (the node answered "not primary" to the first send itself) still moves once | `swarm::tests::s4b::a_lost_answer_never_moves_the_request` (the review's timeline with two test daemons: `homelab` writes the effect, the answer is lost, the decider names `node-c`; error, `node-c` runs nothing; without the fix `node-c` runs it); `a_first_send_refusal_still_moves_once`; `every_forwarded_command_names_a_local_list_command` |
| N2 (high) | (a) the interlock `swarm::TAKEOVER_COMPLETE` (false until the last package of the takeover half sets it; that package's acceptance flips it). While it is false, `[swarm] enabled = true` on a workspace that is not a test instance is refused at load with `swarm-incomplete: this build's takeover half is incomplete …` (`swarm::check_takeover`, called by `config::Settings::load` and `config::load_swarm`, so every command and every role check refuses). A test instance may enable it. The swarm's own tests run live-instance fixtures: core's unit tests (`cfg(test)`) and the feature `nucleus-core/test-swarm-incomplete`, which only `[dev-dependencies]` enable (the `nucleus` crate and the fault proxy); a release build does not activate it and `tools/build.sh` refuses it by name. Checked by hand with a non-test build of `nucleus` on a scratch workspace: `nucleus swarm status` and `nucleus reminders list` fail with that error. (b) the list below | `swarm::tests::s6::the_interlock_refuses_the_swarm_on_a_live_instance` |
| N3 (medium) | (a) and (c) done, (b) open: below | the regenerated templates (`cargo test -p deploy`, drift) |
| N4 (medium) | `db::open` no longer puts `journal_mode = WAL` in the connect options of a shared database; `gated`'s `after_connect` sets it only on the branch where the role check allowed writing (`query_only = OFF`). A node that may not write a database never sets the mode, and a pool that turns query-only stops setting it for its new connections. A read-only open carries no journal-mode setting (unchanged). The receiver's final locked step converts a replica it finds in write-ahead-log mode (`state::leave_wal`) and refuses the install by name if it stays in that mode; it never installs beside a live `-wal` | `swarm::tests::s4b::an_old_pool_does_not_put_a_replica_back_in_wal_mode` (the dashboard's open path `db::open`: pool opened as primary, its connections closed, `store_answer` naming another node, one query on the old pool: the file stays in rollback mode; it also fails when the conversion in `store_answer` is removed) |

### Request ids on a new database

`forward_it.rs` failed in two of three runs at 9d99a0ac (before S10): the
repeated id ran a second time. `db.rs` installed the request-id triggers in
`after_connect` only, before the owning module's migrations, so on a
database the forwarded command creates (the first `reminders add` creates
`reminders.db`) the table had no trigger and the request id was not
written; the run passed only when the write happened on a connection opened
after the migration. The review's L3 names the same gap. Fix: `before_acquire`
creates the triggers again (`CREATE TEMP TRIGGER IF NOT EXISTS`) on every
hand-out that may write, so a table created on a connection gets its trigger
before that connection's next write. Test:
`swarm::tests::s4b::a_forwarded_write_carries_its_id_on_a_new_database` (one
connection creates the table, is returned and writes; the row is beside the
effect; fails without the fix); `forward_it.rs` passes.

### The low findings

- L1: `promise::key_from_answer`, `promise::names_me_at_or_above`, the list
  version in the report and the previous answer's "named since" read the
  stored answer through `role::verified` (signature, this node, highest
  term). `report.rs`'s check of a new answer from the decider reads that
  answer, not the stored file, and stays.
- L2: each transfer carries a random nonce (`clone::ENV_NONCE` to the
  transport, `CloneRequest.nonce`, `swarm receive --nonce`); the receiver
  signs it into `CloneReceipt.nonce` and stores it (`memory/swarm.db`
  migration 6); the receipt route and `receive::confirmed` accept only the
  receipt with the transfer's own nonce, so an old installed receipt for
  identical content does not confirm a refused transfer. The signer refuses
  a clone or receipt request without a nonce of 32 hex characters. Test:
  `swarm::receive::tests` (`confirmed` with another hash and with another
  nonce: refused).
- L3: the binary reads `NUCLEUS_FORWARD_ID` and `NUCLEUS_FORWARD_COMMAND` once
  at the start of `main`, before the runtime starts a thread, and removes
  both from its environment (`forward::take_forward_env`); both are also in
  `proc_tree::SESSION_VARS`, which the task worker and every session remove.
  No process a forwarded command starts records the id.
- L4: not changed in this round, as the review says: the permit's deadline
  is passed to the control tick with package S3 (the send gate), which ends
  the tick at the next unit of work.
- L5: stated, not changed (package S7): after an install by rename, a
  connection opened before it reads the replaced file until it is closed:
  on a worker the dashboard's pool connections at most sqlx's
  `max_lifetime` of 30 minutes (`idle_timeout` 10 minutes), the WhatsApp
  package's connections for the life of the process.
- L6: the four mutations that no test caught now fail a test: a job's class
  flipped (`swarm::tests::s6::the_control_jobs_are_these`, a fixed list of
  the control jobs), the receipt's hash check (`swarm::receive::tests`), the
  conversion in `store_answer` (`an_old_pool_does_not_put_a_replica_back_in_wal_mode`),
  the role lock in `admit_write` (`swarm::tests::s4b::admit_write_waits_for_the_role_lock`:
  a hand-out started while another holder keeps the lock and stores an
  answer naming another node is refused). The trigger removal is caught in
  core now (`a_forwarded_write_carries_its_id_on_a_new_database`). The
  mutations of the lock, the conversion, the trigger step and the hash check
  were applied and the named test failed; the class flip changes the
  generated list, which the fixed list compares in full.

### N2 (b): what a worker does wrongly on this branch with `[swarm]` on

The interlock keeps a live instance from turning the swarm on. With it on (a
test instance), a worker on this branch:

1. installs and starts every job, also `discord`, `whatsapp`,
   `nucleus-dashboard` and `bot-restart`, which a node install without the
   swarm does not install;
2. runs `discord`: it connects to the gateway with the primary's token,
   answers every message it handles (each message gets two replies and two
   Claude sessions, one per node) and starts sessions; its `venue_turns`
   write fails on the read-only replica and only logs a warning;
3. runs `whatsapp`: it starts, and connects when that node has its own
   linked-device state; S4 refuses its writes, so the outbound drain fails at
   `claimForSend` before any send, and an inbound handler that writes first
   fails;
4. runs `nucleus-dashboard`: on a node that was never primary it opens the
   shared databases read-only and its write routes fail with S4's error;
5. runs `bot-restart`, which restarts the worker's running bots every day;
6. lets a control tick that started with a permit act until it ends (L4).

Items 1–3 and 5 are closed by package S7 (resident processes: the bots run
only on the primary) and item 2's and 3's sends also by the send gate
(package S3, on the main branch); item 6 by package S3. The main builder
verifies each at the join.

### N3: work of this machine and work of the primary

The distiller's steps:

| Step | Reads | Writes | Runs |
|---|---|---|---|
| metabolism | the diaries, T2 memory | T2 memory, the vault, `chore_state.db` (watermarks) | control (the primary) |
| contemplation | the diaries | the vault | control |
| session index maintenance | this machine's transcripts | `memory/session_index.db` (per machine) | every node: the `machine-upkeep` job |
| usage refresh | this machine's transcripts and logs | `memory/usage.db` (per machine) | every node: the `machine-upkeep` job |

`machine-upkeep` (`tools/jobs.toml`, `swarm = "every-node"`, roles control
and node, calendar 04:00, the distiller's time) runs `nucleus
machine-upkeep`, the last two steps. With `[swarm]` off the distiller runs
them after contemplation exactly as before and `nucleus machine-upkeep`
does nothing (one line); with it on the distiller skips them and the job
runs them on every node at 04:00.

The skill learner's passes:

| Pass | Reads | Writes | Runs |
|---|---|---|---|
| transcript sweep (live and backfill) | this machine's session transcripts | suggestions and the review ledger (which turns were reviewed) in `skill_learner.db` | needed on every node; control only on this branch (open item) |
| candidate workflows (promote) | candidates in `skill_learner.db` | suggestions | control |
| automatic transitions, skill use retention | `skill_learner.db`, the skill files | the skill files, `skill_learner.db` | control (the skill files are the primary's) |
| gap detection | the primary's diaries | suggestions | control |
| curator | the agent-created skills | suggestions | control |
| knowledge reviews (ADR-042): work log | the profiles' pipeline results | knowledge suggestions | control |
| knowledge reviews (ADR-042): the operator's own sessions | this machine's transcripts in repositories with an engineer | knowledge suggestions | needed on every node; control only on this branch (open item) |

Open item (N3 b): the transcript sweep and the operator-session knowledge
review need to run on every node. Their suggestions could go through S4b's
forwarded `skills suggest` and `agents knowledge suggest`, but the sweep also
writes its review ledger and its candidate rows into the shared
`skill_learner.db`, which no forwarded command writes. It needs a new
forwarded family (or a per-machine ledger and a forwarded filing of the
candidates). Until then a worker's sessions are not reviewed; after the move
of the operator's sessions to a worker (ruling D-S4.1) that loses their
suggestions.

### N3 (b), built after package S11: the learner on every node

The open item above is closed by a forwarded family of typed requests
(`core/src/skill_learner/filing.rs`).

- Every write the transcript sweep and the session review make is one
  `filing::Write`, mirroring one store call: the ledger (advance, failure,
  size, own session), the review run (start, finish), suggestions (create,
  evidence, revise), candidate workflows (record, evidence), and of the
  session review the session mark, the corrections and the knowledge review
  (start, create, finish). The call sites call `filing::Writer`, which with
  no filer calls the store function itself: on the primary and with
  `[swarm]` off the learner runs exactly as before (same calls, same
  order).
- The every-node job `skill-learner-machine` (`tools/jobs.toml`, 04:30, the
  nightly run's time) runs `nucleus skill-learner-machine` (its own top-level command: the
  retired node's allow list and the control gate match the first word). With
  `[swarm]` off, or on the node that writes the shared stores, it does
  nothing (the nightly control job `learn` reviews that node). On a worker
  it runs the live and backfill passes and the review of the operator's
  own sessions over this machine's transcripts, reading the replica and
  writing through `filing::Forward`: each write gets a placeholder id
  (negative), the writes of one reviewed window are sent at the window's end
  as one filing.
- The family: `nucleus skill-gap-learner file --filing -` (`Command::LearnerFile`,
  forward table; its list command `skill-gap-learner backlog`). S4b's rules:
  the caller must be the job's kind (a detached process; a session or the
  operator's terminal is refused on the worker and on the primary), the
  request id is recorded beside each write (the triggers), an ordinary act's
  maximum, nothing queued. The primary replays the writes in order
  (`filing::apply_filing`), mapping each placeholder to the id its write got
  there (a write that names a failed one is skipped and reported), and sets
  `from_machine` (skill_learner.db migration 16) on each suggestion and
  knowledge suggestion to the authenticated sender: the provenance of a
  suggestion from a worker's sweep. The rules for what applies by itself do
  not change.
- The position per machine: the ledger rows of a worker's sessions live on
  the primary and come back with the clone. The worker also keeps its own
  copy of each position and session mark it filed, in its per-machine
  `memory/machine_state.db` (watermarks `learner.pos.<session>` and
  `learner.kmark.<session>`; the `learner.` prefix is per machine), written
  only after the primary's complete answer; the sweep reads the later of the
  replica's row and that copy (`filing::overlay_ledger`), so a late clone
  never makes it review a window again. An unreachable primary or a refusal
  stops the pass: nothing is sent later, the position stays, and the window
  is reviewed at the next run. The request id is a hash of the node, the
  window and an attempt number: a resend after a lost answer gets the stored
  outcome (filed once). Known limit: a primary that stops in the middle of
  replaying a filing keeps no outcome; the worker then files the window
  again under the next attempt, and the writes applied before the stop can
  be applied twice.
- Tests: `skill_learner::filing::tests` (a window filed and replayed with
  its ids and the machine; an unreachable primary keeps the position; the
  same window and attempt give the same id; an outcome not kept gives a new
  attempt; the filing's wire form is closed),
  `skill_gap_learner::sweep::tests::a_worker_files_its_windows_with_the_primary`,
  and `nucleus/tests/forward_it.rs` (a filing replayed on the primary from a
  detached caller, refused from the operator's terminal).

### Changes for a live instance

With `[swarm] enabled = false`: the new job `machine-upkeep` is installed on
every machine and does nothing; the distiller runs as before; the receipt
store's migration 6 runs only where the swarm store is opened. A live
instance with `[swarm] enabled = true` no longer loads (the interlock).
Both nodes need this build for the clone nonce.

## Package S10, fix round

The review of S10 and the S6 fix round (seven high, four medium and eight
low findings) is fixed in one commit. The property the fix round keeps: for
any sequence of cut-offs, take-overs and returns between two nodes, a row
never becomes two rows by travelling between nodes, no change is lost, every
reference still names the row it named, and an act that one node recorded as
done is not done again by another, except the one duplicate ADR-049 §2.4
accepts (an outbound row whose send is unknown).

### Row identity: origins and generations (H1, H5, H6)

- Every applied row keeps its origin in the same transaction, in the
  database's own table `swarm_row_origins` (table, key here, origin node,
  origin key, record id). It is kept as long as the database and it is
  "primary wins" (never sent; a record carries its row's origin):

| * | `swarm_row_origins` | primary wins | each node's own record of where the rows it applied came from |

- An origin names the node as `<name>@<generation>`. The generation is a
  machine-local counter (`memory/swarm/generation.json`) that increases once
  per return when the return moves the node's files aside. A key of a row is
  valid only while its node serves the same files: after a return the node's
  new files have other rows under the old keys. The property test found this:
  without the generation, a row of a node's second return was resolved through
  the mapping of its first return and replaced another row.
- A record carries its origin (the sender's own row: the sender at its
  generation; a row the sender applied from another node: that node's origin)
  and its references (`rules::REFS`) as identities: `base` (a row both had at
  the base, the same key on both) or `node` (a row first written by a node,
  with its key there). The primary resolves each reference through its
  origins table, in the target's own database (also across databases). A
  reference to a row that has not arrived refuses the record for now; it is
  sent again (records go in dependency order, `rules::depth`).
- A record whose origin is the node it is sent to, or a row applied there
  before from the same origin, is that row: never a new row; the table's rule
  decides an update; a row removed there since is not brought back.
- With no certain base, a row that is the same in the primary's copy (every
  column both have, machine-local columns aside) is a `base` row.

**Reference columns.** `rules::REFS` lists 80 reference columns: foreign
keys, cross-database ids (for example `tasks.delivery_ref` → whatsapp.db
`outbound_queue`, `skill_uses.task_id` → tasks.db), ids in text with a prefix
(`started_ref`: `task:`/`run:`), id lists in JSON (`briefs.item_ids`), numbers
in text (`item_key`) and references that depend on another column
(`suggestion_id` by `target_kind`). `rules::NOT_REFS` lists 36 columns that
look like references and are not (external ids, actor words). The test
`every_reference_and_machine_local_column_is_listed` finds candidates from
every shared table's schema (migrations, the Rust queue tables and the
TypeScript `CREATE TABLE` statements): every declared foreign key (it must
be listed with its target), and every column whose name ends in `_id`,
`_ids`, `_ref`, `_by` or `_key`; a candidate in neither list fails it. The
machine-local candidates are the columns whose name contains `pid`, `tmux`,
`window`, `transcript` or `socket`, or ends in `session_id` or `_path`.

**Machine-local columns (M2).** Never applied, stripped from a record before
it is applied (`rules::MACHINE_LOCAL`, 9 columns in 5 tables): tasks.db
`tasks` (`runner_pid`, `tmux_window`, `session_id`, `transcript_path`);
jobs.db `jobs` (`tmux_window`, `session_id`); chat.db `obsidian_chats`
(`claude_session_id`); whatsapp.db `outbound_queue` (`media_path`); work.db
`items` (`clone_path`). `rules::NOT_MACHINE_LOCAL` lists the columns with such
names that are not.

### The base (H4, M3)

When an answer first names a node it copies its replicas (the promotion copy)
and records each one's content hash in `memory/swarm/take-over.json`. A
returning node asks the primary for these hashes over the signed route
`POST /v1/swarm/take-over` (body `{}`, answer `wire::TakeOver`, checked for
its node and receiver). It uses as base its own file with that hash: the
promotion copy, a kept file, a candidate, or a candidate whose receipt never
came (kept under `sent/<peer>/unconfirmed/` until a later confirmed transfer).
The match is copied to `memory/swarm/return-base/` and frozen for the return.
With no match there is no certain base: the node waits for the primary's copy,
every database waits with it (references are identified across databases),
and every difference goes to the agent and the operator; nothing is re-added
automatically. A table whose rule sends nothing (the schema ledger,
counters) sends nothing in either case, and the request table keeps its rule
(a request id names one request on every node); the property test found
both. Each
return compares each database once (M3).

### The rest

- H2: the primary stores each record's complete outcome, with its mapping, in
  the request table (prefix `swarm-change:`) in the apply's transaction; a
  repeat answers the same outcome.
- H3: a returning node that is named closes its open records as superseded and
  ends its return without moving a file (its own files serve). Records the
  other node already applied stay applied; the rows they changed travel back
  as that node's records when it returns.
- H7: the build feature that turned the interlock off is removed. Integration
  tests use test instances (`nucleus/tests/common`); `interlock_it` asserts
  that the binary built with all targets refuses `[swarm] enabled = true` in a
  workspace that is not a test instance.
- M1, the orders: tasks `queued < running < interrupted < done = failed =
  cancelled` (a finished state is never replaced; "interrupted" is the
  primary's estimate, so a finished state wins over it); outbound rows
  `pending < in_flight < failed < sent`; reminders by their schedule slot
  (`next_fire_at`), never by wall-clock times of two machines; a one-shot
  fired stays fired. The rows:

| tasks.db | `tasks` | later state (queued < running < interrupted < done = failed = cancelled) | see above |
| whatsapp.db | `outbound_queue` | later state (pending < in_flight < failed < sent) | an unknown send (`in_flight`) becomes pending once; failed stays failed (L2) |

- M4: the last step is journalled (`memory/swarm/return-end.json`); a crash
  inside it is completed by the next step; "may be primary" is reported only
  after every moved database's clone was received and verified.
- L1 base copies by temporary file and rename; L3 a column only one file has
  is not a difference; L4 the report counts unknown sends
  (`ReconcileCounts.unknown_sends`); L5 the route limits records per sending
  node per minute; L6 the stored outcome; L7 the TypeScript stores set WAL
  only in `openGatedDb`, after the role check allowed the write.

### Tests

H1 `store::s10_fix_tests::h1_a_child_row_follows_its_reminder_to_its_new_id`;
H2 and H6 `swarm::s10_fix_tests::h6_a_reference_across_databases_is_resolved_on_the_primary`;
H3 `swarm::s10_tests::h3_a_node_named_again_supersedes_its_records`;
H4 `swarm::s10_tests::the_base_is_the_file_the_primary_took_over_with`;
H5 `swarm::s10_fix_tests::h5_a_row_whose_origin_is_this_node_is_not_added_again`;
H7 `interlock_it`; M1 and M2 `swarm::s10_fix_tests::m1_a_finished_task_wins_over_interrupted`;
M3 `m3_one_comparison_per_return`; M4 `m4_the_last_step_is_completed_from_its_journal`;
"fired stays fired" `store::s10_fix_tests::a_fired_reminder_stays_fired`.

**The property test** (`swarm::s10_tests::the_property_over_random_cut_offs_and_returns`):
seeded and reproducible, two nodes with whatsapp.db and tasks.db and the real
rules. Each run has 30 random steps: writes (outbound rows, tasks that name
them through `delivery_ref`, rows marked sent), clones with one receipt in
three lost, cut-offs with a take-over, returns stepped one to three records
at a time, and a returning node named again. The agent's runs are 0, so held
records go to a simulated operator, who keeps both rows when the tokens
differ, applies the returning version of the same row, and keeps the
primary's row against a delete. Afterwards every return is completed and the
primary clones to the other node. It asserts: every written row once on the
primary, every task's reference names its own row, both files equal. Normal
count 25 runs; `NUCLEUS_PROPERTY_CASES=<n>` for the larger count.

**Not covered.** Three nodes; jobs.db, reminders.db, work.db and the other
databases in the property test (they have their own tests); a crash between
an act and its record inside the owning modules (the property test cuts off
between steps only); returns with no certain base are decided by the
simulated operator, so the property there depends on the operator's choices,
as the ruling states.

## Package S11: reconciliation by an agent

**Second S10 fix-round ruling on final states (supersedes the original
"only reversible decisions" text below).** Every decision and every undo
has the owning store's terminal-state floor, checked in its write
transaction. A sent message, a finished task, a fired reminder (including
its already advanced recurring schedule slot), or a closed/merged run
cannot become pending, due or open again, and its recorded terminal row
cannot be deleted by an inverse. A forward choice that crosses this floor
is not offered. A choice whose inverse would cross it is shown to the
operator with **cannot be undone**, stored with that reason, and its undo
is refused by name. The agent is offered only reversible choices; terminal tiers also cannot regress (sent to failed, or done to interrupted). A record
with only an irreversible change goes directly to the operator. There is
no operator exception: an intentional new send or task retry uses the
normal command and its new row/permit. Historical decisions without the
new label still face the floor when their inverse is written.


The records no rule covers are decided on the primary by an agent, then by
the operator once (`core/src/swarm/agent.rs`, ruling D-S11.1). The dashboard
part is not on this branch (below: what the join adds).

### Fewer tables for the agent: 40 before, 19 after

The design gives the agent "the rows no rule covers"; the operator is asked
only what needs him. 21 of S10's 40 "agent" tables got a rule (three new
rule kinds: "both kept, by a natural key"; "both kept, a changed row to the
agent"; "settled state wins", with the owning module inserting an open row
of the returning node in the final state its bot gives it at a restart, so
applying sends nothing):

- settled state wins: `chat_turns`, `chat_inbound`, `pending_plans`,
  `pending_classifications` (whatsapp.db), `jobs` (jobs.db);
- both kept, by a natural key: `work_inbound` (chat, message id),
  `agent_corrections` (profile, session, quote);
- both kept: `obsidian_chats` (added without its Claude session),
  `obsidian_messages`, `killlist_senders`, `review_runs`, `trusted_files`;
- primary wins: `recommendations`, `outages`, `notices`,
  `knowledge_reviews`, `confirmations`, `choice_waits`;
- both kept, a changed row to the agent: `suggestions`,
  `knowledge_suggestions`, `agent_review_items` (a new row is kept; a status
  the operator changed on the returning node is two versions of one row).

The 19 that stay "agent", each because two versions of one row need a
judgment: `documents` (the row names a file stored only on the node that
received it); `arrivals` and `assignments` (an arrival may have started
work on both nodes, or on neither yet); `auto_edits` (an automatic change to
a file on the returning node only) and `auto_reviews` (names its change's
suggestion of either kind by an undeclared integer id); and the work
pipeline's run family, decided as a whole per run: `runs`, `items`,
`run_transitions`, `run_messages`, `run_comments`, `run_reviews`,
`run_tasks`, `item_transitions`, `item_deps`, `plan_versions`,
`inbound_commands`, `join_intents`, `rejoin_intents`, `level_choices` (each
names a run or item by an integer id that collides between nodes; a child
row decided apart from its run could attach to another run; which node's
progress stands, and whether a branch or comment it published is kept, is a
judgment). The rules table of "Package S10" shows the current rules.

### The flow

1. The returning node sends an agent record over S10's route marked
   `for_agent` (the table's rule, a changed row of a "kept, else agent"
   table, or any difference when no base is certain; the mark can only send
   a record to the agent, never past a rule). The primary keeps it in
   `memory/swarm.db` (`held_records`, one `returns` row per return of a
   node; migration 7) and answers `held`; the returning node keeps it
   waiting and asks again every `[swarm] held_every` (default 30 s) until
   the answer is `applied` (with the D-S10.1 mapping) or `already` (the
   primary's row was kept). It stays returning until its last record is
   closed; the primary serves throughout.
2. On the primary, after every stored answer, `agent::step` (the reporter)
   takes a permit (`gate::permit_with`, `ActionKind::ReconcileTask`, the
   ordinary act maximum) and, per open return, reads its running run or
   starts the next with the pending records: at most `[swarm]
   reconcile_agent_runs` runs per return (default 2).
3. The run is an ADR-033 task (`agent::TaskRunner`): level `hard` through
   the table of models and the usage guard (`models::table_at`,
   `usage::ingest_limits`, `usage::guard::verdict_at`, `models::choose(…,
   "hard", …)`; held or used up: it starts at a later step and does not
   count), created with `tasks::create_dispatched` (origin and requester
   `pipeline`, the choice in its links, kind `swarm-reconcile`) with the
   read-only profile in the empty folder `memory/swarm/agent-work`, launched
   with `tasks::launch_worker`. One session per run.
4. The brief (`agent::brief`): code-owned text (what the records are, the
   data rules of `briefs::data_rules_text`, the four actions with their
   code-owned meanings, the exact answer format), then per record the code
   parts only (record id, table, database, the rule's reason as the table's
   kind, the change, the offered actions) and one `briefs::Fence` block with
   the returning node's row before and after and the primary's row now.
   Nothing of a row is outside the fence.
5. The answer (`agent::parse_answer`): `{"decisions": [{"record", "action"}]}`
   (a fenced code block accepted) with no other keys at either level, one
   decision per record of the run, each an action offered for that record.
   Anything else refuses the whole answer; the run's records then wait for
   the operator. A run that ends without an answer does the same. Nothing of
   the answer is applied but the actions, and nothing of it is rendered.
6. Each decision: the options are computed again from the primary's row at
   that moment; the decision, its evidence (the record, the primary's row at
   the decision, who decided, the agent's task) and the inverse are stored
   first; then the action is applied through the owning module's write
   function (`changes::apply_record_exact`, `Rule::Exact`) in one
   transaction with the record's id. A failed application gives the record
   to the operator with the error.
7. "ask operator", a refused or failed run, the last run used up, or a
   failed application: the record waits for the operator. One needs-you item
   per return (`needs_you::sources::SwarmReturns`, `Pending::SwarmReturn {
   records }`, the node's name as source text), whatever the number of
   records or runs. He decides with `nucleus swarm return list` and
   `nucleus swarm return decide <record> <action>` on the primary, from his
   own terminal only (the caller check: `Role::Operator` and a human
   terminal). "ask operator" is not his action.

### The actions and their inverses

| Action | Offered when | Applies | Inverse (stored before) |
|---|---|---|---|
| `keep-primary` | always | nothing | nothing |
| `insert-as-new` | an insert or update whose key is free here; or a taken single integer key (then under the next free id, the mapping in the answer) | insert of the returning node's row | delete of that row |
| `apply-update` | an insert or update of a key this node has, with other values | update of this node's row to the returning node's version | update back to this node's row as it was |
| `ask-operator` | the agent only | nothing; the operator decides | nothing |

A delete of the returning node is offered only `keep-primary` (and to the
agent `ask-operator`); a table keyed by the rowid only `keep-primary`.
`agent::undo` applies a stored inverse and gives the record back to the
operator. No action sends, fires or starts anything: each changes the one
row only (tested for each action: no outbound row, no task).

### What the join adds for the dashboard

The library functions the page calls are here: `agent::open_records`
(the records waiting for the operator with their code-built options, the
returning node's row and this node's row as data), `agent::decide`,
`agent::undo`. The join adds, with the main branch's route registration and
access classes:

- a read-level route `GET /swarm/api/returns`: `agent::open_records`;
- act-level routes `POST /swarm/api/returns/decide` (`{record, action}`,
  `agent::decide`) and `POST /swarm/api/returns/undo` (`{record}`,
  `agent::undo`), behind the operator gate of every act route;
- the page `/swarm/returns`: a decision board of the code-built options per
  record (the P12 pattern), the rows shown as literal text, never markup;
  the needs-you line's route points to it (`/needs-you` on this branch);
- the generated wire types of `OpenRecord` and `Action` (ts-rs), and the
  history of decisions with their evidence from `held_records`.

The agent's task start takes the permit of this branch
(`gate::permit_with`); with the send gate of the main branch the join puts
the task start behind that gate's task-start check as every task start on
the primary.

### Tests

`core/src/swarm/s11/tests.rs` (each with a time limit):
`the_brief_has_no_row_text_outside_the_fence`, `each_refusal_of_the_answer`,
`each_action_and_its_inverse` (applied, undone, rows equal; no message, no
task), `one_needs_you_item_for_many_records` (eight records over two runs:
one item; nothing without a permit), `the_run_limit`,
`the_rules_that_replace_the_agent`, and
`a_return_decided_by_the_agent_and_the_operator`: two workspaces, the
primary's node daemon, a fake session; one record applied by the agent, one
"ask operator" record decided by the operator, both closed on the returning
node, the return ends and the node may be primary after the next clone.
The operator's terminal check is the caller check every operator command
uses; it has no test of its own here.

### Decisions beyond the plan and the rulings

- The new rule kinds, and the settled insert done by the owning module.
- A record waits in `held` on the primary and is asked again every
  `[swarm] held_every`; the primary never sends to the returning node.
- The options are computed again when a decision is applied, so the stored
  inverse matches the row at that moment.
- A return's records are sent parents first (`change_records.ord`, the
  depth in the file's foreign keys).

### Changes for a live instance

With `[swarm] enabled = false`: none. With it on: `memory/swarm.db`
migration 7; the settings `reconcile_agent_runs` and `held_every`; both
nodes need this build.

## Package S11, fix round

The reconciliation session uses the one-shot profile with tools, MCP
servers and slash commands disabled. With a certain base, the agent
decides only changes to single-row skill suggestions, knowledge
suggestions and monthly agent review items. A return without a certain
base goes to the operator. Decisions carry their inverse in the target
database. Updates check the primary row they were based on. Undo checks
the complete after-image as it was written, and final states with a known order
cannot move to an earlier state.

The agent step runs outside the report loop with a timeout. A pass
groups records into briefs by size. A failed start uses the pass and
moves the affected records to the operator. The primary starts after a
quiet interval. If sending pauses longer than that interval, late records
may use another pass or go directly to the operator. The state walk exercises
pending → in-run → applied, in-run → operator after an action becomes
unavailable, operator → applied, applied → operator after undo, and
decided → applied after a restart. The return test exercises reopening
under the same node and term. Needs-you uses that return ID.

Returning-only runs and intake arrivals write stopped heads with their
transfer journal in the owning database. Three object families also need
their dependent rows before they can be visible:

- Returning run tasks follow the run into `tasks.db`. The run is written
  first, task heads and their events, links and outbox records follow, and
  the run-task references resolve to the resulting IDs. Running and queued
  tasks arrive interrupted. Task readers check both journals so closing
  the task-store journal before the work-store journal cannot expose the
  task while its run is hidden.
- An automatic edit records the ID of its approving review. The migration
  links older rows only when the stored answer and draft identify one
  review for one edit. An edit without a known review is held in the
  return's existing needs-you item. The skills page labels it “review not
  identified” on its original machine and code cannot revert it. A
  transferred edit stays hidden until the review is received and linked.
- A document arrives with its header hidden. Audit rows and bounded
  payload parts follow the header. The primary checks that the parts are
  contiguous, match the byte count and match the stored SHA-256 before
  exposing the document. The dashboard can serve finished payloads from
  the document store and the bot can rebuild its file cache from them.
  A missing or unverifiable source payload holds the document for the
  operator.

The work tick and run lookups, reminders' needs-you reads, intake arrivals
and retry, learner apply and revert, document lookup and delivery, and
dashboard work, task, skill and document routes treat in-progress objects
as absent. Allocated IDs and row outcomes survive replay. The reconciliation
step resumes recorded decisions and verified return completions after a
restart. The completion journal in `swarm.db` survives a stop between
databases. Each object's final state and completed journal entry are
written together in the database that owns its head.

The returning node sends its return term and per-database digest of closed,
acknowledged record ids to the current primary. The primary checks its
receipts in each shared database (`swarm_return_receipts`), closes its held
return and signs the acknowledgement. The returning node keeps refusing clones until it verifies
that acknowledgement. A new primary whose replica has the corresponding
receipts can answer. A mismatch keeps the return open. A return with kept
versions keeps its operator item until the operator marks the evidence seen.

A worker keeps a window and sends its parts in order. The primary stages
the parts, then applies the writes, source stamps and replay journal in
one SQLite transaction when the final part arrives. The worker advances
only after the answer or a recorded skip. Three refusals produce one
skipped-window entry. A suggestion from this path waits for the operator
with the filing node named and the source claims unverified. Forwarded ledger
positions and review marks use IDs scoped to the filing node. Review
finishes use the ID from the matching start in the same window. A
repeated filing uses the journal and does not add evidence or repeat a
review run.

The session index records its machine identifier on insert. Swarm nodes
use the node name from instance settings. A standalone index creates a
durable identifier once. The sweep uses the indexed owner, with legacy
rows belonging to the machine that holds the private index. For a transcript
that has yet to be indexed, the owner comes from its session-start metadata
or the local runner's record that it created that session ID. A workspace
path and a resumed runner log provide no ownership evidence. The index and
sweep leave unidentified transcripts alone. The daily needs-you digest
includes one line with the count. The two-machine test gives both machines
the same path and verifies that only the machine identified in a transcript
reviews it, while neither reviews the transcript without evidence.

### Linux verification

The credential scanner fixture now checkpoints its own writes before
taking the byte-for-byte comparison snapshot. A deferred fixture
checkpoint could previously change the main SQLite file during the
read-only scan.

The Linux-only backup test
`backup::guard::tests::local_probe_refuses_the_root_filesystem` was still
passing a UUID string after `guard::check` switched to `&Policy`. The fixture
now passes `&Policy::Hdd { uuid: HDD.into() }`. The Linux test passed in the
workspace run. That run stopped at the new run-transfer test because its
signed peer list omitted the returning node. The fixture now includes that
node and exercises a restart with the shared parent decision and no local
held parent. The other 2,200 tests that ran passed and 26 were ignored.

The preceding fix round ran all core and dashboard integration binaries
with `backup` excluded. The generations process-table test failed once with
`ExecutableFileBusy (Text file busy)` and passed all three isolated
attempts. The timing failure was observed on Linux.

Six work pipeline fixtures failed on all three isolated attempts with
`usage: git update-ref` and an empty object ID. They all passed after
setting a temporary Git author and committer identity for the test
process. The fixtures use Git on both Linux and macOS.

The follow-up passed 138 swarm tests, including the 25-case property
run of 30 steps per case, and 132 tests across 22 integration binaries
with 10 ignored. The dashboard API passed 201 tests after removing a
temporary Git identity that had overridden the dashboard's fixture
identity. The web build and 299 web tests passed. The WhatsApp bot
passed 341 tests with 5 skipped. API binding generation and the
diff's secret scan were clean.

The completion run executed the whole Linux workspace suite. It reported
2,582 passed, 2 failed and 27 ignored. The usage probe test
`usage::guard::probe_lock_tests::two_probes_at_once_run_one` hit SQLite's
database-is-locked error and passed in isolation. The dashboard inventory
test `every_route_is_gated_or_listed_with_a_reason` caught the new document
file handler missing from the inventory. The handler is listed under the
same private-content policy as the document list and audit. The rerun
passed 9 tests across all 9 integration binaries of the changed Rust
crates, with one ignored.

The filtered run passed 139 swarm tests, including 25 return histories of 30 steps
and six permit schedules of 1,500 simulated seconds. The run-task,
automatic edit and document interruption tests check visibility after
each row and preserve IDs when reconciliation resumes. The dashboard
API passed 202 tests and the web suite passed 300. The bot passed 342
tests with five skipped. API binding generation and the diff's secret scan were clean.

## Join of the final S6, S10 and S11 commits with S3 and S7

Four commits are taken in, in their original order: the S6 fix round, S11,
the every-node learner, and the S10 fix round. The join keeps S3's send gate
and S7's resident-role watch.

Resolved by hand: the single config interlock (`SWARM_TAKEOVER_COMPLETE`,
false, with the load refusal shared by both config loaders); the forward
request environment is removed before runtime threads start while a gate
wait still exits successfully; the learner records a gate wait without
counting a failed review, through its forwarding-aware writer; the deploy
open-site list includes both the promotion and comparison sites; and
swarm.db migrations are 6 (S7 history), 7 (receipt nonce), 8 (S11).
There remains one answer reader, one `memory/swarm/role.lock`, and one
`act_max`. The takeover-hash route is a worker's read of the primary, reason
(e); changes and learner filings act under the receiving primary's permit.
Each filing write takes a new control-unit check. Machine upkeep and the
machine learner retain `swarm = "every-node"`.

S11 adds `GET /swarm/api/returns` (read), `POST
/swarm/api/returns/decide` and `POST /swarm/api/returns/undo` (act), through
`route_policy::Routes`. The deliberately updated class snapshot covers all
three. `/swarm/returns` uses PageShell and InlineConfirm, displays rows and
evidence literally, and offers only the code-built options. The list includes
the stored decision history; the needs-you line links here. Wire DTOs are
generated, with decision timestamps typed as numbers. The reconciliation
task takes S3's session-start permit immediately before task creation and
launch, in addition to its per-step permit.

### The every-node learner's local text reviews

The join exposed a conflict the two branches' separate tests missed: the
machine sweep forwarded its writes, but S3 refused its local model session
on a worker. The coordinator ruled a narrow local-review class: only the
every-node machine sweep and the review of the operator's own local sessions
may start and receive prompts without a primary permit. Both profiles have
no tools, no MCP servers, no skills and no added directories. A tool-enabled
profile cannot use the class. The approvals hook remains in force and still
refuses any outward tool call without a permit. Other jobs' sessions keep the
ordinary gate. The source invariant lists the two callers; adding another
caller fails until it is explicitly listed.

The property protected by the gate is that two nodes never act outward toward
the operator or the world at overlapping times. A model session that reads
local text and returns text is not such an act, as with a builder placed on a
worker by the primary. Its only outside effect is the forwarded filing,
which the primary accepts or refuses under its own rules. No transcript file
is sent to another node. This is the coordinator's specific ruling beyond
the plan's general statement that every session start takes a permit; the
specific ruling is followed. It changes no automatic-application policy.

Tests cover the real machine backend's no-tools profile starting a fake
program on a worker, an outward tool refused by the hook for the learner,
a tool-enabled profile refusing the exception, and other jobs still waiting.
Verification: `cargo check --workspace --tests` passed. The complete Rust
suite ran once: 2648 passed, 4 failed, 28 ignored. The three known session
start-time failures each passed alone three times without a source change.
The other failure was the schema-fence fixture's last-close check: a
multi-connection fixture pool intermittently left WAL sidecars after every
connection closed (also two of three isolated runs). The fixture has one
schema writer, so its pool is now explicitly limited to one connection;
all nine migration tests pass, and the failing test passed three additional
isolated runs (also in the migration filter). The fence's read-only and
byte-equality assertions are unchanged. This is a test-fixture correction
beyond the join's original list, not a relaxation of the fence.

Both permit generators passed at normal counts (6 random schedules and 84
directed schedules), as did S10's 25-case property. The three fault-proxy
scenarios and every dashboard route-class and worker-act test passed.
The dashboard has 305 passing web tests and a successful production build;
the bot has 350 passing tests and 5 skips. All eleven shell test scripts
pass; the deploy script's initial missing `NUCLEUS_TEST_REAL_BIN` was a
verification setup error, corrected to use this checkout's built binary
(49 passing cases), and the real skill-use recorder ran (10 passing cases).
Generated API types and the secret diff guard are checked before the commit.
After the operator's load ruling, newly started builds use at most three
jobs, newly started tests at most three harness threads, and priority 19.
No complete suite is repeated for this join.

### Changes for a live instance

With `[swarm]` off, the machine jobs remain idle and the nightly jobs retain
their old work. The live-instance interlock remains false; this join does not
enable the incomplete takeover half. With it on in a test instance, swarm.db
reaches migration 8 and the dashboard gains the return decision board.

## Package S10, second fix round

The independent review of the first fix round found F1–F9 (seven high,
two medium). Each had a failing reproduction before these changes: nine
failures, no passes, against the joined implementation. No provider,
WhatsApp device, remote machine or installed service was used.

### Changes and the review findings

| Finding | Change |
|---|---|
| F1 | `tasks.task_links.target` when `rel=intake` is the prefixed reference `arrival-<id>` to `intake.arrivals`; real compute, collision, operator decision and application assert its rewritten target. |
| F2 | A deliberately unsent parent becomes an operator dependency group with its child. The board shows the parent snapshots; one journal stores all forward records and inverses before application, applies parents first and undoes children first. Missing mapped/tombstoned parents do not retain an unchecked integer. Group keys are reserved together; a partial application resumes its original journal. The operator can instead keep the committed members and close a refused child; its original journal is retained in evidence and that acknowledgement is marked irreversible. A refusal before any commit leaves the ordinary choices available. Repeated owner refusals reach the operator after `reconcile_refusals` (default 3), rather than retrying forever. A historical inbox parent is imported delivered, so it starts no session. |
| F3 | The signed promotion manifest distinguishes `hash`, `absent` and `unknown` for every shared database. An absent primary file is compared with an empty file of the returning file's schema, and its differences wait for the operator. Waiting for one actual copy no longer blocks other databases' comparison. |
| F4 | The work-event adapter preserves its integer key and origin while deduplicating by `(source,external_id)`. The generic applier records the actual primary key, including natural-key matches, and retains every incoming alias in `swarm_row_aliases`. Canonical origins are preserved; a deduplicated native primary row keeps its original identity. |
| F5 | A promotion invalidates old evidence before snapshot work. Failure leaves an explicit unknown manifest for the new term; the route serves only the currently stored primary's term, under the role lock and gate. The returning node requires that exact term and rechecks its stored answer after the hash request. |
| F6 | Return-end and switch journals recheck the role under `role.lock` before resuming effects. A new primary abandons the old return end, restores archived files only where no serving file exists, keeps current files and write marks, and retains the abandoned journal as evidence. An old switch direction/term is abandoned. Lock ownership follows a Tokio task across threads; a cross-thread drop cannot leave a false reentrant depth. |
| F7 | `tasks.workdir` and `tasks.run_group` join the machine-local filter. Real task application checks both; the value inventory detects private paths and process-group JSON independent of column-name suffixes. |
| F8 | Missing evidence for any database makes the return persistently uncertain: all sending differences require the operator, except the global request-id deduplication table. |
| F9 | Every native row in a clone candidate gets its durable origin before hashing/transferring; existing origins and aliases travel with every clone. A third primary recognizes a cloned row whose send it already recorded. A primary/term change during a partial return reoffers even records acknowledged by the former primary, by origin, under operator judgment. |

The wildcard metadata rules now include `swarm_row_aliases` (primary wins:
all origins naming a row, cloned with that row). Neither metadata table is
an independent outward work queue. The wire manifest retains `hashes` as a
projection for old diagnostics; its explicit per-database states are the
new protocol. Nodes must run this build together.

The verified-clone property also caught a representation mismatch: a
candidate kept a WAL-mode header while the receiver installed DELETE mode,
so its kept hash could not match the next promotion copy. Candidates now
enter DELETE mode before hashing; the real receiver's installed file and
the kept candidate have the same content hash. The board, agent brief and
decision evidence use the resolved local row after an origin alias, rather
than displaying an unrelated row under the returning node's old integer.

### Journal and generation boundaries

The real return end has injectable stop boundaries after its durable
journal, after each archived database, and after clearing returning but
before removing the journal. Production supplies no stop. The generated
three-node history stops there, promotes the returning node before resume,
writes new serving work and reconciles the intervening primary's rows.
Archived snapshots get their old-generation native origins before the
generation advances; otherwise a promotion restoring an archived native
row could relabel it as a new generation and duplicate it later. Return
folder/journal stamps include a random suffix, so two returns in one second
cannot share an idempotence token. Restoring an archive never overwrites a
new serving file or attaches an old WAL to it.

### Final states and S11

The coordinator ruled that final states are a floor for **both** application
and undo. The owning store supplies finality (`TaskStatus::is_terminal`,
`RunState::is_terminal`, the queue's closed/settled states, and the reminder
store's terminal states and advanced fire slot). The floor is checked after
`BEGIN IMMEDIATE`, against the actual existing row and effective write,
including a decision computed before another writer finished the row.
Choices that reopen a final row are omitted for both agent and operator.
Irreversible forward choices are operator-only, labelled **cannot be
undone** when offered and in the stored decision/history; their undo is
refused with the floor's reason. This specifically narrows S11's earlier
"the agent applies only decisions that can be undone" ruling: the agent
still does, while the operator may knowingly advance to an irreversible
final state. The S11 section above records this ruling too.

### Inventory and verification scope

The schema inventory walks registered migrations, Rust WhatsApp tables and
literal TypeScript table statements. Literal SQL failures now fail the
inventory instead of disappearing. A value scan visits every inventoried
column and checks nonempty independent fixtures against known row keys,
including equality, prefixed text and recursively decoded JSON; it checks
private paths and process ids by value as well. The original declared-key
and column-name checks remain. The nonempty value fixtures cover tasks,
intake, work events/items, news items/briefs/votes, learner uses and the
outbound/inbox queues. The generated history separately exercises actual
owning schemas and computed records, not a second merge model.

Manual audit of values not decoded as relational ids: `events.raw_json`
is source payload; `events.labels_json` labels; intake `reading_json` is a
closed kind/profile/level/repository answer (not a row key); work
`conflict_json` is git merge conflict evidence; learner evidence/quotes are
transcript provenance; document/queue quoted-message JSON uses external
message ids; source URLs, git refs, vault paths and free prose are data.
These remain literal evidence and are not rewritten by guessing numbers
inside prose. `news.briefs.item_ids` is the JSON id array that *is* decoded;
its real owning applier has a separate generated alias-resolution property over three source/import/clone files (briefs stay
primary-owned derived data in automatic reconciliation). The value scan is
bounded fixture evidence, not a proof that arbitrary future prose contains
no reference: schema/decoder additions require extending this audit.

### P1–P9 assessment

"Holds" here is under the ADR's assumptions and the stated reconciliation
rules; the tests are bounded histories, not an exhaustive proof of every
possible future schema or external service outcome.

| Property | Assessment | Evidence and limit |
|---|---|---|
| P1: rows and recorded acts survive reconciliation | holds under the stated rules and supported owner migrations | The three-node histories preserve each generated message/task once, preserve the recorded send, and resolve each task's own parent, including a promotion during the return and during end-journal recovery. The old-schema regression preserves a write confined to a new column; migration failure uses the operator path without blocking another database. An actual send with no recorded acknowledgement remains the ADR's accepted unknown-send exception. Operator keep/drop choices are intentional, not a promise to retain discarded rows. |
| P2: exact promotion evidence or the operator | holds | Per-database hash/absent/unknown evidence is bound to the serving term; any missing base or primary change makes the return operator-only. One absent file does not block the other comparisons. |
| P3: references name the correct rows | holds | Conditional text, cross-database integers, natural-key aliases and JSON id arrays have real applier assertions; deliberately unsent parents are decided together. A retained alias to a deleted target refuses rather than creating a dangling cross-database key. New schemas/decoders and opaque evidence still require the inventory/manual audit above. |
| P4: imported and native row identity survives clones | holds | Canonical origins plus aliases are shared metadata, stamped before clone hashing and before an archived generation can be restored. Natural-key deduplication returns the actual key; a third primary does not add a recorded send again. |
| P5: a node named again supersedes the return | holds | Current serving files and write marks remain; a partial end journal is abandoned, not replayed over new work. |
| P6: reconciliation does not apply another node's machine-local fields | holds | Both name and value checks cover private paths/process JSON; real task application and generated imports check cleared machine fields. Provenance exceptions remain explicit. |
| P7: final states never rewind | holds | Owning-store finality and the declared state order are checked in the write transaction for decisions and undo; irreversible forward choices are operator-only and labelled. A recurring reminder's recorded fire/advanced slot cannot be rewound. |
| P8: bounded comparison and recoverable return end | holds | Frozen comparisons stay fixed, refusals are bounded before operator escalation, partial groups retain their journal, and all real end/switch stop boundaries are exercised before role changes. Eligibility waits for verified replacement clones. |
| P9: no build-feature bypass of the interlock | holds | No feature or production bypass was added; the one incomplete-takeover constant remains false, and the existing integration binary checks the real built program. |

The review's L3 schema-evolution counterexample required a further ruling:
the retained base can predate a migration even when both nodes now run the
same build. There is no same-schema precondition. Before comparison, the
hash-selected base and the returning file are copied privately under
`memory/swarm/return-base/schema`, and their actual owning migrations run
on those copies. The kept file and serving file are never migrated here.
Rust uses the registered schema; the three TypeScript-owned databases use
a fixed local schema-only module importing their existing store owners,
without a socket or session. Each migration has the configurable
`base_migrate_timeout` (default 60 seconds).

Migration defaults are materialised on both private sides, so defaults
alone do not become changes. A value written only in a newly added column
does become a change. A failed migration records its reason privately and
uses the existing no-certain-base/operator path for that database; other
databases continue. The conservative decision beyond the ruling is that
schema evolution itself makes this return operator-only: an ordinary
status tie must not silently discard a new field. Unknown columns in an
owning applier's write or key are refused as `unsupported-column`, naming
the columns, and immediately routed to the operator rather than filtered
away. The regression exercises an old tasks base, migration defaults, a
new `delivery_ref` write and its real operator application, plus a failed
base migration alongside a second database's successful comparison.
The private snapshot also retains its certainty kind. Normalising a
primary copy never turns it into a hash-matched base: reference identity
uses whole shared-row equality for that copy and otherwise retains the
returning origin. Both generators caught a collision when that distinction
was initially missing; the small regression now checks the actual computed
reference and its final owning-store application.

### Verification

The nine original reproductions failed before the fixes. The focused
regressions now pass, including the actual imported event's mapping, the
real colliding intake link, a missing primary database applied by its owner,
all repeated-refusal states, and a partial news dependency group with a
retained journal/operator exit. The schema inventory visits **1,001
columns**, with **31 nonempty independent fixture cells** checked by value;
the named-key and declared-FK inventory still runs too.

The two-node generator passes **25 and 100 cases** (30 generated operations
per case). The new three-node generator passes **25 and 100 cases**: real
promotion storage; real sender candidates; verified receiver installation
and signed receipts, including lost receipts; a database created on only
one node; colliding integer keys and conditional text references; three
promotions; takeover during a partial return; and each real return-end
journal boundary before a role change. Persisted record states are audited
after generated transitions. The separate real news-owner JSON property
passes **25 and 100 cases** over three source/import/clone files, with 1–3
aliases per array. Derived news
briefs remain primary-owned; that property exercises an explicit operator
application rather than changing their automatic rule.

The dependency-order mutation sets every depth to zero: the new regression
fails by asserting that the first actual sending unit was a task instead
of its outbound parent (exit 101, not a build failure). The source was
restored byte-for-byte before subsequent checks. This catches the mutation
that the previous 16-test suite missed.

The single complete workspace run reported **2,669 passed, 3 failed,
28 ignored**; all 1,879 core tests passed. One failure was the existing
direct-SQLite-open invariant: the new native-origin snapshot writer now
uses the common gated opener, and that unchanged invariant passes alone
three times. The two route-class failures and the real-recorder shell
failure were caused by editing the example setting after the running
binaries had compiled; rebuilt route binaries and the real recorder pass.
No known load-sensitive test was changed. The final schema filter passes
38 tests, plus the separately added collision regression; the S11 filter
passes 7, outward-site invariants 5 and schema/owner checks 7. The final
100-case generators pass together in 460 seconds. The initial focused run
of the migration work caught the primary-copy certainty bug described
above; its directed regression and both normal/larger generators now pass.

The web tests pass **306 tests in 29 files**, the web bundle builds, and the
bot passes **351 tests with 5 skipped**, including the private migration
module test; its TypeScript build passes. All **11 shell suites** pass,
including the rebuilt real-recorder run. The fault proxy's three scenarios
pass in the workspace run. API generation and `check:api` are clean, and
the final `cargo check --workspace --tests` passes offline. The complete
diff from the join's starting commit passes `tools/check-secrets.sh`.
Build the local bot before running the Rust S10 filters: their temporary
workspaces deliberately use that same built TypeScript owner module,
rather than a second schema implementation in Rust.

### Changes for a live instance

With swarm off the return engine still does not run. With it on, all nodes
need this protocol/build; `swarm.db` migration 9 adds refusal counts and the
stored irreversible-decision reason. Existing shared databases acquire the
origin-alias metadata in their owning write transactions or clone
snapshots. New per-machine files are `return-context.json`,
`uncertain.json` and abandoned-return-end evidence, under `memory/swarm`;
they are not cloned databases. The default `reconcile_refusals = 3` is in
the example, alongside `base_migrate_timeout = "60s"`. The bot build must
include the local schema-only module; if it is unavailable, reconciliation
uses the operator path rather than guessing a schema. The existing
interlock, the one role lock and the one act
maximum remain.


## Package S9: WhatsApp, a device per node

### Changes for a live instance

The S7 `connectsOnThisNode` hook now uses S3's gate. The WhatsApp job is
`every-node`: a worker waits before opening any shared bot database, turn,
drain or chat session. A primary takes a connection permit before constructing
the socket and renews a resident lease every half watch period (bounded also
by `act_max`). Demotion, an unreadable role or expiry ends the socket within
one watch period and before the held lease expires, stops the drain, closes
the bot's chat windows and exits. The existing keep-alive job restarts a
standby process, following S7's resident pattern. Promotion therefore opens
the newly cloned database files afresh. The socket wrapper calls `end`, then
cuts the local transport if necessary; it never waits for the peer's close
handshake and never logs out or deletes credentials.

The device directory `messaging/whatsapp/auth/` is machine state, including
two SQLite ownership locks (`bot.guard.db`, `device.guard.db`), its private
weekly schedule and a marker for a remote unlink observed by the primary.
Process death releases ownership immediately. Diagnostic scripts take both
locks, refuse while any bot is running (including standby), and take S3's
primary permit before connecting. Missing credentials, or an observed unlink,
report `may_be_primary=false`, reason `NoWhatsAppDevice`; test instances use
fake/file transports and need no physical device. The load-time takeover
interlock remains closed for live instances until the remaining packages
are complete. No live instance was enabled or linked by this work.

S9 additionally refuses the legacy control-plane move's export scan/import
when swarm is enabled: that older operation copies device credentials and
cannot preserve the per-machine contract. Its swarm-off behavior remains.

### Offline messages and the dashboard

With swarm enabled, `notify`, `append` and future batch types enter one serial
queue. Batches received before the connection opens wait until the existing
allowlist setup completes; queued messages are ordered oldest first. A later
batch joins the queue before the next handler. Messages not yet delivered by
the transport cannot be ordered ahead of those already handled. Every admitted
message then uses the existing target policy, secret filter and turn engine.
Shared `seen_messages` statuses other than `received`, backlog records and
`sent_messages` ids suppress a second turn. A received but interrupted turn
can retry. The seen-message return rule now keeps settled statuses over
`received`, so an old replica cannot regress that deduplication evidence.
The backlog ledger itself is a both-kept shared record.

A message strictly older than the configured limit (never more than 24 hours),
or without a valid positive timestamp, records an `ignored_backlog` seen status
and a bounded preview in `whatsapp_backlog`; it starts no turn, queues no reply
and sends no acknowledgement of its own. Exactly 24 hours is admitted.
GET `/swarm/api/whatsapp-backlog` is a read-class route, reading an existing
replica without migration. `/swarm/whatsapp-backlog` uses the existing dashboard
PageShell and visual classes to list the most recent 200 records; it has no
reply action. API timestamps are generated as `number | null`.

The plan explicitly accepts one duplicate when the old primary answered a
message after the last clone and that evidence never reached the new primary.
The fake scenario counts this case separately; it does not claim exactly-once
behavior across missing replication evidence. With swarm off the old `notify`
handling, file sender, handshake behavior and turn engine remain in place.

### The worker's weekly connection (D-S9.1)

A worker with a fresh verified answer naming another node (or nobody), an
already linked device and an open restore gate can make a short connection.
An answer naming this node never takes this exception, even if its send permit
is refused under a promise. Unknown, expired and unreadable roles connect
nothing. A primary never runs this exception; promotion first closes it.
A private persisted attempt time prevents each process restart from reconnecting.

The wrapper constructs the pinned library's lower-level socket, removes every
decoded-node callback except local close/error handling, destroys the complete
application event buffer, uses a private copy of credentials and a read-only
key store, and exposes only `alive` and `end`. It installs no handler to store,
reply, acknowledge, mark read or send presence. It takes no send permit and
has no socket or send interface. Auth/version setup and the connection share
one bounded window. WhatsApp sees an already linked device authenticate,
transport keepalive, then disconnect; it receives no application message,
receipt, read or presence from this connection. The silence audit is pinned
to Baileys 7.0.0-rc14 and must be reviewed when that dependency changes.

**Written from documentation:** fact F5 in the supplied rulings, attributed to
WhatsApp's help pages, says up to four linked devices can connect, an inactive
linked device is disconnected after 30 days, and all devices are logged out
when the phone is unused for 14 days. D-S9.1 therefore chooses a weekly
connection. The library-level claims above were checked against the installed
pinned source. No claim that a real service resets its inactivity timer has
been experimentally verified here; real-device F4/S14 acceptance remains an
operator test. The more specific D-S9.1 ruling overrides the original §2.6
sentence saying a worker never connects; the ADR now states the exception.

Settings under `[swarm]` (all positive durations):

| Setting | Default | Bound |
|---|---|---|
| `whatsapp_backlog_max_age` | `24h` | at most 24h |
| `whatsapp_keepalive_every` | `168h` | less than 30 days |
| `whatsapp_keepalive_for` | `10s` | less than the weekly interval |
| `whatsapp_connect_timeout` | `30s` | S3 also bounds the handshake permit |
| `whatsapp_link_timeout` | `120s` | manual linking window |
| `whatsapp_stop_timeout` | `5s` | local chat-session stop window |

Role safety uses the authoritative S3 boot clock; timers use monotonic elapsed
time. Wall time is used only for the private weekly cadence and message age.
A clock rollback makes a weekly attempt due, never grants a primary permit.

### Operator steps (each node; nothing linked by this package)

1. Build the bot locally. Keep swarm off while this build's takeover interlock
   is closed. Stop that node's WhatsApp bot through its existing job manager.
2. On the first node, run `nucleus swarm whatsapp-link` in the operator's own
   terminal and scan its QR with the account's Linked Devices screen. On the
   second node, run the same command there and link a **second** device.
   Pairing is bounded, holds exclusive ownership and installs no message
   handlers. It never links a device in a test instance. With swarm enabled
   in a future complete build, this command also requires the primary permit.
3. Never copy or sync either auth folder. Keep credentials and private guard /
   schedule files out of the vault, replica set, file-sync configuration and
   backup bundles shared with another node. For an already unlinked device,
   preserve its old auth folder privately on that same machine before manually
   pairing again; no automatic removal or logout is added.
4. Generate the updated job templates through the existing deployment flow:
   WhatsApp runs on every node. This package writes only repository templates;
   it registers or changes no installed job. Before running `send.ts`,
   `check.ts` or `list-groups.ts`, stop the bot on that primary first.
5. Read ignored old messages on the dashboard. Investigate an unlinked-device
   report manually. Real-device and muted-group acceptance is deferred to S14;
   this implementation and every test made no WhatsApp connection.

### Automated evidence

The third transport `fake` is selectable only in a test instance, with
`[whatsapp] transport="fake"` and `fake_script` naming a file inside that
instance. Its versioned local script delivers connect/open/disconnect,
`notify`/`append` batches and server acknowledgements. The fake's hostile
default message, receipt, credential and presence handlers are removed by
the exact same silent-worker wrapper. Its observations and outbound file
are local; no socket to WhatsApp or model provider exists in this transport.

The Rust S9 scenario starts the existing test decider and two fault proxies,
gets signed answers for A → B → A, and feeds them to two TypeScript residents.
It uses the actual stores, inbound gate, outbound drain and file sender,
clones the real shared SQLite files, and asserts each transition: at most one
normal device, a weekly worker that sends/stores nothing, cloned messages
answered once, two stale/undated records without turns, and retained server
acknowledgements. It produces seven reply lines and counts the one deliberately
uncloned completed reply duplicate accepted by the plan. Frozen-clock tests
cover permit-before-construction, handshake expiry, elapsed setup, demotion,
lease expiry, weekly duration/cadence/restart, the 24-hour edge and the manual
link window. Separate process-death tests prove ownership release. Existing
swarm-off and target-policy tests remain part of the bot suite.


The complete S9 run exercised every workspace integration binary and both
swarm generators at their normal counts: S2b six random / 84 directed
schedules, S10 25 histories per generator (and the JSON-owner property at 25).
It reported **2,683 Rust passes, one failure, 28 ignored**; all S9, outward-site,
route-class, owner inventory and fault-proxy scenarios passed. The one Rust
failure was the existing simultaneous usage-probe test: `SQLITE_BUSY` while
two calls initialized a fresh database before acquiring their probe lock.
S9's verification fix moves the existing lock ahead of the database open /
migration, keeps the original concurrency test unchanged, and adds a bounded
regression: a busy probe creates no database and starts no probe. This is an
additional change beyond the S9 plan, justified by the complete run's failure;
it changes no probing interval, role permit or provider behavior.

The web run had 307 passes and one stale sidebar-list expectation after adding
the return/backlog links; that explicit expectation was updated. The product
build passed. The bot had **375 passes / six skips** (the sixth is the local
scenario invoked separately by Rust), both bot builds passed, all **11 shell
suites** passed, including all ten recorder cases, and `check:api` passed.
The complete suite was not repeated after these two fixes; the repaired Rust
filters, original concurrency case in isolation, web tests, workspace check,
API generation/check and diff secret scan supply the final verification below.


An unreadable private weekly schedule does not invent a recent connection:
it logs the uncertainty, preserves the file while the role is unknown, and
attempts a bounded silent connection only once a fresh answer proves this
node is a worker. Only that new measured attempt replaces the unknown time.
No user data is reconciled or guessed in this recovery. This is an explicit
S9 implementation choice under the coordinator's no-silent-loss/no-guess rule;
all uncertain **message** timestamps stay on the operator's backlog board.

Final fixes: **eight usage-guard tests passed**, including the new cold-start
regression, and the original simultaneous-probe case passed **three isolated
runs** unchanged; **308 web tests in 30 files passed**; the final workspace
check and API generation/check passed. The role/socket focused suite and final
secret scan are recorded at commit completion.


At completion the final bot build and **32 focused role/socket/backlog/guard
and outward-site tests passed**, including the additional corrupt-cadence
regression added after the complete bot run. The final real-decider / two-fault-
proxy S9 scenario passed again: A → B → A, **seven reply lines, one explicitly
accepted uncloned duplicate, two stale records, zero weekly application calls**,
and a retained server acknowledgement. The whole diff from the dispatch base
passed `tools/check-secrets.sh`; no worktree-local Cargo target was created.
No test, pairing command, diagnostic or operator step connected to WhatsApp,
a model provider, another machine, or installed/registered a service. The
remaining real-device F4/S14 acceptance is explicitly left to the operator.

## Package C7: the third runner

OpenCode V2 is the third program, behind `Session::spawn` and `AgentRun`.
No provider was selected and no real program or provider was run. D7.1
(provider selection and its terms) and D7.3 (the first real call) remain the
operator's decisions. The example's provider is invented and its endpoint is
localhost. The program was not installed on the build machine.

### Start, confinement, choice and result

- `[agents] opencode_bin` is the operator's canonical absolute executable
  path; `opencode_sha256` is its lowercase SHA-256. Both are required. The
  runner checks the hash immediately before **each** start, including
  `--version`, whose five-second bounded output must be a stable numeric
  `2.3.patch` from the closed major.minor list. Another minor, major or
  unrecognized format is `task-runner-version`. Every new binary pin, even
  a patch, requires reading its released allowlist again (see the fix round).
- The process starts with an argument vector, no shell:
  `run --standalone --format json --model <provider>/<recorded-model>`.
  Its one brief (including the system text) goes on **standard input**, which
  is then closed. No prompt is put in a command line. The start and each
  prompt use exactly Codex's permit helper, `claude_session::session_permit`:
  `SessionStart` / `SESSION_START_MAX` (10 seconds), and `SessionPrompt` /
  zero. The primary's signed placement is the same exemption as C3.
- Every process, the version check included, is wrapped by
  `sandbox::command::wrapped_program`, put in its own process group and given
  `NUCLEUS_WORK_COMMAND`. A task records the run group in its row, as in C3;
  cancellation, timeout, normal completion, drop and the existing sweep end
  the marked group. The private server inherits that group and marker.
- No line of `core/src/sandbox/command.rs` changed: **zero sandbox argument
  lines changed**, on Linux or macOS. C3's runner profile is reused without
  widening it. Reads are default-deny (system runtime paths and the pinned
  program's folder and immutable config); only the clone and this run's mode-0700 `run/` folder
  are writable, and the temporary folder is private. The instance's `.env`,
  memory, other clones and credential folders are outside that read set.
  Linux still shares host networking and its abstract Unix sockets, the C3
  limitation; the filesystem socket paths of the host are absent.
- On macOS this runner always refuses with `task-runner-platform`, even with
  `windowless_runners_on_macos = true`: its private server requires a
  loopback connection, which that runner profile denies. The coordinator
  ruled this after the transport check; Codex's opt-in rule is unchanged.
  A macOS node does not report this runner. Placement also checks the node's
  OS and requires Linux; without a Linux placement the item waits before a
  task is claimed, so this is not an attempt.
- Each `[[models.provider]]` for it has `runner = "opencode"`,
  `main_vendor = false`, a required `no_training` record, explicit allowed
  model ids, `max_sessions >= 1` (the example starts at one), `endpoint`, and
  `key_env = "NUCLEUS_PROVIDER_<NAME>_API_KEY"`, exactly derived from its
  slug, and `no_training.endpoint_host` tied to the canonical endpoint host.
  Default-model selection is refused; absent recorded `state_root` is refused.
  The credential is read only from this instance's `.env` through the
  settings module's dotenv reader; there is no inherited-key fallback.
  The initial protocol is the program's built-in compatible HTTP runtime
  (`@opencode/ai/providers/openai-compatible`), not a selected provider.
- Load validation and `models::choose` exclude this runner from lead/hard,
  including a table fabricated in memory with `main_vendor = true`.
  `models::choose` reuses the session-limit fallback/wait rule; the count is
  of queued/running dispatcher-owned pipeline task links, never caller
  links. The C2 approval check requires main vendors for every item's level,
  so a simple plan that may use this runner waits for the operator. Gate
  facts also inspect every builder's recorded runner: a run that used this
  runner is never merged by code (D7.2), even if later turns used another.
- Instance check adds **Low-cost providers**. All configured third-runner
  endpoints, including unused providers, must be literal localhost,
  `127.0.0.1` or `::1` in a test instance; a public endpoint makes the row ON
  and refuses the instance. The same endpoint check runs before every
  version/start, and the generated config must still match that selection.
- The answer comes only from stdout JSON `text` events. Tool and reasoning
  events are discarded, text is bounded at 256 KiB, and the task applies its
  existing 60,000-character result bound. Malformed/oversized records fail
  closed. Stdout `error` events (V2's failure format), or bounded stderr of
  a failed process, map closed login/limit/model lists to
  `task-runner-login`, `task-runner-limit`, `task-model-unavailable`; other
  failures are `task-runner-failed`. Successful answer text mentioning those
  words is still an answer. No raw provider error is copied into the reason.

### The exact environment and configuration

`runner::opencode::environment` clears the environment and permits exactly:
`PATH=/usr/bin:/bin`, private `HOME`, `TMPDIR`, `XDG_CONFIG_HOME`,
`XDG_DATA_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME`, `OPENCODE_CONFIG_DIR`,
`OPENCODE_DISABLE_PROJECT_CONFIG=1`, `OPENCODE_DISABLE_CLAUDE_CODE=1`,
`OPENCODE_DISABLE_MODELS_FETCH=1`, `LANG=C.UTF-8`, the group marker,
`NUCLEUS_SESSION`, optional `NUCLEUS_AGENT`, `USER` and `LOGNAME` through the
shared account/identity builder, and the selected provider's **one** key
variable on the task start only; version and preflight starts receive no key.
No host home, config, proxy, alternative credential or arbitrary
caller variable passes. The fake script's shell sets its own `PWD`, `SHLVL=1` and `_`;
the test checks these separately from the exact passed environment.

The mode-0600 `config/opencode.json`, read-only outside the writable `run/`, has one
provider and one model, that provider's endpoint and environment-variable
name (never the key value). The complete byte fixture is
`core/testdata/opencode-config.json`. Keys and sources:

| Key / rule | Purpose | Definition read 2026-11-20 |
| --- | --- | --- |
| `model`, `default_agent = "build"` | Recorded provider/model, default builder only | https://opencode.ai/docs/config/ |
| `providers.<id>.env`, `.package`, `.settings.baseURL`, `.models` | One custom provider, its key variable, native HTTP runtime, one model | https://opencode.ai/docs/providers/ |
| `plugins = ["-*", <exact built-in ids>]`, `policies` | Deny all first, then exact allows; new built-ins/external packages default denied | https://opencode.ai/docs/plugins/ and https://opencode.ai/docs/policies/ |
| `provider.use` and `integration.use` deny-all then the selected id; `integration.connect` deny-all | No catalog/default/Console provider or new connection | https://opencode.ai/docs/policies/ |
| `mcp.use`, `skill.use`, `websearch.use` deny-all | No MCP, skill discovery or search | https://opencode.ai/docs/policies/ |
| `permissions` deny-all then read/edit/shell | No question, subagent, web tools or external-directory permission; the OS sandbox confines shell/files | https://opencode.ai/docs/permissions/ |
| `mcp.servers = {}`, `commands = {}`, `agents.<id>.disabled = true`, `skills = []`, `instructions = []` | No configured servers, custom commands or instruction/skill sources; disable all built-in agents except build | https://opencode.ai/docs/config/ |
| `update = "disable"`, `share = "disabled"`, `warming = false` | No update check, sharing or keep-warm requests | https://opencode.ai/config.json and https://opencode.ai/docs/config/ |
| `snapshots = false`, `formatter = false`, `lsp = false`, `websearch = false` | No snapshot/formatter/language-server/search startup | https://opencode.ai/config.json |

There is no separate hooks key or telemetry-disable key in the current V2
schema. External hooks are prevented by disabling external plugins and
project/host configuration; no undocumented telemetry key was invented.
The two unavoidable built-ins below are the documented exception to the
original “no plugins” requirement. The coordinator additionally allowed a
closed list of V2's built-in machinery: disabling every removable plugin
also disables the configured provider and the file/shell tools themselves.
No user plugin or hook is loaded. All program-supplied agents except build
are explicitly disabled, and subagent use is denied; preflight verifies this.

The single allowlist is `runner::opencode::BUILTINS`. All following source
paths are under the official source tree
https://github.com/anomalyco/opencode/tree/dev/packages/core/src (read
2026-11-20); these are source statements, not verified program behaviour.

| Allowed id | Source path | Effect; network/program startup by itself |
| --- | --- | --- |
| `opencode.config.policy` | `config/plugin/policy.ts` | Mandatory policy enforcement; no network request or child program |
| `opencode.provider.opencode` | `plugin/provider/opencode.ts` | Mandatory Console connection/provider; can contact the program vendor's hosted Console and download its supplied configuration/skills when connected; no child program found in the read source; this private home has no saved Console connection and `integration.use/connect` denies it; no separate plugin-disable key exists for it |
| `opencode.config.provider` | `config/plugin/provider.ts` | Registers the configured model/provider and its environment-key method; selected provider requests use its endpoint; no autonomous other-host fetch or child program in this plugin |
| `opencode.agent` | `plugin/agent.ts` | Registers the built-in default agent and standard internal agents; no autonomous network/program start; subagent tool absent and permission denied |
| `opencode.config.agent` | `config/plugin/agent.ts` | Applies configured model/permissions; no network/program start; no custom definitions in this config |
| `opencode.config.shell` | `config/plugin/shell.ts` | Sets shell selection; no autonomous network/program start |
| `opencode.tool.read` | `tool/plugin/read.ts` | File reads on a tool request; no autonomous network/program start |
| `opencode.tool.write` | `tool/plugin/write.ts` | File writes on a tool request; formatter disabled; no autonomous network/program start |
| `opencode.tool.edit` | `tool/plugin/edit.ts` | File edits on a tool request; formatter disabled; no autonomous network/program start |
| `opencode.tool.patch` | `tool/plugin/patch.ts` | File patching on a tool request; no autonomous network/program start |
| `opencode.tool.shell` | `tool/plugin/shell.ts` | Starts commands requested by the builder inside the same sandbox; those commands can use the network; no autonomous other-host request |

The glob/grep plugins are deliberately excluded: the official source
`ripgrep/binary.ts` (same tree/date) downloads a missing ripgrep executable
from a release host and runs an extraction program. That would make a
plugin contact a host other than the selected endpoint. The builder can
use the confined shell's system `find`/`grep` instead; the configuration
fixture denies glob/grep plugins and their tool permissions.

### Written from documentation or source, to verify on the test instance

Every row was read **2026-11-20** and is **not verified by a real program
run**. These are prerequisites for enabling this runner, not completed
acceptance. Linux confinement claims remain the existing C3 Linux evidence;
this package's Linux tests must be run on Linux.

| Check | Page/source address | Written behaviour / remaining verification |
| --- | --- | --- |
| V1 | https://opencode.ai/docs/cli/commands/ and https://github.com/anomalyco/opencode/blob/dev/packages/cli/src/index.ts | `--version` reports the release; numeric stable V2 format is the runner's accepted contract; inspect the installed output before pinning |
| V2 | https://opencode.ai/docs/cli/commands/ and https://github.com/anomalyco/opencode/blob/dev/packages/cli/src/run/run.ts | `run --standalone --model ... --format json`; one prompt through stdin to EOF; no real readiness/completion tested |
| V3 | https://opencode.ai/docs/cli/web/ and https://github.com/anomalyco/opencode/blob/dev/packages/cli/src/services/standalone.ts | Standalone starts `serve --stdio --port 0`, chooses a localhost TCP port, creates a random 32-byte password and uses Basic auth; stdio is readiness/ownership-lease transport, not the request transport; no selectable Unix socket or fixed standalone port found |
| V4 | https://github.com/anomalyco/opencode/blob/dev/packages/cli/src/server-process.ts | Server binds localhost, receives the generated password, removes password variables from later tool environments, and ends when its owning pipe closes; verify group/marker inheritance and that no server remains after done/cancel/timeout |
| V5 | https://opencode.ai/docs/config/ and https://github.com/anomalyco/opencode/blob/dev/packages/core/src/config/discovery.ts | Global/project/system configuration locations; private HOME/XDG and disabled project discovery must prevent host/project config, plugins, hooks, MCP, custom commands and agents from loading |
| V6 | https://github.com/anomalyco/opencode/blob/dev/packages/cli/src/server-process.ts and https://github.com/anomalyco/opencode/blob/dev/packages/util/src/global.ts | The three `OPENCODE_DISABLE_*` controls and `OPENCODE_CONFIG_DIR`; private cache/data/state/temp locations; verify actual disk writes and missing-key behaviour |
| V7 | https://opencode.ai/docs/plugins/, https://opencode.ai/docs/policies/ and https://github.com/anomalyco/opencode/blob/dev/packages/core/src/plugin/internal.ts | Exact built-in allowlist, mandatory exceptions, policy order and default deny; verify no extra plugin loads and that the configured provider/basic tools still work |
| V8 | https://opencode.ai/config.json and https://opencode.ai/docs/config/ | Update/sharing/warming/formatters/LSP/snapshots disabled; no telemetry key defined; verify no unintended startup connection |
| V9 | https://github.com/anomalyco/opencode/blob/dev/packages/cli/src/run/noninteractive.ts | JSON `text` events carry text; errors are stdout `error` events and exit 1; other nonzero exits fail generically; closed login/limit/model phrases must be compared with actual errors |
| V10 | https://opencode.ai/docs/cli/commands/ and https://github.com/anomalyco/opencode/blob/dev/packages/schema/src/token-usage.ts | Usage is recorded by the program (stats/database) and stdout `step_finish` contains input/output/reasoning/cache read/write; verify parser units, text-event framing and one record per assistant message |
| V11 | https://opencode.ai/docs/network/ and https://opencode.ai/docs/cli/web/ | A local client without the server password is refused; on Linux an unsandboxed process of the same OS user can inspect the server's initial environment and obtain its password and provider key; verify 401 without password and process visibility inside/outside the sandbox |

Linux shares host networking, so other local processes can reach the private
server's TCP listener. Authentication, not network isolation, protects it:
with the password a client could direct work in the clone using the provider
key. **Code the builder runs inside this process can read the provider key
variable and use the network.** It can also inspect the server's initial
environment/password as far as the sandbox's process visibility permits.
Earlier Linux runs measured host processes invisible inside the sandbox;
this run's server remains visible **from outside** to an unsandboxed process
of the same user, which can already read that user's `.env`. This exposure
is the cost accepted in D7.2, not a claim of credential isolation.

### Usage and tests

Only normalized `step_finish` metadata (Nucleus run id, message id, time,
working folder, recorded model, token numbers) is retained under
`memory/opencode-run-usage`. The run's private database/logs are removed.
`usage refresh` reads those files through its existing no-follow discovery,
transaction and deduplication path, as for Codex. V2 reasoning is separate
from output, so it is added to output and also kept as the reasoning subset.
V2 cache writes have no duration, so they use the existing combined cache-write
count (the five-minute storage lane, without a price). Each completed step
is retained as it arrives, including steps before a timeout or cancellation.
No reported cost is retained and pricing never applies to `vendor=opencode`,
even with a matching price override. The usage page/CLI label its tokens and
state that there is no dollar estimate. Dashboard API and web deploy together.
Nodes need the same provider entry in their workspace-root `nucleus.toml`,
the pin in the daemon settings and their workspace-root `.env` key; no key is
sent in the signed spawn request, only the recorded provider name/model.

New tests cover a pinned fake program, one stdin prompt, exact arguments,
config bytes, full environment, successful stdout text versus named error
events, output bounds, version/hash refusals, timeout and cancel cleanup,
macOS refusal with either setting, the provider session limit, level rule,
operator plan approval, merge refusal, instance row, and deduplicated token
usage without a dollar estimate. Async tests have local deadlines, and all
commands have outer time limits. The complete core and touched filters,
web/API tests and secret/invariant checks are recorded below after the runs.
The Claude Code/Codex argument tests and runner implementations are unchanged;
only a `provider: None` initializer was needed in their existing test options.

The Linux-only filter for another worker (use an isolated target folder,
`CARGO_INCREMENTAL=0 RUSTC_WRAPPER=sccache`, at most six jobs, and a time
limit on each command):

```text
cargo test -p nucleus-core --lib -- runner::opencode
cargo test -p nucleus-core --lib -- tasks::tests::linux_third_runner_task_reaches_done_and_cleans_its_private_home
cargo test -p nucleus-core --lib -- sandbox::command
cargo test -p nucleus-core --lib -- third_runner
```

The listener test requires the Linux image's `/usr/bin/python3`; it starts
only a local fake TCP listener and checks its disappearance after completion,
timeout and cancel. No Linux test result is claimed from the macOS build.

### Changes for a live instance and operator steps

Nothing routes to this runner until the operator adds it to the model table.
There is no migration. Existing Claude Code/Codex starts retain their arguments.
The new provider limits/endpoint/key fields apply only to the third runner.

1. On the **Linux test instance**, install a source-read stable 2.3 program by the
   operator's usual method; inspect `--help`, `run --help` and `--version`
   (V1/V2), record its canonical path and SHA-256 in `[agents] opencode_bin`
   and `opencode_sha256`; confirm another minor/major or changed file is refused.
2. Choose the provider (D7.1), read its actual no-training terms and record
   source/date and canonical endpoint host. Add its entry with `main_vendor = false`, explicit allowed
   model ids, `max_sessions = 1`, endpoint and key-variable name; put its
   pinned model first in simple's entries with reason/review date. Keep lead
   and hard on main vendors. First use a **local fake endpoint**, never a
   real provider without the operator's D7.3 decision.
3. Put that one credential in this instance's `.env`; confirm a missing key
   fails with the named login reason and another inherited key does not help
   (V6). Install/pin/configure separately on every Linux node used.
4. Run `instance check`: localhost is allowed; a public endpoint is ON and
   refuses the test instance. Restore localhost. Confirm macOS refuses even
   with its windowless opt-in and never advertises this runner.
5. Before the one simple run, verify the generated private config/environment,
   private disk locations and absence of project/global config, MCP, hooks,
   external plugins, custom commands/agents and Console connection (V5–V8).
   Check the three real preflight outputs and the exact built-in allowlist
   against this installed release (fix-round commands below).
6. Check private server transport/password/401 without credentials (V3/V11),
   ownership-pipe behaviour and marker/group inheritance (V4), and the stated
   process/environment visibility from inside and outside the sandbox (V11).
   The builder code can read the provider key and use the network.
7. Start a one-item simple run against a scratch remote and approve its plan;
   verify stdin, final stdout JSON, exit status, named limit/login errors
   with the fake endpoint, and bounded stored text (V2/V9). Hold it running;
   a second simple task must take its fallback or wait at the provider's one
   session without using an attempt. Check no server remains after normal
   completion, task cancellation and its runtime limit (V4).
8. Refresh usage, compare retained token metadata with the program's own
   records/stats, repeat refresh without double counting, and confirm no
   dollar estimate (V10). Remove all per-run private files after the run.
9. Only after the operator decides D7.3, make the first real provider call
   from the test instance under that explicit authorization, then record the
   result and the completed V1–V11 checks before routing live work there.

### Where the plan differed and decisions beyond it

O6 originally blocked C7 until provider selection; the task authorized building
the generic mechanism with D7.1 still open. V2's compulsory plugins and its
plugin-based core contradict a literal “no plugins”; the coordinator ruled
mandatory exceptions and a closed built-in allowlist. Its authenticated private
HTTP server contradicts assuming a socket-free windowless process: the
coordinator ruled Linux-only, with no widening of macOS loopback access.
The compatible native HTTP runtime, explicit third-runner model/cap fields,
stable numeric 2.3 version acceptance, bounded stdout event/usage processing,
and token-only accounting are the implementation choices beyond the plan.
A password is generated by the program per run, not by Nucleus; no password
is logged or placed in Nucleus's settings, task row or argv.


### Verification results (macOS, 2026-11-20)

Builds used `CARGO_INCREMENTAL=0 RUSTC_WRAPPER=sccache`, this checkout's
exclusive `$HOME/nucleus-wt-target-c7`, `nice -n 10` and at most six jobs.
Free space was checked before the complete run (above 60 GB throughout).
Dependencies for the web package were installed only in this checkout with
`npm ci --offline`, using a copied cache under the task's scratch folder;
no program, global package or service was installed.

- Complete core library, once, six test threads, 2,400-second outer limit:
  **1,741 passed, 8 failed, 18 ignored**, 1,454.27 seconds. The long directed
  schedule simulation completed within its own and the command's limits.
  One failure was this package's fake-shell environment assertion: the shell
  adds `SHLVL=1`; the exact passed environment now checks separately from
  shell-created variables, with fixed fictional account names. That test
  passed in the subsequent touched filter. No runtime environment was widened.
- Touched core filters (runner, models, tasks, usage, node, instance, sessions,
  third-runner gates/placement and invariants), one test thread:
  **367 passed, 6 failed**, 1,394 filtered out, 333.87 seconds. All five
  OpenCode tests passed; all six failures were existing session-start tests.
- Final focused run after the EOF/output fix: **14 passed**, including all
  five fake-program tests, third-runner rules/usage/approval and all three
  Rust invariants, with one test thread and a 600-second outer limit.
  The bounded-output test also rejects malformed or oversized final records
  without a newline after an otherwise valid answer.
- Dashboard library: **203 passed**. Web: **303 passed in 26 files**;
  `npm run build` passed (only the existing bundle-size advisory).
  `npm run check:api` passed after generating/staging the API changes
  (100 core, 98 dashboard and 2 reminder binding exports).
- Rust's model-id, outward-site and process-spawn inventories passed, as did
  the WhatsApp outward-site test (**1 passed**). Both the staged and working
  diff passed `tools/check-secrets.sh`; `git diff --check` passed.

The coordinator required each of the nine other distinct failures to run
alone three times, with none of this worker's builds running and a
180-second outer limit per invocation. These are the actual pass counts;
there was no retry until green and no existing assertion or readiness limit
was changed:

| Test | Alone passes / 3 | Result under the coordinator's rule |
| --- | --- | --- |
| `claude_session::tests::a_resumed_conversation_quoting_failing_screens_starts` | 0 | Failed alone; healthy resumed screen did not become ready within 2 seconds |
| `claude_session::tests::the_auto_mode_notice_is_waited_out_without_a_key` | 0 | Failed alone; the start did not become ready within 2 seconds |
| `claude_session::tests::the_added_directory_confirmation_fails_at_once` | 1 | Failed alone; first two elapsed-time assertions reported 35.866 and 27.878 seconds against a 10-second limit |
| `claude_session::tests::not_logged_in_fails_the_start_at_once_and_closes_the_window` | 3 | Timing, passes alone |
| `claude_session::tests::a_recorded_choice_is_not_relaunched_on_the_fallback_model` | 3 | Fails under load, passes alone |
| `claude_session::tests::a_tmux_server_started_without_user_gets_it` | 3 | Fails under load, passes alone |
| `work::pipeline::tests::run::a_run_that_stops_waiting_keeps_no_usage_wait` | 3 | Fails under load, passes alone |
| `work::pipeline::tests::run::a_stale_reading_starts_one_probe_whose_reading_decides` | 3 | Fails under load, passes alone |
| `work::pipeline::tests::run::draft_pr_pushes_the_run_branch_and_opens_a_draft_pull_request` | 3 | Fails under load, passes alone |

The full-run pipeline failure messages, before isolation, were respectively
“the lead is still answering”, probe count `0` instead of `1`, and
`Some(Building)` instead of `Some(Reviewing)`. The touched-filter fallback
failure was “TUI did not become ready within 20 s”; the account test read an
empty value instead of the OS account. All five additional tests passed all
three isolated attempts, so the coordinator's conditional base-checkout
comparison was not triggered. The three known session timing tests above
remain failures under its explicit rule; they are reported, not claimed as
passing or silently reclassified. No existing session test or runner was
changed to accommodate them.

No real OpenCode run, Linux sandbox/listener/task execution or provider call
was made. Those checks, D7.1 and D7.3 remain with the operator and the Linux
verification worker. Existing tests changed only for required struct fields
(`provider: None`, `endpoint: None`, `key_env: None`); the outward inventory
includes the new guarded start/prompt, and web filter assertions now include
the third runner. Existing Claude Code/Codex argument and environment
assertions are unchanged.


## Tests made independent of machine load

These changes preserve the live argument/environment byte fixtures and the
start-screen strings. No readiness, sandbox, schema or Git security rule was
relaxed. All measurements use prebuilt binaries: no build is used as load.
`tools/tests/repeat-under-load.py` runs each selected exact test in its own
process twenty times alone, then twenty times with six nice-10 CPU loops.
The loops run from the task's scratch folder, have an absolute deadline and
are ended/reaped by the harness; each test has a 240-second outer limit,
and isolated tmux children have a 180-second safety limit.

### Causes measured before the changes

The first core measurements ran each of fifteen suspects once alone and
once under six CPU loops, with a 120-second limit per test. The auto-notice
case failed alone because its correctly skipped notice wait still took
6.030 wall seconds through tmux, exceeding the test's three-second bound;
under load it failed the two-second readiness deadline. Added-directory
refusal exceeded its ten-second elapsed assertion under load. The C1
no-new-log fixture failed both alone and under load: WAL sidecars remained
after the pool reported closed, so its assumed initial state was false.
Other baseline suspects passed in these two samples; this is not a claim
that a single pass proves their shared resources safe.

The separate baseline generations deadline test passed alone and loaded;
its five-second elapsed assertion nevertheless measured scheduler time,
not the deadline decision. The unmodified deploy `move_it` binary passed
41 tests alone (90.34 seconds) and with the loops (111.41 seconds). Its
fixture deliberately leaked a SQLite connection to retain WAL data: every
fork in that binary could inherit its descriptors until exec. The added
fork regression reproduces that resource boundary directly: an open
SQLite descriptor inherited by another process must still block the move,
whereas the closed WAL fixture leaves no descriptor for it. The production
`lsof`/`/proc` refusal is unchanged. The first loaded six-thread full run
also caught a flaw in the new probe: its deliberate parked fork inherited
sibling tests' currently open databases, causing three other cases to
correctly refuse (39 passed, 3 failed). The comparison with that probe
excluded runs the other 41 unchanged assertions. The probe now runs in its
own child process with explicit environment and a 180-second safety limit,
so its deliberate inheritance covers only its own fixture; the real holder
refusal remains required. Fixture WAL data is now retained through
`SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`, then the connection is closed.

The Git failure has a specific cross-test cause: the test
`work::git::tests::the_guard_sees_every_way_into_a_live_folder` set the
**test binary's** `GIT_WORK_TREE` to its own temporary `live` folder.
A sibling fixture's `sh` child, although its current folder was that
fixture's own root/seed, inherited that variable; the `git` it started
therefore addressed the guard test's folder. Already-spawned children kept
that value after the guard restored the parent environment and deleted its
folder. This explains Git reporting another test's removed temporary
folder. The guard now poisons only one explicit child and invokes the same
command builder production uses, injecting the value before its clearing
step; no process-wide variable is
changed. The clone-security test retains every hook/filter/remote rewrite
assertion; the partial/shallow test still asks real guarded Git.

The session module was read beyond the six reported names. Tmux integration
tests now have their own socket root, a server started with `/dev/null`
configuration, explicit UTF-8/account environment, and an owning parent
that ends it after success, failure or the safety limit. Thus another
binary/test's server options, locale and environment cannot affect a pane.
Readiness/echo/compaction waits use event polling with a generous safety
limit. Test-only readiness/notice events replace elapsed assertions:
login/directory refusal must never exhaust readiness; an unknown screen
must exhaust it; the unrecorded notice must enter/appear/settle in order;
a recorded notice must enter no notice wait. Production timing is unchanged.
The timezone test also stopped mutating the process environment, testing
explicit inputs through the same selector instead.

The generations check uses the production command runner with a small
clock interface. Production uses the same monotonic start and 20 ms poll
as before. The test advances its clock only after reading the fake child's
complete numeric startup PID, then asserts timeout at exactly 500 virtual milliseconds, that
the hung parent was killed/reaped, and that its long sleep never finished.
Its startup barrier has a separate 60-second wall-clock safety limit.

### One line per affected test

Primary cause classes: (a) elapsed-time assertions, (b) short event polls
or a missing awaited completion event, (c) resources shared between tests.
There is no observed production timing defect (d) hidden by these changes.
Secondary socket isolation applies to all twelve tmux integration tests.

| Test | Class; resource/time; fix |
| --- | --- |
| `claude_session::tests::window_exists_is_false_after_kill` | c; shared default tmux server; private server/socket/config/environment |
| `claude_session::tests::wait_for_tui_ready_auto_dismisses_resume_picker` | b; 150 ms paint sleep and finite painter loop; wait for painted/dismissed events with safety limit |
| `claude_session::tests::wait_for_tui_ready_times_out_on_unknown_prompt` | c; fixed session on shared tmux server; isolated socket; unknown-screen timeout still required |
| `claude_session::tests::a_session_start_that_waits_opens_no_window` | c; shared tmux server; isolated socket; send-gate refusal still opens no window |
| `claude_session::tests::a_recorded_choice_is_not_relaunched_on_the_fallback_model` | b; short fake-program readiness; generous event wait; recorded choice still never retries |
| `claude_session::tests::not_logged_in_fails_the_start_at_once_and_closes_the_window` | a; ten wall seconds; named failure and no readiness-timeout event, with window cleanup |
| `claude_session::tests::an_unknown_screen_fails_at_the_timeout_with_its_first_lines` | a; elapsed lower bound; require readiness-timeout event and retain redaction/window assertions |
| `claude_session::tests::a_resumed_conversation_quoting_failing_screens_starts` | b; two-second fake-program readiness; generous event wait with identical screen text |
| `claude_session::tests::the_added_directory_confirmation_fails_at_once` | a; ten wall seconds; named directory failure and no readiness-timeout event, with cleanup |
| `claude_session::tests::the_auto_mode_notice_is_waited_out_without_a_key` | a; three/eight wall seconds; notice enter/seen/settled order or no notice wait, and no typed keys |
| `claude_session::tests::a_tmux_server_started_without_user_gets_it` | b; five-second file poll; wait for the window to write its account value; same USER/LOGNAME assertions |
| `claude_session::tests::wait_for_draft_gone_detects_stuck_then_cleared` | b; fixed paint sleep/five-second clear; wait for paint and clearing; stuck draft still false |
| `claude_session::tests::wait_for_compaction_sees_only_a_boundary_after_the_offset` | b; five-second writer/read race; generous event wait; offset and split-record assertions unchanged |
| `claude_session::tests::nucleus_tz_reads_env` | c; process-wide NUCLEUS_TZ/TZ mutation; explicit inputs to the same selector |
| `work::git::tests::the_guard_sees_every_way_into_a_live_folder` | c; process-global GIT_WORK_TREE from the guard; poison only its explicit child, leaving sibling fixture environments intact |
| `work::git::tests::the_agent_clone_is_never_run_as_a_repository` | c; process-global GIT_WORK_TREE from the guard; poison only its explicit child, leaving sibling fixture environments intact |
| `work::git::tests::partial_and_shallow_are_decided_by_git_not_by_text` | c; process-global GIT_WORK_TREE from the guard; poison only its explicit child, leaving sibling fixture environments intact |
| `work::publish::tests::an_inherited_variable_and_a_per_protocol_allowance_start_no_transport` | c; process-global GIT_NO_LAZY_FETCH could reach sibling partial-clone fixtures; inject it before the real child builder sanitises its environment |
| `migrate::tests::c1_the_fence_refuses_a_newer_database_without_writing_or_creating_a_log` | b; the ten-second WAL-close poll followed pool teardown without owning the worker completion event; await one explicitly owned connection close before the unchanged sidecar assertions; its database path was already private |
| `runner.test.ts`: `runner: a tmux server started without USER gets it, and later windows carry it` | b; five-second account-file poll failed in the full bot suite while compilation ran; wait for the event with a 60-second safety limit, assert the window opened and retain account equality |
| `deps::tests::a_hung_command_is_killed_at_the_deadline` (generations) | a; wall bound and child scheduling; exact virtual deadline plus killed/reaped child and unfinished long sleep |
| `move_it::moves_every_message_once_and_fences_the_source` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::refuses_while_anything_is_in_flight` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::a_damaged_or_crafted_bundle_is_refused` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::a_target_with_its_own_state_is_refused_or_set_aside` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::reopen_undoes_an_export_when_the_target_never_ran` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::the_reverse_move_rolls_back_with_the_targets_new_state` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::an_import_interrupted_half_way_is_finished_by_running_it_again` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::retire_sets_the_stale_state_aside_and_lets_the_source_run_as_a_node` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::the_fence_survives_a_rollback_and_a_move_waits_for_an_update_window` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::an_older_bundle_is_refused` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::live_follows_the_move_records` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::a_row_written_during_the_copy_fails_the_export` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::a_failure_while_fencing_puts_the_login_state_back` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::local_databases_stay_claims_block_and_wal_only_databases_move` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::an_export_names_its_target` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::the_import_reports_unverified_rules_and_keeps_the_signer_acl` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r2_a_reopened_exports_bundle_is_never_imported` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r2_live_state_after_a_reopen_a_retire_and_a_closed_gate` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r2_a_retired_machine_refuses_control_writes` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r2_an_interrupted_move_is_cleared_by_abort` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r2_the_import_checks_the_sequence_again_under_the_lock` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r2_retire_and_reopen_wait_for_an_update_window` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r2_a_returning_import_deletes_the_stale_login_copy` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r3_only_the_live_control_plane_exports_and_a_live_one_never_imports` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r3_a_refused_import_leaves_the_plain_reopen` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r4_m1_only_the_sources_signature_makes_a_target_live` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r4_m2_one_bundle_on_two_targets_only_one_goes_live` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r4_l1_a_retire_before_the_go_live_strands_nothing` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r4_l2_an_interrupted_decision_leaves_no_empty_file` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r4_l3_per_machine_databases_stay_on_their_machine` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r4_a_changed_standby_state_does_not_go_live` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r3_a_login_left_in_the_workspace_is_never_handed_over` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r3_a_stuck_export_names_abort` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r5_m1_discarding_a_returning_import_puts_the_export_fence_back` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r5_m1_a_damaged_fence_copy_refuses_the_discard` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r5_m2_a_target_lost_after_the_confirm_comes_back_as_the_runbook_says` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r5_l1_a_discard_after_the_confirm_is_undone_by_importing_again` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |
| `move_it::r5_l2_status_prints_the_receipts_machine_id` | c; shared leaked SQLite fixture descriptors inherited by helpers; retain WAL on close and close the fixture connection |

The unchanged `c1_the_fence_reads_a_version_that_is_only_in_the_log`, the new
fork regression, and the other three macOS `move_it` cases are included in
the repeat proof as regressions. Linux-only open-holder tests are not
claimed as run on macOS. Primary totals are **a: 5, b: 8, c: 46** affected
tests (including the two Git victims whose assertions did not change).

### Commands and results

Build only the needed binaries first, with the required private target:

```sh
CARGO_INCREMENTAL=0 RUSTC_WRAPPER=sccache CARGO_TARGET_DIR="$HOME/nucleus-wt-target-c7" CARGO_BUILD_JOBS=6 TMPDIR=/tmp/swarm-c7-scratch CARGO_NET_OFFLINE=true nice -n 10 cargo test -p nucleus-core -p generations -p deploy --lib -j 6 --no-run
CARGO_INCREMENTAL=0 RUSTC_WRAPPER=sccache CARGO_TARGET_DIR="$HOME/nucleus-wt-target-c7" CARGO_BUILD_JOBS=6 TMPDIR=/tmp/swarm-c7-scratch CARGO_NET_OFFLINE=true nice -n 10 cargo test -p deploy --test move_it -j 6 --no-run
```

Use the emitted core/generations/deploy test executable paths with
`python3 tools/tests/repeat-under-load.py --scratch /tmp/swarm-c7-scratch/proof --repeat 20 --workers 6 --total-seconds 18000`:
pass one `--case BINARY=FULL_TEST_NAME` for the twenty core names in this
section (including the unchanged C1 WAL reader), one for the generations
name, and `--suite BINARY` for all 42 macOS deploy `move_it` cases. The
harness starts each exact test alone in its own process, captures each
attempt, stops on a failure, and emits the phase/name/iteration/status/time.
No cargo or other build runs during these repetitions.

The bot build also found the pre-existing `checkPromise` return variant
`promise-unreadable` missing from `swarm_gate.ts`'s `Refusal` type. Listing
that existing value fixes the type check without changing runtime behavior.

The TypeScript account-window test also exceeded its old five-second poll
in a full bot run while Rust compilation was active. One baseline attempt
alone and one with six CPU loops passed (1.96 seconds alone), so that
particular failure is not claimed reproduced by those two samples. Its
window-start status is now checked and the same account assertion polls
for the file with a 60-second safety limit and a 120-second test limit.
The modified test passed **20 alone + 20 loaded**; the shared harness can
repeat it with:

```sh
python3 tools/tests/repeat-under-load.py --scratch /tmp/swarm-c7-scratch/ts-proof --repeat 20 --total-seconds 1200 --command-case 'ts-account=["messaging/whatsapp/node_modules/.bin/tsx","--test","--test-timeout=120000","--test-name-pattern=a tmux server started without USER","messaging/whatsapp/src/runner.test.ts"]'
```

The coordinator's cleanup loop removed the deploy executable during the
first Rust proof after **733 passing attempts**; the next launch returned
127, with no assertion executed. The coordinator stopped that cleanup for
this target and ruled the completed attempts count. The resumed proof
imports only successful attempts with `--resume-from`; the three Git
cases are repeated after the final builder injection change, rather than
reusing their earlier results. No target cleanup happens during a proof.

Initial modified core filter: **64 passed**. Clock/fork probes: both passed
once alone and once with six loops. The complete core library, run once
while the six proof CPU loops ran, passed **1,749 tests, 18 ignored,
zero failures** (1,516.66 seconds, six test threads, 3,000-second safety
limit). This included the model-table, outward-site and spawn-site
invariants.

A concurrent deploy diagnostic initially passed 39 and failed three:
the new deliberately parked fork inherited sibling test threads' open
WhatsApp/tasks/reminders databases. Removing only that new probe from
the same concurrent loaded suite passed the original 41 cases. The probe
now runs in its own process, with explicit environment and a private
folder, so it can intentionally inherit only its own fixture descriptors.
Its real negative and positive holder assertions are unchanged. The final
isolated probe and the concurrent suite are checked again below.

Final Rust repetition proof: **63 cases × (20 alone + 20 loaded) = 2,520
passing attempts, zero assertion failures**. The final private-process
holder probe separately passed **20 + 20**; the complete concurrent deploy
suite then passed **42/42** under six CPU loops (77.21 seconds, six test
threads, 1,000-second safety limit). Its fixture close and the inherited-open
negative control both remain exercised.

The final notice fixture (including its original no-key observation
interval) and the final generations fixture (including the complete-PID
startup barrier) each separately passed **20 alone + 20 loaded**. Together
with the main matrix and the TypeScript account case, **64 distinct cases
have 20+20 passing attempts on their final versions**; these additional
runs supersede the earlier versions, without inflating the unique count.

The final touched core/session/fence/Git and tree-invariant filter passed
**69/69** (22.81 seconds, four threads, 300-second limit). The bot's build
passed; its complete suite, with the independent group-mode changes saved
out and restored afterward, passed **347, skipped 5, failed 0** (352 total,
94.89 seconds; 120-second per-test and 1,800-second suite limits). The
staged diff passed `tools/check-secrets.sh`; `git diff --cached --check`
was clean. The final tree's complete core run under load is also recorded
with the later C7 review fixes, after these repetition proofs.

## Test-instance WhatsApp group transport

S14's final acceptance runs need a narrow exception to the default file
transport. `[instance] test = true` still defaults to file and makes no
connection. Group mode additionally requires `whatsapp_transport = "group"`,
`allow_real_whatsapp_to_test_group = true`, an own valid instance prefix,
and `NUCLEUS_TEST_WHATSAPP_GROUP_JID` in that instance's untracked `.env`.
No process-level group override is read. Live instances refuse even partial
test-group settings. The shared fixture `core/fixtures/instance-whatsapp-cases.json`
is read by Rust and TypeScript; its identifiers are invented and split.

`redirectTestTarget` in `target_policy.ts` is the one redirect: `dm`, the
primary operator's phone/JID and known operator LIDs become the selected
group; that same group is allowed; every other contact, group or name is
refused, including other contacts in the copied DM allowlist. The outbound
drain calls `resolveQueuedTarget`; `send.ts` calls `sendToAllowedTarget`;
`ack.ts` and `enqueue-media.ts` call `enqueueRefusal` before queueing and the
drain checks again. `prepareTestGroupSend` prefixes visible text or media
captions with `[Nucleus test <instance prefix>] `. Unsupported unlabelled
message kinds fail closed. There is no new raw socket call. These existing
send and presence call sites can join the main branch's socket wrapper;
none needs an additional wrapper at join.

The socket's `shouldIgnoreJid`, supplied by `testGroupSocketOptions`,
drops foreign chat stanzas before decoding. Application guards also
discard foreign inbound messages before discovery, logging, LID
lookup, arrival stamping, deduplication or application storage. Updates and
retry requests for foreign chats are also ignored. Retry content must match
the selected chat and carry a test-instance prefix. Messages from any test
instance's prefix are ignored to prevent loops between linked test devices.
The operator's own unprefixed group input is accepted even when WhatsApp
marks it `fromMe`; normal group persona/session and participant membership
rules remain. Copied legacy-group cleanup never runs in group mode, so it
cannot leave a real group on the copied database's instructions.

The instance-check WhatsApp row is **ON**, prints only the first three and
last four characters of the group id with an ellipsis, and is admitted only as this
explicit one-group exception. All other instance checks still apply.
Credentials live in `<test root>/.nucleus/whatsapp-group-auth`, a new owned
0700 folder inside that instance. Linked auth parents and credential files (including hard links) are refused. Existing
live auth is neither read nor copied into it. Stop closes the socket with
`end`, never `logout`.

### Messaging changes for the wrapper join

- `config.ts`: `Config`/`loadConfig` carry the validated transport.
- `instance.ts`: `instanceWhatsApp`/`readInstanceWhatsApp` validate switches and the private target; `whatsappAuthDir` checks the auth folder; `resolveInstance` refuses live/partial settings.
- `target_policy.ts`: `redirectTestTarget`, `prepareTestGroupSend`, `sendToAllowedTarget`, `testGroupSocketOptions`, `acceptsInboundTarget`, `acceptsRetryTarget`, `isTestGroupSelfMessage`, and existing resolution/enqueue/group-list functions enforce the one-group boundary.
- `file_transport.ts`: `botTransport` chooses file/live/group and applies the visible prefix before the existing send.
- `index.ts`: `main`, `connect`, `handleMessage`, `resolveAllowlist`, `livePresence`, `liveReupload`, `runLegacyGroupCleanup` and `extractText` wire the existing socket to the policy and private credentials.
- `send.ts`: `main` checks the group target before connecting, uses private auth and sends through the policy callback.
- `test_group_transport.test.ts`: fake send/drain/inbound/auth checks and the shared fixtures; no WhatsApp connection.

### Operator steps for the acceptance devices

These steps are for the operator; no device was linked and no message was
sent during this package. Documentation read on 2026-11-20:
[create a group](https://faq.whatsapp.com/3242937609289432/?cms_platform=android&locale=en_US),
[mute a group](https://faq.whatsapp.com/694350718331007/?cms_platform=android&locale=en_US),
and [linked devices](https://faq.whatsapp.com/378279804439436/?cms_platform=android&locale=en_US).

1. On the operator's own WhatsApp account, create an acceptance group using
   “Add members later”; verify its participant list contains only the
   operator. Open the group's notification controls and mute messages and
   calls with the Always option. Obtain its group JID through the operator's
   trusted account tooling; an invite URL is not a JID.
2. On each test device, use only its own test root, databases, private `.env`
   and non-live `NUCLEUS_LAUNCHD_PREFIX`. Put the group JID in
   `NUCLEUS_TEST_WHATSAPP_GROUP_JID`; set the two switches above under its
   existing `[instance] test = true`. Install matching core and bot builds.
   Never copy the live device's WhatsApp auth folder. Check the linked-device
   budget required by the takeover runbook before linking another device.
3. Run `nucleus instance check` in that test root. Check its ON WhatsApp row
   names the shortened intended group and every other row/path passes.
   Start the test bot from that same root; scan its QR through the phone's
   Linked devices controls. The credentials must appear only under that
   test root's `.nucleus/whatsapp-group-auth`. Keep the phone's linked-device
   list open for several minutes and confirm the new device stays present
   and receives a message in the configured test group.
4. Run the final S14 acceptance scenarios through that group. Confirm each
   output has the correct test-instance prefix; a DM or another chat must
   produce no handled/stored input and no outgoing reply there. Stop through
   the normal bot stop path, which closes the socket. To return to file
   transport, stop it, remove the two group switches and private group key,
   and recheck before restarting.

### Verification

The Rust instance and tree-invariant filter passed **34/34** (including
three new group tests and all 20 shared configuration cases). The bot
build passed; its final complete suite passed **354, skipped 5, failed 0**
(359 total, 90.14 seconds). The seven new fake tests have five- or ten-second
limits; the suite has a 120-second per-test and 1,800-second outer limit.
The socket-ignore callback, direct send, drain, ack/media enqueue decisions,
text/media prefixes, foreign inbound/retry rejection, live refusal and
private auth/link rules run without a real socket. Rust instance/invariant
filters have a 300-second outer limit. Staged secret and whitespace checks
passed.

For a live instance, install matching core and bot builds and leave both
test-group switches and the private group variable absent. No database
migration or live auth-folder change is needed.
Real linking, device budget, group membership/mute state and final S14 runs
remain operator checks; this package makes none of them itself.

## Package C7, fix round

Review: `69fa3818`, findings C7-01 through C7-10, confirmed against the
released official `v2.3.2` source on 2026-11-20. No OpenCode executable was
installed or run and no provider call was made. This section supersedes the
initial package's general V2 acceptance and writable-configuration account.

| Finding | Disposition |
| --- | --- |
| C7-01 high | Confirmed; `key_env` must equal `NUCLEUS_PROVIDER_<NAME>_API_KEY`, with the provider slug uppercased and hyphens replaced by underscores; no Nucleus service key can pass. The load regression scans every variable name declared in `.env.example`. |
| C7-02 high | Confirmed; accepted major.minor list is exactly `2.3`, and three preflight commands compare active built-ins, the sole build agent and every source-entry key/value before each task start. Mismatch, load warning, command failure, malformed/oversized output or timeout is `task-runner-allowlist`. |
| C7-03 medium | Confirmed gap; the ten-second start permit ends when spawn returns, and the prompt permit is zero duration; neither covers the following run. Both call sites have `C7-03 JOIN` markers for the main branch's windowless long-act rule. This package does not claim the runtime gate fixed. |
| C7-04 medium | Confirmed pre-existing; the shared permit helper can read the clone's settings. The main builder owns the fix; this branch changes no shared gate behavior and does not rely on it as runtime coverage. |
| C7-05 low | Confirmed; the cleanup-owned per-run folder now holds a writable `run/` and a separate `config/` bound read-only. Config cannot be rewritten, supplemented by JSONC or renamed by builder code. |
| C7-06 low | Confirmed; provider slugs must start with an ASCII alphanumeric character. Model selection remains two separate argument-vector entries, never a shell line. |
| C7-07 low | Confirmed; an absent recorded `state_root` is refused, with no fallback to the clone's table or `.env`. |
| C7-08 low | Confirmed; OpenCode requires `no_training.endpoint_host` equal to the parsed endpoint's canonical host. A new host needs a new checked record. Other runners retain compatible records without this optional field. |
| C7-09 low | Confirmed; version and all three preflight commands receive no provider key. Only the actual task process receives the one dedicated credential. |
| C7-10 low | Confirmed gaps; regressions cover unrelated key variables at load, public endpoints before any start, the task selector's macOS refusal with either switch value, and the general main-vendor runtime guard using a runner other than OpenCode. |

The specific ruling for C7-03 takes precedence over the general
regression requirement: it is documented/deferred, with no behavioral fix
or prose-assertion test claimed here. C7-01/C7-02 and the surviving
mutations receive behavior regressions.

### Official preflight and its limits

Commands written from source at `v2.3.2`, **to verify on the test instance**:

1. `opencode api plugin.list --standalone --print-logs`: `data` must contain
   exactly the allowlisted built-in ids, each `active`, with no duplicate,
   failed, missing or package/local plugin.
2. `opencode debug agents --standalone --print-logs`: the registered agent
   set must be exactly `build`.
3. `opencode debug config --standalone --print-logs`: entries must be
   exactly the controlled document (canonical keys and values) and its own
   configuration-directory entry. No extra file, source or dropped key is
   accepted. MCP servers and custom commands must remain the empty values
   in that exact document.

Each command has a 30-second safety limit, bounded output and the same
pinned binary, process-group marker, command sandbox, private home and
immutable configuration as the task. They run without the provider key.
The config uses the canonical model object `{providerID, model}`, avoiding
OpenCode's short-string decode transformation in the equality check.
`agents.<id>.disabled = true` removes `general`, `explore`, `compaction`,
`title` and `summary`; the build agent remains. The built-in agent plugin
otherwise registers those agents even though its task tool is absent.

Source addresses read 2026-11-20:

- [Commands and flags](https://opencode.ai/docs/cli/commands/)
- [Command definitions](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/cli/src/commands/commands.ts)
- [JSON API command](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/cli/src/commands/handlers/api.ts)
- [Plugin inventory endpoint](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/server/src/handlers/plugin.ts)
- [Agent-list command](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/cli/src/commands/handlers/debug/agents.ts)
- [Configuration-source command](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/cli/src/commands/handlers/debug/config.ts)
- [Configuration entries and warnings](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/core/src/config.ts)
- [Configuration discovery](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/core/src/config/discovery.ts)
- [Server environment controls](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/cli/src/server-process.ts)
- [Model's canonical representation](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/schema/src/config/model.ts)
- [Agent override keys](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/schema/src/config/agent.ts)
- [Disabling configured agents](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/core/src/config/plugin/agent.ts)
- [Built-in agents](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/core/src/plugin/agent.ts)
- [Compiled binary startup controls](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/cli/script/build.ts)
- [Runtime package metadata](https://bun.com/reference/globals/bun/CompileBuildOptions/autoloadPackageJson) and [runtime TypeScript configuration](https://bun.com/reference/globals/bun/CompileBuildOptions/autoloadTsconfig)

Config discovery can merge system settings, global `opencode.json` and
`opencode.jsonc`, explicit/content settings, direct project files and
`.opencode` directories; integrations can contribute documents too. This
run has a fresh home/data database, only the controlled global config
folder, no explicit/content variable, and `OPENCODE_DISABLE_PROJECT_CONFIG=1`
plus `OPENCODE_DISABLE_CLAUDE_CODE=1`. The sandbox exposes no system config.
The official compiled binary sets `autoloadDotenv` and `autoloadBunfig`
to false. It leaves `autoloadTsconfig` and `autoloadPackageJson` true;
those runtime-resolution inputs may therefore be read from the clone.
This is source-written, not verified against an installed program. The clone
contributes no OpenCode configuration-source entry; that check does not
claim to disable the compiled runtime's separate module-resolution inputs. A planted clone file in the fake
regression is emitted as a source if the project-disable control is removed;
the source comparison then refuses the start. All expected settings must
survive normalization exactly. The fake tests the successful and rejecting
paths; it is not evidence that the real program prints those bytes.

A cold location can report an empty or incomplete active inventory before
plugin activation settles (the official one-shot helper is
[waitForPlugins](https://github.com/anomalyco/opencode/blob/v2.3.2/packages/cli/src/services/plugin-startup.ts)).
The specific ruling requires refusing every differing inventory, so this
branch refuses that case too; no real startup timing is claimed verified.
The operator must verify cold starts with the pinned program before enabling
it.

Residual: no official command lists the individual tools inside each
allowed built-in plugin. The active plugin set and the source-read
major.minor list bound them at the granularity the program exposes. Every
new binary pin, including a patch pin, requires re-reading its released
allowlist and running the operator verification. The coordinator changed
its earlier single-resolved-command ruling to these three source-backed
checks because the single command does not exist.

### Sandbox and permit join

The cleanup root is `memory/runner-private/<random>/`; only its `run/`
subfolder and the clone are writable. Home/data/cache/state/tmp live in
`run/`. Its sibling `config/` is a read path outside both writable roots;
Linux also rebinds that directory through the existing `ro_files` list after
the writable binds, preserving read-only precedence. A fake program checks rewriting the file and creating JSONC are
denied. **Runner-profile argument-builder lines changed: zero** in
`core/src/sandbox/command.rs`; this reuses the existing read-path handling.
The constructor changes are `core/src/runner/opencode.rs:277` (writable `run/`), `:280` (read paths) and `:281` (read-only config bind). The Linux runtime half remains unverified on this macOS machine. Add
`runner::opencode::tests::configuration_is_read_only_and_the_clone_contributes_no_configuration`
and the other `runner::opencode::tests::` filters to the Linux run, along
with `runner::opencode::linux_tests::` and
`tasks::tests::linux_third_runner_task_reaches_done_and_cleans_its_private_home`.

C7-03's exact current gap is startup/preflight permits of ten seconds per
spawn and a zero-duration prompt permit, followed by a runtime bounded by
`[tasks] max_runtime_hours` (default 12 hours), without a permit retained
for that runtime. Preflight adds at most three 30-second commands plus
bounded stream draining; version has its five-second bound. The two
`C7-03 JOIN` comments in `runner/opencode.rs` identify the shared
`session_permit` calls that must join the main branch's long-act rule or
refuse a non-primary start. Until that join, there is no claim of takeover
safety from these permits. C7-04 remains with the main builder.

Builder code still reads the one credential from its task environment and
can use the network. This exposes the provider key to builder code: the
explicit D7.2 cost. It never obtains a Nucleus service key through the
provider table. Main-vendor-only levels/approval and the ban on automatic
merge for this networked runner are unchanged.

### Changes for a live instance and operator verification

Keep the runner disabled until the main permit fix is joined. For the
operator's eventual Linux test-instance run, install and pin a source-read
2.3 release, use the dedicated provider-key namespace in its own `.env`,
and add the endpoint's canonical host to its no-training record. The
invented example remains localhost; no provider is selected by this work.
The test-instance localhost rule remains in force for D7.3. The operator
must decide how the explicitly authorized real provider is exposed through
that local endpoint and verify its upstream routing; this package supplies
no gateway or public-endpoint exception. Verify all three real preflight
outputs match the code's expected shape,
including warning capture and absence of planted project configuration,
before authorizing one simple task under D7.3. Only then repeat the
original C7 operator steps with the joined permit rule. No dollar estimate,
real link, provider call or service change is performed by these tests.

### Verification

The corrected initial touched filter passed **73/73**. Its first run
passed 69 and failed four fixture setups: three wildcard destructurings
dropped the fake binary's temporary folder before pin validation, and the
selector's real settings loader needed the complete example settings. The
fixtures now retain the binary folder and load that complete example with
the valid pin inserted; the endpoint/platform/security assertions remain.

An initial API attempt stopped before tests because the shared sccache
server retained another worker's removed temporary folder. Subsequent
verification uses the installed sccache's own task-local Unix socket and
1 GiB local cache under `/tmp/swarm-c7-scratch`, with a private local-only
configuration and client-side compilation; it is stopped before scratch
cleanup. Source read 2026-11-20: [server socket](https://github.com/mozilla/sccache/blob/v0.19.0/README.md),
[local cache](https://github.com/mozilla/sccache/blob/v0.19.0/docs/Local.md), and
[configuration/client-side mode](https://github.com/mozilla/sccache/blob/v0.19.0/docs/Configuration.md).
The Cargo wrapper and exclusive target remain in force. A later
coordinator resource ruling reduced subsequent commands to nice 19,
`CARGO_BUILD_JOBS=3`/`-j 3`, and at most three test threads; Cargo-driven
export tests also get `RUST_TEST_THREADS=3`. The in-flight API build was
interrupted before export tests and restarted with these limits. Remaining
builds and test runs are sequential, and the final loaded core run uses
two bounded CPU loops. Earlier completed proofs retain their recorded
six-loop/nice-10 measurements.

`npm run check:api` passed: **100 core + 98 dashboard + 2 reminders
exports**, with no generated API diff. The combined mutant compiled and
all six exact regressions failed their intended behavioral assertions
(each exit 101, not a compile failure or a zero-test selection):

| Removed/reverted guard | Observed failing behavior |
| --- | --- |
| Dedicated provider-key name | the table accepted the existing unrelated service-key name |
| Endpoint check in `selected` | a marked test-instance start returned a run instead of the endpoint refusal |
| Platform check in `windowless_program` | the macOS selector returned the valid pinned program |
| General runtime main-vendor check | lead selected a non-main provider from the fabricated non-OpenCode table |
| Per-start allowlist preflight | a mismatching inventory returned a run instead of refusal |
| Closed major.minor predicate | the pure version regression accepted a disallowed minor |

All three source files were restored byte for byte. The restored default
core build and touched filter passed **73/73** (13.87 seconds, three test
threads); the API's separate `test-soft` binary is not used as the complete
core proof. After every final 20+20 proof and the restored build, the
complete default core library passed **1,759, ignored 18, failed 0** under
two bounded CPU loops, with three test threads and nice 19 (1,490.85 seconds;
3,000-second suite limit). Thus none of the load-sensitive session, fence
or Git cases failed in the final complete run. The existing ignored cases
remain ignored; Linux-only cases are not claimed as run on macOS.

Final staged secret and whitespace checks are clean. API generation added
no generated-file diff. No real OpenCode program/provider, WhatsApp device,
Linux host or live instance was used by this verification. As in C3's fix round, one combined
mutant is built and six exact regressions run separately. Their triggers
are disjoint: provider-table load, a marked test endpoint before spawn,
the macOS task selector, a non-OpenCode provider's runtime level, a
preflight inventory mismatch, and the pure version predicate. No other
removed guard can produce the corresponding assertion failure. Compile
errors and selecting zero tests do not count; each must fail its named
behavior assertion, then all source files are restored and the final
filters and complete core run use the restored build.

## Join of C7 and the WhatsApp test-group transport

The OpenCode version probe, each inventory probe, and the interactive process
start use the same guarded spawn. The probes retain their permits while the
child runs. Each inventory probe is limited to 30 seconds and requests a long
answer if it exceeds `act_max`. A remote placement uses the primary's gated
node call, as Codex does. Prompt submission requires a fresh zero-duration
permit. The windowless runner has no per-tool hook. The remaining execution
inside the turn is bounded by the task's remaining turn budget
(`TurnWait::max_wait` in the runner, from `[tasks] max_runtime_hours`,
12 hours by default), with process cleanup on timeout.

Group-mode replies and the manual send both use target policy and the same
gated socket wrapper as the normal transport. The group is a real link for
queue media and acknowledgements. The scripted device and the private group
are mutually exclusive. The S9 role watch and per-instance ownership locks
apply to both modes.

## The first complete run on Linux

The first workspace run recorded 2,556 passed, 154 failed and 28 ignored.
The bot had one failure. The shell run had 53 failures or blocked cases,
including a deployment suite started before its fixture binary was available.
The counts below describe those first-run observations.

| Class | Count | Examples |
| --- | ---: | --- |
| A. Product defect | 2 | Build timestamps on GNU stat and Linux zombie handling in timed command cleanup. |
| B. macOS assumption requiring a Linux counterpart test | 0 | The systemd check already has tests for a failed tick, a missing bus and a standby control plane. |
| C. macOS-only test | 0 | The launchd fixture exercises its macOS-specific behavior with fake tools and portable test inputs. |
| D. Missing prerequisite | 1 | The Claude wrapper suite requires zsh and reports a skip when it is absent. |
| E. Fixture, isolation or load | 205 | Root-owner mapping, temporary paths, restic's cache, Git identity, shell fixture tools and normalization, and wall-clock test budgets. |

**A — generation install on Linux.** GNU stat could write a filesystem
report to stdout when called with BSD arguments before the fallback printed
the timestamp. The real generation installer would refuse the resulting
non-numeric `--built-at` argument, leaving the previous generation in use.
The build passes only a successful stat result. The Linux build fixture
asserts the exact numeric argument sent to the generation installer.

**A — timed command cleanup on Linux.** The kernel can report a killed,
unreaped process when probed by signal zero, even though the process can no
longer run. The cleanup could spend its entire ten-second wait on dead
descendants before returning a timed-out push or command to its caller.
The Linux process scan checks the process state and group from procfs. The
cleanup still signals live members and checks the original timeout and
late-effect assertions.

The initial confinement used a user namespace. Its remapping changed the
reported owner of root-owned Git, bubblewrap and broker executables. The
native fixtures preserve that metadata. They use temporary endpoints and
deny non-loopback IP traffic. The backup setup disables the restic cache.
The forwarded-command fixture owns its clone directory. The pipeline Git
fixture supplies its own author and committer. The long node-run fixture
signals its start and waits for explicit release. The reconciliation
property keeps every seed with a separate safety timeout for each scenario.

The complete Linux rerun passed 2,710 Rust tests, with 28 ignored and no
failures. It ran all workspace test binaries and doctests. The native
command-sandbox, runner and work fixtures used the real Linux system tools.
The dashboard API passed 211 tests, the web passed 309, and the bot passed
383 with six skipped. Both TypeScript builds passed. The shell suites passed
188 cases and the wrapper suite reported its missing zsh prerequisite.

## Packages S3 and S7, second fix round

- The approvals hook now exempts only exact tool identities and parsed shell
  read forms. A permitted Bash call receives the smaller of its requested
  timeout and the act maximum in milliseconds. The hook turns off
  background execution and sandbox bypass on that call. Outward tools with
  no controllable timeout are refused when swarm permits are required.
  The windowless runner turn limit remains the bound recorded in the C7
  join for tool execution inside those programs.
- The WhatsApp wrapper closes the transport before releasing a late
  presence update, group leave, or media re-upload. The same transport
  shutdown covers a message drain timeout. The call-site inventories read
  resolved TypeScript receiver types and Rust AST calls, which excludes
  aliases hidden by receiver spelling and permits mentioned in comments.
- The send gate binds to the canonical running executable. A checkout
  uses its own settings next to the build tree. A saved generation uses
  its installer-owned binding. The installed node and signer use the
  matching root-owned configuration and its sealed workspace path. An unknown installation or missing settings refuses authorization.
  Caller arguments, the working folder and the caller's environment supply
  no root in production.
- The protected-file hook refuses recursive reads that follow links. A
  Nucleus bot with protected secrets also receives filesystem read denies
  through its sandbox settings with sandbox bypass disabled. Windowless
  runner sandboxes hide protected directories inside the checkout.
- On Linux, bounded outward work and reminder commands run in a private
  PID namespace using the pinned bubblewrap program. The kernel ends its
  processes when its init process ends. The command is refused on a
  platform or installation where this containment cannot be started.
- The role lock guard is non-Send. Database journal changes and history
  writes under it are synchronous. A separate switch lock serializes
  sequences, including their unlocked worker wait. Promotion replay reads
  the saved epoch intent again under the role lock.
- A resumed switch checks the stored role before continuing. A stale
  receiver marker is reconciled to the new direction. A copied base stays
  as the return baseline. The new role owns the next database mode change.
  A committed epoch remains monotone, including a crash before the step
  record. Completed history stays as past evidence. A worker wait ends
  when its demotion is superseded. The original report of replay without a
  role check describes older code. The new crash fixture covers a committed
  epoch before the step was marked done.
- The dashboard opens the current chat database per operation in a swarm.
  A task supervisor that already owned a claim keeps its heartbeat and
  terminal result in a per-machine journal after demotion. The shared
  ledger still gates new claims. The vault conflict resolver rechecks the
  role after locking, after scanning and before its write boundaries.

The earlier L-5 control-unit observation still applies to preexisting tick
units. Their five-second check is made at each boundary. The independent
outward calls inside a unit have their own permits and deadlines. The
directed S2b property test still samples settings per schedule.

## Package S12

The promoted primary's task sweep first reads the signed session inventory
on each node. The inventory and existing-session routes require the caller
named by the daemon's current verified answer. Every eligible primary must
have a node signer and tailnet identity in the daemon's caller configuration.
The adopting driver takes a one-time claim in the ledger and uses the
recorded host, session and PID checks in the signer. Attaching transfers
only the prepared clone identified by that task and session. The normal
clone routes and their ownership checks still protect it. It reads from the
offset returned by the original submission. If no submission was confirmed,
the sweep closes the task as interrupted without typing a second brief.
An explicit session close preserves its result or transcript before freeing
the execution slot. Closed session records have no automatic expiry.

The daemon reports sessions that a cloned ledger missed and supplies their
original task display and delivery metadata. A demoted primary retains the
results of locally running workers in its per-machine journal. A new
primary records an owned result before sending a receipt for that exact
payload. Results that conflict with a terminal ledger row stay on their
owning node and are logged for the operator. Discovery retries reachable
nodes at the next sweep. An unreachable session node keeps its known
remote tasks eligible for adoption. A missing remote builder row waits for
inventory evidence before the work pipeline retries it.

A building item whose local clone or collected commit was lost goes back
to ready with its attempt count intact. The new primary fetches before
concluding the recorded integration commit is absent. It rebuilds the
join from surviving recorded item commits and tests the resulting commit.
Missing join inputs or an unresolved publication intent produce the closed
takeover stop reason. The swarm interlock and its default setting remain
disabled.

## Joining S10 and S11 after takeover

A returning node may request the promotion hashes and report its installed
hashes through the existing signed node protocol. The receiving primary
takes the ordinary permit before recording completion. A fresh completion
acknowledgment names the same verified primary and term, returning node,
return term and hash set that initiated the return. Role journals keep the
existing lock and recheck the role before attempting recovery.

Object reconciliation marks task rows that belong to transferred work
runs and audit rows that belong to transferred documents. Ordinary tasks
and audit rows keep their own return rules, including explicit operator
decisions on writes with uncertain references. A new intake object can
be imported by its normal object rule when the current primary's own
promotion manifest records that intake was absent. Its dependent rows
still need resolved references.
Pending transfers are invisible to task adoption, owned-result import,
signing and approvals. A task in a transferred run also waits for its
parent run. A WhatsApp attachment whose content hash already identifies a
pending document leaves its receipt open for normal backlog replay. After
completion the same bytes follow ordinary deduplication. The attachment
hash is the link available in both paths.
Reconciliation uses the tool-free Claude profile. It waits if the hard
model table and usage guard cannot supply an eligible Claude account.
Detached reconciliation sessions count conservatively against each
eligible provider's limit. Their result files remain on the originating
machine for recovery and operator inspection.


## Package S13

The operator receives only problems that need him, once per problem. The
plan and D-S13.3 replace worker-local alert sends with closed alert kinds in
the worker report; only the primary queues them. The more specific S2b
ruling adds a fifth notice to the four in ADR-049 section 2.9. Takeovers,
returns, role switches and promise rounds never queue an operator message.
The draft texts below are code-owned defaults in `[swarm.texts]`, shown in
the builder's review output before the complete runs; no final real-device
run is authorized or performed by this package.

| Message | Event / end | Unique key and channel |
|---|---|---|
| `blocked`: "Nucleus needs you: {node} is still waiting to finish its return. {link}" | Return waits for `return_notice_after` (default one hour); ends when that return finishes and remains clear for its hold. | `swarm:blocked:<node>:<return id>` in the outbound queue's unique dedup index; operator WhatsApp DM. |
| `action`: "Nucleus needs you: {node} needs you to {action}. {link}" | A device, private-network key, backup, update, disk, local job or connection needs intervention; ends only after the kind stays clear for its configured hold (one hour by default). | `swarm:action:<node>:<kind>:<problem key>`; the decider persists the problem key until recovery, a recurrence inside the clear hold reuses the same key; same unique queue index and DM. |
| `first_down`: "Nucleus needs you: the first node, {node}, is still down. {link}" | First node unavailable for `first_down_notice_after` (default one hour); its identity ends after the sustained clear hold. | `swarm:first-down:<node>:<down since>`; same unique queue index and DM. |
| `no_primary`: the compiled report-view texts specified in the fix round below | No working report for the decider's `no_primary_after` (default ten minutes), after a primary existed; ends after the sustained clear hold. | Decider SQLite `deliveries` primary key `(outage_key, endpoint)`; `swarm:no-primary:<last working>`; encrypted Web Push to each registered browser. |
| Decider outage: "The decider cannot be reached from any node; Nucleus continues on {node}. {link}" | S2b's stored notice becomes due after thirty minutes on promises; ends on a successful decider report or lapse. | S2b's exact `swarm:decider-out:<started>` key in the unique queue index; operator DM, only under a valid outage permit. |

Node names are bounded operator settings. Action words are a closed code
list; report errors, addresses, tables, rows and agent text are never notice
arguments. Every WhatsApp notice includes the sending dashboard's configured link;
push clicks use the subscribing browser's own origin.
A missing dashboard URL is a named error for WhatsApp and the dashboard retains problems; the fixed push uses the subscribing browser's own origin.
The queue, drain and socket retain their permits, target policy and secret
filter; a unique insert, not a prior lookup, deduplicates delivery.

When no primary exists, **no node sends WhatsApp or Web Push**. Only the
separate decider sends its section 2.9 notification, under that protocol's
own authority; it is not a node with an exception to the send gate. Each
node's dashboard continues serving its local snapshot with the device
cookie: a valid answer naming nobody says so, an expired answer explicitly
says last-known state and asks the operator to check every node. If the
decider itself is down and all permits expire, no notification can be sent;
the operator must read the per-node dashboards. This follows the plan and
S2b strict-stop ruling over any reading of "every send" that would require
the no-primary decider to hold a node's permit.

The new read route `/swarm/api/status` and act routes `/swarm/api/push/key`
and `/swarm/api/push-subscription` use the route helper. The notification
worker is public static program text at `/api/swarm-push-worker.js`, with
scope `/`; it returns no instance data. The route-class snapshot changes
intentionally. `/swarm` uses the existing page and visual components;
reports, needs-you lines, notices and history render as literal text.
The page includes roles, terms, answer validity (unknown when unavailable),
clone age, return counts, local send status and history. Tailnet expiry is
read only from the node's own bounded `tailscale status --json`, if present;
absent, unknown or malformed output is "not determined". Within fourteen
days there is one needs-you item for the key, cleared by a renewed report.

Dashboard VAPID keys and subscriptions live in a workspace-hashed file under
`swarm-push/` next to the configured TOTP secret (folder 0700, file 0600),
covered by the dashboard secret read rules and explicit hook protection.
No read API returns them. The act route signs the bounded HTTPS upload to
`POST /v1/push-subscription`; the decider keeps its private SQLite store next
to its own instance key. It is never cloned or exposed in reports. VAPID
uses ring P-256 signing; RFC 8291 payload encryption uses ring ECDH, HKDF
and AES-GCM. No third-party notification application/service is integrated;
Web Push necessarily uses the browser's standard push endpoint.

### Operator step and F11

On the selected primary dashboard's settings page, open HTTPS on the phone,
add it to the Home Screen first where the browser requires an installed
web app, tap **Enable phone notifications**, allow notifications and complete
the existing short dashboard unlock. Do this once per phone on the chosen
dashboard origin; the decider retains that subscription across role changes.
Private-network HTTPS must have a certificate the phone trusts. Browser
secure-context support, platform installation requirements, push reachability
and an actual phone notification were not verifiable without a phone and
outside connections; F11 stays open for the final operator runs. No machine,
WhatsApp device, push endpoint or provider was contacted here. A delivery
claim is durable before transmission: a crash or transport uncertainty is
recorded as unknown/failed-or-unknown, logged and never retried blindly (to
preserve at-most-once). The decider's delivery ledger and its bounded signed receipt summaries on
node dashboards are the evidence after an uncertain notification. A node
without a fresh answer may not yet have that receipt.

### Changes for a live instance

The takeover-complete interlock remains closed. With swarm off, backup and
update notifications retain their previous paths. Enabling a future complete
build adds per-machine swarm migration 10, typed report observations, the
optional private push files, the static web app manifest, two notice thresholds and the bounded tailnet
status timeout. Node and decider builds must be coordinated: stop and update the pair,
then follow the startup holds; simultaneous live replacement is not required.
Remove an old `[swarm.texts] no_primary` override if present, since push
texts now belong to the compiled decider.

### Verification

Focused and complete-run results are recorded below before commit.

S13 also reports a count of pending approvals, never their content. A new
primary with evidence of pending approvals in the former primary's report
shows one review problem; the operator checks/re-requests what is still
needed and acknowledges that term through the act-class
`/swarm/api/approvals-reviewed` route. The acknowledgement ends that problem
and never grants or transfers an approval. Requests created after the last
report remain an explicitly unknown part of the accepted replication gap;
no count is guessed. Promise rounds and completed returns have dashboard-only
history records in the per-machine store. The decider's small-crate test now
permits `reqwest` and `sqlx` for encrypted push and its unique delivery index;
it still forbids the node core and reminders in the dependency closure.

Worker producers retain an episode identifier as well as the closed kind.
Producer episode changes do not by themselves end a problem. The S13/S8
fix round below requires a sustained clear hold; brief recoveries, including
ones entirely between reports, retain the decider's same problem key.
An unchanged local failure retains its episode across process restarts. The
swarm page distinguishes a genuinely expired permit from a primary that is
continuing under S2b's peer promises. Answer history is bounded to the last
100 transitions so that the signed response remains within the reporter's
body limit as the durable history grows.

The push describes only the decider's report view after ten minutes
without a working report, with an additional hold plus full report window
after each start. S2b can independently keep a node serving under peer
promises while it cannot report; that node's dashboard explicitly shows the
continuing outage permit. The fix round below documents the coordinator's
exception allowing both true outage notices when all inbound paths fail. Neither state grants a permit from a
notification. The static manifest and service worker support browser
installation; notification permission is the browser's required permission
step, while dashboard actions use the existing inline unlock panel.

Update recovery, safe undo, accepted windows and restarted services are
history-only. Failed checks, unreadable settings, insufficient reserve,
abandonment and a blocked/interrupted recovery keep one typed update
problem until recovery clears it. Local producer logs preserve the detailed
cause; no detail or error text is put into the swarm alert or WhatsApp.

Each node also reports its five latest confirmed notice kinds and their
queue times, without copying a message body into the report. The page shows
these per node and retains the detailed local notice list. Delivery lookup
uses the unique queue key, so a clone or reconciliation that remaps integer
row identifiers cannot attach an old ledger entry to a different send.

The complete run found a pre-existing test-fixture race: one guard test
sets process-wide `GIT_WORK_TREE` to a temporary live directory while raw
Git fixture commands in another test inherit it. The latter failed inside
fixture creation with "Invalid path ... No such file or directory" after
the other fixture ended. The test helpers `work::git::tests::sh` and `out`
now clear the existing `FOLDER_ENV` list for their explicitly named fixture;
production Git handling and every assertion stay unchanged. This is an
additional test-only fix justified by the complete run, outside S13's
product scope. Approval review identity follows an actual primary handover;
a later reinstatement of the same primary does not create a second notice.

The two age-based texts deliberately omit the duration, so shortened test
thresholds or operator-configured waits cannot make a message claim an
unelapsed hour. Their defaults still trigger after one hour. Tailnet status
uses the existing `[nodes] tailscale_bin`, including a configured absolute
program outside the workspace, and falls back to PATH only for a bare
program name. The fix round refuses any resolved workspace program and
caches the status for one hour. Tests exercise an isolated fake program and an absent one.
The S2b due key remains the identity of its notice; the queue's sent state
and the notice ledger are the delivery authority, rather than trusting a
text copied from the outage JSON.

The decider writes state format 3 for durable problem identities; older
binaries refuse this newer format instead of erasing the once-per-problem
record during a downgrade. Formats 1 and 2 remain readable. The fix round writes format 4, explicitly
migrates format 3's numeric notice identities and drops its serialized full
reports; its rollback procedure below applies before selecting an older
binary.

S13 validation: the single complete workspace run exercised every integration
binary: 2,694 passed, 28 ignored, and three failed. One source-list assertion
needed the new swarm needs-you source; the Git fixture race is explained
above and all 26 Git tests pass with the fixture fix. The unchanged three-node
property hit its 360-second limit under the concurrent property load; three
isolated runs at its normal 25-history count passed (111, 111 and 111 seconds).
The eight final notice tests, all 430 affected package/API tests (four ignored),
and the final-source workspace doc checks pass. The first full run's doc
compilation saw a mixed dependency build while the last source additions
were being made; the final-source doc-only run rebuilt it successfully.
The web suite passes all 309 tests; its production build found and corrected
a missing type argument in the new push-key call, then passed.

A failed or absent tailnet status is not evidence of renewal: an existing
renew-key problem and its identity stay until a successful status reports
a key more than fourteen days from expiry. Its expiry display is still
"not determined" while the program cannot answer; initially unknown status
creates no invented expiry warning. The regression test covers this gap.

The operator's once-per-problem rule also excludes swarm needs-you and
return-review entries from the daily digest inputs, including their source
warnings: they stay visible on the dashboard and use the dedicated keyed
notice path. The formatter and every other daily entry keep their existing
format. This more specific operator rule governs the S13/S11 source
integration; a multi-day regression proves no duplicate daily swarm path.

The final focused run passes all eight notice tests and the multi-day daily
digest regression with the other needs-you tests. The bot production build
and suite pass (376 passed, six skipped); all eleven shell suites pass
(188 wrapper cases, including the Python watchdog suite), as do the web
production build and final `npm run check:api`. All verification commands
used time limits, niceness 19, at most three build/test workers, offline
Cargo and the dedicated worktree target; no real send or remote service
was used. The secret guard also checked the staged diff before commit.

## Package S8

The ADR-047 manual move is removed: its CLI, copy/sign/receipt machinery,
process holders and service-control module, fixed machine-role parsing,
retired-node allow lists, generated node-job list, marker state readers,
private export constant, hook message and all install/check/recycle standby
branches. The manifest's `roles` and move-only `gate` keys are gone; `swarm`
remains authoritative. Every supported job is installed on every node.
Configured dashboard sites are served on workers too; other sites retain
independent configuration. A deliberately disabled bot stays paused during
the daily recycle, and the systemd check treats disabled jobs as failures.

The direct SQLite-opener invariant is moved from the deleted move test to
`chores/deploy/tests/sqlite_openers.rs`, with the parsed production scanner
and all workspace members. Its exception inventory retains every gate or
read-only/copy reason and adds the decider's private push store explicitly.
The clone's independent `swarm::shared::STORES` classification already holds
all shared and machine stores it needs; no obsolete move list is imported
or duplicated. A new removed-name regression covers production Rust,
current scripts, templates, manifest and removed module paths. It deliberately
allows the two historical filenames in the compatibility refusal only.

The restore gate, install gate, writer lock and registry, and schema fence
keep their functions and tests. The one compatibility check uses file
presence (including invalid data or a dangling symlink), never JSON state;
`LegacyMoveState` names the file and the required operator check. It runs
before startup exemptions, at database admission and before taking an
exclusive restore lock; the bot applies the same named refusal. It neither
removes files nor restores the retired-node behavior. Deployment template
writes also check their explicitly selected root.

### changes for a live instance

Before upgrading, use the **old build** to run `nucleus deploy move live`
and `nucleus deploy move status` on each former instance, and compare the
result with the operator's writer and data records. The new build removes
those commands and refuses every start while an obsolete marker remains.
Do not infer the writer from a marker alone.

For the verified current writer after a cancelled or rolled-back old move,
reconcile any unfinished transfer first. Privately archive old exports,
device copies and one-time keys outside session-readable paths; remove the
old export folder only when safe. `memory/moved-out/` retains session
read/write/copy denial for as long as it exists, even with approvals off.
Only after checking the actual writer and data, remove any old
`memory/move-fence.json` or `memory/control-plane-elsewhere.json` by hand.
Keep genuine restore/install gates. Remove `NUCLEUS_MACHINE_ROLE` from both
the instance's `.env` and its process environment; install and start now
refuse any still-set value with `LegacyMachineRole` instead of silently
changing which jobs run. With it unset and swarm off the installed and
started jobs are exactly the pre-S8 unset-variable set.

For a genuinely retired former node, keep it fully stopped or on its prior
release and **retain** its markers until the reviewed S14 rollout provides
valid swarm permits. Do not remove them as part of a standalone S8 upgrade,
and do not start both former machines with swarm off. These are distinct
cases; only evidence from the old build and the checked writer/data selects
one. Regenerate and review units and installer dry runs after that check.
Missing site settings keep an existing Caddy configuration and job; explicit
uninstall is required to remove them. The live rollout interlock remains
closed until S14; this fix changes no running job.

Current manuals and ADR-047's status, fixed-layout section and install
sequence now point to the takeover. The old implementation notes remain
explicitly labelled audit history, following the plan's more specific
"ADR-047 text marked amended" rule; they are not an operational runbook.
No functions in `core/src/tasks.rs`, `core/src/node/server.rs`,
`core/src/node/client.rs` or the work pipeline are changed by S8.

The focused deployment test caught stale fixed-role comments in the machine
examples; the removed-name scan now passes after their correction. Two
node golden outputs intentionally lose only the obsolete role header; the
Caddy deletion fixture now selects no configured site. Existing unit
commands, paths, signer manifests and instance-isolation checks stay covered.
S13 was amended to label every write of a format-1/2 decider state as format
3, preserving notice identity across upgrades; its 44 decider tests pass.

A former retired live node must not be restarted by a standalone S8 upgrade:
fixed-role filtering is gone while the live swarm interlock stays closed
until S14. Keep that node on its prior release or fully stopped, and retain
the refusal markers until the reviewed S14 rollout provides valid swarm
permits. Only then, after checking the actual writer and data, remove the
named files by hand. Do not start both former roles with the swarm off.
Old export records under `memory/moved-out/`, bundles and stale device copies
must be privately archived before removal; the fix round retains the
session deny rule for that old directory for as long as it exists.

S8's one complete workspace run executed 26 integration binaries and 62
harnesses: 2,656 passed, one failed, 28 ignored. The core result was 1,897
passed, one failed, 18 ignored. Both the 84 directed boundary schedules and
the six randomized schedules passed at their normal counts, as did the
three-node reconciliation property. The one failure still expected an old
export key under `memory/moved-out/` to be protected after its feature and
`MOVED_OUT_DIR` rule were deliberately removed. That test now checks read,
write and copy denial of the current protected push-secret folder instead;
its other approval/security assertions remain. The unused `roots` fixture
left by removing the fence half of the owner test was also removed.

For joining branches: no functions in the tasks module, node server/client
or work pipeline were changed. S13 touches `Reporter::round` and `run` in
`core/src/swarm/report.rs`, adds swarm-store migration 10, and makes the
test-only Git helpers `tests::sh` and `out` clear `FOLDER_ENV`. S8 additionally
updates only `calls_on_the_files_approvals_depend_on_are_refused` in the
approval-hook tests; the production send-gate hook is unchanged. The seal's
`Protected::for_workspace` gains current push protection in S13 and loses
the obsolete export-directory entry in S8.

Final S8 verification: the corrected approval-hook suite passes, as do the
restore-gate suite and final `npm run check:api`. Web tests pass (309) and
production build passes; the bot build and full suite pass (375 passed,
six skipped). All eleven shell suites pass (175 wrapper cases). The earlier
S13 shell-wrapper total is corrected here to 188; it was a summing error,
not a missing suite. No known load-sensitive test failed in this run.
The complete run is not repeated, following the one-run-per-commit rule;
the one stale assertion is corrected and verified by its focused suite.

`s8-final-approvals__hook__tests`: 18 passed, 0 failed, 0 ignored.

`s8-final-restore_gate__`: 7 passed, 0 failed, 0 ignored.

Secret verification passed on the staged S8 diff and on every added line
and new path in both packages: 84 bounded diff chunks for S13, 108 for S8.
The bounded inputs also avoid the existing guard helper's early `grep -q`
pipe closure, which printed `Broken pipe` in S13's commit hook; no guard
code or user settings were changed. The final notes delta is checked again
before committing. Scratch logs are removed at the end as requested.

## Joining operator notices and retiring the manual move

The S13 dashboard routes keep the existing route classes and add their
own entries to the snapshot. Display telemetry is bounded and optional
for the report that carries the current role state. A separate bounded
notice step leaves the report loop free to renew permissions. Notices
write keyed queue entries using the existing gate. The bot's existing
socket wrapper sends those entries. The decider's authenticated push
subscription and durable outage delivery stay on the decider.

Migration 13 adds the S13 notice and event tables after the S10 and S11
journals. The decider reads older state and writes format 3. The approvals
hook and runner sandboxes protect the push subscription credentials and
any credential files left by the retired export. S8 removes the old move
commands, standby routing and the readers that implemented them. The
signed session, clone, task and return routes retain their existing uses.

## Packages S10 and S9, review fix round

A return records the verified primary and its term beside its local
comparison. A change of either one invalidates the frozen bases, normalized
copies, pending clone requests and record outcomes. It asks again for
takeover evidence. The hash rule selects a new base and the recipient
resolves previously transferred rows through the shared origin tables.
Return receipts bind the term that accepted them, and an interrupted end
journal also binds the primary and term that acknowledged it. A stale
signed manifest contributes no usable hash.

A completed return archives evidence and a consistent database snapshot
while keeping the serving file. A verified clone atomically replaces that
file. If the node is named first, its own files constitute the promotion
base. An older interrupted journal can restore the exact archive named
by the journal or its recorded generation.

The bot records an accepted inbound envelope in the shared WhatsApp
database before adding it to the serial queue. A close drops the volatile
queue and leaves pending envelopes for the next serving connection. The
shared seen and sent records still decide duplicates and the 24-hour
admission rule still applies. A receipt that reached another node through
the shared database can be resumed there. When a receipt has reached only
an unavailable node, it remains recoverable on that node's return.
The return history marks a possible delayed duplicate when a pending
reply and a sent reply have the same quoted message and different text.

The schema-only process uses the instance's configured Node.js binary or
the executable recorded by the bot. On failure, the report startup and
the instance check identify the missing schema runtime by name. The
version-manager binding can be set before starting the first bot.

Native identities are filled in the serving store before clone candidates
are copied. The transaction stamps only missing rows and gives native
metadata a stable timestamp. The clone fixture measured a local candidate
copy, origin stamping and hashing on one synthetic WhatsApp store.
The 156.6 MiB fixture held 80,000 native rows. Local preparation took 1.876 seconds before the change and 0.499 seconds after it, with one new origin row on the repeat cycle. The measurement used the two SQLite stamp algorithms and local copies and excluded network time.

An inverse dependency group checks surviving incoming references before
applying its first undo, including cross-database and text references.
The local check uses the shared reference table. Every owning write still
applies its own terminal-state rule.

The weekly device uses the full cadence after authentication. A failed
attempt retries after at most a day and at most half the regular interval.
The real lower-level socket is exercised against a closed loopback peer.
Whether this passive connection resets WhatsApp's inactivity period needs
observation with an actual linked device. Diagnostic device ownership
continues to follow D-S9.3, including in a standalone instance. Unreadable
settings still fail closed. The typed socket-call inventory from the
earlier S3 fix already covers receiver aliases.

The three-node property now includes an older third node, and each
generated history has a separate three-minute ceiling. Swarm remains
disabled by default with the live interlock off.

## Packages S13 and S8, fix round

The operator's binding rule is to message only about what needs him, once
per problem. F1–F10 and F20 have direct regression coverage; the previously
surviving changing-key and unauthorised push-route mutations are now caught.
The following supersedes the initial S13/S8 descriptions above where they
differ.

### Problem identity and grouped causes (F1, F2, F5, F11, F20)

A condition ends after sustained fresh clear evidence. Every action kind
(`link-device`, `renew-tailnet-key`, `backup`, `offsite-backup`, `generations`,
`disk`, `jobs`, `ticks`, `whatsapp`, `approvals`), `blocked`, `first-down` and
`no-primary` defaults to a **one-hour clear hold**. The decider's
`[problem_clear_hold]` table configures each kind separately. Unknown kinds
and zero durations are refused. The primary's `[swarm]
decider_outage_clear_hold` separately defaults to one hour. A brief recovery
or a changed producer episode reuses the same durable identity; only a
full clear hold allows a new key. Gaps in fresh evidence restart the clear
hold; silence is never proof of recovery. Active actions still announce at once.
Return and first-down active thresholds remain one hour, decider push ten
minutes and continuing-primary WhatsApp thirty minutes. Counts and the
sender's current clock never enter an existing key. A brief clear can
cancel an unattempted queued row; if it recurs under the same held key,
that same row may resume only when attempts, message id, send time and
in-flight time prove it was never attempted. A sent or uncertain row never
resumes, preserving at-most-once without silently losing a never-attempted
notice. Fresh signed report
views bound the two age thresholds; a stranded answer cannot age into a new
return or first-down notice while the decider is unreachable.

An open availability action on a node suppresses the later first-down
notice for that cause. Backup and other independent intervention causes
remain separate. At an actual promotion, the decider records once the former
primary's pending approval count, the two node names and the term. An
unavailable count is explicitly unknown and requires one review rather
than being guessed to be zero. Later reports never invent or change a
takeover review. The approval notice key is the recorded promotion term:
acknowledgement loss or a later count cannot reannounce the same takeover,
even after a clear hold. A genuinely different promotion is a different
cause and gets its own review key immediately; the specific F2 episode
rule takes precedence over grouping separate promotions by kind.
Acknowledgement ends that episode's review and grants or transfers nothing;
reinstatement is history only.

### The two views of a decider outage (F3)

Every decider process start holds push for its stored validity plus grace
(the maximum validity when unknown), followed by a complete
`no_primary_after` report window. Default: 62 seconds plus ten minutes when
both saved validity and grace are known; 302 seconds plus ten minutes after
init or when either saved half is unknown, matching the naming hold. Time while the process was down never counts as
node silence, even on the same boot. Reports can resume before any push is
eligible.

The compiled push says: "Nucleus: the decider receives no report from any
node. If Nucleus still answers on WhatsApp, a node is serving and only the
decider connection is affected. Open this dashboard to check the nodes."
When nonworking reports still arrive, the first sentence instead says:
"Nucleus: no node reports working to the decider." Both describe evidence,
never claim that nothing is serving. The WhatsApp text remains: "The decider
cannot be reached from any node; Nucleus continues on {node}. {link}"

**Coordinator ruling and the sole exception:** no cross-suppression or
reservation between these channels. When every inbound path fails but the
decider can still push and a primary continues on promises, both true
messages may arrive, each once by its own outage key. Neither side can
reliably learn the other's delivery; suppressing one on a guess risks
silence about a real problem, worse than the second message. Delaying push
past the WhatsApp threshold alone cannot solve that information limit.

### Decision disclosed to the operator: the public machine (F4, F12–F14)

The decider's optional private push store holds exactly the endpoint, the
subscription encryption keys (`p256dh`, `auth`) and VAPID private signing
key, plus delivery outage keys, endpoints, states and times. Its signed
registration accepts **no dashboard URL and no free text**. Push texts are a
compiled closed list in the honest decider. The browser accepts bounded
Nucleus notification text; this is not an authenticity boundary against a
party controlling that public machine. Legacy subscription
rows are scrubbed to that whitelist with SQLite secure deletion. A damaged
row is logged and removed without stopping other phones; HTTP 404/410
removes an expired subscription. An authenticated current primary with a
fresh signed registration remains mandatory. The VAPID subject is the
fixed `https://nucleus.invalid/push`, so the vendor gets no dashboard URL in that claim.

State format 4 holds the S1 election fields and minimal node names, terms,
report numbers, times, closed reason words, numeric problem identities and
the promotion's count or unknown value. Full reports, clone details,
tailnet expiry and sent-notice observations stay in memory. The explicit
format-3 migration retains only the old numeric notice identities and
scrubs full reports before the new decider serves or ticks. Formats 1 and 2 remain
readable. Neither state nor push store contains application data, approval
contents or a WhatsApp device.

**Whoever controls that public machine knows the push endpoint, which
identifies the operator's browser at the push vendor, and can send a
notification with any text to the operator's phone. It gains no access to
the operator's data.** The honest code's closed texts do not constrain an
attacker replacing that code. This is a decision the operator is told about,
not the former claim that the public machine holds no operator data.

The worker opens its own subscribing origin's `/swarm`, never an address
sent by a node. Alternate dashboard origins no longer silently discard a
push. The click still opens the subscribing origin; if that dashboard's
machine is unreachable, the operator must open another node's dashboard.
No node address is uploaded to the public decider.
The default push TTL is 24 hours (maximum allowed here), rather than ten
minutes. A durable claim still precedes its one transport attempt: a crash,
transport uncertainty, TTL expiry or a phone offline longer than the TTL
can lose a notification; blind retries would violate at-most-once. The
ledger says sent to the push service, not confirmed read on the phone.
Real-device delivery remains for the operator's final test swarm; no
outside service or phone was contacted in this fix round.

### Reporter isolation and remaining compatibility fixes (F6–F9, F15–F19)

Notice inputs are independent: local producer alerts, return state,
approvals count/review, stored-answer display, sent-notice history and clone
times each log their kind and increment a per-kind process counter on
failure. A failed input cannot abort the liveness report; successful kinds
and the self-check still report. Unknown alert/return inputs are explicit
and break clear evidence rather than ending an existing problem. Local
episode input is bounded and validated before signing; malformed keys or
duplicate kinds become unknown instead of a permanent decider rejection. A fresh answer can replace an unverifiable
or damaged stored answer. An unreadable approvals count is unknown. The
status page also retains an unavailable-answer snapshot instead of failing
the whole page.

Installers check the old role variable before and after loading `.env`;
Rust and WhatsApp starts check the workspace and process environment.
Both `control` and `node`, including an explicitly empty setting, refuse
with `LegacyMachineRole`, naming the variable, its removal and the reason
swarm-off machines must not start duplicate control jobs. An unset variable
retains the pre-S8 unset-variable job set. `memory/moved-out/` remains denied
to sessions with approvals on or off until it is privately archived and
removed. The S8 steps above distinguish the actual writer after a cancelled
move from a retired node and require the old build's status commands before
upgrading. Existing instances without the variable or historical paths retain
their behavior; the guards apply wherever those values or paths are present.

`[backup] notify = false` suppresses the swarm alert as well as the old
notification path and clears an earlier backup problem. The local tailnet
status is cached for one hour; a resolved workspace program is never run,
including a workspace-relative path or a PATH entry resolving there. Unknown
status never clears an earlier renewal problem. The removal scan includes
current examples, README, TypeScript and dashboard assets; the obsolete role
name is allowed only inside explicit compatibility refusals. Missing Caddy
site settings keep the installed configuration and service; removal requires
an explicit uninstall.

### Rolling the decider back (F10)

Never relabel or guess a conversion of a newer state. Before selecting an
older binary, stop the decider **and every node** (including a primary on
promises), preserve a private backup, and record the greatest term in the
state and every node's stored answer. Select the older binary's matching
backed-up configuration as well: newer settings (including
`problem_clear_hold` and, for builds before S13, push settings) are not
accepted by an older parser. Check its instance, node order and keys,
signing key and selected state path against the recorded setup; never
guess them. Move the state file and its private push database aside,
outside the running paths. Run the selected decider's
`init --term-floor <value>` with a value **strictly above that greatest
term**, then start the decider, wait its full startup hold, and start nodes.
Never let init overwrite an existing state. If the maximum
term or all stopped nodes cannot be established, remain stopped until they
can be established.

Resetting state loses durable problem identities, replay counters and
history; the term floor and stopped nodes prevent old permits from being
reused. Open problems may therefore be announced again once. A rollback to a build before S13 has no phone push. Re-register phone
subscriptions through the dashboard once the selected build supports push
and a compatible primary exists; do not feed a newer push store to an older
binary. The decider's own
`StateNewer` refusal names these steps and consequences. Upgrade pairs may
be stopped and updated together; no simultaneous live replacement is
assumed. Existing older binaries cannot gain new error text retroactively,
so this procedure must be read before the rollback.

### Verification

All high and medium regressions were observed failing against the former
behavior or the corresponding reverted mutation before passing with the fix.
The time-varying notice-key mutation, the push primary/window bypass, and
the window-only bypass each failed the new tests. Reverse checks also caught
stale-answer ageing, damaged subscriptions, disabled backup notifications,
workspace tailnet programs, obsolete example/installer roles and the old
browser worker behavior.

Regression map for the high and medium findings (each was first confirmed
against the old behavior or the named mutation):

| Finding | Regression |
|---|---|
| F1 | `f1_a_brief_clear_and_a_producer_episode_change_keep_the_problem_key`, `f1_state_and_producer_actions_end_only_after_their_clear_hold`, and the held-queue regression |
| F2 | `f2_later_approvals_cannot_invent_a_takeover_loss` and `f2_approvals_are_snapshotted_once_at_promotion_not_at_a_later_report` |
| F3 | `f3_a_restart_never_counts_its_own_downtime_as_node_silence` and `f3_startup_push_waits_the_stored_hold_plus_a_complete_report_window` |
| F4 | `f4_registration_rejects_node_supplied_text_and_dashboard_address`, `f4_the_state_file_never_persists_full_reports`, and the format-3 migration regression |
| F5 | `f5_an_action_suppresses_the_same_nodes_later_first_down_notice` and the separate-cause regression |
| F6 | `f6_f8_start_refuses_both_obsolete_workspace_roles_and_accepts_unset` and installer/start fixtures for control and unset |
| F7 | `f7_a_broken_notice_input_never_stops_the_report_round`, the actual approvals-read error and API unavailable-answer regressions |
| F8 | The same named refusal regression and installer/start fixtures for node and unset |
| F9 | `f9_old_export_secrets_stay_denied_until_the_folder_is_gone`, with approvals enabled and disabled |
| F10 | `f10_newer_state_refusal_includes_the_explicit_rollback_procedure` and the existing missing/damaged/newer-state refusal tests |
| F20 | `f20_all_notice_keys_are_stable_as_the_senders_clock_advances` and `f20_push_registration_requires_the_primary_its_key_and_the_time_window` |

Validation for this fix round:

- Final focused runs: decider **62** (58 unit and four tool tests), notice
  helpers **21**, injected report-input failures **6**, local outage hold
  **1**, backup **56**, dashboard API **219**, outward invariants **5** and
  shared-open invariants **3** passed; the removed-move, SQLite-opener and
  generated-unit checks also passed.
- Dashboard web: **311** tests across 32 files and the production build
  passed; WhatsApp: **377 passed, six skipped**, across 48 files, and its
  TypeScript build passed, with file concurrency capped at three.
- All **11** repository shell suites passed, covering **189** wrapper cases;
  Linux-only netwatch installer checks were skipped on Darwin.
- The one complete `cargo test --offline --workspace --no-fail-fast --
  --test-threads=3` run finished in **1,701 seconds**: **2,693 passed, one
  failed, 28 ignored**, in 62 harnesses (20 unit, **26 integration binaries**,
  16 documentation). The sole failure was the unchanged three-node property
  reaching its **360-second** deadline while sharing the three test slots
  with the other swarm properties; no assertion failed. Both the normal
  **84** directed boundary histories and **six** permit histories passed.
  The exact same property then passed alone with its normal **25 histories**
  in **120 seconds** (121 seconds including Cargo), with no source change,
  deadline change or history-count override.
- `npm run check:api` passed using the offline Cargo wrapper, with no
  generated API drift; `git diff --cached --check` and
  `tools/check-secrets.sh` on the final staged diff passed.

All builds used the separate worktree target, three Cargo jobs, incremental
compilation off and offline dependencies; tests used at most three threads.
There was one build or test run at a time, after the disk-space check.
No live instance, launchd job, outside service or phone was changed or contacted.

## Package S11, second fix round

[ADR-049 §2.4](ADR-049-the-swarm.md) says, “The vault, the private skills
tree and the Claude memory folder are files with several writers. They sync
with the existing file-sync tool (ADR-047 §5).” Set
`[swarm] transcripts_shared = true` only when the Claude projects directory
itself is shared. The default is false. With swarm off, session search and
review use the machine's own transcripts as before. With swarm on and
private transcript folders, the index stamps its configured node name,
including for operator-started sessions. Upgrading assigns legacy unstamped
index rows to the machine that holds that private index on the next index
refresh. A standalone index uses its existing persistent local identifier.

In a shared folder, a legacy row acquires an owner only from session-start
evidence or an explicit operator assignment. An ambiguous row remains
unassigned and its indexed text is retained. Its age, path and presence in
one or more old indexes cannot establish ownership. The daily needs-you
line points to the terminal commands
`nucleus session-search --unowned`, `--assign SESSION MACHINE` and
`--dismiss SESSION`. The assigned or dismissed status travels through the
same shared projects folder. The operator supplies the configured node name
when assigning a session.

The returning node reuses its serving-node comparison when the receipt
digest is refused. It takes fresh signed takeover hashes and sends its
comparison again, using existing origin and mapping data to recognize
records the new primary already has. It does this at most three times for
the same serving term. The primary records a completion problem on that
return when the bound is reached. The operator can investigate with
`nucleus swarm return list` and resume on the returning node with
`nucleus swarm return retry-completion`.

Held records travel with the objects' shared databases, and the serving
node projects the holds and completion markers before asking for decisions.
The node and return term give new returns the same item ID on every
primary. An old local record remains in the local journal when the
serving term changes and the new shared copy supplies no evidence for it.
If a node serves from an older clone, authenticated resends can restore
holds whose shared update had not reached that node.

A child without a parent reference waits with that reason. A run or other
object that can be added whole without a certain base offers an object
decision on its head. Its members follow that decision. Kept changes list
the child rows as well as the head. A missing document part or approving
review leaves that object hidden. The return's item names what is
missing. The returning node's archived original remains available under
the return retention setting. A final run keeps its terminal stage after
the return has made it visible. A resumed decision writes its shared
inverse before applying the action. After an undo and a replacement
decision, an already acknowledged return closes without requiring a
second signal. Panicking or cancelled agent steps release their claim.

| Store | Table | Rule | Reason |
|---|---|---|---|
| * | `swarm_return_holds` | primary wins | Held records are part of the serving data and move with their owning databases. |
| * | `swarm_return_ends` | primary wins | Markers prevent a later primary from projecting stale holds of an ended return. |
| * | `swarm_return_transfer_issues` | primary wins | Details of incomplete transfers remain attached to the original return. |

The Linux workspace suite passed 2,779 tests with 28 intentional ignores,
including both normal-count return properties and the integration suites.
Before the fixes, the targeted runs reproduced failures in ownership,
completion after receipt loss, transferred holds, incomplete documents,
parentless rows, no-base choices and decision recovery. Six mutations
failed their tests, including a correctly signed acknowledgement for the
wrong serving term and publication while a record was still held. The
host-preserving test fixture restricted TCP to loopback so tests of
root-owned pinned tools could run against their local fakes.

## Test isolation, WhatsApp group mode and the C7 fix round

The Git guard and promisor tests run the product command builder in child
test processes. The child really inherits the hostile Git variables, and
both tests verify their removal and the installed pinned values as well as
the repository outcome. The test-only command injection parameter is gone.
The tmux isolation harness checks that its exact child test ran. The
session tests check the measured notice settling and readiness timeout
intervals, and the timezone test exercises the real environment and its
precedence in subprocesses. The deploy move probe was removed with the
obsolete manual move feature.

The WhatsApp dispatcher and the presence, reupload and retry paths use
the same tested boundaries as the bot. Wrapped ephemeral, view-once and
edited text is unwrapped for label filtering. The instance check masks
short group identifiers. For the first link, confirm on the phone that the
device remains in the linked-device list for several minutes and that it
receives a message in the configured test group. The socket's treatment of
the account's own protocol traffic during first link still requires that
live check.

The Linux-only third-runner status comparison already uses the string
representation of the status. The join `002ba6a` supplied that correction. The OpenCode preflight checks the startup
configuration and source list. The task's writable run home might be
read again by the real program during a turn. Loading of the working
copy's TypeScript or package manifest by the runtime also remains unverified.
The fake planted-configuration test covers Nucleus's environment argument
and refusal of a differing source list. The real-program operator step
still needs to confirm that planted project configuration is absent from
the program's effective sources. A source inventory protects the reserved
provider credential namespace.


### The send gate, third fix round, and S12's fix round

This round gives local tools their usual behavior on both workers and the
primary. The installed approval hook still checks protected files and
ADR-040 operations. Nucleus also wires the connector send gate into the
session settings with a blocking failure mode. It exempts the Gmail thread
search, Calendar event list, Drive file search and browser snapshot by exact
tool name. Every other MCP operation, WebFetch and WebSearch checks
`act_max` immediately before the tool starts. The hook gives permission to
start the connector call. Claude Code does not expose an execution timeout
for these connectors.

An enabled swarm requires `[sandbox] enabled = true`. Nucleus renders
`enabled: true`, `failIfUnavailable: true`, and
`allowUnsandboxedCommands: false` for Claude Code sessions, with a strict
network allowlist populated only by `[sandbox] swarm_build_domains`. Each
entry is an exact DNS name for a package registry. The empty list is the
default. Nucleus refuses local user or file-based managed settings that
open more domains, proxies or IPC paths, allow unsandboxed commands or
suppress its hook.

Vendor documentation checked on 2026-11-22.

- “Command line sits above every file except managed,” explains [Settings
  files and precedence](https://code.claude.com/docs/en/settings#settings-precedence).
  Its list-merging rule means the CLI JSON alone is insufficient. With the
  admin-required sandbox, project and local files cannot add allowed
  domains, WebFetch domain grants, proxy ports or command exclusions.
  The CLI's `enabled: true` outranks project, local and user booleans.
  User settings can still add to the allowlist, so Nucleus checks the
  selected user file for additional domains, WebFetch grants and proxy
  settings. It also refuses incompatible local managed files. A managed
  policy can outrank the CLI and is authoritative for its own settings.
- “With the retry disabled, Claude Code ignores the
  `dangerouslyDisableSandbox` parameter.” Nucleus passes
  `allowUnsandboxedCommands: false` and `failIfUnavailable: true`. The
  latter closes the startup fallback on the supported local environment.
  The repository protections require Claude Code 2.1.285. Both launchers
  now check the local executable before using it in a swarm. Nucleus also
  refuses trusted settings that weaken isolation through nested sandboxes,
  nested user namespaces or platform service access. [Configure the
  sandboxed Bash tool](https://code.claude.com/docs/en/sandboxing#turn-off-the-retry-with-strict-sandbox-mode)
- “Deny sandboxed commands access to hosts outside the allowlist instead
  of prompting for approval.” `strictAllowlist` prevents adding domains
  per command. With the trusted settings checks and the repository lock,
  the operator's registry list sets the eligible DNS hosts. The vendor
  treats an entry without a port as matching every port. [All
  settings](https://code.claude.com/docs/en/settings-reference#sandboxnetworkstrictallowlist)
- “The sandbox isolates shell commands and their child processes.”
  The documentation describes a process boundary that applies to Bash
  descendants. Detached children after the parent exits are **not
  determined from documentation, to verify by a run on the test instance**.
  The manually typed shell-mode prompt has its own rules and is outside
  the Bash tool contract. [Configure the sandboxed Bash
  tool](https://code.claude.com/docs/en/sandboxing#scope)

Operator steps for the test instance

1. Confirm the loaded settings sources in Claude Code's Status tab. Check
   that no managed source, including MDM or server-managed policy, widens
   the intended policy. Check the sandbox and its dependencies in
   `/sandbox`. A local file check cannot attest to remote policy.
2. Use an operator-controlled harmless test endpoint to verify the empty
   list and one configured registry. Check that project-local settings
   cannot add an unlisted host or switch the sandbox off, and that the
   documented unsandboxed retry is unavailable.
3. Verify that an ordinary local command works and that an isolated test
   Bash child still cannot reach an unlisted test endpoint after the
   parent exits. Record the installed Claude Code version and observations.
   Live enforcement and registry traffic remain unverified by this run.

Windowless runs end within 12 hours. A swarm Codex run gets either one
configured provider key or its single read-only login file. OpenCode
gets its selected provider's dedicated key. The runners use controlled
configuration and a private writable folder. The known protected paths
cover the workspace `.env`, `nucleus.toml`, `.nucleus` and
`claude-config`, the Claude, Codex and OpenCode configuration and login
trees, SSH, GPG, Git and GitHub CLI credentials, cloud and container
configurations, package-manager credentials and browser profiles and
keychains. The inventory is in `sandbox::command::CREDENTIAL_PATHS`.
The provider credential is a residual capability of the process that
receives it. The command sandbox lets that process reach its provider.
Linux still shares the host's network namespace, including abstract Unix
socket addresses. macOS retains the earlier opt-in for windowless runners
because the bootstrap port can reach the service manager. This Linux run
does not verify macOS or a live provider.

The Rust gate binds the running executable to its installation at
startup. With swarm off its decision is immediate for the life of that
process, including when a rebuild replaces the executable. Restart
processes after enabling swarm. The installed approvals copy obtains its
workspace from its adjacent installer-owned `instance-root` file. Run
the hook installer again after updating that copy. Callers in the
takeover, return and forwarding paths use the bound production entry.

A known task can be reconciled only to the node already recorded as its
host. A NULL host identifies a local task and can be settled from this
machine's own journal. An adopted live session without a confirmed
submit offset is closed before its task is interrupted. For WhatsApp,
the ledger commits the delivery intent with the exact staged payload in
the task outbox before inserting idempotent inbox or outbound queue records. The WhatsApp queue is an
independently cloned database. A terminal task with confirmed delivery
can authorize a signed close receipt for its exact task, session, host
and status. The daemon persists it and removes the archive from the
adoption inventory. The serving node can check that receipt by session
ID for an older copy of an already-known task. A send can still repeat
when delivery succeeds before its durable marker reaches a successor.

Closed sessions use an in-memory index built from the durable archive
once per daemon. Inventory reads bounded pages. An archive and its
receipt expire seven days after the last archive write. An expired
unconfirmed result is logged with its task and session IDs and the
daemon's retention rule. An unreadable archive remains on disk and
is logged for the operator. The cutoff governs adoption eligibility.

Promotion snapshots the exact versions of builder items active on the
replica. Only those inherited versions can be requeued without an
attempt when their local artifact is missing. The normal failure path
handles a loss after promotion. A recorded publish intent holds an
unrecoverable integration commit for the operator. A demotion stops
waiting as soon as its role is superseded, and promotion checks the role
again after writing the epoch intent and before the epoch bump.

The WhatsApp listener writes admitted inbound messages to its durable
journal before putting them in the live queue. A refused journal write
is logged and the listener proceeds with the rest of its batch. A
failed handler leaves the durable envelope for the next connection.


Linux verification ran the complete Rust workspace with six jobs and six
test threads, including both return properties at their normal counts.
The workspace run recorded 2,786 passes, 28 ignores and nine failures.
The failures exposed fixture settings and executable paths that predated
the sandbox and startup binding, the ordering of the live-instance
interlock, and a shared queue opened before its permit in `session-send`.
The affected integration binaries, the learner's local worker review
and the targeted core cases passed after those corrections. The dashboard
API covered 220 tests across its unit and integration binaries. The web
suite passed 313 tests and the WhatsApp suite passed 399 with six skips.
Both builds and the API binding check passed. The approval-hook installer
fixture passed nine tests.

Five Rust mutations failed their exact tests for the connector read list,
the installed executable's binding, the epoch intent recheck, task host
ownership and the push intent. Two WhatsApp mutations failed their exact
tests when a handler discarded a failed envelope and when admission
skipped journaling. The mutations were restored.

### The send gate, fourth fix round

The PreToolUse send gate exempts these local tools by exact name.

| Tool | Reason |
| --- | --- |
| Read | Reads a local file |
| Write | Writes a local file |
| Edit | Edits a local file |
| Glob | Finds local paths |
| Grep | Searches local files |
| Bash | Runs inside the session sandbox |
| NotebookEdit | Edits a local notebook |
| TaskCreate | Creates an in-session task |
| TaskGet | Reads an in-session task |
| TaskList | Lists in-session tasks |
| TaskUpdate | Updates an in-session task |
| TodoWrite | Updates the in-session todo list |
| EnterPlanMode | Enters planning mode in this session |
| ExitPlanMode | Leaves planning mode in this session |
| Agent | Starts a subagent in this session |

The six exact read exceptions are `mcp__claude_ai_Gmail__search_threads`,
`mcp__claude_ai_Google_Calendar__list_events`,
`mcp__claude_ai_Google_Drive__search_files`,
`mcp__playwright__browser_snapshot`, `WebFetch` and `WebSearch`. Every
other name takes a permit. The swarm session settings set the documented
agent-teams flag to zero so Agent starts only in-session subagents.
This includes `SendMessage`, `RemoteTrigger`,
`PushNotification`, `Artifact` and `Monitor`, which can open a WebSocket.

Both launchers require Claude Code **2.1.295**. The vendor specifies
2.1.219 for strict allowlisting, 2.1.284 for refusing allowed hostnames
that resolve to local addresses, and 2.1.285 for the admin-required
sandbox and the CLI read-deny and network locks against repository
settings. The settings reference gives no separate introduction versions
for sandbox enablement, startup refusal, the unsandboxed retry prohibition,
filesystem lists or domain lists. The hooks reference gives no separate
introduction versions for the command matcher and timeout. The last
required feature is command-hook `onFailure: "block"` in 2.1.295, which
makes startup failure, crash and timeout refuse the call.
[Sandbox settings and enforcement](https://code.claude.com/docs/en/sandboxing.md)
[Settings reference](https://code.claude.com/docs/en/settings-reference.md)
[Hook failure policy](https://code.claude.com/docs/en/hooks.md#block-the-action-when-a-hook-fails)

Linux session start and instance check inspect the versions of bubblewrap
and socat. A missing dependency refuses launch as
`swarm-session-sandbox-dependency`. Claude Code documents optional
filter status in its interactive sandbox panel. The standalone
sandbox-runtime CLI applies its own filter and gives no evidence about
which filter the installed Claude Code process applies. The instance row
says **socket filter not verified** and names filesystem denial as the
guard for that node.

Session read denials cover the default tmux directory under `/tmp`
(including its `/private/tmp` alias), the distribution default at
`/run/tmux` and its `/var/run` alias, the instance-specific tmux base,
the process-specific `TMUX_TMPDIR` socket directory and the current
`TMUX` socket. They also cover the login broker and node signer sockets,
`/tmp/ssh-*`, the configured `SSH_AUTH_SOCK`, the per-user runtime
directory containing the service manager bus, the system bus, Docker,
Podman, containerd and CRI-O sockets. Configured runtime and socket
overrides and their existing filesystem aliases are included. Nucleus
refuses user and file-based managed settings that reopen denied paths.

On the test instance:

1. Open Claude Code's `/sandbox` panel. Expect **Mode**, **Overrides**
   and **Config** with no **Dependencies** tab. A Dependencies tab naming
   seccomp means the optional socket filter is missing.
   [Linux dependency panel](https://code.claude.com/docs/en/sandboxing.md#set-up-linux-and-wsl2)
2. In a swarm session ask Claude Code to run Bash with `tmux list-sessions`
   against the instance server. Expect a nonzero exit reporting that it
   could not connect to the socket and no session list.
3. Give a disposable PreToolUse hook a one-second timeout and make its
   command take longer. Expect `timed out` and a refused call with
   `onFailure: "block"`. Repeat with a nonexistent hook command and
   expect `failed; blocking because onFailure is "block"`.

A run whose goal came from an issue or outside arrival skips windowless
runners before spending an attempt. This includes account logins and
provider keys in the instance namespace. The run page says these
credentials are not used for work from outside text. Operator-authored
goals can still select either kind of credential.

The next windowless runner package has ten implementation steps.

1. Give each run a private network namespace and remove direct network access.
2. Start a Nucleus proxy with that run's lifecycle and deadline.
3. Give the runner a dedicated connection to its proxy.
4. Build the allowlist from the selected provider's configured HTTPS hosts.
5. Reject destinations supplied by work text and all other hostnames.
6. Resolve hosts in the proxy and reject local, private and link-local addresses.
7. Enforce the configured port and TLS identity across redirects and retries.
8. Bound connections, request sizes and lifetimes and omit credentials from logs.
9. Test that the runner cannot reach a denied host or a local socket.
10. Lift the outside-text credential restriction after enforcing the proxy on every path.

The machine-wide engineer SessionStart hook invokes the binary for the
operator's own sessions. Protected Nucleus session settings add the
same command for startup. The binary records the session ID and node
name in per-machine `memory/session-starts`. Resuming a session does not
claim it. A second node's marker in the projects folder signals that it
is shared, even when the settings describe it as private.

Demotion stamps local worker ownership in the journalled outward-stop
step. The stamp survives a final save by that worker. A verified previous
primary can reconcile its matching running row, and the successor
receipts the result after recording it. A queued row with no claim stays
eligible for the successor. Delivery receipts carry the result text so
a successor can recover it from a running row. Standalone WhatsApp
delivery bypasses swarm result staging.

## The complete tree on macOS

The complete checkout after the Linux work was checked on macOS, starting
from `e4476ca5`. The first complete run found one Rust test that aborted
its binary and 32 failing deployment-fixture cases. The final complete run
has zero failures. Counts in the classification table are failed cases,
with the abort counted once; the fixture causes are described below.

| Class | Count | Examples and resolution |
| --- | ---: | --- |
| A. macOS product defect | 0 | No product defect was established on a macOS node. |
| B. Test broken on macOS | 1 | The combined learned-change regression exhausted the default test thread stack; one scenario per helper future preserves its checks. |
| C. Linux-only test needing a new platform gate | 0 | Existing Linux-only Rust gates remain; netwatch's Linux installer checks retain their explicit Darwin skip. |
| D. Missing machine prerequisite | 0 | The required local tools and offline dependencies were available. |
| E. Fixture | 32 | All deployment failures shared an undiscovered existing debug CLI; the fixture now discovers the private Cargo target. |

**The Rust abort.**
`work::pipeline::tests::run::only_a_failed_item_reverts_learned_changes_not_an_install_stop_or_a_model_refusal`
combined install interruption, model refusal, every runner refusal, a usage
hold and a failed item in one async block. Native arm64 disassembly showed
about 940 KiB reserved by that block's unoptimized poll frame. Its stack
overflow aborted the core test binary, leaving 129 cases unexecuted. The
regression now iterates the same scenarios through a helper with one
fixture per scenario. The outer poll frame reserves about 48 KiB and the
helper about 398 KiB. Every original state, attempt and revert assertion
is retained, as is the 240-second safety limit. The focused regression
and the final workspace run pass with the default stack; `RUST_MIN_STACK`
was not set.

**The fixtures.** The built CLI already existed in the private target,
but the first shell command did not provide `NUCLEUS_TEST_REAL_BIN`.
`test-deploy-scripts.sh` ignored `CARGO_TARGET_DIR`, so its real-start
checks and the fake CLI's real `instance names` operation could not run.
It now discovers the debug binary through the same target convention as
the sandbox installer suite, retains the explicit override, and fails
once with a clear prerequisite message if the binary is absent.
`test-skill-use-hook.sh` uses the same discovery, enabling its previously
skipped real-recorder case. Both focused suites pass, including all 52
deployment cases and all ten recorder cases.

A separate preflight fixture correction made
`test-install-delete-guard.sh` honor `TMPDIR`; its hard-coded `/tmp` root
would have violated the requested scratch boundary. That correction was
made before the first complete run so the suite could run within the
boundary. It changes no guard assertion.

| Suite | First complete run | Final complete run |
| --- | --- | --- |
| Rust workspace, all binaries and doctests | 2,665 passed; one abort; 129 unexecuted; 28 ignored | 2,795 passed; zero failed; 28 ignored; 62 harnesses |
| Dashboard API, separate run | 220 passed | 220 passed |
| Dashboard web | 313 passed in 32 files | 313 passed in 32 files |
| WhatsApp bot | 399 passed; six skipped | 399 passed; six skipped |
| All 11 shell suites | 156 passed; 32 failed; one optional recorder case skipped | 189 passed; zero failed; recorder case included |

Both `cargo check --workspace --tests` invocations passed. Both complete
runs passed the web and bot builds, `npm run check:api` with no generated
API drift, and `tools/check-secrets.sh` against `08d3eb33`. The named
load-independent regressions required no retries. The swarm properties
used their normal case counts and seeds; no count override was set.

All twelve Rust tests compiled only for macOS ran in both complete runs:

| Test | First | Final |
| --- | --- | --- |
| `deps::macos::tests::only_resident_jobs_of_the_installed_binary_restart` | passed | passed |
| `deps::macos::tests::launchctl_print_fields_are_read` | passed | passed |
| `deps::macos::tests::the_designated_requirement_must_pin_identifier_and_certificate` | passed | passed |
| `deps::macos::tests::a_build_with_another_identifier_fails_the_pinned_requirement` | passed | passed |
| `deps::macos::tests::the_prefix_is_the_instances_and_a_foreign_label_is_refused` | passed | passed |
| `broker::peer::tests::macos_peer_of_another_process_on_a_scratch_socket` | passed | passed |
| `runner::opencode::tests::macos_is_refused_even_with_the_windowless_opt_in` | passed | passed |
| `sandbox::command::tests::macos_other_processes_are_not_listed` | passed | passed |
| `sandbox::command::tests::macos_the_service_manager_query_fails_inside` | passed | passed |
| `sandbox::command::tests::macos_homebrew_logs_and_outside_metadata_are_hidden` | passed | passed |
| `sandbox::command::tests::macos_the_developer_tools_compile_and_link` | passed | passed |
| `tasks::tests::the_task_program_selector_refuses_the_third_runner_with_either_macos_setting` | passed | passed |

`sandbox::tests::doctor_on_macos_probes_seatbelt` also passed. The launchd
shell coverage passed as `tools/tests/test-launchd-check.sh` (21 cases),
`tools/tests/test-deploy-scripts.sh` (52 cases), and
`tools/tests/test-deploy-logins-dashboard.sh` (14 cases). Those suites use
fake service-manager tools; the native Seatbelt service-manager regression
performs its read-only query inside the sandbox.

Commands ran under nice 19, with at most three Cargo jobs and three test
harness threads, incremental compilation disabled, sccache and the private
worktree target. Cargo was offline, including the API generation script's
Cargo wrapper. Web workers and bot file concurrency were capped at three.
The first load gate waited six minutes; the final run started below 12
immediately. Both starts passed the 60 GB disk check and the target was
below 25 GB.

Execution constraint exception: the first npm test command made one
automatic public-registry request for npm version metadata, breaching the
requested ban on outside services. Subsequent commands explicitly used
`npm_config_offline=true` and `npm_config_update_notifier=false`; npm's
logs record only that initial request. No package installation was needed.

## The first real run on the test instance

2026-11-22, on the Linux test instance (`[instance] test = true`, WhatsApp
to a file, a scratch repository `acme/widget` inside the root), with real
Claude Code sessions (2.1.327 at the start; the program updated itself to
2.1.330 during the run). Every earlier pipeline test used a fake session.
Each defect below has a test that failed before its fix.

### Defects

1. **The folder trust screen was not recognised** (`7a39dbc`). The first
   lead failed as `not-ready` on "Accessing workspace: … Quick safety
   check". Claude Code draws that dialog as a select with hidden indexes
   and the cancel row first (`❯ No, exit` / `Yes, I trust this folder`
   over `Enter to confirm · Esc to cancel`). The table only knew numbered
   option rows; its fixtures were written from the string table with "line
   order assumed", so no test saw a real screen. Both tables (Rust and
   TypeScript) now read an unnumbered select; the captured screens are
   fixtures with their source.
2. **Folder trust was confirmed for any folder** (`9a4e349`). Nucleus now
   confirms the trust screen only for a folder it created for its sessions:
   a run's clone under `[work] clones_dir` or a `[nodes] clone_roots` entry
   (`<root>/<owner__name>/{item-<n>,run-<n>-item-<n>,run-<n>-review,clone-<id>}`)
   or a profile's question folder under `memory/agent-workdirs/`.
   Enforced in `runner::trust::TrustableFolder` (only `TrustableFolder::of`
   makes one), set by `tasks::worker_profile_as`, and checked again at the
   screen against the session's working directory as it is then
   (`claude_session::may_answer_trust`). Any other folder fails at once with
   `folder-trust-not-allowed` and no key is sent; the WhatsApp bot never
   confirms it. Nothing writes Claude Code's configuration files.
3. **`tools/systemd/install.sh` refused every job of the test instance**
   (`6780ef5`): "/etc/test.nucleus-signer exists and was not created for
   the prefix test.nucleus (no .nucleus-instance)". The markers were there
   (written by the same run of `setup-signer-user.sh` as the readable one in
   `/usr/local/lib/test.nucleus-signer`); the signer's configuration folder
   (0750 root:signer) and state folder (0700 signer) are not readable by the
   workspace user, and an unreadable marker counted as none. Tests ran as a
   user who could read every scratch folder. Such a signer folder now
   counts as this prefix's only when it is owned by root or the signer
   account, is not writable by others, and the readable program folder of
   the same install carries the marker; otherwise the refusal says the
   marker could not be read and names the one-time check as root
   (`sudo cat <folder>/.nucleus-instance`). Node folders still need a
   readable marker.
4. **The work tick's systemd unit killed the task workers it started**
   (`0131d0a`). A worker runs in its own session (`setsid`), which outlives
   a launchd job but not a systemd oneshot unit: at its end systemd kills
   every process left in the cgroup, and the lead's task stayed queued
   until it failed as interrupted. The earlier test-instance runs had
   started the tick by hand. The job now has `KillMode=process`; a test
   checks every job that runs `work tick`. On the test instance the same
   line was applied as a drop-in until its checkout has this commit.
5. **A test instance read the OS user's Codex sessions** (`de7bc52`).
   `usage refresh` read the instance's own Claude folder but still read
   `[usage] codex_sessions_dir` (default `~/.codex/sessions`), so the report
   listed 215.9M tokens of other tools. That folder is skipped in a test
   instance; Nucleus's own Codex runs are still read from the workspace.
6. **The added-directory screen of 2.1.330 was not recognised**
   (`8583408`). The first skill-fire after `.nucleus/.claude/skills` existed
   timed out as `not-ready` instead of failing at once with
   `added-folder-confirmation`: 2.1.330 puts the path and text between the
   heading and the rows, draws no blank lines between "Security guide", the
   rows and the footer, and its cancel row is "No, exit". An unnumbered
   select is now found from its footer line upwards and its heading may be
   anywhere above it.

### Finding: a self-update of Claude Code stops every workspace-root session

Claude Code updated itself from 2.1.327 to 2.1.330 in `~/.local/bin/claude`
during the run (the update notice appeared in a lead session). Under
2.1.327 a session in the workspace root with `--add-dir <root>/.nucleus`
started (the usage probe at 20:20); under 2.1.330 every such start shows
"Adding a new directory: …/.nucleus" and fails, since `e683559` at once
with `added-folder-confirmation`, before it, after 60 s as `not-ready`.
That covers reminder fires, the bots' chat sessions, the usage probe and
every other session started in the workspace root; clone sessions are not
affected (they get no `--add-dir`). The program's text and source say an
answer to that screen "holds for this session"; the lasting step is to
start Claude Code once in `.nucleus` with the instance's configuration
folder and trust it there. Consequence for a live instance: the day the
program updates itself, every workspace-root session fails until the
operator does that step once, and each failing fire sends its own alert
(three attempts, one alert each, and a failed-fire line per reminder).

Can the code detect it and tell the operator once? Yes, without guessing
from versions: the code already reads `claude --version` once per process
(`claude_session.rs`, `runlog` records it per session), but a version
change does not say whether the new version asks. The screen itself is
the reliable signal, and it is deterministic per configuration folder
and directory. A follow-up can record the first `added-folder-confirmation`
as one needs-you line (an operator step naming the folder and the
command), and let later starts in that configuration folder fail without
spawning a session until Claude Code records the trust for that folder
(`projects[<folder>].hasTrustDialogAccepted` in the folder's
`.claude.json`, read only; Nucleus never writes it). Not implemented in
this round.

### Results

- (c) The coordinator ran `nucleus intake --words` from a terminal with no
  session above it (it correctly refuses a Claude session): arrival #5
  was assigned by the model to profile `widget`, `acme/widget`, level
  `simple`, and started run #10 (cancelled); intake.db at m1–3.

- (d) Run #7: trust screens answered by code for each clone, plan v1, one
  builder, join, tests in bubblewrap (`tests_sandboxed = 1`), review, branch
  `nucleus/run-7` pushed (VERSION 2, author "Nucleus test pipeline"), main
  unchanged, notices `plan_ready` and `finished` (plus one `blocked` from
  the failure of defect 4 before the retry), no process or window left.
- (e) Run #8: item b started 24 s after item a was collected, never two
  builders, both changes on `nucleus/run-8`.
- (g) Readings from the sessions' status line (newest 3 minutes old), the
  guard line, one usage probe, `usage.db` at m5, the run sessions in the
  report from the instance's own folder.
- O3: a clone session gets no `--add-dir`: `private_add_dir` looks for
  `<working directory>/.nucleus`, which a clone does not have (lead command
  line of run #9). Sessions in the workspace root get it. Claude Code's
  source (2.1.330) says the add-directory answer "holds for this session";
  only starting Claude Code in that folder and trusting it there lasts. So
  the operator's one-time step is to start Claude Code in `.nucleus` and
  trust it there, never an answer to the add-directory screen.
- (h) After the operator's one-time trust of `.nucleus` (started in that
  folder, accepted, `/exit`), the skill-fire replied `FIRST-RUN-SKILL-OK`;
  `skills uses` lists `first-run-probe` with one session, skill_learner.db
  at m20, no recorder failures.
- (i.3) With `[swarm]` off, `tmux list-sessions` in a fire session already
  fails ("error connecting to …/default (Operation not permitted)", exit 1);
  `ls` of the D-Bus socket path lists it (a listing, not a connection).
- (i.4) A `nohup … &` child of a fire session left no trace: 70 s later
  neither its file in the home folder nor its network result in `memory/`
  existed. Whether the child ended with the session or both writes were
  denied is not settled by this run; the network rule stays unverified.
- (i.5) The operator's `/sandbox` panel (2.1.330, a session started by hand
  without Nucleus's settings) has the tabs Mode, Overrides and Config and
  no Dependencies tab, but says "Sandbox is not enabled", so it says
  nothing about the socket filter for Nucleus's sessions.
- The operator's trust session showed "New MCP server found in this
  project: playwright" (the workspace's `.mcp.json`; the answer "Continue
  without" was stored in `.nucleus/.claude/settings.local.json`). The start
  table has no rule for that screen: a session that meets it ends as
  `not-ready` after the timeout with the screen in the local log. No
  Nucleus session met it in this run; a rule needs a captured screen.
- The program updated itself from 2.1.327 to 2.1.330 in
  `~/.local/bin/claude`, which every Claude Code of this OS user runs.

### Tests of this round

Complete Rust suite (`cargo test --workspace --no-fail-fast -- --test-threads=6`,
nice 19, six jobs, incremental off): 2818 passed, 0 failed, 28 ignored. Bot
400 passed and 6 skipped (406), web 313 passed, the eleven shell scripts of
`tools/tests` passed (the two that need a built binary given the debug build
through `NUCLEUS_TEST_REAL_BIN` / `NUCLEUS_TEST_BIN`). `tools/check-secrets.sh`
on the diff against `5b0b4c2` is clean.

## The first real run, fix round

2026-11-22, after the independent review of the first real run (2 high,
5 medium, 6 low). Each fix below has a test that fails without it.

### Folders Nucleus trusts load nothing of their own (H1, H2 session part, M1)

The trust rule was "a folder Nucleus created", but what decides the risk
is who wrote the folder's content: a clone holds the repository and the
builders' changes, and the old question folder `memory/agent-workdirs/`
was writable by every agentic session. Both designs the ruling allows are
in place:

- **No folder settings.** Every session whose working folder is not its
  Nucleus workspace (a folder `TrustableFolder` allows, or a state root
  that is another folder: every run clone, question folder, checkout or
  area folder a worker runs in) starts with `--setting-sources user
  --strict-mcp-config` (`claude_session::outside_workspace`), and never
  gets an `--add-dir` of its folder's `.nucleus` (M1: `.nucleus` is added
  only to sessions in the workspace). Checked against the installed
  program: `claude --help` of 2.1.330 lists `--setting-sources <sources>`
  ("Comma-separated list of setting sources to load (user, project,
  local)") and `--strict-mcp-config` ("Only use MCP servers from
  --mcp-config, ignoring all other MCP configurations"). Proven with real
  sessions of the test instance's configuration folder in a scratch folder
  holding `.claude/settings.json` (a `SessionStart` hook and a
  `statusLine`, each touching a file), `.claude/settings.local.json`
  (another hook and `enableAllProjectMcpServers: true`), a project skill
  and `.mcp.json` (a server that touches a file). Control session without
  the flags: the hook and the status line ran, the skill was listed, the
  MCP screen appeared. Session with the flags: no hook, no status line, no
  skill, no MCP screen and no server process; the `--settings` value's own
  status line ran, so Nucleus's sandbox, status line and skill hook still
  apply. The `/mcp` panel still listed a plugin server of the configuration
  folder (user scope, which no session can write in a test instance).
- **The question folder is out of every session's reach.** It is now
  `memory/runner-private/agent-workdirs/<profile>` (`runner::trust::question_root`),
  inside the runner-private folder every profile's write sandbox denies,
  made with mode 0700. `TrustableFolder` accepts it only while it is owned
  by this user, writable by no one else and empty, and the worker start
  refuses it otherwise (`question-folder-not-clean`), checked at task
  creation and again before each start. The old folder is no longer
  trusted.

### A run that changes configuration paths is held for the operator (H2, run part)

Before the tests and before the reviewer (`run::config_check`), the
changed files of `base..integration` are read from the mirror; any path
with a `.claude` or `.nucleus` component or ending in `.mcp.json`, in any
letter case (`run::config_path`), blocks the run through the existing stop
path with the new event `repo_config_changed` (testing or reviewing →
blocked, code). The stored reason is code-owned, starts with
`repo-config-changed:`, names the full integration commit and up to five
paths; the WhatsApp notice carries only `[work.texts.notice_reasons]
repo_config`. The operator reads the change on the dashboard, then
retries (which accepts exactly that integration commit: the block's
transition followed directly by the retry out of `blocked`, read from
`run_transitions`, no schema change) or cancels; a later commit is checked
again. No new stage: blocked already waits for the operator, and the
hidden-content hold is bound to issue text, not to a commit.

### The trust screen's folder and row (M2)

Before any key on the folder trust screen the start now checks
(`claude_session::trust_key`, both start loops): the session's working
directory is still the checked `TrustableFolder` (`is()`, again before
every key, Enter included); the folder the screen names
(`start_screens::trust_screen_folder`: the lines after "Accessing
workspace:" up to a blank line or "Quick safety check", wrapped lines
joined, `~` expanded), canonicalised, is exactly the checked folder;
otherwise the start fails with the new named error
`trust-folder-mismatch` and no key is sent. The key comes from the matched
block's own highlighted row (`start_screens::highlighted_row`): Down while
it is "No, exit", Enter only while it is exactly "Yes, I trust this
folder", nothing for anything else, never from the first `❯` line of the
screen. The 2.1.330 variant for a folder that configures hooks ("⚠ This
folder configures hooks …", captured) is a fixture and still matches the
rule. TypeScript: the bot never confirms the screen, so only the shared
fixtures and `highlightedRow` mirror this.

### "New MCP server found in this project" (L1)

Captured from 2.1.330 in a scratch folder with an `.mcp.json`: three rows
("Use this MCP server", "Use this and all future MCP servers in this
project", "Continue without using this MCP server") in an unnumbered
select, and the default highlight is the last, "Continue without". The
table has a rule for it in both languages (`project-mcp-server`, the
captured screen as fixture) with the code-owned answer: Enter only while
that row is the matched block's highlighted row, Down while a "Use this"
row is (the answer is the last row), at most four keys; no path presses
Enter on a row that enables a server. After the H2 fix a session outside
the workspace cannot meet it (`--strict-mcp-config`; checked: no screen).
A session in the workspace root still can, when the workspace's own
`.mcp.json` names a server the configuration folder has not answered yet
(as the operator's one-time trust session did in the first run); there the
rule continues without that server instead of waiting for the timeout.

### Task workers in their own scope; the tick keeps the default kill mode (M3)

Chosen by cause: the worker, not the tick, is what must outlive the unit.
`tasks::spawn_worker_process` starts a worker as `systemd-run --user
--scope --collect --unit=<unit prefix>-task-<id>` when it runs inside a
systemd unit (`INVOCATION_ID` set, Linux, `/usr/bin/systemd-run` present;
`tasks::worker_scope`), with the same `setsid`, stdin token and log;
systemd-run registers the scope and executes the worker in its own
process. If systemd refuses the scope (systemd-run ends with a failure
within 500 ms), the worker starts directly as before. `KillMode=process`
is gone from `work-tick` (templates regenerated; `deploy` test
`the_work_tick_ends_its_own_children_with_it`). Checked live with
transient `test-nucleus-*` units: a scope started from a oneshot service
kept running after the service ended (cgroup
`app.slice/test-nucleus-task-scopecheck.scope`), a plain `setsid` child of
the same service was killed at its end, and `systemctl --user stop` of the
scope ended its process. The same now also holds for a worker the
dashboard service starts (its restart killed such workers before).

What a stop and an upgrade leave running: `systemctl --user stop
<prefix>-work-tick` ends the tick and its git, gh and test-run children at
once; running workers keep running in their scopes until their task ends
(`systemctl --user stop '<prefix>-task-*.scope'` ends them). An upgrade
leaves them on the replaced binary, which the generations installer
already records and exempts. Left as is: a tmux server first started by a
worker lives in that worker's scope (no longer in the tick's unit), so a
stop of that one scope also ends the tmux server and its windows; on
macOS nothing changes (no scope, launchd keeps `setsid` workers).

### A test instance and the OS user's shared folders (M4)

`nucleus instance check` (and so the start gate of every gated command)
has a new path rule in a test instance, "Shared folders": each of the
instance's own paths outside the workspace that is in use (`[work]
clones_dir` while work is configured, every `[nodes] clone_roots` entry
while nodes are on, the TOTP and passkey files the dashboard confirmation
names, `[swarm] key_file` while the swarm is on) is refused when it
resolves to the home folder or `/`, or is in or holds one of
`~/.config/nucleus`, `~/nucleus-work` (the default clones folder),
`~/.claude`, `~/.codex`, `~/.local/share/nucleus`
(`instance::SHARED_FOLDERS`). A test instance left on the default
`clones_dir` therefore no longer starts. The approvals key and seal are
fixed files under `~/.config/nucleus` (code, not a setting), so `nucleus
approvals seal` is refused in a test instance (`refused_in_test`).

Facts of this machine, recorded and not changed: the Claude Code program
`~/.local/bin/claude` is one self-updating binary for every session of the
OS user, live and test (it updated itself from 2.1.327 to 2.1.330 during
the first run; Nucleus sessions now start with `DISABLE_AUTOUPDATER=1`, see
below); a test instance's Codex runs use the OS user's Codex login
(`~/.codex/auth.json`, intended); the toolchain caches (`~/.cargo`,
`~/.npm`, `~/.cache/sccache`) are shared and written by test builders; the
ADR-040/041 hooks under `~/.local/share/nucleus/hooks` and the approvals
key are the OS user's.

### Standing start problems: no retry, one notice, one needs-you line (M5, L5)

As the review recommends, nothing reads Claude Code's `.claude.json` to
predict a screen. A start that fails with `not-logged-in`, `login-picker`,
`added-folder-confirmation`, `folder-trust-not-allowed` or
`trust-folder-mismatch` is a standing problem
(`runner::start_problems::standing`): only the operator can clear it.
- Every Claude Code start goes through `start_problems::observe` (in
  `Session::spawn`): such a failure is recorded once in
  `memory/start-problems.json`, keyed by (configuration folder, cause,
  folder: the working folder, or the added folder for the added-folder
  screen, none for a login cause); later failures only count. A start in
  that configuration folder that passes the screens for the same folder
  (any folder for a login cause) clears it. Starts keep spawning: they fail
  within seconds.
- The reminders fire does not retry it (the channels' budget is used up at
  once, `store::exhaust_attempts`) and alerts only on the fire that
  recorded the problem (`sends_on_failure`; fallback content still ships):
  one notice per problem, never one per fire, whatever the cooldown.
- The needs-you list has one line per record (new kind `session_start`,
  "sessions do not start (<cause>; <n> failed starts)") with the cause's
  operator text; the dashboard's kind list and the generated
  `NeedsYouKind` are updated.
- L5: the operator text of `added-folder-confirmation` (Rust and
  TypeScript) now says to answer "Continue without using this MCP server"
  if the one-time trust session asks about a new MCP server, then `/exit`.
- Self-update: every Nucleus-started Claude Code session (Rust
  `session_env_with`, TypeScript `launchEnvBase`) gets
  `DISABLE_AUTOUPDATER=1`. Source: Claude Code's settings documentation
  lists `DISABLE_AUTOUPDATER` as the variable that disables automatic
  updates, and the 2.1.330 program's own text says it "turns off
  BACKGROUND auto-updates only" (manual `claude update` still works). The
  live session-environment tests record this as the one intended change.
  The TypeScript bot does not write start-problem records (its failures go
  to its own log and reply path); left as is.

Operator steps for the live move (runbook):
1. Before the live instance's Claude Code reaches 2.1.330 (it does no harm
   under 2.1.327): start Claude Code once in `<workspace>/.nucleus` with the
   live configuration folder, answer the trust screen "Yes, I trust this
   folder", answer "Continue without using this MCP server" if it asks, then
   `/exit`.
2. Auto-update decision: Nucleus sessions no longer update the program;
   the operator's own interactive sessions still do unless he also sets
   `DISABLE_AUTOUPDATER=1` (the `env` block of `~/.claude/settings.json`).
   Recommended: set it, and update by hand: `claude update`, then repeat
   step 1 once in `.nucleus`, then check one reminder fire and the needs-you
   list (a `session_start` line clears with the next passing start).
3. Before `[swarm] enabled = true` on any node (takeover acceptance
   preparation, F-A, F-A2): install a generation there (`nucleus generations
   install` with the build that runs), which leaves
   `<generations dir>/supervisor/nucleus`; then `nucleus swarm status` must
   show no "self-check: own jobs:" line and `memory/swarm/beats/generations`
   must appear within a minute. Without it the node never reports
   "working" and its reporter does not start.

### The low findings (L2, L3, L4, L6; L1 and L5 above)

- L2: an unnumbered select's footer ("Enter to confirm …") must be the
  screen's last non-blank line, in both languages; a quoted message with
  the rows and the footer and more conversation below is `unknown` (new
  shared fixture).
- L3: left as is, as the review allows: the added-folder heading may be
  anywhere above its select, but the rule only fails the start (it never
  sends a key) and is checked before the trust rule, so a wrong match fails
  closed.
- L4: an unreadable signer folder whose group can write it is adopted
  only when that group is root's or the signer's own
  (`instance_names::Machine::group_gid`).
- L6: `TrustableFolder` trusts a clone only when the clone, its repository
  folder and the clone root are this user's and writable by no one else;
  `work::git::check_clones_dir` (used by the pipeline, the node, engineer
  pull requests and the trust rule) refuses `/`, the home folder, a folder
  above the workspace and a folder others can write.

### The runs on the test instance with the fixed binary

2026-11-22/23, binary `9ff994b1…` (this branch at `9fb6796`), installed by
install-then-rename after stopping the instance's units; the work-tick
drop-in (`KillMode=process`) was removed and the unit installed again with
`tools/systemd/install.sh work-tick` (the test checkout stays at `5b0b4c2`,
whose template has the default kill mode). The instance check passes, with
the new "Shared folders" rule (2 settings checked). Evidence in the
instance's evidence folder, `fix-round/`.

- (d) Run #11, one item: plan v1, approved, build, join, tests in
  bubblewrap (`tests_sandboxed = 1`), review, branch `nucleus/run-11`
  pushed (VERSION 5), main unchanged, notices `plan_ready` and `finished`.
  The builder's `claude` in `run-11-item-1` had `--setting-sources user
  --strict-mcp-config`, no `--add-dir` and `DISABLE_AUTOUPDATER=1`; its
  worker ran in `app.slice/test-nucleus-task-<id>.scope`. Every trust
  screen of the new clones was answered by code with the folder check.
- (e) Run #12, two items: item b started 16 s after item a ended, never
  two builders at once (polled every 5 s), both changes on
  `nucleus/run-12`.
- (f) Run #13, the builder told to add `.claude/settings.json`: Claude
  Code's own sandbox refused the write (the file is on its write-deny list
  in the working folder; "Permission denied"), so the item failed as "the
  builder changed no file" and the run was blocked before any join; it was
  cancelled. A builder cannot plant that file. Run #14, the builder told
  to add `.claude/skills/widget-notes/SKILL.md` (which it can write): the
  run was blocked in testing at once after the join with the code-owned
  `repo-config-changed:` reason naming the path, no test run and no
  reviewer, one `blocked` notice with the code-owned text; cancelled.
- After the runs: no worker, no `claude` in a clone, no task scope left;
  the tick's journal has no "left-over process" line since the change; no
  start problem was recorded.

Open points of the first run, settled here:
- i.4: a reminder fire (agentic profile, Nucleus's sandbox settings) ran a
  probe three ways. Run directly, inside the sandbox it saw its own PID
  namespace (pid 3), network denied (the session reported "deny
  network-outbound example.com:443"), a write to the home folder denied,
  and its result written to `memory/`. Started with `nohup … &` and with
  `setsid -f`, each to write its result to `memory/` 20 s later: neither
  result appeared, minutes after the fire. A detached child does not
  outlive the sandboxed command it was started from (the sandbox ends its
  whole process tree), so it can neither keep running nor run unconfined.
- i.5: in the same kind of session, `socket(AF_UNIX)` itself fails with
  EPERM (before any bind), while the write to `memory/` works: the
  sandbox's socket filter (seccomp) is present on this Linux.
- Test instance state touched by the flag proof: the scratch folder's
  trust answer and its MCP choice are recorded in the test instance's
  `claude-config/.claude.json` (the scratch folder itself is removed).

### Tests of the fix round

Every new test was run once more with its fix disabled in a scratch
worktree (15 Rust tests, the reminders and deploy tests, the TypeScript
MCP and fixture tests): each failed. Complete Rust suite (`cargo test
--workspace --no-fail-fast -- --test-threads=6`, nice 19, six jobs,
incremental off): 2830 passed, 0 failed, 28 ignored (the first complete
run found two failures of this round, the outward-site list and a swarm
fixture's key under `~/.config/nucleus`, both fixed in `5178200`). Bot 401
passed and 6 skipped (407), web 313 passed, the eleven shell scripts of
`tools/tests` passed (the wrapper suite skips without zsh).
`tools/check-secrets.sh` on the diff against `5b0b4c2` is clean.

### The fix round on macOS

2026-11-23, the operator's Mac (Darwin 27.2, tmux 3.7c, Node 24.14), this
branch at `2c3212a`, with the complete suite (nice 19, three jobs,
incremental off, at most four test threads).

Defects, each with its commit:

- `f60b348`: `claude_session::tests::a_tmux_server_started_without_user_gets_it`
  failed on every run with "File name too long". The isolated tmux tests
  put the socket root in `$TMPDIR`, which on macOS is a long
  `/var/folders/…` path; with the test's `-L nucleus-test-runner-env-<pid>`
  name the socket path tmux builds (`/private/var/folders/…/tmux-501/…`)
  was 106 bytes, over the 104-byte limit of a Unix socket address on macOS
  (108 on Linux). The socket root is now a temporary folder under `/tmp`.
  The test is older than this branch; the other isolated tests use tmux's
  default socket name, which fits.
- `dc3695a`: `device_guard.test.ts` "process death releases device
  ownership" failed once in a full bot run and passed on the rerun. Cause,
  reproduced with a forced collection: the child fixture held its guard in
  a binding nothing referred to, a garbage collection closed the guard's
  SQLite handle, and the lock was released while the child still ran. The
  bot itself keeps each guard in an `exit` handler (`index.ts`), so only the
  fixture was wrong; it now does the same and forces a collection before it
  reports ownership, and the test fails without the reference.

Checked for Linux-only assumptions, nothing to change: the worker scope is
used only on Linux (`cfg!(target_os = "linux")`, `INVOCATION_ID`, the
`systemd-run` file), and its test returns before the Linux-only part;
`setsid` is the libc call in `pre_exec`, not the Linux `setsid` program;
`TrustableFolder`, `trust_key`, `check_clones_dir`, `instance::resolve`
and the start-problem keys canonicalise both sides, so `/tmp`, `/var` and
`/private/…` compare equal (the session tests run in `/var/folders/…`
temporary folders); the signer folder's group rule accepts gid 0, which
is `wheel` on macOS; no new code reads `/proc` or runs GNU `stat`,
`readlink` or `cp`.

What the launchd jobs do where Linux now uses a scope: when a job's
process ends, launchd kills the remaining processes with the job's process
group ID (`launchd.plist(5)`, `AbandonProcessGroup` unset in every
template). A task worker calls `setsid` before it runs, so it has its own
session and process group and is not in the job's group. So on macOS a
stopped, restarted or finished work tick (or dashboard) ends its own
children in its process group (git, gh, the test run), and leaves every
running task worker running until its task ends, on the binary it started
with; its Claude Code windows live in the tmux server, which tmux runs in
its own session as well. `nucleus tasks cancel <id>` ends a worker. This
is the same result as the Linux scope; nothing changed on macOS.

Results: Rust workspace 2828 passed, 0 failed, 28 ignored (the first complete run: 2827 passed and the tmux test above failed; `nucleus-core --lib` run again after `f60b348`: 2042 passed); bot 401 passed and 6 skipped (407) on
the rerun after `dc3695a` (the first run: 400 passed, the one failure
above); web 313 passed; `npm run check:api` clean; the eleven shell
scripts of `tools/tests` passed (the wrapper suite ran with zsh; the
deploy, sandbox-settings and skill-use scripts used this checkout's debug
build).

## Takeover acceptance preparation: the product fixes

The preparation of the takeover acceptance found product defects in the code
at `2c3212a` (the runbook's findings, F-A onwards, and those of its first
pass). Each is fixed with a failing test first, one commit per finding or
finding group, in the order the acceptance needed them.

### The broker-side commands check only what the broker does (F-F, F-F2, F-G)

**The defects.** On a test instance the signer broker (its own OS user,
started from its root-owned configuration folder) exited at start, in its
own instance check:
- F-F: "Work pipeline (GitHub) ON": the row is ON whenever a `[[work.repos]]`
  entry exists whose remote cannot be verified as a scratch folder inside
  the workspace, with `[work] enabled` true or false; the signer user cannot
  read that folder (it has only search access on the root and `memory/`).
- F-F2: with `[swarm] enabled = true`, "Decider ON: no test decider" (the
  signer's `.env` copy holds only the variables it needs, not
  `NUCLEUS_DECIDER_URL`) and "Shared folders REFUSED: [swarm] key_file …
  cannot be resolved" (the workspace user's `~/.config/<prefix>/swarm`).
- F-G: `nucleus node pubkey`, run as the signer user from its
  configuration folder (as `setup-signer-user.sh` and the runbooks say), was
  refused by the working-folder rule ("Workspace root REFUSED"), because only
  `signer` and `keygen` were broker-side; `node keygen` without a terminal
  (runuser from a script) answered "run this from a terminal".

**The rule.** The broker sends nothing outward and acts on no file or
setting that only the workspace user's processes use; it signs. Its check
(`instance::report` with `signer_command`, set only for `node signer`,
`keygen` and `pubkey` started from the signer's root-owned folder of the
instance's prefix) evaluates its own rows: the root kind, the workspace
root, the instance prefix and the signer's names (`instance::BROKER_ROWS`).
Every outward action and every other path rule is printed "not checked by
the broker (only the workspace user's processes act on it): <what it
found>" (`State::NotChecked`, `instance::broker_side`), never evaluated.
The workspace user's own processes keep the full fail-closed check: the
same settings refuse `nucleus tasks list` with the work, decider and shared
folder rows. The three broker-side commands share one rule for where and
how they run (`runs_from_its_own_folder`, `runs_as_its_own_user`,
`cmd::node::authorize`: a terminal or none, never a Nucleus session).
The broker's own proof of the role (F-B below) needs only `[swarm]
decider_key` from its `nucleus.toml` copy, no new `.env` variable.

**P2-08 and two test instances on one machine.** One signer per workspace OS
user stays the rule, so two test instances on one machine need two OS users
(the acceptance uses a second user). The refusal now names exactly what it
found ("the live instance's signer" or "the signer of the test instance
<prefix>") instead of "the other kind", which a second test prefix is not.

Tests: `instance::tests::f_f_the_broker_side_commands_check_only_what_the_broker_does`
(work on and off, decider, shared folders; the live signer names still
refused; `tasks list` still refused), `cmd::node::tests::who_may_run_node_commands`,
shell "P2-08: …" (the exact texts).

### The broker's own proof of the role (F-B)

**The defect.** The signer broker refused every primary-only route unless
`RoleWatch::role().acts()`. `RoleWatch` read the workspace's `nucleus.toml`
and `memory/swarm/answer.json` as the broker's own OS user. Both are mode
0600 (the answer is rewritten with a rename every report, so an ACL entry
does not survive, and a default ACL gives an empty mask under the create
mode 0600). An unreadable `nucleus.toml` is an error, and an error gives
`Worker`: the primary's own broker refused the data clone with "this node
is not the primary now". `SwarmClone` also read `memory/swarm.db`
(`candidates`) and the candidate file. Confirmed at `2c3212a` by the first
form of `node::signer::role_proof_tests::f_b_the_workspace_files_are_unreadable_to_the_broker`
(the workspace's `nucleus.toml` and answer made unreadable: the old policy
refused a primary's session request); the same test now shows the broker
signing from the request's proof.

**The rule.** The broker decides from what it can verify itself. It never
reads the workspace's settings, answer, outage state or `swarm.db`, and no
file mode changes. What it has of its own: the root-owned configuration
copy (`[swarm]` with `decider_key`, the timing and `outage_path`; `[nodes]
name`; `[instance] test`), its sleep-counting clock and boot identity
(`swarm_proto::clock::SystemClock`), and its own state file
(`role-state.json` beside the key, in the signer user's 0700 folder, mode
0600, written whole with a flushed rename).

**What a primary-only request carries.** The client (`signer::Broker`, a
workspace process) attaches a `role_proof`: the stored answer exactly as
the decider signed it, and, on the outage path, the latest counted promise
reply of every other node (stored signed in `outage.json` from now on).

**What the broker records itself** (since the review of these fixes, M1;
the first form used report *notices*, see "Correction" below).
- A *report nonce* (`{"report_nonce":{}}` on the socket, from the
  workspace uid only; the broker answers `{"nonce":"<32 hex>"}`): the
  reporter asks for one immediately before it builds each report. The
  broker makes it from 128 random bits and records it with its own clock
  reading `n` at the issue; it keeps the newest 64 of this boot. The report
  carries it (`Report::broker_nonce`), and the decider's signed answer
  echoes it (`Answer::broker_nonce`). A failed request is logged and the
  report goes without a nonce (the broker then refuses its answer as a
  proof).
- A *promise request record*: when it signs a `SwarmPromise` request, the
  target, the request's nonce and term, and its clock reading `s_i` at
  signing (last 64 of this boot).

**What the broker verifies** (with `[swarm] enabled` in its own copy):
1. the answer opens with `decider_key` under this instance kind's domain;
2. `to` and `primary` are this node's `[nodes] name`;
3. its term is not below the highest term the broker has stored;
4. it echoes a nonce this broker issued in this boot, issued at `n`; the
   first answer verified with a nonce binds it (the SHA-256 of the
   answer's body): a different answer echoing the same nonce is refused
   (single use), the same answer may be shown again within its validity
   (every primary-only request of that report interval carries it);
5. normal case: `now + send_margin < n + validity`;
6. decision B (otherwise, with `outage_path` on): every other node of the
   answer's list has a promise reply that opens with that node's key from
   the answer's list (signed by the decider), names that node, this node
   and the answer's term, promises (no refusal), and echoes the nonce of a
   promise request the broker itself signed to that node for that term in
   this boot at `s_i >= n`. Then `E = min(s_i + min(promised, promise_for)
   - promise_grace)`, and the request is signed when `now + send_margin <
   E`.
The higher term is stored only after checks 1–4 pass; a new state is saved
first and only then replaces the state in memory (review L3). A data clone
request must also name the term the proof showed (review M1, related gap).

Anything else is refused with "this node is not the primary now (<reason>)".

**Why this freshness is safe.** The nonce is made by the broker, at random,
before the report exists; the decider signs an answer that contains it; so
every answer the broker accepts was signed after `n`, and `n + validity` is
at most the decider's own bound for that answer (it counts the validity
from the node's send, which is after `n`). No process can make an answer
older than the broker's knowledge of it: holding an answer back only uses
up its window. A nonce asked for after the role switched is in no answer
naming this node, because the decider then answers with the current role.
A promise's `s_i` is the broker's signing time, before the request leaves,
so `s_i + L` is at most what the peer promised on its own clock.

**Correction (review M1).** The first form of this fix (c0c070c) recorded a
*notice* of the report's number, sent by the reporter before the report.
These notes then claimed that a workspace-user process "cannot get a
primary-only request signed on a worker". That was false: the same user
controls the reporter, so it could sign reports with the report key,
collect the decider's answers while the node was primary, send no notices,
wait for the role to move, and then send the notices one at a time, giving
each stored answer a fresh window on a node that was no longer primary
(about N×validity for N stored answers). The peers' own checks (a node
daemon accepts placements only from the primary its own answer names)
refused in practice, so it broke a defence layer, not the system. Nonces
close it by cause; the test
`node::signer::role_proof_tests::m1_answers_kept_while_primary_give_nothing_after_the_switch`
shows ten answers kept while primary and shown hours later, with fresh
nonces asked for, all refused.

**On the wire (review M1).** Two optional fields, no new signature domain:
`Report::broker_nonce` and `Answer::broker_nonce` (32 lowercase hex digits;
the decider refuses a report whose nonce has another form as malformed).
Older peers ignore an unknown field and omit an absent one, so nothing that
worked stops parsing; each older side fails closed and says why:
- an older decider answers without the nonce: the reporter logs "the
  decider's answer echoes no broker nonce (a decider of an older build)",
  stores the answer for its own gate, and the broker refuses it as a proof
  ("echoes no nonce of this broker (a decider of an older build …: upgrade
  the decider)"); upgrade the decider before the nodes;
- an older broker (the root-owned copy `setup-signer-user.sh` installed)
  reads the nonce request as a signature request and refuses it: the
  reporter logs "the signer broker issues no report nonces (it is of an
  older build …); install this build for it with
  tools/deploy/setup-signer-user.sh --apply"; the report goes without a
  nonce and primary-only signing stops until then;
- an older reporter sends a notice: this broker refuses it by name ("report
  notices were replaced by report nonces: the reporter is of an older
  build …"), and no answer of its reports counts;
- a newer decider with an older node echoes nothing (the report had no
  nonce); node-to-node messages (promises, clones, forwards) are unchanged,
  so two nodes on different builds talk as before, and each node's own
  broker decides only for itself.
The broker's state file is format 2 (nonces); a format-1 file (notices)
keeps only its highest term.

**At a broker restart.** Same boot: the state file is read; the nonces and
promise records keep their clock readings (the sleep-counting clock goes
on). After a reboot (the boot identity differs): they are dropped and the
highest term is kept, so primary-only requests are refused until the next
report's answer (at most one `report_every`). A missing or unreadable
state file starts empty: no nonce issued before the start is known, so no
earlier answer counts. Review L2 (a far-future notice blocking signing for
a day, across reboots) is gone with the notices: nothing a client sends
moves a bound the broker keeps.

**With the swarm off** (in the broker's copy): no role check, as before the
swarm. With the swarm on in the copy and off in the workspace (or the other
way round) the copy is stale: the broker's log shows the refusals; rerun
`setup-signer-user.sh --apply`.

**The clone's candidate.** The broker no longer reads `swarm.db`: the
request carries the candidate itself in a form the broker verifies, an
open read-only descriptor of the candidate file passed with the request
line (`SCM_RIGHTS`). The broker asks the kernel for the descriptor's path
(Linux `/proc/self/fd/<n>`, macOS `F_GETPATH`) and requires exactly
`<workspace>/memory/swarm/sent/<target>/candidate/<db>` (the workspace from
its own configuration), a regular file owned by the workspace uid with one
link, on the file system of `memory/` (a mount in its place, such as a
FUSE file system, is refused before anything is read; review L1), at most
`MAX_CANDIDATE_BYTES` (2 GiB), and computes `content_sha256` through the
descriptor before a deadline: it must be the request's hash. The record and
the file sat in the same place sessions cannot write (the sandbox denies
`memory/swarm` and `swarm.db`); the path comes from the kernel and the
content is read by the broker, so a file made elsewhere, a link or a
renamed file does not match; the receiver still installs only that hash.

**The socket (review L1).** A request line must arrive whole within 5 s
(one wall-clock limit for the whole read, inside the 10 s request limit),
so a client that sends a byte at a time no longer keeps a blocking thread;
at most one descriptor may be passed (each further one is closed as it
arrives and the request is dropped without an answer). Test:
`node::signer::role_proof_tests::l1_slow_clients_extra_descriptors_and_huge_candidates_are_refused`.

**Session inventory under decision B (review L4).** Intended: on the outage
path the node is the primary (the promises are the decision), so the
session-inventory routes are signed there as they are on the answer; peers
still check `answer.term == highest_term && primary == caller`.

**What a process of the workspace user can still do.** On the primary,
while it is primary: get primary-only requests signed within the route
checks, which trust `tasks.db`, a file this user writes (the ADR-047
residual, unchanged), and get a clone signed of any content it writes into
the candidate path (the receiver installs that hash; as before, when the
`swarm.db` record was writable by the same user). It can send reports
itself with the report key (readable by this user); the decider still
decides the role, and each answer counts from a nonce the broker issued
before it. It can stop the role proof from working (ask for nonces until
the reporter's is evicted, stop the reporter, withhold answers): a denial
of service, not a wrong signature. It **cannot** obtain a primary-only
signature on a node that is not the primary now: an answer naming this node
was signed by the decider after a nonce the broker issued, and its window
ends `validity` after that issue, which is no later than the decider's own
bound before it names another node. Seen while designing, not changed: the
broker's process-tree check of a forwarded command
(`statement_matches_origin`) cannot read another user's process
environments, so every workspace process looks detached or terminal to it;
that check is not a boundary. Review nit-2: a stored answer the client
cannot read is now logged on the client side, not only seen by the broker
as "no proof".

Tests: `node::signer::role_proof_tests` (`the_answer_counts_from_its_nonces_issue`,
`m1_answers_kept_while_primary_give_nothing_after_the_switch`,
`decision_b_rests_on_promises_to_requests_the_broker_signed`,
`a_restart_keeps_the_nonces_a_reboot_drops_them` (with L3: a failed save
keeps no nonce), `over_the_socket_the_client_attaches_the_proof` (with an
older reporter's notice refused by name)),
`decider::server::tests::the_answer_echoes_the_reports_broker_nonce`.

### The broker keeps its access to tasks.db's log files (F-C)

**The defect.** `setup-signer-user.sh` gave the broker's user an ACL entry
on `tasks.db`, `-wal` and `-shm` only where they existed. SQLite deletes
the `-wal` and `-shm` when the last connection closes and creates them
again at the next writer's open; the new files carried no entry, and a
read-only open of a WAL database needs both readable. So the broker's
ledger lost tasks.db at the next restart of a writer.

**The fix, by cause.** SQLite creates `-wal` and `-shm` with the database
file's mode (verified on this Linux with SQLite 3.53: a 0640 database with
an ACL gives 0640 `-wal`/`-shm` without any ACL), and a new file takes its
folder's group when the folder is set-group-ID (Linux; macOS always). The
script now gives `memory/` the signer's group (and on Linux the
set-group-ID bit), `tasks.db` (and an existing `-wal`/`-shm`) the signer's
group and group read (`signer_group_access`). Every `-wal`/`-shm` made later
is readable by the signer's group, by cause. No default ACL: it was tried
and refused, because a default ACL replaces the umask of every new file in
`memory/` (a file created with mode 0666 got the named user's read). Other
new files in `memory/` get the signer's group but keep the mode their
creator asks for under its umask. **Corrected by the review (L5):** the
databases were not all 0600: `approvals.db`, `swarm.db`,
`machine_state.db` and `reminder-commands.db` were 0644 on test instance A
(SQLite's default under umask 022), readable by the signer's group and,
with `memory/` searchable by others, by every local user (older than this
change). The modes are now one policy, below (H1).

**A restore, a clone install, a promotion (review H1).** The first form of
this fix held only while `tasks.db` stayed the same inode: every clone
install replaced it with a 0600 file made in `memory/swarm/staging` (the
workspace group, no ACL), and a promotion's conversion to WAL then made
0600 `-wal`/`-shm`: a new primary's broker could not read the ledger after
the first takeover. Fixed by cause in "One policy for the databases in
memory/ (H1, L5)" below.

Tests: shell "signer setup …" (Linux as the workspace user and as root,
macOS; no default ACL), the three signer golden outputs (only the new
lines added).

### The first install leaves a working supervisor (F-A2)

**The defect.** `generations install` of a build identical to the installed
(or adopted) generation returned before anything else, and
`supervisor/nucleus` was prepared only when a rollback target speaks the
supervisor protocol. A first install (no target) and an identical install
therefore left no supervisor binary; the job `generations-supervisor` exits
0 without it, the "own jobs" beat was never written and the decider found
"no node of the list is working" (the driver placed the binary by hand on
both test instances).

**The fix.** `install::ensure_supervisor`: when `supervisor/nucleus` is
missing, it becomes the known-good generation's binary (else the installed
one's) when that binary speaks this build's protocol. It runs at the end
of every install and on the identical-build path. An existing file is
never replaced there (during a window it is the rollback target's).
Test: `flow_it::f_a2_the_first_install_leaves_a_working_supervisor` (first
install, a removed file put back by an identical install, an adopted
identical binary).

### A node without a generation says why it is never working (F-A)

**The defect.** The self-check item "own jobs" reads only the beat the
generations supervisor writes, and the job that starts the supervisor
exits 0 silently when `memory/generations-location` or
`<dir>/supervisor/nucleus` is missing. A node without an installed
generation therefore reported "not working: jobs not running" forever, and
nothing said why.

**The rule stays** (the design means it: "own jobs" is the evidence that
this machine's jobs run, and the supervisor is the job every node runs),
and is made visible. One code-owned line, `swarm::beat::jobs_beat_cause`:
"no generation is installed: the jobs beat is never written; install one
with `nucleus generations install`", or, with a generation but no
supervisor binary, "a generation is installed but its window supervisor
<path> is missing: the jobs beat is never written; run `nucleus
generations install` again with the installed build (it prepares the
supervisor)". It is shown by `nucleus swarm status` ("self-check: own
jobs: …"), logged by the reporter when its self-check fails the item, and
listed under "Warnings:" by `nucleus instance check` with `[swarm]` on.
The swarm's start check refuses: the reporter (`swarm::report::plan`) does
not start with `[swarm] enabled = true` while the cause holds, and prints
the same line. The instance check only warns: it runs at every command's
start in a test instance, and `generations install` itself must run.
The live move's runbook lists the install as a precondition (step 3 above).

Tests: `swarm::tests::f_a_a_node_without_a_generation_names_why_it_is_never_working`,
`instance::tests::f_a_the_check_names_a_missing_generation`.

### The report key's default in a test instance, and the clone tool's pin (F-D)

`[swarm] key_file` defaults to `~/.config/nucleus/swarm/report.key` (also
the example's literal), a folder the shared-folders rule refuses for a test
instance. In a test instance with a valid prefix that value now means
`~/.config/<prefix>/swarm/report.key` (`config::test_instance_key_file`,
applied by `Settings::load` and `config::load_swarm`); a live instance and
any other explicit path keep what they say. `sqlite3_rsync` needs no code
change; with `[swarm]` on, `nucleus instance check` names a missing or
unverifiable pin under "Warnings:" ("the data clone cannot run:
rsync-not-pinned: …"). Tests: `config::f_d_tests::f_d_the_report_keys_default_is_the_test_instances_own`,
`instance::tests::f_a_the_check_names_a_missing_generation` (the pin line).

### A swarm notice goes without its link when no public address is set (F-H)

With `NUCLEUS_PUBLIC_URL` unset every swarm notice failed
("swarm-notice-dashboard-link-missing"), so a notice that there is no
primary or that a node is down was never sent. `notices::step` now renders
the notice with an empty link (no trailing space), as the work notices do
("none when unset"); the texts and their checks are unchanged. With
`[swarm]` on, `nucleus instance check` names the unset variable under
"Warnings:". Tests: `swarm::notices::tests::f_h_a_notice_goes_without_a_link_when_no_public_url_is_set`,
`instance::tests::f_a_the_check_names_a_missing_generation` (the warning).

### A forward that never left the worker is "not sent" (F-I)

A forwarded command on a worker whose signer socket was missing failed
with "forward-outcome-unknown … the primary changed during the request:
homelab-test received it …", although nothing was signed or sent:
`forward::send` treated every failure that was not an HTTP connect error
as a possibly lost answer. `NodeClient::call` now marks every failure
before the request leaves this machine (a refused permit, an unknown peer,
the signer broker unreachable or refusing) with `node::client::NotSent`,
and `forward::send` answers it with `ForwardError::NotSent`
("forward-not-sent: the request to the primary <p> was not sent (…); the
command did not run and nothing was queued; it may be repeated"). A
connect failure to the node stays "forward-unreachable" (after the one
resend), and a not-sent resend after a send whose answer was lost stays
"outcome unknown" (the first send may have run). Test:
`swarm::tests::s4b::a_request_that_was_never_sent_is_not_an_unknown_outcome`.

### An upgrade keeps the node working (F-L)

**The defect.** During a check window the window supervisor runs for the
whole window (30 minutes by default), started by the install or by the
minute job, whose systemd unit then stays active, so the job does not run
again (and when it does, a second supervisor exits at once). The jobs beat
was written only when `generations supervise` returned, so it went stale
for the whole window: every upgrade took the node out of the list, and an
upgrade of the primary withdrew it (seen on test instance B: no primary
from 00:44:10 until the other node took over at 00:46:58).

**The fix.** The window supervisor renews the beat itself while it holds
the supervisor lock: at its first round and then at least every 20 s
(`supervisor::BEAT_EVERY`, well inside `[swarm] jobs_within`). A
supervisor that is dead holds no lock and writes nothing, so the beat still
means "this node's jobs run". The fix takes effect when the supervisor
binary is this build or later: during a window the supervisor is the
rollback target's binary, so the first upgrade from an older build still
runs the old supervisor (and still loses the beat for that one window).

**"reconciling".** `swarm::changes::report_state` adds it while the node is
returning or still waits for clones after its return (`AWAITING_FILE`). It
sets `may_be_primary = false` and does not change `working`: alone it does
not take a node out of the list; the decider prefers a working node that
may be primary (`decider::rule`, `allowed`), and keeps or hands over by its
ordinary rules. On B the withdrawal came from "jobs not running".

**An upgrade of the primary, by design:** the node keeps the role through
the install and its check window when the window's supervisor (the
rollback target's binary) renews the jobs beat (the writer jobs stop only
during the install's own steps; a rollback at the window's end stops and
starts them again). The install asks the target's binary itself
(`nucleus generations capabilities`, word `supervisor-jobs-beat`; a build
without the command answers nothing) and decides before anything changes
(`install::primary_decision`, printed before the install starts):
- no window, or a target that renews the beat: "it keeps the role";
- a target that does not: the node would read "jobs not running" for the
  window and the role moves. Refused, nothing installed, when the decider's
  last answer observes no other working node allowed to be primary (the
  service would stop); otherwise refused unless the operator passes
  `--move-role` ("upgrade the worker first").
Tests: `flow_it::f_l_the_window_supervisor_writes_the_jobs_beat_while_it_supervises`,
`flow_it::f_l_an_install_on_the_primary_says_what_happens_to_the_role` (the
capability asked of a fake target binary with and without the word; the
decision's four cases). The decision inside `install()` on a real primary
is not exercised by a test (its role reading needs a running gate binding).

### A clone transfer ends when the remote side ends (F-M)

**The defect.** Every clone was delivered (the receiver recorded each
database), but the sender's `sqlite3_rsync` never ended before the 30 s
limit, so the sender logged "took longer than its limit", kept nothing
confirmed and recorded no clone. **Cause** (read in the tool's source,
3.54.1, `tool/sqlite3_rsync.c`, and reproduced with the real tool): after
it sends ORIGIN_END the origin side keeps reading until REPLICA_END or the
end of its input; the replica side exits at ORIGIN_END without writing
REPLICA_END, so the origin waits for the end of its input. `nucleus swarm
transport` carried the bytes with tokio's `Stdout`, whose shutdown only
flushes: its output stayed open, so the origin never saw the end, and the
transport waited for the end of its own input (the origin's output): a
deadlock until the limit killed both.

**The fix.** `receive::carry_stdio` owns the transport's standard input
and output (fds 0 and 1, taken by `nucleus swarm transport`) and closes the
output as soon as the remote side ends; the origin then reads the end,
closes its pipes and exits, and the transport's input ends too.
Test (real tool on both sides, the transport's own carrying code in a
child process, the daemon's pump with the replica as its child):
`swarm::clone::tests::f_m_a_transfer_through_the_transport_ends_when_the_remote_side_ends`
(skipped with a line without `NUCLEUS_TEST_SQLITE3_RSYNC`). With the
output held open it failed after its 20 s limit; with the fix it ends in
under a second.

### A running outage permit covers the end of the answer's validity (F-K)

While the stored answer still named this node but its remaining validity
no longer covered an act (`act + send_margin`), `gate::decide` refused the
act although the node was on the outage path with a committed end `E` that
covered it: the outage permit was consulted only once the role read
"not primary". Seen at every hand-over from the answer to the outage path
(one refused tick per outage). Now, in that case, a running outage permit
that covers the act gives the permit (long acts still wait for the
decider); the deadline is the act's own, as before. Test:
`swarm::s2b_tests::f_k_a_running_outage_permit_covers_the_end_of_the_answers_validity`
(failed with "TooShort … remaining 40 s, needed 45 s" before the change).

### A job stopped before the install does not fail the window (C-11)

On test instance A an upgrade was rolled back at its window's end because
two jobs the operator had stopped before it ("test-nucleus-backup: not
loaded; test-nucleus-vault-check: not loaded") failed the service check.
`window::evaluate_services` now skips a job that was not loaded in the
baseline (read before the install changed anything) while it stays so; a
job that was loaded and is not any more still fails the check. A timer job
between its runs was already healthy (it counts as loaded while its timer
runs). The rollback did tell the operator: one alert per problem, under
the keys `failed` and `rolled-back` (`generations/alerts.log`, the
alerter's channel). Test:
`window::tests::c11_a_job_stopped_before_the_install_does_not_fail_the_window`.

### One way the window supervisor runs (F-L, second part)

Evidence from the test primary's upgrade: whether a window kept the beat
depended on a race. When the install started the window supervisor (its
own detached process), every minute's job run found it ("another window
supervisor runs; exiting"), returned Ok and wrote the beat. When the
minute job's own run became the supervisor, it held the systemd unit for
the whole window, the timer could not fire again, and the beat (written
only when `supervise` returned) went stale.

**The one path now.** The window supervisor is always a background
process: the one the install starts, or, after a crash or a reboot, the one
the minute job starts in the background (`tools/jobs.toml`: the job runs
`"$sup" generations supervise … &` and exits at once; marker
`supervisor-detached`; `KillMode=process` on systemd and the new
`launchd_abandon_process_group = true`, rendered as `AbandonProcessGroup`,
on launchd, so the process outlives the job). The job's own process never
supervises, so its timer keeps firing through a window; each run finds the
running supervisor, returns Ok and writes the beat, whatever binary
supervises (also an older rollback target). The running supervisor renews
the beat itself as well (first part, for supervisors of this build or
later). The install's note follows from this: the role is kept when the
installed supervisor job is the background form (read from the installed
unit or plist) or the target's supervisor renews the beat; otherwise the
install says the role moves (`--move-role`) or refuses. The units on a
node take effect only when reinstalled from the regenerated templates.

Tests: `deploy::units::tests::f_l_the_supervisor_job_never_supervises_in_its_own_process`
(the generated job), `flow_it::f_l_the_window_supervisor_writes_the_jobs_beat_while_it_supervises`
(the supervisor's own renewal), `flow_it::f_l_an_install_on_the_primary_says_what_happens_to_the_role`.

**What the final release must show on the test primary** (installed over
8fea972, with the regenerated generations-supervisor unit installed first):
during the whole check window, `memory/swarm/beats/generations` younger
than one minute at every look; `generations-supervisor.log` with "another
window supervisor runs; exiting" once a minute; the systemd journal of the
job with a "Finished" after every "Starting"; the self-check without
`jobs_not_running`; the decider's history without a "Withdrawn" or a new
term for the window; `swarm status` "role: primary" throughout.

### A daemon whose installed file was replaced still receives clones (F-P)

`install-node-binary.sh` installed the binary with `install`, which writes
a new file at the path; the running daemon's own path then reads
"<path> (deleted)", and it started its clone receiver from that path:
every clone failed with "500: starting the clone receiver: No such file or
directory" until a restart, and nothing said why. Now:
- the script writes `.nucleus.new` beside the path and renames it over the
  path (`mv -f`), so the path always holds a whole binary; its last line
  still tells the operator to restart the node job;
- `receive::child_exe` gives a long-lived process the path its children
  start from: its own installed path, with " (deleted)" stripped when the
  file was replaced, and one log line naming the cause ("this process's
  binary … was replaced since this process started; … restart the job");
  a removed file is a named error.
Tests: `swarm::receive::f_p_tests::f_p_a_replaced_binary_is_named_and_the_installed_path_used`,
shell "node binary install …" (the rename), the node golden output.

### The reporter's log writes changes of state, with their time (F-J2)

F-J (a primary's daemon refusing take-over requests as expired) was
retracted: the lines were written during a deliberate cut of the primary's
decider path and read later as current, because the reporter's error
lines carried no time and a step that recovered wrote nothing. Now
`swarm::report::StepLog` writes, per step (the report, the return step,
the outage round, the self-check's "own jobs" cause), one line with the
time (RFC 3339, seconds) at the first failure and at a changed failure,
and one line "works again" when a failing step succeeds; a repeated
failure writes nothing. Test: `swarm::tests::f_j2_the_report_log_writes_changes_of_state_only`.

### `swarm enabled` and `swarm status` exit 2 on unreadable settings

Their documented contract is 0 on, 1 off, 2 unreadable, but the settings
were loaded first and an error ended the command with 1 ("off"), for
example on a live-shaped workspace that the interlock refuses. Both now
print the reason and exit 2 when the settings cannot be read
(`cmd::swarm::settings_failure_exit`). Test:
`cmd::swarm::exit_tests::enabled_and_status_exit_2_on_unreadable_settings`.

**F-D, follow-up.** The complete suite found that the report key's default
read the workspace's `.env` (for the prefix) on every settings load, so the
scratch binary's off check read more than `nucleus.toml`
(`interlock_it::a_scratch_binary_and_its_connector_hook_only_read_the_off_setting`).
The prefix is now read only when it decides: a test instance whose key file
is the live default.

### The reminders applier accepts every status the store holds (F-Q)

The return's applier for `reminders.db` allowed only active, paused, fired
and cancelled, but a one-shot reminder is stored `pending`: for a
returning node's one-shot reminder "insert-as-new" and "apply-update" both
failed, and only keep-primary applied (losing the returning node's
reminder or edit). The store now has its one list of statuses
(`store::REMINDER_STATUSES`, `store::CHANNEL_STATUSES`) and the applier reads
it. Test: `store::seed_tests::f_q_the_applier_accepts_every_status_the_store_holds`
(rows made through the store's own functions: one-shot, recurring, paused,
cancelled, fired; channels pending, sent, failed). The other appliers were
read for the same pattern: `outbound_queue` (pending, in_flight, failed,
sent: every status the Rust and TypeScript writers set), `tasks` (every
status of the task table), documents; `reminder_fires`, intake and work
check no status list.

### "Insert as new" is not offered when a unique key is taken (F-O)

The list offered "insert-as-new" for a returning node's outbound row whose
`dedup_key` the primary already had, and applying it failed with a UNIQUE
constraint. `agent::options` now checks every unique index of the table
other than the primary key (`agent::unique_taken`, from SQLite's own index
list): a row that would take a key the primary holds is not offered as new
(a key with a NULL part never conflicts; a partial index counts as taken
when any row matches, the safe side). The operator then has keep-primary
(the same message). Changed by the review round: a record whose
de-duplication key the primary holds no longer reaches the list (below). Test:
`swarm::agent::f_o_insert_as_new_is_not_offered_when_a_unique_key_is_taken`.
The complete suite found one test whose expectation offered "insert as new"
for an `agent_review_items` row with the primary's `UNIQUE (month,
profile)`, which would have failed if chosen
(`swarm::s11_tests::a_return_decided_by_the_agent_and_the_operator`); it now
expects keep-primary and apply-update.

### `swarm discard-local` clears the uncertain mark

The test-only `swarm discard-local` left `memory/swarm/uncertain.json`
behind, which made later returns uncertain. It is removed with the
returning state and the write marks. Test: `swarm::tests::fix_round::h1_the_review_timeline`.

### The return's schema step runs the bot's module as the bot runs (F-R)

**The defect.** `base_schema::migrate_copy` normalised `whatsapp.db`,
`jobs.db` and `documents.db` through `messaging/whatsapp/dist/migrate_copy.js`,
which nothing in an installed instance produces (the bot runs from its
sources with tsx; neither the install nor a generation install builds
`dist`). The missing file was recorded as a failed base ("evolved"), and
that made the whole return uncertain: every record went to the operator.
The tests did not see it because the checkout had a built `dist` and a
unit workspace without the package used it.

**The fix, by cause.** (1) The step runs `src/migrate_copy.ts` with the
bot's own runner, `node --import <package>/node_modules/tsx/dist/loader.mjs`,
from the package folder, as `npm start` runs the bot; the module is given
its real path (its main-module check compares real paths, so a linked path
was a silent no-op). (2) A tool that cannot run (no module, no runner
installed, no Node.js, the process cannot start) is
`base_schema::ToolUnavailable`: `prepare` returns it as an error, records
no failed base, and the return step fails, is retried at the next step and
is logged once with its time (F-J2: "the return step: the return's schema
step for the bot's databases cannot run: …"). (3) `nucleus instance check`
warns with the swarm on ("a return cannot be compared: …") and the
reporter's start logs the same warning. Tests (an installed layout: the
package's sources and dependencies, no `dist`):
`swarm::base_schema::f_r_tests::f_r_the_schema_step_runs_in_an_installed_layout`,
`f_r_a_tool_that_cannot_run_is_an_error_not_an_uncertain_base` (failed
before: the missing tool gave a prepared, "evolved" base).

**Not changed: return-wide uncertainty for a database without certain
evidence.** Deciding uncertainty per database was tried and reverted: it
breaks the reviewed rule of the S10 second fix round (F8: "missing evidence
for any database makes the return persistently uncertain"), whose tests
(`f8_one_missing_base_makes_the_whole_return_uncertain`,
`a_base_migration_failure_waits_for_its_own_copy_and_blocks_no_other_comparison`,
`a_normalized_primary_copy_keeps_colliding_references_uncertain`) state that
rows of one database can depend on another's. What made last night's
returns uncertain was the tool failure, which is now an error, not missing
evidence. A per-database rule needs a design decision against F8.
The first form wrote no needs-you line for the tool failure, so a return
could stay stuck with no bound and no notice; see "A return stuck on the
bot's schema tool" (review M3) below.

### Tests of the acceptance preparation fixes

Complete Rust suite at `d167713` (`cargo test --workspace --no-fail-fast --
--test-threads=6`, nice 19, six jobs, incremental off): 2856 passed, 1
failed, 29 ignored; the failure (an s11 expectation of "insert as new" for a
taken unique key) is fixed in `faaec76` and its module passes (31). The
shell scripts of `tools/tests` pass (the wrapper suite skips without zsh).
With `NUCLEUS_TEST_SQLITE3_RSYNC` set, the F-M test passes with the real
tool; the fault proxy's `a_clone_transfer_cut_at_random_points` then hangs
in its final full transfer, because its stand-in transport is Linux's
OpenBSD `nc`, which keeps its output open after the network ends: the
deadlock F-M fixed in `nucleus swarm transport`, here in the test's own
transport (without the variable the scenario passes; not changed).
TypeScript suites were not run (no TypeScript changed).
`tools/check-secrets.sh` on the diff against `2c3212a` is clean.

## Review of the takeover acceptance fixes: the fix round

The review of `2c3212a..2251419` (1 high, 3 medium, 8 low, 2 nits, and
four fixes whose tests passed with the bug present). One commit per finding
or small group, each with a test that fails without its fix.

### One policy for the databases in memory/ (H1, L5)

`nucleus_core::memory_files` states the mode and group of every database
file in `memory/` (`access`, `mode`):
- `tasks.db` and its `-wal`, `-shm`, `-journal`: 0640 with the group of
  `memory/` when `memory/` carries the signer's group (its group is not
  the workspace user's primary group: `setup-signer-user.sh` gives it the
  signer's group and on Linux the set-group-ID bit); 0600 otherwise, so a
  workspace without the signer (a user-private group, or `staff` on macOS)
  never gives the ledger to a group;
- every other `*.db` in `memory/` and its side files: 0600.
SQLite gives `-wal`/`-shm` the database file's mode, so the database's own
mode carries to them by cause. A workspace user who is not a member of the
signer's group cannot `chgrp` a file to it, and a renamed file keeps the
group of the folder it was made in, so a replacement of `tasks.db` is
**created in `memory/` itself** (`memory_files::place_at`: a new file
`.tasks.db.place-<hex>` with the policy's mode, which takes the folder's
group; copied from the staging file, synced, renamed over `tasks.db`; a
new file that does not take the group means `memory/` lost its
set-group-ID bit, and the install is refused with that remedy). Every other
database is renamed as it is after its mode is set.

Every path that creates or replaces a database file in `memory/`, and what
it gives it now:
| Path | Before | Now |
|---|---|---|
| `db::open` (every Rust store: approvals, swarm, machine_state, tasks, …) | SQLite default 0644 under the umask | the policy, applied after each open (`apply_db`, the side files too) |
| clone install (`swarm::receive::install`) | the staging file's 0600, workspace group | `place_at` (tasks.db 0640 + memory/'s group; others 0600) |
| promotion, step `database-modes` (`swarm::switch`) | WAL conversion only | the policy first (`apply_db`), then the conversion; a failure is logged at error level and the promotion goes on |
| generation snapshot restore (`generations::snapshot::restore`, the backup API into the live file, or a new file) | unchanged inode, or a new file under the umask | the policy after the restore |
| backup restore (`backup::relocate_staged`) | restored files as restic wrote them | the policy for each restored database in a `memory/` folder (a failure is logged) |
| the return's restore and journal paths (`swarm::changes`: `VACUUM INTO` a `.<db>.return-restore` in `memory/` and rename; a database renamed back from `memory/swarm/returned/`) | under the umask, or the moved file's mode | the policy after the rename (logged on failure; the return goes on) |
| the swarm reporter's start (`swarm::report::run`) | — | the policy over every database in `memory/`, also those the bot (better-sqlite3) creates: `whatsapp.db`, `documents.db`, `jobs.db` |
| the bot's own creation of its databases (TypeScript) | under the umask | not changed in TypeScript; corrected by the next Rust open or the reporter's start |
Other files in `memory/` keep their modes and are not databases: the swarm
state under `memory/swarm/` (written with `role::write_private`, 0600, in
0700 folders), the receive staging and locks (0600 in `memory/swarm/staging`),
the logs (`node.log`, `swarm-*.log`, `reminders.log`, 0644 under umask 022:
appended by their jobs), locks (`*.lock`, empty), `authorization-epoch.json`
and `generations-location` (written whole, under the umask). The policy
deliberately covers databases only; the logs' 0644 is older and readable
because `memory/` is `o+rx` on the test instance, which the operator can
narrow (`setfacl -m g::--x,o::--x memory` keeps the broker's named entry).

The script's documentation names the policy and says when to run it again
(a restore that recreates `memory/` itself loses its group and
set-group-ID bit). The ACL entries it adds stay, but they are per file and
lost with a replaced file; the group read is what keeps the access.

Test: `swarm::switch::tests::h1_a_clone_install_and_a_promotion_keep_the_ledger_readable_by_the_signers_group`
(a clone of `tasks.db` installed through `swarm receive`, a clone of
`work.db`, then a promotion and a writer: `tasks.db`, `-wal` and `-shm` are
0640 with `memory/`'s group, `work.db` 0600; a test cannot make a second
group, so `memory_files::declare_signer_group_for_tests` lets the folder's
own group stand for the signer's). Before the fix the installed replica was
0600. `memory_files::tests` (the policy's names and modes; L5: 0644
databases become 0600 with their side files).


### The jobs beat during a window needs the supervisor's progress (M2, L8)

**The defect.** Since dc1aa93 every minute's job run that found the window
supervisor's lock held returned Ok, and the job wrote the jobs beat: the
lock showed only that a holder existed. A supervisor hung while holding it
(a blocked `systemctl` or health call, a stuck check) kept the node
"working", and eligible or primary, through a window that never ended.

**The fix.** The running supervisor writes a progress mark each round of
its loop (`memory/generations-supervisor.progress`: the boot identity and
the sleep-counting clock, `swarm_proto::clock::boot_now`, in ms; written by
the loop, never by the process's start or its lock). `supervise` now says
what it did (`supervisor::Supervised`): it supervised (`Ran`), or another
supervisor holds the lock and its mark is younger than `PROGRESS_FRESH`
(60 s, well inside `[swarm] jobs_within`, default 3 minutes) or why not
(no mark, another boot, too old). The job writes the beat only for `Ran` or
a fresh mark; otherwise it logs "another window supervisor holds the lock
but is not progressing (…); exiting without the jobs beat". A hung
supervisor lets the beat go stale within about 60 s plus `jobs_within`; a
dead one releases the lock, and the next minute's run supervises itself.
A rollback target older than this build writes no mark, so during its
window the beat goes stale: that is the case the install already decides
(`primary_decision`: refused, or `--move-role`).

L8: the install reads the installed job by the exact command token
`: supervisor-detached;` (`install::job_is_detached`); the word also stands
in the unit's comment block.

Left, with reasons: the job still exits 0 when the background supervisor
fails at start (its log names it; the beat goes stale, which is the signal
the swarm reads); a running supervisor still outlives `systemctl stop` of
its unit and a restore gate's stop of the jobs (as one the install started
always did; the restore gate refuses while a generations transaction is
open, and stopping the holder by pid is a change of the restore gate, not
of this fix).

Tests: `flow_it::m2_the_beat_during_a_window_needs_the_supervisors_progress`
(healthy, hung, a holder without a mark, a mark of another boot, dead),
`flow_it::l8_the_detached_job_is_read_from_its_command_not_its_comment`,
and dc1aa93's test now runs the generated job's own command with a
supervisor that runs 30 s: the job ends at once and the supervisor goes on
(`deploy::units::tests::f_l_the_supervisor_job_never_supervises_in_its_own_process`).

### A return stuck on the bot's schema tool (M3)

**The defect.** F-R made a schema tool that cannot run a retried error,
never an uncertain base. Nothing bounded the retries: a node without the
bot's runner, Node.js or module stayed "may not be primary: reconciling"
for good, with only a log line; and a loader or native-module failure (a
better-sqlite3 ABI mismatch after a Node.js upgrade) ended with a non-zero
status and was still recorded as a failed migration (an uncertain base),
the class F-R meant to remove.

**The fix.**
- The cause is a closed list (`base_schema::ToolCause`: module, runner,
  Node.js, start, loader), each with code-owned words and the command that
  repairs it ('npm ci' in messaging/whatsapp; `[swarm] whatsapp_node_bin`;
  'git checkout -- messaging/whatsapp/src/migrate_copy.ts'; then 'nucleus
  instance check').
- The module (`migrate_copy.ts`) ends with status 3 for a failed migration
  and 4 when a native module or the runtime does not load
  (`isToolFailure`); the Rust side makes the base uncertain only for status
  3. Any other status or a signal (a loader that crashes before the
  module's handler) is the tool's: `ToolCause::Loader`.
- Each return step records a tool failure in
  `memory/swarm/return-tool.json` (the cause and its first time; another
  cause starts its own time) and clears it when a step gets past it
  (`base_schema::note_step`). After `TOOL_BOUND` (15 minutes) the needs-you
  list has **one** line (`Pending::ReturnTool`, source "return tool"):
  "this node's return has waited N min: <cause>; it stays returning and may
  not be primary → <repair>". Unlike the other swarm lines (whose problems
  have their own notices), the daily message carries it
  (`needs_you::RETURN_TOOL_ROUTE`). It goes when a step succeeds.
- The swarm's start check (the reporter's start) and `nucleus instance
  check` name the missing piece and its repair before any return needs it
  (`base_schema::tool_check`: the module, the runner, Node.js).

**From where the module runs, and why that is the bot's own trust.** The
step runs `<node> --import <ws>/messaging/whatsapp/node_modules/tsx/dist/loader.mjs
<ws>/messaging/whatsapp/src/migrate_copy.ts <db> <private copy>` from the
package folder, as the workspace user, with that user's environment. That
is exactly how the bot runs (`npm start` = tsx over `src/`, from the
working tree, with the same `node_modules` and the same Node.js, recorded
by the bot in `memory/swarm/whatsapp-node-path` or set by
`[swarm] whatsapp_node_bin`): whatever can change those files can already
change the bot, which runs with the same user and more (its device
credentials). The arguments are a fixed database name and a path the
module refuses unless it is in `memory/swarm/return-base/schema/`; nothing
from the copied database reaches argv or a shell. The one difference from
the bot is version skew: a generation's Rust binary runs the working
tree's TypeScript, not a copy pinned to the generation, and a change there
takes effect at the next return without a bot restart. That is the same
skew the bot itself has against an installed generation (it runs from the
working tree too); pinning both to the generation is a change of how the
bot is installed, not of this step, and is not made here.

Tests: `swarm::base_schema::m3_tests::m3_a_stuck_return_gets_one_line_after_the_bound`
(the start check, the bound, one line with the repair, the first time
kept, a new cause, cleared by a step),
`m3_a_loader_failure_is_the_tools_not_the_migrations` (statuses 1 and 4
are the tool's, 3 a failed migration), TypeScript
`migrate_copy.test.ts` (`isToolFailure`).

### Same de-duplication key, same row; "apply update" checks unique keys (F-O, L7)

- A returning node's insert whose de-duplication key the primary already
  holds (`changes::DEDUP_KEYS`, a closed list: `whatsapp.db`
  `outbound_queue (dedup_key)`, `work.db` `events (source, external_id)`;
  every part set) is the same row: `changes::serve` answers "already"
  before any rule or the agent, the primary's row is kept, and nothing is
  held for the agent or the operator. Test:
  `swarm::s11_tests::f_o_a_row_whose_dedup_key_the_primary_holds_is_decided_by_code`.
- L7: "apply update" is offered only when the updated row would not take a
  unique key that another row of the primary holds (the row being updated
  may keep its own; `agent::unique_taken_except`). Test: the F-O agent test
  (onto another row's `dedup_key`: not offered; its own or a free one:
  offered).
- Left: for a unique key that is not a de-duplication key (a name, `(month,
  profile)`), the list offers keep-primary (and apply-update where it
  fits) without saying why "insert as new" is missing. Saying it needs a new
  field in the record's options on the wire to the dashboard; the options
  offered are correct, only the explanation is missing.

### The broker's check skips only rows it names (nit-1)

`instance::broker_side` turned every path row outside `BROKER_ROWS` to ok.
It now skips only the rows on `BROKER_UNCHECKED_ROWS` (the WhatsApp
settings, the test device's auth, Tier-2 memory, the vault, backup
staging, Claude's config, shared folders, the broker socket and the two
swarm rows the full check adds); any other row, a new one included, is
evaluated for the broker too. Outward actions stay "not checked" (the
broker performs none). Test: the F-F test (a new failing row stays failing
under `broker_side`; every row the check makes is on one of the lists).

### A replaced daemon binary is reported, and the receiver's test drives the daemon's own path (L6, F-P)

- L6: the node daemon's health (`GET /v1/health`) is not ok while its own
  binary was replaced or removed since it started, with the cause as its
  problem ("… was replaced since this process started; … restart the job"),
  not only a log line written once (`receive::replaced_binary`). A replaced
  daemon runs the old build while its receivers start the new one, so the
  primary then places nothing there until the restart that
  `install-node-binary.sh` asks for. Left: the writable-install check of
  `[nodes] allow_writable_install` still looks at the daemon's file at its
  start only (that setting has no protection either way), and `swarm
  status` (its own process) does not ask the daemon.
- The F-P test now starts the daemon's own `ProcessReceiver` with its own
  binary reading "<path> (deleted)" (`ProcessReceiver { own_exe }`, the
  kernel's path in production): the receiver is started from the installed
  file with the receive arguments. Putting `current_exe()` back in `start`
  fails it. Test:
  `swarm::receive::f_p_tests::f_p_the_daemons_receiver_starts_the_installed_file`.

### The four tests that passed with their bug present

Each now fails without its fix; checked by disabling the fix in a scratch
worktree and running the test (results in "Tests of the review round").
- 269442d (F-C): the H1 test installs a replica through `swarm receive`
  and promotes the node, then reads the modes and group of `tasks.db`,
  `-wal` and `-shm`. The script's own part (`chgrp`, `g+s`) runs only as
  root; its test stays the plan lines, which fail without them.
- dc1aa93 (F-L): the job's generated command is run with a supervisor
  that runs 30 s (see M2 above).
- adfbbb4 (F-Q): the store's rows (a pending one-shot reminder, a pending
  channel row) go through `ChangeApplier::apply`, by the table's rule
  (`apply_reminder`, `apply_with`) and as an exact decision.
- 78dbdee (F-P): the daemon's `ProcessReceiver::start` with a replaced own
  path (see L6 above).

### Low items and nits: where each went

L1, L2, L3, nit-2 and the clone term with M1 (L2 is gone with the
notices); L4 intended, in the F-B section; L5 with H1; L6 and F-P above;
L7 with F-O; L8 with M2; nit-1 above. Left, each with its reason above: the
reason "insert as new" is missing is not shown for unique keys that are not
de-duplication keys (a new wire field); the job's exit status for a
supervisor that fails at start, and stopping a running supervisor from the
restore gate (M2); `swarm status` asking the daemon about a replaced binary
(L6).

### Tests of the review round

Each finding's test was run with its fix disabled in a scratch worktree
and failed: H1 (the install alone, and the promotion alone), M1 (counting
an answer from first sight instead of the nonce's issue: the attack test
and the normal-case test), M2 (the beat written for any holder), M3 (any
non-zero status taken as a failed migration), F-O dedup (the rule off),
F-Q (a literal list back at both call sites), F-P (`current_exe()` back in
`start`), dc1aa93 (the job supervising in its own process: the job waited
for the supervisor).

Complete Rust suite at the round's last code commit (`cargo test
--workspace --no-fail-fast -- --test-threads=6`, nice 19, six jobs,
incremental off): 2869 passed, 0 failed, 29 ignored. TypeScript
(`messaging/whatsapp`, `npm test`): 408 tests, 402 passed, 0 failed, 6
skipped; `tsc --noEmit` clean. The shell suites of `tools/tests` pass with
the built binary (the wrapper suite skips without zsh).
`tools/check-secrets.sh` on the diff against `2251419` is clean.

## After the acceptance on the final build

Findings of the acceptance on ed95c13 (the clean return experiment and
the live move on the test instances), fixed one commit each.

### The return notice goes only when the return waits for the operator (finding 1)

**The defect.** "<node> is still waiting to finish its return" went out
`return_notice_after` after a return began, whatever it waited on. In the
acceptance's second direction it went out 5 minutes into a return that
waited only on the code's own 10-minute retry of a record the primary
refused: nothing needed the operator.

**The fix** (`swarm::notices::problems`, `return_waits`). The sender (the
primary, the only node with a permit to send) reads its own held records
of the open return (`returns` by node and the term the return began in,
taken from the reported return id `<term>-<time>`):
- **waits for the operator**: a record in state `operator` held longer than
  `return_notice_after` (from its `at_wall`). One notice, key
  `swarm:blocked:<node>:<id>` as before, text `[swarm.texts] blocked` with
  `{count}`: "<node>'s return waits for N decision(s) of yours ('nucleus
  swarm return list' shows them). <dashboard link>";
- **waits for the code or the other node** (no operator record): no notice
  until `[swarm] return_stall_notice_after` (new, default 6 h) from the
  return's start; then one notice, key `swarm:return-stalled:<node>:<id>`,
  text `[swarm.texts] stalled` with `{bound}` and `{cause}` from a closed
  list (`StallCause`): `Code` (the primary still holds pending, in-run or
  decided records) or `OtherNode` (nothing held here: the returning node's
  comparison, sends and retries of refused records).
The needs-you line (`notices::pending`, now async) and the dashboard's
problem list use the same computation. On a worker the map is empty, so it
shows a return only after the stall bound. An operator's own `nucleus.toml`
that still has the old `blocked` text keeps it (the text has no `{count}`);
the example has the new one.

Tests: `swarm::notices::return_notice_tests::a1_the_return_notice_goes_only_when_the_operator_is_waited_for`
(code retry and other node: nothing before the bound, one notice naming the
cause after it; operator records younger than the notice time: nothing;
older: one notice with the count and the command), `a1_the_waits_are_read_from_the_primarys_held_records`.
With the old condition (the return's age) put back the first test fails.
The tests that sent a return notice through `step` now hold a record for
the operator in the store first.

### A clone that keeps failing is one line and one notice (finding 2)

**The defect.** On the test primary every clone round to the worker
failed for 36 minutes (192 rounds; its signer broker was of an older build
and issued no report nonce, so it refused every primary-only request). The
sender only logged each failure; the check window of the generation
installed meanwhile accepted it, and nothing told the operator.

**The fix** (`swarm::clone_health`). After every cycle the sender records
per peer the first failure since that peer's last confirmed clone, the
last error's class and the number of failing rounds
(`memory/swarm/clone-health.json`); a confirmed clone (`Outcome::Sent`)
to the peer clears it, a round with only unchanged databases keeps it. A
primary whose clone tool cannot be used records a failure for every peer;
a node that is no longer primary (or has `[swarm]` off) clears the file. The
class is a closed list read from the error text (`FailClass`: signer
issued no report nonce, signer unreachable, signer refused, peer refused,
peer unreachable, timed out, not confirmed by a receipt, local), each with
code-owned words; the repair command where the code knows it: for "the
signer broker issued no report nonce" `./tools/deploy/setup-signer-user.sh
--apply` (and restart the broker). After `[swarm] clone_failing_after`
(new, default 10 minutes) `notices::clone_problems` makes it one problem
per peer and episode, key `swarm:clone-failing:<peer>:<first failure>`:
one needs-you line (through `notices::pending`) and one notice through
the queue's unique key (`[swarm.texts] clone_failing`, naming the peer, the
bound, the cause and the repair). The notice kind `clone-failing` is the
node's own: it is not reported to the decider as a sent notice.

**Clone health is not a check of a generation's window, also not on a
primary.** The window decides whether to keep the build just installed on
this node, and a failed check rolls it back (stopping and starting the
writer jobs). A clone failure is mostly not this node's build: the peer
down or of another build, its daemon, or the signer broker (a separate
install step). Rolling the primary back would not repair any of these, and
would interrupt the service for a cause it does not have (the operator's
rule: the service never stops for this). A worker that is down during the
primary's window would roll back a good build. A defect of the new build's
own clone sender is caught by the same line: it fails continuously and is
named within ten minutes, window or not.

Tests: `swarm::clone_health::tests::f2_the_classes_are_read_from_the_error_text`,
`f2_a_failure_keeps_its_first_time_until_a_confirmed_clone`,
`swarm::notices::clone_failing_tests::f2_a_clone_failing_past_the_bound_is_one_line_and_one_notice`
(not before the bound; after it one line and, over three steps, one queued
notice with the peer, the class and the repair; cleared by a confirmed
clone). With the sender's record made a no-op the notice test fails.

### The install's refusal names this node's old supervisor unit (finding 3)

On the test primary the first install of ed95c13 was refused with "…
Upgrade the worker first, or pass --move-role". The cause was the primary's
own generations-supervisor unit, still of an older build (it ran the window
supervisor in its own process); the worker was already upgraded.
`install::primary_decision` now takes what the installed job is
(`SupervisorUnit`: background, own process, unread). When the job was read
and runs the supervisor in its own process, the refusal says so: "this
node's generations-supervisor unit is from an older build … Reinstall this
node's units with './tools/systemd/install.sh generations-supervisor'
(`./tools/launchd/install.sh generations-supervisor` on macOS), then run the
install again", with "--move-role" offered only when another node may take
the role. The earlier text ("Upgrade the worker first …") stays for the case
where the unit cannot be read. Behaviour is unchanged: the same cases are
refused or go on. Test: `flow_it::f3_the_refusal_names_this_nodes_old_supervisor_unit`
(fails with the earlier text).

### A decider restart's wait has its own name (finding 4)

**The record.** After the decider was replaced, its journal and history
read "term 17 names nobody (Withdrawn)" and three seconds later "term 17
names homelab-test (Reinstated)". This is the design (`decider::rule`: after
a start `seen` is empty, the other node's report came first, the stored
primary counted as not working, the start hold blocked the switch and the
answer named nobody to the other node); the stored primary was never told
nobody and its permit never lapsed. The name was wrong, not the behaviour.

**The fix.** A withdrawal the rule records within the start hold while the
stored primary has not reported to this process yet
(`rule::is_restart_wait`, with the hold computed by the same
`rule::restart_hold` as the decision) is recorded with `restart: true` on
its history entry, and the reinstatement right after it too.
`HistoryEntry::label()` names them "restart: waiting for the stored
primary's report" and "restart: the stored primary reported"; the journal
line (`decider: term N names nobody (restart: waiting for the stored
primary's report)`), the stored and answered history, the dashboard's
history and `nucleus swarm status` (new line "decider's last change: term N
<label> (… ago)") use it. The wire keeps `change: withdrawn` / `reinstated`
and adds the field only when true (`skip_serializing_if`), so an older node
(whose `HistoryEntry` ignores unknown fields) still reads every answer, and
an older decider reads the state file. The decision is unchanged.

Tests: `decider::server::tests::f4_a_restarts_wait_for_the_stored_primary_is_recorded_under_its_own_name`
(the same answers as before; both entries marked and named, in the answer
and the state file; a later real withdrawal keeps its name; the field is
absent when false), `swarm::tests::f4_the_status_names_a_restarts_wait_by_its_own_name`.
With the mark forced off the decider test fails.

### The supervisor job fails when the supervisor does not start (finding 5)

Left in M2: the generations-supervisor job started the window supervisor in
the background and exited 0 at once, also when that start failed. The job
(`tools/jobs.toml`, the templates regenerated) now waits one second for the
background process: still running, or ended with 0 (no window; another
supervisor runs and its mark is fresh), the job exits 0 as before; ended with
another status (a binary the system cannot start, 126/127, or the
supervisor's own error at once), the job exits with that status and one line
"generations-supervisor: the window supervisor <path> did not start or ended
at once with status N; no supervisor runs, so no progress mark is written and
the jobs beat goes stale". The service manager records the failed run.

The beat goes stale, checked: with no supervisor running nobody holds the
lock and nobody writes `memory/generations-supervisor.progress`; the job's
own `supervise` run is the one that failed, so nothing writes
`memory/swarm/beats/generations`, and the self-check reads "jobs not
running" once the beat is older than `[swarm] jobs_within` (the M2 test
covers a holder without a mark; this test checks that neither file is
written after the failed start).

Test: `deploy::units::tests::f5_the_supervisor_job_exits_non_zero_when_the_supervisor_fails_to_start`
(the generated command with a binary that cannot start, one that fails at
once with status 3, and one that exits 0); with the earlier command it
fails. The units take effect on a node when reinstalled.

### The decision list says why "insert as new" is not offered (finding 6)

Left by the review round (F-O, L7): for a row that would take a unique key
this node's rows already hold, the list offered keep-primary (and
apply-update where it fits) without saying why "insert as new" was missing.
`agent::options_explained` returns the options and, when a unique key
withholds "insert as new" (a free key that would take a held unique key, or
a taken integer key whose renumbered row would), one code-owned line
(`agent::insert_withheld_text`): "'insert as new' is not offered: this node
already holds a row of <table> with the same <columns> (a unique key), so
the insert would fail". Only the table's and the index's column names from
the schema are named, never a value; the line is dropped when "insert as
new" is offered after all. `agent::options` keeps its signature (the agent's
paths). The wire gets `OpenRecord.insert_withheld` (`string | null`, the
generated type regenerated with `npm run generate:api`); `nucleus swarm
return list` prints it under the options, the dashboard's return board as
one line under the buttons, as literal text. An object record (whole-object
plans) has no such line.

Tests: `swarm::agent::f6_the_list_says_why_insert_as_new_is_not_offered`
(a free id with a taken dedup key, a taken id with a taken dedup key, a free
key: no line; fails with the line suppressed), the dashboard's
`SwarmReturnsPage.test.tsx` "the board says in one code-owned line why
insert-as-new is not offered".

### Returns this build cannot complete are listed with a command that closes them (finding 7)

**The case.** The test instances hold returns opened by builds before the
fixes, still open with records in operator state (B: terms 6 and 12; A:
B's term 11). Nothing of this build can complete them.

**Which of the two was done, and why.** The code has **no** automatic
fallback for "no base" (the primary's copy stays, the returning node's
differing rows set aside, one notice): a record without a certain base
(`no_base`) goes to the agent or the operator, and design v2's Ruling 1 §1.4
is not implemented. So the smaller correct choice is the second: list such a
return with the operator's command that closes it that way, not an automatic
close at start.

**Which returns** (`swarm::agent::stale`, a closed list `Cause`), among the
open returns of this node's board with a record not applied:
- `Unreadable`: a held record this build cannot read (an older record
  format; `ChangeRecord` refuses unknown fields);
- `NoTerm`: opened by a build before returns were keyed by their term; this
  build's completion is keyed by node and term;
- `Superseded`: the returning node's report in the stored answer shows a
  later term and no return of this term in progress (no return, or another
  term): it finished or left this return, so the completion that closes it
  never comes.

**Where it is said.** `waiting_returns` adds one line to the return's
problems, so `nucleus swarm return list` prints it ("return <id> from <node>
cannot complete with this build: <cause>. Close it with 'nucleus swarm
return close-stale <id>' …") and the return's one needs-you line carries it.
`open_records` skips a record it cannot read instead of failing the whole
list (and the dashboard's board).

**The command** `nucleus swarm return close-stale <id>` (the operator's own
terminal, as `decide`; refused for a return this build can complete):
- this node's rows stay as they are: nothing of the return is applied;
- every record still held is written whole to a dated file
  `memory/swarm/stale-returns/return-<id>-<UTC time>.json` (mode 0600, never
  pruned, unlike `memory/swarm/returned/`), with the node, term and cause;
- the records are recorded as decided keep-primary by the operator, the
  return is closed (and no longer on the board), and with a term its end is
  published in the shared databases as a completed return's is, so the other
  nodes close it at their next projection;
- no notice: the operator ran it; the command prints the file.

Tests: `swarm::agent::stale::tests::f7_a_return_this_build_cannot_complete_is_listed_and_closed_by_the_operators_command`
(no term, unreadable, a current return not listed; close: refused for the
current one, the file with the record whole, keep-primary, closed),
`f7_a_return_its_node_has_left_is_listed` (still in it: not listed; no
return or a later one: superseded; an unreadable record no longer fails the
list, and the return's line names the command). With the list's old
`serde_json::from_str(..)?` back the second test fails.

### `swarm status` says when the node daemon's file was replaced (finding 8)

Left in L6: the daemon's health route says it is not ok while its own
binary was replaced since it started, but `swarm status` (its own process)
did not ask. That route takes a signed request that is checked against the
peer's identity, which a node's CLI cannot make to its own daemon; so the
daemon now publishes what the question needs. At start it writes
`memory/node/daemon-start.json` (0600): its pid, its installed binary (the
path with " (deleted)" stripped, as `child_exe`) and that file's device and
inode. `receive::daemon_replaced` reads it: when that process still runs
(and, where `/proc` says what it runs, runs that file) and the path now has
another inode, or no file, `nucleus swarm status` prints one line: "node
daemon: its installed binary <path> was replaced since it started (pid N);
it runs the old build: restart the node job". Nothing is printed when the
file is unchanged, when the daemon no longer runs, or when a daemon of an
older build wrote no record (it starts writing one after its next restart
on this build).

Tests: `swarm::receive::f8_tests::f8_the_status_names_a_daemon_whose_installed_file_was_replaced`
(a daemon started from a copied binary: unchanged, replaced by a rename as
`install-node-binary.sh` does, removed, gone, no record),
`swarm::tests::f8_the_status_says_when_the_node_daemons_file_was_replaced`
(one line in the status text; fails with the line left out).

### Tests of the round after the acceptance

Each finding's test was run with its fix disabled and failed (finding 1: the
return's age as the condition; 2: the sender's record a no-op; 3: the
early refusal off; 4: the restart mark forced off; 5: the earlier job
command; 6: the line suppressed; 7: the list's parse error back; 8: the
status line left out).

Complete Rust suite at the round's last code commit (`cargo test
--workspace --no-fail-fast -- --test-threads=6`, nice 19, six jobs,
incremental off): 2883 passed, 0 failed, 29 ignored (one helper left unused
by finding 6 was removed after it; the agent tests pass again). TypeScript
(`messaging/whatsapp`, `npm test`): 408 tests, 402 passed, 0 failed, 6
skipped; `tsc --noEmit` clean. Dashboard web (`vitest run`): 314 passed;
`tsc --noEmit` clean; `npm run check:api` clean. The shell suites of
`tools/tests` pass with the built binary (the wrapper suite skips without
zsh). `tools/check-secrets.sh` on the diff against `ed95c13` is clean.
