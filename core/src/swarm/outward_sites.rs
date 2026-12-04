//! Package S3's invariant (assumption A5: every outward path takes the
//! permit): every place in the Rust code that opens a network connection,
//! starts a program, or posts through a client is listed here with its
//! class, and the test fails for a site that is not listed (a new HTTP
//! client, a new program start, a new post) until it is listed with its
//! gate or its reason. The TypeScript half is
//! `messaging/whatsapp/src/outward_sites.test.ts`.
//!
//! Scanned: the production code (test modules at the end of a file and
//! `tests` files are not) of every crate. Forms: `reqwest::Client::new(`,
//! `reqwest::Client::builder(`, `reqwest::get(`, `TcpStream::connect(`,
//! `UdpSocket::bind(`, `UnixStream::connect(`, every `Command::new(…)` by its
//! program, the Discord client's posts (`.send_message(`, `.say(`,
//! `.create_response(`, `.create_followup(`, `set_global_commands(`,
//! `broadcast_typing(`, `start_typing(`), the Discord gateway client
//! (`Client::builder(&`), and tmux's `"new-window"` (a session's start).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Why a site is what it is (the texts are for the reader of the table).
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum Class {
    /// Takes a permit immediately before the act: `gate` must appear in the
    /// file, and `limit` (the act's time limit taken from the permit or the
    /// constant it asked for) too.
    Gated { gate: &'static str, limit: &'static str },
    /// A read that sends no state: a permit with maximum 0 (`gate` in the
    /// file); it keeps its own time limit.
    Read { gate: &'static str, reads: &'static str },
    /// Not gated, for a reason of the closed list: (a) the reporter's and
    /// the promise protocol's own messages; (b) a session that Nucleus
    /// starts on a worker for the primary; (c) per-machine actions ruled
    /// not gated (backup, D-S3.2); (d) reads of local tailnet peers for
    /// health; (e) a request to the primary, which acts on receipt under its
    /// own permit (the sender holds none and changes nothing outside its
    /// machine).
    Reason(&'static str),
    /// Receiving (package S9's matter).
    S9(&'static str),
    /// Not an outward site: a program or connection that stays on this
    /// machine (a listed exception with its reason, Q4 iii).
    Local(&'static str),
    /// Section 2.9: only the separate decider sends no-primary Web Push.
    DeciderAuthority,
}

pub struct Site {
    pub file: &'static str,
    pub key: &'static str,
    pub count: usize,
    pub class: Class,
}

const fn s(file: &'static str, key: &'static str, count: usize, class: Class) -> Site {
    Site { file, key, count, class }
}

use Class::*;

const TMUX: Class = Local("tmux: the terminal multiplexer on this machine (windows, keys, screens)");
const PS: Class = Local("ps/lsof: reads this machine's process table");
const LOCAL_GIT: Class = Local("git without a network subcommand on a local repository");
const SERVICE_CTL: Class = Local("launchd/systemd control of this machine's own jobs");
const OWN_BINARY: Class = Local("this Nucleus binary as a subprocess; its own outward acts are gated at their own sites");

/// Every site, with its class. Keep the order of the scan (file, key).
pub const SITES: &[Site] = &[
    s("core/src/swarm/notices.rs", "Command::new(&program)", 1, Local("bounded status read from this machine's tailnet program; no network act")),
    s("core/src/swarm/push.rs", "reqwest::Client::builder(", 1, Gated { gate: "super::gate::act(", limit: "timeout(permit.max())" }),
    s("decider/src/push.rs", "reqwest::Client::builder(", 1, DeciderAuthority),
    s("core/src/swarm/supervisor_check.rs", "Command::new(sup)", 1, Local("F-S: the installed window supervisor's own read-only `generations status`, bounded in time; it loads the settings and prints; no network act")),
    s("core/src/swarm/base_schema.rs", "Command::new(node)", 1, Local("the fixed local schema-only WhatsApp module runs owning database constructors on private snapshots; no transport, session or outward act")),
    s("core/src/swarm/whatsapp.rs", "Command::new(\"node\")", 1, Local("the fixed local pairing module; its device locks and socket factory require the primary send gate, or swarm off")),
    // S3 fix round, S3-08: sites the earlier scan did not reach.
    s("chores/reminders/src/lib.rs", "Command::new(\"sh\")", 1, Gated { gate: "command_permit(", limit: "output_with_containment(" }),
    s("core/src/swarm/receive.rs", "Command::new(exe)", 1, Local("the clone receiver starts this binary's `swarm receive` (S5); the sender holds the transfer's permit")),
    s("news/fetcher/src/feed.rs", "reqwest::Client::builder(", 1, Local("the feeds' HTTP client; each GET takes a read permit in news/fetcher/src/lib.rs (GATED_CALLS)")),
    s("news/fetcher/src/lib.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("tools/hooks/delete-guard/src/approval.rs", "Command::new(&link.program)", 1, Local("the delete guard runs this binary's approval request on this machine")),
    s("tools/hooks/delete-guard/src/policy.rs", "Command::new(&link.program)", 1, Local("the delete guard identifies its caller in the local process tree")),
    s("tools/hooks/delete-guard/src/docker.rs", "UnixStream::connect(", 1, Local("the local Docker socket: lists this machine's containers")),
    s("tools/hooks/delete-guard/src/gitro.rs", "Command::new(&bin)", 1, LOCAL_GIT),
    s("tools/swarm-test/fault-proxy/src/lib.rs", "TcpStream::connect(", 1, Local("the test fault proxy's upstream on loopback (a test tool)")),
    s("chores/backup/src/guard.rs", "Command::new(\"/usr/sbin/diskutil\")", 1, Local("reads the UUID of a local macOS backup volume")),
    s("chores/backup/src/guard.rs", "Command::new(\"/usr/bin/plutil\")", 1, Local("extracts the UUID from diskutil's local property list")),
    s("chores/backup/src/guard.rs", "Command::new(\"/bin/sh\")", 1, Reason("(c) the backup's guard on this machine (D-S3.2)")),
    s("chores/backup/src/guard.rs", "Command::new(\"ssh\")", 1, Reason("(c) the backup reaches this machine's own repository (D-S3.2)")),
    s("chores/backup/src/offsite.rs", "Command::new(\"ssh\")", 1, Reason("(c) the off-site copy of this machine's backup (D-S3.2)")),
    s("chores/backup/src/offsite.rs", "Command::new(&self.cfg.restic_bin)", 1, Reason("(c) restic for the off-site copy (D-S3.2)")),
    s("chores/backup/src/offsite/s3.rs", "reqwest::Client::builder(", 1, Reason("(c) the off-site copy's object store (D-S3.2)")),
    s("chores/backup/src/restic.rs", "Command::new(&self.bin)", 1, Reason("(c) restic, this machine's backup (D-S3.2)")),
    s("chores/distiller/src/lib.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("chores/generations/src/checkpoint.rs", "Command::new(\"/usr/bin/rsync\")", 1, Local("copies local workspace checkpoint paths")),
    s("chores/generations/src/checkpoint.rs", "Command::new(\"/usr/sbin/lsof\")", 1, PS),
    s("chores/generations/src/checkpoint.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("chores/generations/src/deps.rs", "Command::new(\"ps\")", 1, PS),
    s("chores/generations/src/deps.rs", "Command::new(&bin)", 1, OWN_BINARY),
    s("chores/generations/src/deps.rs", "Command::new(bin)", 1, OWN_BINARY),
    s("chores/generations/src/deps.rs", "Command::new(program)", 1, Local("the update window's configured checks of this machine's install")),
    s("chores/generations/src/deps/macos.rs", "Command::new(\"codesign\")", 4, Local("code signing of this machine's binaries")),
    s("chores/generations/src/deps/macos.rs", "Command::new(\"/usr/bin/python3\")", 1, Local("compares local launchd definitions")),
    s("chores/generations/src/deps/macos.rs", "Command::new(\"launchctl\")", 7, SERVICE_CTL),
    s("chores/generations/src/deps/macos.rs", "Command::new(\"plutil\")", 1, Local("reads a property list on this machine")),
    s("chores/generations/src/deps/systemd.rs", "Command::new(&self.systemctl)", 1, SERVICE_CTL),
    s("chores/skill-gap-learner/src/lib.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("core/src/agent_msg.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("core/src/agents/private_git.rs", "Command::new(&pin.path)", 2, LOCAL_GIT),
    s("core/src/agents/repo_key.rs", "Command::new(&pin.path)", 1, LOCAL_GIT),
    s("core/src/agents/trust.rs", "Command::new(\"git\")", 1, LOCAL_GIT),
    s("core/src/approvals/remote.rs", "UnixStream::connect(", 1, Local("the approvals socket on this machine")),
    s("core/src/approvals/resolve.rs", "Command::new(\"git\")", 1, LOCAL_GIT),
    s("core/src/approvals/route.rs", "Command::new(\"tmux\")", 2, TMUX),
    s("core/src/approvals/shell.rs", "\"new-window\"", 1, Local("a word in the shell parser's list, not a start")),
    s("core/src/broker/chrome/cdp.rs", ".send_message(", 2, Local("the broker's DevTools pipe to its own browser process")),
    s("core/src/broker/chrome/mod.rs", "Command::new(&self.executable)", 1, Local("the login broker's browser; every request to the broker is gated in the workspace-side client (Q4 i)")),
    s("core/src/broker/chrome/proxy.rs", "TcpStream::connect(", 1, Local("the broker browser's egress proxy; requests to the broker are gated in the workspace-side client (Q4 i)")),
    s("core/src/broker/client.rs", "UnixStream::connect(", 2, Local("the broker's socket on this machine; the login requests through it take their permit in cmd::broker::gated_request")),
    s("core/src/broker/vaultwarden/mod.rs", "reqwest::Client::builder(", 1, Local("the broker's credential store: reached only through broker requests, gated in the workspace-side client (Q4 i), or the operator's unlock (D-S3.1)")),
    s("core/src/claude_session.rs", "\"new-window\"", 1, Gated { gate: "session_permit(opts, crate::swarm::gate::ActionKind::SessionStart", limit: "tokio::time::timeout(SESSION_START_MAX" }),
    s("core/src/claude_session.rs", "Command::new(\"tmux\")", 30, TMUX),
    s("core/src/claude_session.rs", "Command::new(claude_bin())", 1, Local("`claude --version`, which reaches nothing")),
    s("core/src/claude_session.rs", "Command::new(&path)", 1, Local("the resolved Claude Code executable reports its version locally")),
    s("core/src/credential_scan/redact.rs", "Command::new(\"lsof\")", 1, PS),
    s("core/src/credential_scan/redact.rs", "Command::new(\"ps\")", 1, PS),
    s("core/src/credential_scan/redact.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("core/src/credential_scan/scan.rs", "Command::new(\"git\")", 1, LOCAL_GIT),
    s("core/src/discord_sdk.rs", "reqwest::Client::new(", 1, Gated { gate: "ActionKind::DiscordSend", limit: ".timeout(permit.max())" }),
    s(concat!("core/src/home", "/calendar.rs"), r#"Command::new("/usr/bin/plutil")"#, 1, Local("reads the calendar helper's app bundle property list")),
    s(concat!("core/src/home", "/calendar.rs"), "Command::new(program(&app).await?)", 1, Local("reads calendar events from EventKit with the configured local helper")),
    s(concat!("core/src/home", "/mod.rs"), "Command::new(runtime)", 1, Local("runs the configured study reader on the local study state")),
    s(concat!("core/src/home", "/vault.rs"), r#"Command::new("/usr/bin/git")"#, 1, LOCAL_GIT),
    s("core/src/models/check.rs", "reqwest::Client::builder(", 1, Read { gate: "gate::act(ws, &crate::swarm::gate::Action::read())", reads: "a provider's public model list page (GET)" }),
    s("core/src/node/capabilities.rs", "Command::new(\"vm_stat\")", 1, Local("reads this machine's memory statistics")),
    s("core/src/node/client.rs", "reqwest::Client::builder(", 1, Gated { gate: "ActionKind::NodeCall, max: Duration::ZERO", limit: "UNGATED_ROUTES" }),
    s("core/src/node/identity.rs", "Command::new(&self.bin)", 1, Reason("(d) `tailscale whois`: a read of the local tailnet")),
    s("core/src/node/identity.rs", "UnixStream::connect(", 1, Reason("(d) the tailnet daemon's local socket: a read of the local tailnet")),
    s("core/src/node/server.rs", "Command::new(\"tmux\")", 2, TMUX),
    s("core/src/node/signer.rs", "UnixStream::connect(", 1, Local("the signer broker's socket on this machine")),
    s("core/src/node/signer_caller.rs", "Command::new(&binary)", 1, Local("the macOS signer bootstrap starts its local caller inspector under the workspace account")),
    s("core/src/node/signer_caller.rs", "Command::new(binary)", 1, Local("the macOS signer bootstrap execs the broker under its separate account")),
    s("core/src/node/signer_role.rs", "UnixStream::connect(", 1, Local("the signer broker's socket on this machine: a report's notice (F-B)")),
    s("core/src/ntfy.rs", "reqwest::Client::new(", 1, Gated { gate: "ActionKind::NtfyPublish", limit: ".timeout(permit.max())" }),
    s("core/src/runner/opencode.rs", "Command::new(&wrapper)", 1, Gated {gate:"crate::swarm::gate::act_long(",limit:"SESSION_START_MAX"}),
    s("core/src/runner/codex.rs", "Command::new(&program)", 1, Gated { gate: "session_permit(opts, crate::swarm::gate::ActionKind::SessionStart", limit: "SESSION_START_MAX" }),
    s("core/src/sandbox/command.rs", "Command::new(&prog)", 1, Local("the command sandbox's probe with a fixed probe command")),
    s("core/src/sandbox/doctor.rs", "Command::new(program)", 1, Local("the sandbox doctor's probes on this machine")),
    s("core/src/services/check.rs", "TcpStream::connect(", 1, Read { gate: "gate::permit(ws, &crate::swarm::gate::Action::read())", reads: "a TCP connect to a watched service (no bytes sent); tailnet and loopback targets are reason (d)" }),
    s("core/src/services/check.rs", "reqwest::Client::builder(", 1, Read { gate: "gate::permit(ws, &crate::swarm::gate::Action::read())", reads: "a GET of a watched service; tailnet and loopback targets are reason (d)" }),
    s("core/src/skill_learner/auto_edit.rs", "Command::new(\"bash\")", 1, Local("tools/check-secrets.sh on a text")),
    s("core/src/swarm/forward.rs", "Command::new(&self.exe)", 1, Local("the node daemon starts this binary's `swarm-forwarded` for a forwarded command (S4b); its acts take their own permits")),
    s("core/src/swarm/forward.rs", "Command::new(exe)", 1, OWN_BINARY),
    s("core/src/swarm/report.rs", r#"Command::new("/usr/bin/pmset")"#, 1, Local("reads local Mac power capabilities before a report")),
    s("core/src/swarm/report.rs", "TcpStream::connect(", 1, Reason("(a) the reporter's internet probe, part of its report")),
    s("core/src/swarm/report.rs", "reqwest::Client::builder(", 1, Reason("(a) the reporter's request to the decider")),
    s("core/src/swarm/decider_tls.rs", "reqwest::Client::builder(", 1, Reason("(a) nucleus instance check's GET of the decider's health route, which sends no state")),
    s("core/src/tasks.rs", "Command::new(\"ps\")", 1, PS),
    s("core/src/tasks.rs", "Command::new(\"tmux\")", 2, TMUX),
    s("core/src/tasks.rs", "Command::new(&args[0])", 1, Local("systemd-run --user --scope: the task worker's transient scope in this user's own service manager, which then executes this Nucleus binary (first-run review M3)")),
    s("core/src/tasks.rs", "Command::new(&exe)", 1, OWN_BINARY),
    s("core/src/usage/limits.rs", "Command::new(\"/bin/sh\")", 1, Local("the operator's own status-line command (Q4 iii)")),
    s("core/src/vault/sync/syncthing.rs", "reqwest::Client::builder(", 1, Local("the file-sync tool's API on localhost (Q4 iii)")),
    s("core/src/work/git.rs", "Command::new(&program)", 1, Local("a repository's test command in the command sandbox; what it does inside the sandbox is the sandbox's matter")),
    s("core/src/work/publish.rs", "Command::new(\"bash\")", 1, Local("tools/check-secrets.sh in no-git mode")),
    s("core/src/work/tools.rs", "Command::new(&git.path)", 2, LOCAL_GIT),
    s("core/src/work/tools.rs", "Command::new(&runner)", 1, Local("the pinned PID-namespace launcher for a permitted command")),
    s("core/src/work/tools.rs", "Command::new(&self.path)", 2, Local("Pin::command and Pin::start, the pinned git and gh: their network commands take the permit in work::git (git_command_net, mirror_git_remote) and work::github (GhCli::run), checked in GATED_CALLS")),
    s("messaging/discord/src/lib.rs", ".create_followup(", 1, Gated { gate: "post(&self.workspace_root, cmd.create_followup(", limit: "tokio::time::timeout(permit.max(), f)" }),
    s("messaging/discord/src/lib.rs", ".create_response(", 2, Gated { gate: "post(&self.workspace_root, cmd.create_response(", limit: "tokio::time::timeout(permit.max(), f)" }),
    s("messaging/discord/src/lib.rs", ".say(", 1, Gated { gate: "post(&self.workspace_root, msg.channel_id.say(", limit: "tokio::time::timeout(permit.max(), f)" }),
    s("messaging/discord/src/lib.rs", ".send_message(", 2, Gated { gate: "post(ws, channel.send_message(", limit: "tokio::time::timeout(permit.max(), f)" }),
    s("messaging/discord/src/lib.rs", "Client::builder(&", 1, S9("the Discord gateway connection (receiving)")),
    s("messaging/discord/src/lib.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("messaging/discord/src/lib.rs", "broadcast_typing(", 1, Gated { gate: "post(&self.workspace_root, job.channel_id.broadcast_typing(", limit: "tokio::time::timeout(permit.max(), f)" }),
    s("messaging/discord/src/lib.rs", "reqwest::Client::builder(", 1, Local("the dashboard's API on 127.0.0.1")),
    s("messaging/discord/src/lib.rs", "reqwest::Client::new(", 1, Local("the news fetcher's API on 127.0.0.1")),
    s("messaging/discord/src/lib.rs", "set_global_commands(", 1, Gated { gate: "post(&self.workspace_root, Command::set_global_commands(", limit: "tokio::time::timeout(permit.max(), f)" }),
    s("nucleus-dashboard/api/src/handlers/agents.rs", "Command::new(\"launchctl\")", 1, SERVICE_CTL),
    s("nucleus-dashboard/api/src/handlers/agents.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("nucleus-dashboard/api/src/handlers/dashboard.rs", "Command::new(\"tmux\")", 1, TMUX),
    s("nucleus-dashboard/api/src/handlers/dashboard.rs", "reqwest::Client::builder(", 1, Read { gate: "gate::act(&s.workspace_root, &nucleus_core::swarm::gate::Action::read())", reads: "a GET of the dashboard's own public health route" }),
    s("nucleus-dashboard/api/src/handlers/skills.rs", "Command::new(\"git\")", 1, LOCAL_GIT),
    s("nucleus-dashboard/api/src/handlers/usage.rs", "Command::new(program)", 1, OWN_BINARY),
    s("nucleus-dashboard/api/src/handlers/vault.rs", "Command::new(&exe)", 1, OWN_BINARY),
    s("nucleus-dashboard/api/src/handlers/work.rs", "Command::new(exe)", 1, OWN_BINARY),
];

/// (f) A text-only model review of machine-local files is not an outward
/// act toward the operator or world. Only its forwarded filing has an
/// outside effect; the primary gates that effect. The hook still gates tools.
pub const LOCAL_REVIEW_CALLERS: &[(&str, Class)] = &[
    ("chores/skill-gap-learner/src/lib.rs", Reason("(f) the every-node learner's no-tools transcript sweep")),
    ("core/src/agents/knowledge_review.rs", Reason("(f) the every-node no-tools operator-session knowledge review")),
];

/// Every gated site that is not found by a form (it is a call through a
/// listed site's function), with the file and the text that must be there.
pub const GATED_CALLS: &[(&str, &str)] = &[
    // The git network commands go only through `mirror_git_remote` (the
    // permit and its limit), and `git_command_net` refuses one without.
    ("core/src/work/git.rs", "remote.net_permit(push_key)?"),
    // gh: a read with maximum 0, a write as a long act with its limit.
    ("core/src/work/github.rs", "act_long(&self.gate_root, &Action { kind: ActionKind::GitHubWrite, max: GH_WRITE_MAX }"),
    ("core/src/work/github.rs", "super::tools::output_with_containment(cmd, limit, \"gh\","),
    // A prompt typed into a session (Claude Code and Codex).
    ("core/src/claude_session.rs", "session_permit(&self.opts, crate::swarm::gate::ActionKind::SessionPrompt, Duration::ZERO)"),
    ("core/src/runner/codex.rs", "crate::swarm::gate::act(&self.gate.0, &crate::swarm::gate::Action { kind: crate::swarm::gate::ActionKind::SessionPrompt, max: Duration::ZERO })"),
    ("core/src/runner/opencode.rs", "crate::claude_session::session_permit(&self.opts, crate::swarm::gate::ActionKind::SessionPrompt"),
    // The login broker's requests.
    ("core/src/cmd/broker.rs", "crate::swarm::gate::act(&ws, &crate::swarm::gate::Action { kind: crate::swarm::gate::ActionKind::BrokerRequest, max })"),
    // The daemon's placement routes accept only the named primary.
    ("core/src/node/server.rs", "crate::swarm::gate::accepts_placement(&state.workspace_root, &caller)"),
    // The join of S4–S10: the clone transport, the receiving routes of the
    // primary (a forwarded command, a change record) and the sender.
    ("core/src/cmd/swarm.rs", "gate::permit(&ws, &Action { kind: ActionKind::CloneTransfer, max: limit })"),
    ("core/src/swarm/clone.rs", "gate::permit(&self.0, &Action { kind: ActionKind::CloneTransfer, max })"),
    ("core/src/swarm/forward.rs", "super::gate::permit_for(&action)"),
    ("core/src/swarm/changes.rs", "super::gate::permit_for(&super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max })"),
    // Local transcript-only reviews use the closed exception below.
    ("core/src/claude_session.rs", "opts.local_review.is_some()"),
    // S11's task and the learner's forwarded filing use the same gate.
    ("core/src/swarm/agent.rs", "super::gate::act(ws, &super::gate::Action { kind: super::gate::ActionKind::ReconcileTask"),
    ("core/src/skill_learner/filing.rs", "crate::swarm::gate::control_unit(ws)"),
    // S3-08: the news fetcher's feed reads.
    ("news/fetcher/src/lib.rs", "nucleus_core::swarm::gate::act(workspace_root, &nucleus_core::swarm::gate::Action::read())?;"),
    // S3 fix round, S3-01: the approvals hook takes a permit before every
    // outward tool call of a session Nucleus started (one site).
    ("core/src/approvals/outward.rs", "act_at_max(ws, ActionKind::SessionToolCall)"),
    ("core/src/approvals/hook.rs", "super::outward::authorize(ws)"),
    ("core/src/cmd/approvals.rs", "approvals::outward::authorize(&ws)"),
    ("core/src/cmd/tasks.rs", "task_command_permit(&ws)"),
    ("core/src/agent_msg.rs", "act(&opts.workspace_root, &Action { kind: ActionKind::SessionPrompt, max: SEND_MAX })"),
    ("chores/reminders/src/lib.rs", "schedule_permit(workspace_root)"),
    // S3 fix round, S3-06: the approved reminder commands (a condition, a
    // fallback) are acts with their own limit as maximum, in a process group.
    ("chores/reminders/src/lib.rs", "command_permit(workspace_root, Duration::from_secs(timeout_secs)"),
    ("chores/reminders/src/lib.rs", "nucleus_core::work::tools::output_with_containment(reminder_shell(cmd, workspace_root)"),
];

/// Every route of the node daemon (`node::server`), its client call and its
/// class: the client (`node::client`) takes a permit with maximum 0 before
/// every call but `UNGATED_ROUTES`; the clone stream takes the transfer's
/// permit in the transport; a route whose serving side acts takes its own
/// permit there.
pub const NODE_ROUTES: &[(&str, Class)] = &[
    ("/v1/capabilities", Reason("(d) a read of a tailnet peer's capabilities for placement and health")),
    ("/v1/health", Reason("(d) a read of a tailnet peer's health")),
    ("/v1/sessions", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/submit", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/swarm/return-complete", Reason("(e) a returning node reports installed hashes; the primary records them under its own permit")),
    ("/v1/sessions/{id}/attach", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/ask", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/transcript", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/result", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/delivery", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/owned-result", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/approvals", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/sessions/{id}/approvals/{ask}", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/swarm/promise", Reason("(a) the promise protocol's own request (S2b)")),
    ("/v1/clones", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/clones/{id}/bundle", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/clones/{id}/prepare", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/clones/{id}/collect", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/clones/{id}/run", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/clones/{id}", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    // S5: the transport takes a permit for the transfer's whole limit
    // (`cmd::swarm`, checked in GATED_CALLS); the stream does not use `call`.
    ("/v1/swarm/clone", Gated { gate: "ActionKind::CloneTransfer", limit: "max: limit" }),
    // The sender reads the receiver's signed receipt after the transfer.
    ("/v1/swarm/clone/receipt", Gated { gate: "ActionKind::NodeCall", limit: "Duration::ZERO" }),
    ("/v1/swarm/changes", Reason("(e) a returning node's change record (S10): the primary applies it under its own permit (changes::serve)")),
    ("/v1/swarm/take-over", Reason("(e) a returning node reads the primary's signed promotion hashes; sends no state")),
    ("/v1/swarm/forward", Reason("(e) a worker's forwarded command (S4b): the primary runs it under its own permit (forward::serve)")),
];

/// Whole files that are test modules (declared `#[cfg(test)]` in their
/// parent): not production code.
const TEST_ONLY_FILES: &[&str] = &["core/src/swarm/outward_sites.rs", "core/src/swarm/test_support.rs", "core/src/swarm/permit_cases.rs"];

const FORMS: &[&str] = &[
    "reqwest::Client::new(",
    "reqwest::Client::builder(",
    "reqwest::get(",
    "reqwest::Client::default(",
    "reqwest::ClientBuilder::new(",
    "TcpStream::connect_timeout(",
    "lookup_host(",
    "TcpStream::connect(",
    "UdpSocket::bind(",
    "UnixStream::connect(",
    ".send_message(",
    ".say(",
    ".create_response(",
    ".create_followup(",
    "set_global_commands(",
    "broadcast_typing(",
    "start_typing(",
    "Client::builder(&",
    "\"new-window\"",
];

/// The production text of a Rust file (S3-08: by its parsed structure;
/// every test item blanked, wherever it is).
fn production(text: &str) -> String {
    crate::source_scan::production(text).unwrap_or_else(|e| panic!("a source file does not parse: {e}"))
}

/// (file, key) → count over the production code under `root`.
pub fn scan(root: &Path) -> BTreeMap<(String, String), usize> {
    let mut out = BTreeMap::new();
    for p in crate::source_scan::workspace_sources(root) {
        {
            {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().to_string();
                if TEST_ONLY_FILES.contains(&rel.as_str()) {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                for line in production(&text).lines() {
                    let l = crate::source_scan::code_of(line.trim_start());
                    if l.is_empty() {
                        continue;
                    }
                    for f in FORMS {
                        let n = l.matches(f).count();
                        if n > 0 {
                            *out.entry((rel.clone(), f.to_string())).or_default() += n;
                        }
                    }
                    let mut rest = l;
                    while let Some(i) = rest.find("Command::new(") {
                        let before = &rest[..i];
                        let after = &rest[i + "Command::new(".len()..];
                        let mut depth = 1;
                        let mut end = after.len();
                        for (j, c) in after.char_indices() {
                            match c {
                                '(' => depth += 1,
                                ')' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        end = j + 1;
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if !before.ends_with("Create") {
                            *out.entry((rel.clone(), format!("Command::new({}", &after[..end]))).or_default() += 1;
                        }
                        rest = &after[end.min(after.len())..];
                    }
                }
            }
        }
    }
    out
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect only applications appearing as Rust expressions. Comments,
    /// documentation and strings elsewhere in the file supply no evidence.
    fn application_contains(source: &str, pattern: &str) -> bool {
        use quote::ToTokens;
        use syn::visit::Visit;

        struct Check<'a> { pattern: &'a str, found: bool }
        impl Check<'_> {
            fn consider(&mut self, expression: &impl ToTokens) {
                let text = compact(&expression.to_token_stream().to_string());
                if let Some((callee, _)) = self.pattern.split_once('(') {
                    if let Some((head, _)) = text.split_once('(') {
                        let suffix = head.strip_suffix(callee);
                        self.found |= suffix.is_some_and(|prefix| {
                            (prefix.is_empty() || prefix.ends_with("::"))
                                && text[prefix.len()..].starts_with(self.pattern)
                        });
                    }
                } else {
                    self.found |= text.contains(self.pattern);
                }
            }
        }
        impl<'ast> Visit<'ast> for Check<'_> {
            fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
                self.consider(node);
                syn::visit::visit_expr_call(self, node);
            }
            fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
                self.consider(node);
                syn::visit::visit_expr_method_call(self, node);
            }
        }
        let pattern = compact(pattern.trim_end_matches(['?', ';']));
        let mut check = Check { pattern: &pattern, found: false };
        check.visit_file(&syn::parse_file(source).expect("parsed production source"));
        check.found
    }

    fn compact(text: &str) -> String {
        text.chars().filter(|c| !c.is_whitespace()).collect::<String>().replace(",)", ")").replace(",}", "}")
    }

    #[test]
    fn a_comment_or_a_string_is_not_a_permit_call() {
        let source = r#"fn fixture() { /* gate::act(ws, read()) */ consume("gate::act(ws, read())"); }"#;
        assert!(!application_contains(source, "gate::act(ws, read())"));
        assert!(application_contains("fn fixture() { gate::act(ws, read()) }", "gate::act(ws, read())"));
    }

    /// Assumption A5: no outward site outside the list; every listed site
    /// exists with its count; every gated site has its gate and its limit
    /// in its file, every read its gate.
    #[test]
    fn every_outward_site_is_listed_with_its_gate_or_its_reason() {
        let root = repo_root();
        let found = scan(&root);
        let listed: BTreeMap<(String, String), usize> = SITES.iter().map(|s| ((s.file.to_string(), s.key.to_string()), s.count)).collect();
        let unlisted: Vec<_> = found.iter().filter(|(k, _)| !listed.contains_key(*k)).collect();
        assert!(unlisted.is_empty(), "outward sites not listed in swarm::outward_sites::SITES (list each with its gate or its reason): {unlisted:#?}");
        let changed: Vec<_> = listed.iter().filter(|(k, n)| found.get(*k) != Some(n)).map(|(k, n)| (k, n, found.get(k))).collect();
        assert!(changed.is_empty(), "listed sites whose count changed (listed, found): {changed:#?}");
        for site in SITES {
            let raw = std::fs::read_to_string(root.join(site.file)).unwrap();
            // S3-08: a gate named only in a comment or a test does not count.
            let text = production(&raw);
            match site.class {
                Class::Gated { gate, limit } => {
                    assert!(application_contains(&text, gate), "{}: {} takes no permit (expected {gate:?})", site.file, site.key);
                    assert!(text.contains(limit), "{}: {} has no limit from its permit (expected {limit:?})", site.file, site.key);
                }
                Class::Read { gate, .. } => assert!(application_contains(&text, gate), "{}: the read {} takes no permit", site.file, site.key),
                Class::Reason(r) => assert!(["(a)", "(b)", "(c)", "(d)", "(e)"].iter().any(|p| r.starts_with(p)), "{r}"),
                Class::DeciderAuthority => {
                    assert_eq!(site.file,"decider/src/push.rs","this authority never applies to node code");
                    assert!(text.contains("INSERT OR IGNORE INTO deliveries")&&text.contains("timeout(timeout)"),"the decider claims the outage uniquely and bounds transmission");
                }
                Class::S9(_) | Class::Local(_) => {}
            }
        }
        for (file, text) in GATED_CALLS {
            let t = production(&std::fs::read_to_string(root.join(file)).unwrap());
            assert!(application_contains(&t, text), "{file}: {text:?}");
        }
    }

    /// S3-08: the scan reads every Rust source of every workspace member
    /// (the list is printed with `--nocapture`); none is left out.
    #[test]
    fn every_source_file_is_scanned() {
        let root = repo_root();
        let files = crate::source_scan::workspace_sources(&root);
        let rel: Vec<String> = files.iter().map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().to_string()).collect();
        for must in ["chores/reminders/src/lib.rs", "news/fetcher/src/feed.rs", "tools/hooks/delete-guard/src/main.rs", "decider/src/rule.rs", "nucleus/src/main.rs"] {
            assert!(rel.iter().any(|r| r == must), "{must} is scanned");
        }
        for r in &rel {
            eprintln!("scanned: {r}");
            crate::source_scan::production(&std::fs::read_to_string(root.join(r)).unwrap()).unwrap_or_else(|e| panic!("{r}: {e}"));
        }
        assert!(rel.len() > 300, "{}", rel.len());
    }

    /// The join of S4–S10: every route of the node daemon is in
    /// `NODE_ROUTES` with its class, the client's ungated routes are exactly
    /// the routes listed with a reason, and every gated route's permit is in
    /// the client (or, for the clone stream, the transport).
    #[test]
    fn every_node_route_has_its_class() {
        let root = repo_root();
        let server = std::fs::read_to_string(root.join("core/src/node/server.rs")).unwrap();
        let mut routes: Vec<String> = production(&server)
            .match_indices(".route(\"/v1")
            .map(|(i, _)| production(&server)[i + 8..].split('"').next().unwrap().to_string())
            .collect();
        for (konst, path) in [("crate::swarm::changes::ROUTE", super::super::changes::ROUTE), ("crate::swarm::forward::ROUTE", super::super::forward::ROUTE), ("crate::swarm::changes::TAKE_OVER_ROUTE", super::super::changes::TAKE_OVER_ROUTE), ("crate::swarm::changes::COMPLETE_ROUTE", super::super::changes::COMPLETE_ROUTE)] {
            if production(&server).contains(&format!(".route({konst}")) {
                routes.push(path.to_string());
            }
        }
        routes.sort();
        let mut listed: Vec<String> = NODE_ROUTES.iter().map(|(r, _)| r.to_string()).collect();
        listed.sort();
        assert_eq!(routes, listed, "node routes and NODE_ROUTES");
        let mut reasons: Vec<&str> = NODE_ROUTES.iter().filter(|(_, c)| matches!(c, Class::Reason(_))).map(|(r, _)| *r).collect();
        reasons.sort();
        let mut ungated = crate::node::client::UNGATED_ROUTES.to_vec();
        ungated.sort();
        assert_eq!(reasons, ungated, "the client's ungated routes are the routes listed with a reason");
        let client = std::fs::read_to_string(root.join("core/src/node/client.rs")).unwrap();
        assert!(client.contains("ActionKind::NodeCall, max: Duration::ZERO"), "the client's permit");
        for (r, c) in NODE_ROUTES {
            if let Class::Reason(t) = c {
                assert!(["(a)", "(d)", "(e)"].iter().any(|p| t.starts_with(p)), "{r}: {t}");
            }
        }
    }

    /// Reason (b) is set only by the node daemon, and a permit's deadline
    /// cannot be dropped silently: `placed_by_primary()` is called only in
    /// `node::server`, and no code sets the field to true by hand.
    #[test]
    fn only_the_node_daemon_starts_sessions_without_a_permit() {
        let root = repo_root();
        let found = scan(&root);
        assert!(!found.is_empty());
        let mut callers = Vec::new();
        let mut stack = vec![root.join("core/src"), root.join("chores"), root.join("messaging"), root.join("nucleus-dashboard/api/src")];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                if p.is_dir() {
                    if name != "target" && name != "node_modules" && name != "tests" {
                        stack.push(p);
                    }
                    continue;
                }
                if !name.ends_with(".rs") || name.contains("tests") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let prod = production(&text);
                if prod.contains(".placed_by_primary()") || prod.contains("placed_by_primary: true") {
                    callers.push(p.strip_prefix(&root).unwrap().to_string_lossy().to_string());
                }
            }
        }
        assert_eq!(callers, ["core/src/node/server.rs"]);
    }
}

#[cfg(test)]
mod local_review_invariant {
    #[test]
    fn only_the_listed_local_review_callers_skip_the_permit() {
        let root = super::repo_root();
        let mut found = Vec::new();
        for path in crate::source_scan::workspace_sources(&root) {
            let src = crate::source_scan::production(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for _ in src.match_indices(".local_review(") { found.push(path.strip_prefix(&root).unwrap().to_string_lossy().to_string()); }
            if src.contains("local_machine: true") {
                assert!(path.ends_with("chores/skill-gap-learner/src/lib.rs"), "{} opts into a machine review", path.display());
                assert_eq!(src.matches("local_machine: true").count(), 1);
            }
            if src.contains("local_review: Some(") { panic!("{} constructs a review outside the profile", path.display()); }
            if src.contains("local_review = Some(") { assert!(path.ends_with("core/src/session_profile.rs"), "{} sets the class outside the profile", path.display()); }
        }
        found.sort();
        assert_eq!(found, super::LOCAL_REVIEW_CALLERS.iter().map(|(p, _)| p.to_string()).collect::<Vec<_>>());
    }
}
