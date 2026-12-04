//! Long-lived interactive `claude` sessions driven via tmux.
//!
//! Architecture:
//! - We spawn `claude` (NOT `claude -p`) inside a tmux window. The Max
//!   subscription covers interactive usage; `-p` is moving to API-only.
//! - Every message is typed into the pane as keyboard input in small UTF-8
//!   chunks (`send-keys -H`), so it reaches the model as a typed prompt and
//!   not as `<pasted_content>` (ADR-033).
//! - Responses come out by tailing the session transcript file that
//!   claude writes at `$HOME/.claude/projects/<encoded-cwd>/<session-id>.jsonl`.
//!   No TUI scraping — the transcript is structured JSON, one event per line.
//! - "Done responding" is detected by quiescence: no new transcript lines for
//!   `quiescent_window` after at least one assistant event arrived. Tool
//!   calls and intermediate events are tolerated; we return the *last*
//!   assistant text block seen.
//!
//! The tmux window stays alive across many `ask()` calls — that's the whole
//! point. Closing happens via `Session::close()` or by killing the window
//! externally.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio::process::Command;

use crate::claude::PermissionMode;
use crate::runner::start_screens::{self, Assessment, ScreenAction};
use crate::runner::{AgentRun, Operation, RunnerError, RunnerId, StartError, TurnMark, TurnWait};
pub use crate::runner::Program;

/// The claude binary Session spawns: `NUCLEUS_CLAUDE_BIN` if set (launchd
/// plists set it per Rule 5 — launchd inherits no user PATH), else bare
/// `claude` resolved on PATH.
pub fn claude_bin() -> String {
    std::env::var("NUCLEUS_CLAUDE_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "claude".into())
}

/// The Claude Code runner's fallback model for a session of the workspace
/// at `root` (fable-5 incident 2026-06-13): `[models] claude_code_fallback`
/// in its `nucleus.toml` (ADR-049 C2: the one table names every model).
/// `None`: no fallback retry; the session fails with the original error.
pub fn fallback_model(root: &Path) -> Option<String> {
    crate::models::claude_code_fallback(root)
}

/// True if the pane shows a fatal model-unavailable banner — the session
/// booted but its model can't serve inference, so it would hang at ask
/// time. Markers are Claude Code's own error strings (boot banner + the
/// post-send error). Checked only at spawn (pre-first-ask), so document
/// content can't false-positive.
fn pane_shows_model_error(pane: &str) -> bool {
    pane.contains("is currently unavailable")
        || pane.contains("issue with the selected model")
        || pane.contains("you may not have access to it")
        || pane.contains("not available for your account")
        || pane.contains("not allowed for this account")
}

/// Upper bound on a reply that `classify_infra_reply` will judge. The real
/// banners are one or two sentences; anything longer is a genuine answer
/// that happens to discuss models or API errors, so it must not read as a
/// failure.
const INFRA_ERROR_REPLY_MAX_LEN: usize = 400;

/// How long to wait before re-asking after an API error. 529 Overloaded and
/// the DNS failures clear on their own, but not instantly.
const API_ERROR_RETRY_DELAY: Duration = Duration::from_secs(10);

/// An `ask` reply that is infrastructure failing, not an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InfraError {
    /// The model booted but can't serve inference for this account.
    /// Relaunching on the fallback model fixes it.
    ModelUnavailable,
    /// The API refused or was unreachable (529 Overloaded, ENOTFOUND).
    /// Usually transient — waiting and re-asking fixes it.
    Api,
    /// The CLI's credentials expired. No retry helps; only the operator can.
    NotLoggedIn,
    /// The account hit its Max-subscription usage/session limit. The CLI
    /// prints a one-line "you've hit your … limit · resets …" banner in
    /// place of an answer; only time restores the quota, so an in-fire
    /// retry is pointless. (The heartbeat sweep flooded the operator's
    /// WhatsApp DM with this banner every 30 min, 2026-09-19.)
    UsageLimit,
    /// The session produced a degenerate non-answer — the literal
    /// "No response requested." phantom turn — instead of real content.
    /// Seen when a usage-limited session is respawned and can't run the
    /// prompt at all; the same string is the cursor/quiescence phantom the
    /// venue sessions have hit before. Not a deliverable. (2026-09-19.)
    NoTurn,
}

impl InfraError {
    fn describe(self) -> &'static str {
        match self {
            Self::ModelUnavailable => "the model cannot serve inference",
            Self::Api => "the API is unreachable or overloaded",
            Self::NotLoggedIn => "the claude CLI is not logged in",
            Self::UsageLimit => "the account hit its usage limit",
            Self::NoTurn => "the session produced no real reply",
        }
    }
}

/// True if `reply` is the CLI's one-line usage/session-limit banner rather
/// than an answer. Requires a limit noun AND a banner verb, on a single
/// line: a genuine multi-line report that merely mentions a limit keeps its
/// newlines and won't match, so it still delivers.
fn is_usage_limit_banner(reply: &str) -> bool {
    if reply.contains('\n') {
        return false;
    }
    let lc = reply.to_ascii_lowercase();
    (lc.contains("usage limit") || lc.contains("session limit"))
        && (lc.contains("hit your") || lc.contains("reached") || lc.contains("resets"))
}

/// True if `reply` is the "No response requested." phantom — a session that
/// yielded no genuine assistant turn. Single line, exact modulo trailing
/// punctuation/whitespace so a report quoting the phrase still delivers.
fn is_no_turn_phantom(reply: &str) -> bool {
    if reply.contains('\n') {
        return false;
    }
    reply
        .trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case("no response requested")
}

/// Short description when `reply` is infrastructure failing (a model banner,
/// an API error, the usage-limit banner, the "No response requested."
/// phantom) rather than an answer; `None` for real content. For callers that
/// read a turn's final text from the transcript themselves instead of through
/// [`Session::ask`] (the ADR-033 task worker).
pub fn infra_failure_description(reply: &str) -> Option<&'static str> {
    classify_infra_reply(reply).map(InfraError::describe)
}

/// Whether a turn's reply is the program's "model unavailable" or "model not
/// allowed for this account" message (a closed list of Claude Code's own
/// texts; review C2F-01). The task worker of a recorded choice ends the task
/// with `task-model-unavailable` then.
pub fn reply_is_model_unavailable(reply: &str) -> bool {
    matches!(classify_infra_reply(reply), Some(InfraError::ModelUnavailable))
}

/// Classify an `ask` reply that is infrastructure failing rather than an
/// answer, or `None` when it's real content.
///
/// The spawn-time pane check can't catch any of these: the session boots
/// into a normal TUI and only fails when it has to serve inference, so the
/// banner arrives as the turn's "reply" and gets delivered as content. Three
/// separate fires did exactly that on 2026-08-24 — a fable-5 model banner
/// and an ENOTFOUND both reached the operator's WhatsApp in place of the
/// report they were supposed to send.
///
/// Deliberately narrow: known markers AND a short whole reply. A session
/// explaining any of these incidents writes far more than 400 chars, so it
/// can't false-positive itself into a retry.
fn classify_infra_reply(reply: &str) -> Option<InfraError> {
    let reply = reply.trim();
    if reply.len() > INFRA_ERROR_REPLY_MAX_LEN {
        return None;
    }
    // Order matters: an expired login is fatal, so it must not be mistaken
    // for a transient API error and retried.
    if reply.contains("Please run /login") {
        return Some(InfraError::NotLoggedIn);
    }
    if pane_shows_model_error(reply) {
        return Some(InfraError::ModelUnavailable);
    }
    // Usage limit and the phantom turn are both fatal-for-this-fire: no
    // in-fire retry recovers them, so classify them before the transient
    // API case so the retry path never burns a second turn on them.
    if is_usage_limit_banner(reply) {
        return Some(InfraError::UsageLimit);
    }
    if is_no_turn_phantom(reply) {
        return Some(InfraError::NoTurn);
    }
    if reply.contains("API Error") {
        return Some(InfraError::Api);
    }
    None
}

static CLAUDE_VERSION: tokio::sync::OnceCell<Option<String>> = tokio::sync::OnceCell::const_new();

/// `claude --version` output, executed once per process and cached
/// (ADR-020: version is logged for forensics, never pinned). Best-effort —
/// None when the exec fails. Runs the same binary `Session::spawn` runs,
/// so the recorded version is provably the one that served the session;
/// a `claude update` mid-process shows up after the next restart.
pub async fn claude_version() -> Option<String> {
    CLAUDE_VERSION
        .get_or_init(|| async {
            let out = tokio::process::Command::new(claude_bin())
                .arg("--version")
                .output()
                .await
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!v.is_empty()).then_some(v)
        })
        .await
        .clone()
}

/// A live agent session, started through the runner its options name
/// (ADR-049 §4.2, [`crate::runner`]).
///
/// Fields are private (ADR-020): tmux targets and transcript paths are
/// implementation details of the Claude Code runner — callers go through the
/// read-only accessors so a backend change isn't a breaking change.
pub struct Session {
    /// The runner's own state: the one interface's implementations.
    run: Run,
    /// Run-log bookkeeping (ADR-016). Set when spawned with an `agent_label`;
    /// drives the `runs.jsonl` start/end rows. `None` = no run-log.
    agent_label: Option<String>,
    /// Unique id for this spawn's run-log row (distinct from `session_id`).
    run_id: String,
    /// Where Nucleus's own files go (`SpawnOptions::state_root`, else the
    /// working directory): the `memory/logs/<agent>/` run-log and the
    /// daily-session record.
    workspace_root: PathBuf,
    /// Daily-session continuity (ADR-029): set by
    /// `SessionProfile::daily_session`; the first successful `ask` records
    /// this session as the day's session for the key. Recording only after a
    /// reply means a session that never produced one is not what the next
    /// spawn resumes.
    daily: Option<DailySessionRecord>,
    /// What the most recent typed submit of this session observed (how the
    /// harness recorded the prompt, typing stalls). `None` before the first.
    last_submit: Option<SubmitOutcome>,
    /// Where and when the turn of the most recent `ask` started: the
    /// transcript offset its records follow and the time (ADR-044, the
    /// reply check reads the turn's tool failures and matches statements
    /// from that time). `None` before the first ask.
    last_turn: Option<(u64, chrono::DateTime<chrono::Utc>)>,
}

/// The implementations of the runner interface. A closed set: the runner
/// id in [`SpawnOptions::runner`] selects one.
enum Run {
    ClaudeCode(ClaudeCodeRun),
    Codex(crate::runner::codex::CodexRun),
    OpenCode(crate::runner::opencode::OpenCodeRun),
}

impl Run {
    fn agent(&mut self) -> &mut dyn AgentRun {
        match self {
            Run::ClaudeCode(r) => r,
            Run::Codex(r) => r,
            Run::OpenCode(r) => r,
        }
    }
    fn agent_ref(&self) -> &dyn AgentRun {
        match self {
            Run::ClaudeCode(r) => r,
            Run::Codex(r) => r,
            Run::OpenCode(r) => r,
        }
    }
}

fn unsupported(runner: RunnerId, op: Operation) -> anyhow::Error {
    anyhow::Error::new(RunnerError::Unsupported { runner, op })
}

/// What `Session::ask` persists on its first success when the spawn opted
/// into daily-session continuity.
#[derive(Clone)]
pub(crate) struct DailySessionRecord {
    pub key: String,
    pub date: String,
    pub recorded: bool,
}

/// Options for starting a session.
///
/// `Clone` so a `Session` can keep its own spawn config and relaunch itself
/// on the fallback model when the configured one dies mid-conversation
/// (see `ClaudeCodeRun::respawn_on_fallback`).
#[derive(Clone)]
pub struct SpawnOptions {
    /// Which program the session runs in (ADR-049 §4.2). Every caller names
    /// it; the session profiles pass [`RunnerId::ClaudeCode`].
    pub runner: RunnerId,
    /// The dispatcher-recorded provider, required by the third runner.
    pub provider: Option<String>,
    /// The model the session starts with (`--model` / `-m`). `None` = the
    /// program's configured default, which is what every caller passes
    /// today; the Claude Code runner's fallback-model retry overrides it.
    pub model: Option<String>,
    /// The runner and model are a run task's recorded choice (ADR-049 C2,
    /// review C2-01): the session never changes its model by itself. A
    /// model-unavailable start or turn ends it with
    /// [`crate::models::MODEL_UNAVAILABLE`]; `[models] claude_code_fallback`
    /// applies only to sessions without a level.
    pub recorded_choice: bool,
    /// A runner without a window runs inside Nucleus's own command sandbox
    /// (ADR-049 C3 fix round, review C3-03); `None` for Claude Code, whose
    /// session sandbox is `sandbox`.
    pub runner_sandbox: Option<crate::sandbox::command::RunnerSandbox>,
    /// The program's binary, with the SHA-256 it must have right before it
    /// starts. `None` = the runner's default (`NUCLEUS_CLAUDE_BIN` or
    /// `claude` on PATH; `codex` on PATH).
    pub program: Option<Program>,
    /// CWD that claude is launched from. Determines auto-memory + .claude/ resolution.
    pub workspace_root: PathBuf,
    /// Optional persona / instructions prepended to the system prompt.
    pub append_system_prompt: Option<String>,
    /// Permission mode (default: claude's own default).
    pub permission_mode: Option<PermissionMode>,
    /// Tool patterns to refuse.
    pub disallowed_tools: Vec<String>,
    /// Tool patterns pre-approved without prompting the auto-mode
    /// classifier — passed through as `--allowed-tools`. Use for MCP
    /// tools the persona is expected to call repeatedly (e.g.
    /// `mcp__claude_ai_Google_Calendar__create_event` for JARVIS).
    pub allowed_tools: Vec<String>,
    /// Extra dirs claude is allowed to touch (`--add-dir`).
    pub add_dirs: Vec<PathBuf>,
    /// tmux session name (e.g. "nucleus-discord"). Created if missing.
    pub tmux_session: String,
    /// tmux window name. Defaults to the first 8 chars of the session UUID.
    pub window_name: Option<String>,
    /// How long to wait for the input prompt after launching claude.
    pub ready_timeout: Duration,
    /// If `Some(uuid)`, resume that existing claude session. If `None`, a
    /// fresh UUID is generated and a new session is started.
    pub resume_session_id: Option<String>,
    /// Registry agent name (ADR-016). When `Some`, each spawn appends a row
    /// to `memory/logs/<agent>/runs.jsonl` pointing at the transcript, so the
    /// raw output survives the window being killed. `None` = no run-log
    /// (examples, tests, ad-hoc sessions).
    pub agent_label: Option<String>,
    /// Extra environment variables for the `claude` process, and so for every
    /// tool command it runs. The task ledger uses them to tell its CLI who is
    /// calling (ADR-033: a chat session's task scope, a worker's role).
    pub env: Vec<(String, String)>,
    /// Where Nucleus keeps its own files for this session (the run-log under
    /// `memory/logs/`, the ADR-029 daily-session record). `None` = the
    /// working directory. A session that runs in another repository (the
    /// issue pipeline's worktrees, ADR-036) sets it to the Nucleus workspace
    /// root, so nothing of Nucleus is written into that repository.
    pub state_root: Option<PathBuf>,
    /// A session with no tools at all (ADR-036, the work interpreter):
    /// `--tools ""` (no built-in tool), `--strict-mcp-config` without a
    /// config (no MCP server), `--disable-slash-commands` (no skill), no
    /// `--add-dir` (the operator-private tree included) and no
    /// `--allowed-tools`, whatever `add_dirs` and `allowed_tools` hold.
    pub no_tools: bool,
    /// Package S3, reason (b): a session the node daemon starts on a worker
    /// at the primary's signed request (a builder or reviewer placed on a
    /// node). Its start and prompts take no permit here: the primary's call
    /// to the node is the gated act, and the daemon accepts it only from the
    /// node its stored answer names as primary. Set only by
    /// `node::server` (the invariant test checks).
    pub placed_by_primary: bool,
    /// Closed text-only local-review class (the invariant lists its callers).
    pub local_review: Option<crate::swarm::gate::LocalReview>,
    /// The write sandbox of the session's profile (ADR-041 layer 2), passed
    /// as `--settings`. `None` passes nothing, so the session follows the
    /// settings files alone (examples and tests). Every profile sets it:
    /// while `[sandbox] enabled` is false it renders
    /// `{"sandbox":{"enabled":false}}`.
    pub sandbox: Option<crate::sandbox::SandboxSpec>,
    /// The working folder's Claude Code trust screen may be confirmed only
    /// when this is the folder (a folder Nucleus created for its sessions,
    /// [`crate::runner::trust`]); `None` = never: the screen fails the start
    /// with [`crate::runner::StartError::FolderTrustNotAllowed`].
    pub trust_folder: Option<crate::runner::trust::TrustableFolder>,
}

// NOTE (ADR-020): `Default` is deliberately NOT implemented for
// `SpawnOptions` / `AskOptions`. Hand-rolled `..Default::default()` configs
// were how the safety-critical knobs (await_turn_complete, the Settings
// disallowed_tools posture) got silently dropped per-binary. Construct via
// `crate::session_profile::SessionProfile` instead; core-internal code
// writes full literals.

/// Tunables for `Session::ask`.
#[derive(Debug, Clone)]
pub struct AskOptions {
    /// Hard ceiling on how long a single ask may take.
    pub max_wait: Duration,
    /// "Stopped writing for this long" → consider claude done.
    pub quiescent_window: Duration,
    /// Wait for the model's turn to genuinely end (`stop_reason: end_turn`)
    /// instead of treating a quiet transcript as "done". REQUIRED for
    /// multi-step agentic asks (skill fires): the model goes quiet while it
    /// thinks between tool calls, and the quiescent heuristic alone tears the
    /// session down mid-task — the bug behind the daily-report skill-fire failures
    /// (2026-05-26). Leave `false` for short interactive turns
    /// (Discord) where the legacy quiescent behavior is fine and a hung tool
    /// shouldn't block up to `max_wait`.
    pub await_turn_complete: bool,
}

impl AskOptions {
    fn turn_wait(&self) -> TurnWait {
        TurnWait {
            max_wait: self.max_wait,
            quiescent_window: self.quiescent_window,
            await_turn_complete: self.await_turn_complete,
        }
    }
}

impl Session {
    pub fn session_id(&self) -> &str {
        self.run.agent_ref().session_id()
    }

    /// The runner this session runs in.
    pub fn runner(&self) -> RunnerId {
        self.run.agent_ref().runner()
    }

    /// tmux `session:window` target — debugging/attach surface only. `None`
    /// for a runner without a window (Codex).
    pub fn tmux_target(&self) -> Option<&str> {
        match &self.run {
            Run::ClaudeCode(r) => Some(&r.tmux_target),
            Run::Codex(_) | Run::OpenCode(_) => None,
        }
    }

    /// The session's transcript file. `None` for a runner without one
    /// (Codex runs with `--ephemeral`).
    pub fn transcript_path(&self) -> Option<&Path> {
        match &self.run {
            Run::ClaudeCode(r) => Some(&r.transcript_path),
            Run::Codex(_) | Run::OpenCode(_) => None,
        }
    }

    /// The process group and marker of a run without a window (ADR-049 C3):
    /// what cancel and the runtime limit end. `None` for Claude Code (its
    /// window is ended by name).
    pub fn run_group(&self) -> Option<crate::sandbox::command::CommandRecord> {
        match &self.run {
            Run::ClaudeCode(_) => None,
            Run::Codex(r) => r.group().cloned(),
            Run::OpenCode(r) => r.group().cloned(),
        }
    }

    /// The Claude Code run, or the named "unsupported" error for callers
    /// that need its window and transcript (the task worker, the node
    /// daemon, `SessionProfile::run_one_shot`).
    pub fn require_window(&self) -> Result<(&str, &Path)> {
        match &self.run {
            Run::ClaudeCode(r) => Ok((&r.tmux_target, &r.transcript_path)),
            Run::Codex(_) => Err(unsupported(RunnerId::Codex, Operation::Window)),
            Run::OpenCode(_) => Err(unsupported(RunnerId::OpenCode, Operation::Window)),
        }
    }
}

impl Session {
    /// Start a session in the runner `opts.runner` names and return it once
    /// it can take its first prompt. A start that fails returns a named
    /// [`crate::runner::StartError`] in the error chain and leaves nothing
    /// running.
    pub async fn spawn(mut opts: SpawnOptions) -> Result<Self> {
        if opts.runner == RunnerId::ClaudeCode {
            let root = crate::session_settings::instance_root(opts.state_root.as_deref().unwrap_or(&opts.workspace_root));
            let (swarm, _, _) = crate::config::load_swarm(&root)?;
            if swarm.enabled {
                // A refused role opens no window. The final start still
                // takes its own permit immediately before the actual spawn.
                session_permit(&opts, crate::swarm::gate::ActionKind::SessionStart, SESSION_START_MAX)?;
            }
            anyhow::ensure!(
                !swarm.enabled || opts.sandbox.as_ref().is_some_and(|spec| spec.profile.is_bot() && spec.sandbox.has_swarm_network()),
                "swarm-session-sandbox-required: this Claude session has no enforced network sandbox"
            );
            if swarm.enabled {
                if cfg!(target_os = "linux") {
                    crate::sandbox::doctor::linux_swarm_dependencies(&crate::sandbox::doctor::Real)?;
                }
                let dir = session_config_dir(&opts)?.or_else(|| {
                    opts.env.iter().find(|(key, _)| key == "CLAUDE_CONFIG_DIR").map(|(_, dir)| PathBuf::from(dir))
                }).or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from))
                    .unwrap_or_else(|| crate::instance::claude_home(&root));
                anyhow::ensure!(dir.is_absolute(), "swarm-session-policy: CLAUDE_CONFIG_DIR must be absolute");
                opts.sandbox.as_ref().expect("enforced above").sandbox.check_swarm_claude_policy(&dir)?;
                opts.env.retain(|(key, _)| key != "CLAUDE_CONFIG_DIR");
                opts.env.push(("CLAUDE_CONFIG_DIR".into(), dir.to_string_lossy().into_owned()));
                let effective = c4_settings(&opts).and_then(|settings| serde_json::from_str::<serde_json::Value>(&settings).ok());
                anyhow::ensure!(opts.no_tools || effective.as_ref().is_some_and(|settings| settings.pointer("/hooks/PreToolUse/0/hooks/0").is_some()),
                    "swarm-session-hook-required: this Claude session can change the connector gate executable");

            }
        }
        let run = match opts.runner {
            // A start that fails on a screen only the operator can clear
            // is recorded once and not retried; a start that passes clears
            // what it proves fixed (review M5, runner::start_problems).
            RunnerId::ClaudeCode => {
                let (root, place) = start_place(&opts);
                Run::ClaudeCode(crate::runner::start_problems::observe(&root, &place, ClaudeCodeRun::start(&opts).await)?)
            }
            RunnerId::Codex => Run::Codex(crate::runner::codex::CodexRun::start(&opts).await?),
            RunnerId::OpenCode => Run::OpenCode(crate::runner::opencode::OpenCodeRun::start(&opts).await?),
        };

        // Run-log: append an in-flight row pointing at the transcript so the
        // raw output is recoverable after the window is killed (ADR-016).
        // Best-effort — never fail a spawn because the index couldn't write.
        // A runner without a window and transcript writes no row.
        let run_id = uuid::Uuid::new_v4().to_string();
        if let (Some(agent), Run::ClaudeCode(r)) = (&opts.agent_label, &run) {
            let row = crate::runlog::RunRow {
                run_id: run_id.clone(),
                agent: agent.clone(),
                session_id: r.session_id.clone(),
                started_session: opts.resume_session_id.is_none(),
                transcript_path: r.transcript_path.to_string_lossy().into_owned(),
                tmux_target: r.tmux_target.clone(),
                started_at: chrono::Utc::now().to_rfc3339(),
                ended_at: None,
                ok: None,
                claude_version: claude_version().await,
            };
            let state_root = opts.state_root.as_ref().unwrap_or(&opts.workspace_root);
            if let Err(e) = crate::runlog::record_start(state_root, &row) {
                tracing::warn!("run-log record_start failed for {agent}: {e:#}");
            }
        }

        Ok(Self {
            run,
            agent_label: if matches!(opts.runner, RunnerId::ClaudeCode) { opts.agent_label.clone() } else { None },
            run_id,
            workspace_root: opts.state_root.clone().unwrap_or_else(|| opts.workspace_root.clone()),
            daily: None,
            last_submit: None,
            last_turn: None,
        })
    }

    /// Send a user message and wait for the session's next reply. Blocks
    /// for at most `opts.max_wait`.
    /// Claude Code: refuses a message over [`MAX_TYPED_PROMPT_BYTES`] before
    /// typing. Codex: one ask per run (a second one is unsupported).
    pub async fn ask(&mut self, message: &str, opts: AskOptions) -> Result<String> {
        if !self.run.agent_ref().runner().supports(Operation::Window) {
            let run = self.run.agent();
            let mark = run.submit(message, opts.quiescent_window).await?;
            self.last_turn = Some((mark.offset, mark.started_at));
            run.wait_turn_end(&mark, opts.turn_wait()).await?;
            let reply = run.read_result().await?;
            self.record_daily_session().await;
            return Ok(reply);
        }
        check_prompt_size(message)?;
        // A retry below belongs to the same turn: its start stays the first
        // attempt's.
        self.last_turn = None;
        let reply = self.ask_once(message, &opts).await?;
        let Some(kind) = classify_infra_reply(&reply) else {
            self.record_daily_session().await;
            return Ok(reply);
        };
        // Fix what can be fixed, re-ask once, and never return the banner.
        match kind {
            InfraError::NotLoggedIn => {
                // Retrying can't mint credentials. Fail now so the caller
                // alerts instead of burning a second turn.
                anyhow::bail!(
                    "ask: {} — no reply was produced (log the CLI back in)",
                    kind.describe()
                );
            }
            InfraError::UsageLimit | InfraError::NoTurn => {
                // Neither recovers on a re-ask inside this fire: the usage
                // quota only refills with time, and the phantom turn means
                // the session couldn't run the prompt at all. Fail so the
                // caller's failure path (cooldown + alert-on-exhaustion)
                // handles it — never forward the banner/phantom as content.
                anyhow::bail!("ask: {} — no reply was produced", kind.describe());
            }
            InfraError::ModelUnavailable => {
                let Run::ClaudeCode(run) = &mut self.run else {
                    anyhow::bail!("ask: {} — no reply was produced", kind.describe());
                };
                if run.opts.recorded_choice {
                    return Err(anyhow::Error::new(crate::models::RecordedModelUnavailable::for_model(run.opts.model.as_deref())));
                }
                let Some(fb) = fallback_model(run.opts.state_root.as_deref().unwrap_or(&run.opts.workspace_root)) else {
                    anyhow::bail!(
                        "ask: {} — no reply was produced, and no fallback model is set ([models] claude_code_fallback)",
                        kind.describe()
                    );
                };
                tracing::warn!(
                    "ask: {} — relaunching on fallback model {fb} and re-asking once",
                    kind.describe()
                );
                run.respawn_on_fallback(&fb).await?;
            }
            InfraError::Api => {
                // Transient. The window is fine — wait for the far side to
                // recover and re-ask in place.
                tracing::warn!(
                    "ask: {} — waiting {:?} and re-asking once",
                    kind.describe(),
                    API_ERROR_RETRY_DELAY
                );
                tokio::time::sleep(API_ERROR_RETRY_DELAY).await;
            }
        }
        let retry = self.ask_once(message, &opts).await?;
        match classify_infra_reply(&retry) {
            // Never return the banner as content. A loud error routes the
            // caller into its ⚠️ alert path, which says something useful.
            Some(again) => anyhow::bail!(
                "ask: {} — still failing after one retry, so this turn produced no content",
                again.describe()
            ),
            None => {
                self.record_daily_session().await;
                Ok(retry)
            }
        }
    }

    /// Opt this session into daily-session continuity (ADR-029). Only
    /// `SessionProfile` calls it; the record itself happens on the first
    /// successful `ask`.
    pub(crate) fn set_daily_session(&mut self, key: String, date: String) {
        self.daily = Some(DailySessionRecord { key, date, recorded: false });
    }

    /// Persist this session as the day's session for its key, once.
    /// Best-effort: a failed write costs one extra transcript, never the turn.
    async fn record_daily_session(&mut self) {
        let Some(d) = self.daily.as_mut() else { return };
        if d.recorded {
            return;
        }
        let session_id = self.run.agent_ref().session_id().to_string();
        match crate::chore_state::set_daily_session(&self.workspace_root, &d.key, &d.date, &session_id).await {
            Ok(()) => d.recorded = true,
            Err(e) => tracing::warn!(key = %d.key, err = %e, "daily-session record failed"),
        }
    }

    /// One send-and-wait round trip on the Claude Code runner, through the
    /// runner interface's steps. `ask` wraps this with the model-failure
    /// retry; nothing else should call it.
    async fn ask_once(&mut self, message: &str, opts: &AskOptions) -> Result<String> {
        let Run::ClaudeCode(run) = &mut self.run else {
            return Err(unsupported(self.run.agent_ref().runner(), Operation::Submit));
        };
        let mark = run.settle(opts.quiescent_window).await;
        if self.last_turn.is_none() {
            self.last_turn = Some((mark.offset, mark.started_at));
        }
        let outcome = run.type_prompt(&with_date_preamble(message)).await?;
        self.last_submit = Some(outcome);
        run.wait_turn_end(&mark, opts.turn_wait()).await?;
        run.read_result().await
    }

    /// Type `message` (with the date preamble) as keyboard input and submit
    /// it, verified against the transcript. Does not wait for a reply: the
    /// caller follows the transcript from the returned byte offset with a
    /// [`crate::turn_tracker::TurnTracker`]. Used by callers that need the
    /// whole turn (progress, background tasks, cancel) instead of one reply —
    /// the ADR-033 task worker. Claude Code only.
    /// Refuses a message over [`MAX_TYPED_PROMPT_BYTES`] before typing.
    pub async fn submit_typed(&mut self, message: &str) -> Result<u64> {
        let Run::ClaudeCode(run) = &mut self.run else {
            return Err(unsupported(self.run.agent_ref().runner(), Operation::Window));
        };
        check_prompt_size(message)?;
        let mark = run.settle(Duration::from_secs(3)).await;
        let outcome = run.type_prompt(&with_date_preamble(message)).await?;
        self.last_submit = Some(outcome);
        run.cursor = mark.offset;
        Ok(mark.offset)
    }

    /// What the most recent typed submit observed: how the harness recorded
    /// the prompt (`promptSource`) and the typing stalls. A prompt recorded as
    /// pasted content is also logged when it happens.
    pub fn last_submit(&self) -> Option<&SubmitOutcome> {
        self.last_submit.as_ref()
    }

    /// When the turn of the most recent `ask` started (ADR-044).
    pub fn last_turn_started(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.last_turn.map(|(_, at)| at)
    }

    /// The tool failures of the most recent `ask`'s turn that no later
    /// success of the same tool answered (ADR-044 §1). Empty before the
    /// first ask, when the transcript cannot be read, and for a runner
    /// without a transcript.
    /// Reads only the turn's part of the transcript, off the async worker.
    pub async fn last_turn_tool_failures(&self) -> Vec<String> {
        let Some((from, _)) = self.last_turn else { return Vec::new() };
        let Some(path) = self.transcript_path() else { return Vec::new() };
        crate::checked_output::failures::tool_failures_in_transcript_async(path, from, None)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(err = %e, "reading the turn's tool failures failed");
                Vec::new()
            })
    }

    /// Whether the most recent turn ended with a clean final reply: Claude
    /// Code, the transcript ends on a text-only assistant message
    /// ([`transcript_ends_with_clean_reply_async`]); Codex, the run exited
    /// 0 with a non-empty last message.
    pub async fn ended_clean(&self) -> bool {
        match &self.run {
            Run::ClaudeCode(r) => transcript_ends_with_clean_reply_async(&r.transcript_path).await,
            Run::Codex(r) => r.ended_clean(),
            Run::OpenCode(r) => r.ended_clean(),
        }
    }

    /// Send one Escape (stop the running turn or compaction) and wait until
    /// the transcript is quiet. Only one: a second Escape in a row opens
    /// Claude Code's message-rewind list. Claude Code only.
    pub async fn interrupt(&mut self) -> Result<()> {
        let Run::ClaudeCode(run) = &mut self.run else {
            return Err(unsupported(self.run.agent_ref().runner(), Operation::Interrupt));
        };
        let _ = send_keys(&run.tmux_target, "Escape").await;
        run.cursor = wait_for_transcript_quiet(&run.transcript_path, Duration::from_secs(3))
            .await
            .unwrap_or(run.cursor);
        Ok(())
    }

    /// Type `/compact` into the session and wait until the transcript
    /// records its compact_boundary (the daily compaction, ADR-025). The
    /// command is typed as it is, without the date preamble. On timeout the
    /// call fails and the compaction may still run; the caller stops it with
    /// [`Self::interrupt`]. The session id does not change. Claude Code only.
    pub async fn compact(&mut self, timeout: Duration) -> Result<()> {
        let Run::ClaudeCode(run) = &mut self.run else {
            return Err(unsupported(self.run.agent_ref().runner(), Operation::Compact));
        };
        // The previous turn may still be writing its last records; a command
        // typed into a busy session is queued instead of run.
        let from = wait_for_transcript_quiet(&run.transcript_path, Duration::from_secs(3))
            .await
            .unwrap_or(run.cursor);
        let submitted = type_and_submit_verified(
            &run.tmux_target,
            COMPACT_COMMAND,
            Some((run.transcript_path.as_path(), from)),
        )
        .await;
        if let Err(e) = submitted {
            if format!("{e:#}").contains("input wedged") {
                let _ = Command::new("tmux")
                    .args(["kill-window", "-t", &run.tmux_target])
                    .output()
                    .await;
            }
            return Err(e).context("type /compact");
        }
        if !wait_for_compaction(&run.transcript_path, from, timeout).await {
            anyhow::bail!("/compact wrote no compact_boundary within {} s", timeout.as_secs());
        }
        run.cursor = wait_for_transcript_quiet(&run.transcript_path, Duration::from_secs(3))
            .await
            .unwrap_or(run.cursor);
        Ok(())
    }

    /// True while the session's program still runs. Claude Code: the tmux
    /// window exists. A window can die without the pool noticing (claude
    /// crash, manual kill, `claude update` swapping the binary, operator
    /// cleanup) — callers must check before reusing a pooled session instead
    /// of timing out against a ghost.
    ///
    /// The check lists every window id on the server and looks for this one.
    /// `display-message -t <missing id>` cannot be used: tmux 3.7 exits 0 for
    /// a window that no longer exists, so a killed window read as alive
    /// (2026-11-07 WhatsApp DM outage).
    pub async fn is_alive(&self) -> bool {
        self.run.agent_ref().is_alive().await
    }

    /// Stop the session's program (Claude Code: kill the tmux window and the
    /// claude inside it).
    ///
    /// Finalizes the run-log row (sets `ended_at`, `ok = true`) — `ok` means
    /// "closed cleanly", which is true on every explicit close. A run that
    /// dies without `close()` (crash, SIGKILL) leaves `ended_at` null, which
    /// reads as "ran, outcome unknown". Error-tracking proper is out of scope
    /// (ADR-016): for scheduled agents the launchd exit code carries it; for
    /// fires the diary + ⚠️ alert do.
    pub async fn close(mut self) -> Result<()> {
        if let Some(agent) = &self.agent_label {
            if let Err(e) =
                crate::runlog::record_end(&self.workspace_root, agent, &self.run_id, true)
            {
                tracing::warn!("run-log record_end failed for {agent}: {e:#}");
            }
        }
        self.run.agent().stop().await;
        Ok(())
    }
}

/// The Claude Code implementation of the runner interface: `claude`
/// (never `claude -p`, Rule 4) in a tmux window, prompts typed as keyboard
/// input, replies read from the session transcript.
pub struct ClaudeCodeRun {
    session_id: String,
    /// tmux window id (`@N`). Used as the `-t` value for every command.
    tmux_target: String,
    /// Path to the claude transcript file we tail.
    transcript_path: PathBuf,
    /// Byte offset into the transcript; we only read past this on each `ask`.
    cursor: u64,
    /// The options this run started with, kept to relaunch on the fallback
    /// model.
    opts: SpawnOptions,
    /// The reply of the turn that ended last, until it is read.
    last_reply: Option<String>,
}

impl ClaudeCodeRun {
    /// Start + readiness: launch `claude` in a tmux window and return once
    /// its input prompt shows. Launch with the configured/default model
    /// first; if it boots into a fatal model-unavailable banner, retry ONCE
    /// with the fallback model (fable-5 incident 2026-06-13). Both attempts
    /// kill their window on any failure so retries can't leak windows.
    async fn start(opts: &SpawnOptions) -> Result<Self> {
        let (session_id, resuming) = match opts.resume_session_id.clone() {
            Some(id) => (id, true),
            None => (uuid::Uuid::new_v4().to_string(), false),
        };
        let window_name = opts
            .window_name
            .clone()
            .unwrap_or_else(|| session_id.chars().take(8).collect());

        ensure_tmux_session(&opts.tmux_session).await?;
        let transcript_path = transcript_path_for(&opts.workspace_root, &session_id);

        let target = match launch_window(opts, &session_id, resuming, &window_name, None).await? {
            Some(t) => t,
            None if opts.recorded_choice => {
                return Err(anyhow::Error::new(crate::models::RecordedModelUnavailable::for_model(opts.model.as_deref())))
            }
            None => {
                let Some(fb) = fallback_model(opts.state_root.as_deref().unwrap_or(&opts.workspace_root)) else {
                    anyhow::bail!(
                        "session spawn: the configured/default model is unavailable and no fallback \
                         model is set ([models] claude_code_fallback in nucleus.toml)"
                    );
                };
                tracing::warn!(
                    "session spawn: configured/default model unavailable — retrying with fallback model {fb}"
                );
                match launch_window(opts, &session_id, resuming, &window_name, Some(&fb)).await? {
                    Some(t) => t,
                    None => anyhow::bail!(
                        "session spawn: both the configured/default model and the fallback \
                         model {fb} are unavailable (set [models] claude_code_fallback to a \
                         model you can use)"
                    ),
                }
            }
        };

        // CRITICAL: when --resume'ing, the transcript file already has all
        // the prior turns. If we start reading from offset 0, wait_for_assistant
        // sees those as "current" content, marks haveAssistant=true on the
        // first poll, then triggers the quiescent extractor after 3s of
        // (silent) new-bytes-waiting — pulling the LAST historical assistant
        // text instead of the response to the current ask. Pin the cursor to
        // the file's current size at spawn time so we only ever consider
        // content appended AFTER this Session was created.
        let cursor = if resuming {
            tokio::fs::metadata(&transcript_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0)
        } else {
            0
        };
        Ok(Self { session_id, tmux_target: target, transcript_path, cursor, opts: opts.clone(), last_reply: None })
    }

    /// Wait for the transcript to be quiet for `settle` before snapshotting
    /// the cursor. Claude can keep writing after the previous
    /// `wait_for_assistant` returned (late tool outputs, continuation
    /// tokens), and without this settle the next ask reads from a stale
    /// offset and returns trailing content from the prior turn — the classic
    /// "one message late" symptom.
    async fn settle(&mut self, settle: Duration) -> TurnMark {
        let offset = wait_for_transcript_quiet(&self.transcript_path, settle).await.unwrap_or(self.cursor);
        TurnMark { offset, started_at: chrono::Utc::now() }
    }

    /// Type `payload` and submit it, verified against the transcript.
    /// Typed, not pasted (ADR-033): a paste reaches the model wrapped in
    /// `<pasted_content>`, which Claude Code treats as text the user may
    /// not have written.
    async fn type_prompt(&mut self, payload: &str) -> Result<SubmitOutcome> {
        // Package S3: a prompt Nucleus types takes a permit with maximum 0
        // (this node is primary now): the typing is local terminal input;
        // the turn it starts runs inside the session's own process.
        let _permit = session_permit(&self.opts, crate::swarm::gate::ActionKind::SessionPrompt, Duration::ZERO)?;
        // Size the transcript BEFORE sending: growth past this mark is proof
        // claude accepted the message.
        let pre_send_len = tokio::fs::metadata(&self.transcript_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let submitted = type_and_submit_verified(
            &self.tmux_target,
            payload,
            Some((self.transcript_path.as_path(), pre_send_len)),
        )
        .await;
        if let Err(e) = &submitted {
            // A wedged TUI (submit verified to have NOT landed after the full
            // recovery ladder) is unrecoverable from outside: kill the window
            // so is_alive() fails and pool callers respawn with --resume,
            // and fail THIS turn loudly instead of timing out against a
            // black hole (operator DMs silently piling up, 2026-07-18).
            if format!("{e:#}").contains("input wedged") {
                let _ = Command::new("tmux")
                    .args(["kill-window", "-t", &self.tmux_target])
                    .output()
                    .await;
            }
        }
        submitted
    }

    /// Kill this session's window and relaunch it on `model`, resuming the
    /// same session id so a pooled chat keeps its history. Only `ask`'s
    /// model-failure path calls this.
    async fn respawn_on_fallback(&mut self, model: &str) -> Result<()> {
        let _ = Command::new("tmux")
            .args(["kill-window", "-t", &self.tmux_target])
            .output()
            .await;
        let window_name = self
            .opts
            .window_name
            .clone()
            .unwrap_or_else(|| self.session_id.chars().take(8).collect());
        // `--resume` on the same id: the transcript already holds the
        // conversation, including the turn that just failed.
        let target = launch_window(&self.opts, &self.session_id, true, &window_name, Some(model))
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("respawn: fallback model {model} is unavailable at boot too")
            })?;
        self.tmux_target = target;
        // Same reason as spawn's resuming branch — pin past the existing
        // transcript so the retry can't read the failed turn back as its own
        // reply.
        self.cursor = tokio::fs::metadata(&self.transcript_path)
            .await
            .map(|m| m.len())
            .unwrap_or(self.cursor);
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentRun for ClaudeCodeRun {
    fn runner(&self) -> RunnerId {
        RunnerId::ClaudeCode
    }
    fn session_id(&self) -> &str {
        &self.session_id
    }
    async fn submit(&mut self, prompt: &str, settle: Duration) -> Result<TurnMark> {
        check_prompt_size(prompt)?;
        let mark = self.settle(settle).await;
        self.type_prompt(&with_date_preamble(prompt)).await?;
        Ok(mark)
    }
    async fn wait_turn_end(&mut self, mark: &TurnMark, wait: TurnWait) -> Result<()> {
        let reply = wait_for_assistant(
            &self.transcript_path,
            mark.offset,
            wait.max_wait,
            wait.quiescent_window,
            wait.await_turn_complete,
        )
        .await?;
        self.cursor = tokio::fs::metadata(&self.transcript_path)
            .await
            .map(|m| m.len())
            .unwrap_or(self.cursor);
        self.last_reply = Some(reply);
        Ok(())
    }
    async fn read_result(&mut self) -> Result<String> {
        self.last_reply.take().ok_or_else(|| anyhow::anyhow!("no turn has ended since the last read"))
    }
    async fn is_alive(&self) -> bool {
        window_exists(&self.tmux_target).await
    }
    async fn stop(&mut self) {
        let _ = Command::new("tmux")
            .args(["kill-window", "-t", &self.tmux_target])
            .output()
            .await;
    }
}

/// Create one tmux window running `claude`, answer or refuse the start
/// screens ([`crate::runner::start_screens`]), wait for the input prompt,
/// wait out the one-time auto-mode notice, and check for a fatal
/// model-unavailable banner.
/// Returns:
///   `Ok(Some(target))` — ready, model usable
///   `Ok(None)`         — model unavailable (window killed; caller may
///                        retry with the fallback model)
///   `Err(e)`           — hard spawn failure (window killed); a screen the
///                        table names is a [`crate::runner::StartError`]
/// `model_override` passes `--model`; `None` uses `opts.model`.
async fn launch_window(
    opts: &SpawnOptions,
    session_id: &str,
    resuming: bool,
    window_name: &str,
    model_override: Option<&str>,
) -> Result<Option<String>> {
    let env = session_env(opts)?;
    let mut bin = claude_program(opts)?;
    if opts.sandbox.as_ref().is_some_and(|spec| spec.sandbox.has_swarm_network()) {
        bin = swarm_claude_program(&bin).await?;
    }
    // Target the window by its server-unique id (`@N`), never by
    // `session:name`. Window names aren't unique — a stale window left
    // by a previous process (or a failed spawn) shares the chat-key
    // name, and tmux refuses ambiguous name matches outright (`can't
    // find window`). That made every capture/paste/kill fail and leaked
    // one more duplicate per message (2026-06-11 WhatsApp DM outage).
    // The name stays purely cosmetic, for `tmux attach` debuggability.
    let new_window = new_window_args(opts, session_id, resuming, window_name, model_override, &env, &bin)?;
    // Package S3: the start is an outward act (the program then reaches its
    // provider from its own process); the permit covers the window's
    // creation, which is given SESSION_START_MAX.
    let _permit = session_permit(opts, crate::swarm::gate::ActionKind::SessionStart, SESSION_START_MAX)?;
    // S3 fix round, L-3: a tmux that answers after the limit is ended, so
    // it cannot create the window after the start permit.
    let out = tokio::time::timeout(SESSION_START_MAX, Command::new("tmux").args(&new_window).kill_on_drop(true).output())
        .await
        .context("tmux new-window did not return within the session start's limit")?
        .context("tmux new-window")?;
    if !out.status.success() {
        anyhow::bail!(
            "tmux new-window failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let target = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !(target.starts_with('@') && target[1..].chars().all(|c| c.is_ascii_digit())) {
        anyhow::bail!("tmux new-window returned unexpected window id: {target:?}");
    }

    let kill = |t: String| async move {
        let _ = Command::new("tmux").args(["kill-window", "-t", &t]).output().await;
    };

    // First-time visits to a cwd show a "trust this folder?" prompt that
    // blocks claude from booting. Any readiness failure must kill the
    // window we just created or repeated retries leak windows.
    // Nucleus confirms that prompt only for a folder it created for its
    // sessions (crate::runner::trust); any other folder fails the start.
    let may_trust = may_answer_trust(opts);
    let ready = match dismiss_trust_prompt_if_present(&target, Duration::from_secs(5), may_trust).await {
        Ok(ready) => ready,
        Err(e) => {
            kill(target).await;
            return Err(e);
        }
    };
    // Claude only creates the transcript file when it gets its first
    // message. Wait instead for the TUI to render the input prompt — at
    // that point send-keys is safe. Once a ready input prompt was seen, no
    // start-screen rule is evaluated again (crate::runner::start_screens).
    if !ready {
        if let Err(e) = wait_for_tui_ready_trusting(&target, opts.ready_timeout, may_trust).await {
            kill(target).await;
            return Err(e);
        }
    }
    // Small extra beat for cursor positioning — also lets the
    // model-unavailable banner finish rendering before we check.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The first session in a configuration folder in auto mode gets a
    // one-time notice appended after its start; a prompt typed while it
    // renders was lost (test-instance fourth run). Wait it out, bounded.
    if crate::runner::start_screens::auto_mode_notice_possible(opts.permission_mode, read_claude_json(&env).as_deref()) {
        if let Err(e) = wait_out_auto_mode_notice(&target, AUTO_NOTICE_APPEAR, AUTO_NOTICE_SETTLE, AUTO_NOTICE_MAX).await {
            kill(target).await;
            return Err(e);
        }
    }

    let pane = Command::new("tmux")
        .args(["capture-pane", "-t", &target, "-p"])
        .output()
        .await
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if pane_shows_model_error(&pane) {
        kill(target).await;
        return Ok(None);
    }

    Ok(Some(target))
}

// ---- pool ----

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

/// Configuration shared across all sessions in a `SessionPool`.
#[derive(Clone)]
pub struct PoolConfig {
    pub workspace_root: PathBuf,
    pub append_system_prompt: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    pub disallowed_tools: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub add_dirs: Vec<PathBuf>,
    pub tmux_session: String,
    /// Sessions idle for longer than this get reaped on the next reap_idle()
    /// call. Set generously — re-spawning costs ~5s.
    pub idle_timeout: Duration,
    /// Registry agent name for the run-log (ADR-016); threaded into every
    /// session this pool spawns. `None` = no run-log.
    pub agent_label: Option<String>,
    /// The write sandbox every session of the pool gets (ADR-041 layer 2).
    pub sandbox: Option<crate::sandbox::SandboxSpec>,
    /// The runner the pool's sessions start in (ADR-049 §4.2). A pool keeps
    /// sessions across messages and compacts them, so it needs a runner
    /// that has every operation (Claude Code).
    pub runner: RunnerId,
    /// The model the pool's sessions start with; `None` = the program's
    /// configured default.
    pub model: Option<String>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            runner: RunnerId::ClaudeCode,
            model: None,
            workspace_root: PathBuf::from("."),
            append_system_prompt: None,
            permission_mode: None,
            disallowed_tools: vec![],
            allowed_tools: vec![],
            add_dirs: vec![],
            tmux_session: "nucleus".into(),
            idle_timeout: Duration::from_secs(60 * 60 * 4), // 4h
            agent_label: None,
            sandbox: None,
        }
    }
}

/// Manages a `HashMap<chat_key, Session>`. Each chat keeps its own long-lived
/// claude in its own tmux window. Spawning is on-demand; closing is either
/// explicit or via `reap_idle`.
///
/// `chat_key` is whatever string identifies the conversation to the caller —
/// Discord channel ID, WhatsApp chat JID, "news-fetcher", etc. The pool
/// uses it both as the HashMap key and (truncated to 8 chars) as the tmux
/// window name.
pub struct SessionPool {
    config: PoolConfig,
    /// Two-phase slots (ADR-020): the map lock is only ever held briefly
    /// (claim/fetch/unlink a slot) — NEVER across a `Session::spawn`. The
    /// per-slot mutex is the per-key serializer; cold spawns happen under
    /// it, so chat A's 5-60s boot can't block chat B. Lock ordering:
    /// slot-then-map; the map lock is never held while acquiring a slot.
    entries: Arc<RwLock<HashMap<String, Arc<Mutex<Slot>>>>>,
}

struct Slot {
    /// None = slot claimed, session not (or no longer) live: a spawn is in
    /// flight, failed, or the window died and a respawn-in-place is pending.
    session: Option<Session>,
    last_active: Instant,
}

/// Result of a `SessionPool::ask` call.
pub struct AskResult {
    pub reply: String,
    pub session_id: String,
    pub elapsed: Duration,
    /// True if a fresh session was spawned for this call.
    pub was_cold_spawn: bool,
    /// When the turn started and its unanswered tool failures (ADR-044).
    pub turn_started: chrono::DateTime<chrono::Utc>,
    pub tool_failures: Vec<String>,
}

impl SessionPool {
    pub fn new(config: PoolConfig) -> Self {
        Self {
            config,
            entries: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Send `message` on behalf of `chat_key`. Spawns a session if one isn't
    /// already live for that key. If `resume_session_id` is supplied AND no
    /// live session exists, the spawned session resumes that prior conversation.
    /// Claim/fetch `chat_key`'s slot (brief map write), then serialize on the
    /// slot's own mutex. Other chat keys proceed in parallel.
    async fn claim_slot(&self, chat_key: &str) -> (Arc<Mutex<Slot>>, tokio::sync::OwnedMutexGuard<Slot>) {
        loop {
            let slot_arc = {
                let mut entries = self.entries.write().await;
                entries
                    .entry(chat_key.to_string())
                    .or_insert_with(|| {
                        Arc::new(Mutex::new(Slot {
                            session: None,
                            last_active: Instant::now(),
                        }))
                    })
                    .clone()
            };
            let guard = slot_arc.clone().lock_owned().await;
            // While we waited for the slot, the reaper/shutdown may have
            // unlinked it from the map — spawning into an orphaned slot
            // would leak a session the pool no longer tracks. Retry on the
            // fresh slot.
            let current = self.entries.read().await.get(chat_key).cloned();
            match current {
                Some(c) if Arc::ptr_eq(&c, &slot_arc) => return (slot_arc, guard),
                _ => continue,
            }
        }
    }

    /// Unlink `slot_arc` from the map when it is still `chat_key`'s slot.
    async fn unlink_slot(&self, chat_key: &str, slot_arc: &Arc<Mutex<Slot>>) {
        let mut entries = self.entries.write().await;
        if let Some(cur) = entries.get(chat_key) {
            if Arc::ptr_eq(cur, slot_arc) {
                entries.remove(chat_key);
            }
        }
    }

    /// How this pool spawns `chat_key`'s session (resuming `resume` when set).
    fn spawn_options(&self, chat_key: &str, resume: Option<String>) -> SpawnOptions {
        SpawnOptions {
            provider: None,
            placed_by_primary: false,
            local_review: None,
            recorded_choice: false,
            runner_sandbox: None,
            runner: self.config.runner,
            model: self.config.model.clone(),
            program: None,
            workspace_root: self.config.workspace_root.clone(),
            append_system_prompt: self.config.append_system_prompt.clone(),
            permission_mode: self.config.permission_mode,
            disallowed_tools: self.config.disallowed_tools.clone(),
            allowed_tools: self.config.allowed_tools.clone(),
            add_dirs: self.config.add_dirs.clone(),
            tmux_session: self.config.tmux_session.clone(),
            window_name: Some(sanitize_window_name(chat_key)),
            // 20s is too tight for a cold `claude` boot under load.
            ready_timeout: Duration::from_secs(60),
            resume_session_id: resume,
            agent_label: self.config.agent_label.clone(),
            env: vec![],
            state_root: None,
            no_tools: false,
            sandbox: self.config.sandbox.clone(),
            trust_folder: None,
        }
    }

    pub async fn ask(
        &self,
        chat_key: &str,
        message: &str,
        resume_session_id: Option<String>,
        ask_opts: AskOptions,
    ) -> Result<AskResult> {
        // A pool keeps one session per chat across messages: its runner must
        // take a further prompt into a running session.
        if !self.config.runner.supports(Operation::SubmitFollowUp) {
            return Err(unsupported(self.config.runner, Operation::SubmitFollowUp));
        }
        let t0 = Instant::now();
        let mut resume_session_id = resume_session_id;
        let mut was_cold = false;

        // Phase 1 — claim this chat's slot.
        let (slot_arc, mut guard) = self.claim_slot(chat_key).await;

        // Phase 2 — dead-window detection, under the slot lock (the old
        // read-check-then-write-remove dance had a TOCTOU window). A pooled
        // session whose tmux window died (claude crash, binary upgrade,
        // manual kill) is respawned in place, resuming the same claude
        // session id so the conversation continues where it left off.
        if let Some(session) = &guard.session {
            if !session.is_alive().await {
                if let Some(dead) = guard.session.take() {
                    resume_session_id = Some(dead.session_id().to_string());
                }
            }
        }

        // Phase 3 — spawn if needed, holding ONLY the slot mutex.
        if guard.session.is_none() {
            let spawned = Session::spawn(self.spawn_options(chat_key, resume_session_id.clone())).await;
            match spawned {
                Ok(s) => {
                    guard.session = Some(s);
                    was_cold = true;
                }
                Err(e) => {
                    // Unlink the empty slot (only if the map still holds
                    // THIS one) so the next ask retries a clean spawn. The
                    // slot stays locked until it is unlinked, so an ask
                    // parked on it re-claims a fresh slot.
                    self.unlink_slot(chat_key, &slot_arc).await;
                    drop(guard);
                    return Err(e);
                }
            }
        }

        let session = guard.session.as_mut().expect("session ensured above");
        let started = chrono::Utc::now();
        let reply = session.ask(message, ask_opts).await?;
        let session_id = session.session_id().to_string();
        let turn_started = session.last_turn_started().unwrap_or(started);
        let tool_failures = session.last_turn_tool_failures().await;
        guard.last_active = Instant::now();

        Ok(AskResult {
            reply,
            session_id,
            elapsed: t0.elapsed(),
            was_cold_spawn: was_cold,
            turn_started,
            tool_failures,
        })
    }

    /// Drop sessions idle longer than `config.idle_timeout` and kill their
    /// tmux windows. Safe to call from a background task on a timer.
    ///
    /// Idleness is re-checked under each slot's lock (an ask may race in
    /// between the scan and the close), and the slot is unlinked from the
    /// map while its lock is held — an ask parked on the same mutex wakes
    /// to a not-current slot and re-creates cleanly.
    pub async fn reap_idle(&self) -> Result<usize> {
        let idle_threshold = self.config.idle_timeout;
        let candidates: Vec<(String, Arc<Mutex<Slot>>)> = {
            let entries = self.entries.read().await;
            entries.iter().map(|(k, e)| (k.clone(), e.clone())).collect()
        };
        let mut reaped = 0usize;
        for (key, slot_arc) in candidates {
            let mut guard = slot_arc.clone().lock_owned().await;
            if guard.last_active.elapsed() <= idle_threshold {
                continue;
            }
            let session = guard.session.take();
            {
                let mut entries = self.entries.write().await;
                if let Some(cur) = entries.get(&key) {
                    if Arc::ptr_eq(cur, &slot_arc) {
                        entries.remove(&key);
                    }
                }
            }
            if let Some(session) = session {
                let _ = session.close().await;
                reaped += 1;
            }
        }
        Ok(reaped)
    }

    /// The daily compaction (ADR-025): compact every stored chat session in
    /// place, one chat at a time. `stored` is the caller's session map (every
    /// chat, not only the live slots), so a chat whose session was reaped, or
    /// that no ask has touched since the process started, is compacted too.
    /// For each chat:
    ///
    /// - skipped when its `last_active` is unknown or more than 24 h old, or
    ///   when its transcript has fewer than [`COMPACT_MIN_TURNS`] turns since
    ///   the last compaction
    ///   ([`crate::turn_tracker::turns_since_compaction`]);
    /// - waits for the chat's slot (an ask in progress holds it), at most
    ///   [`COMPACTION_BUSY_WAIT`]; an ask that arrives meanwhile waits on the
    ///   slot until the compaction is done;
    /// - resumes the stored session id when no live session exists (never a
    ///   fresh session), runs the summary turn ([`SUMMARY_PROMPT`]), writes
    ///   the `daily_compact <chat>` and `memory_flush <chat>` diary entries,
    ///   and [`Session::compact`]s the session;
    /// - closes a session it resumed again and leaves no slot for it, so the
    ///   next ask resumes it as before; a live session stays live and its
    ///   `last_active` is not changed (the idle reaper behaves as before).
    ///
    /// The session id does not change and nothing is written to the caller's
    /// map. A failure is recorded in the agent's diary and the pass goes on;
    /// the session stays as it was; nobody is messaged. No chat is started
    /// after `budget`, and each step's timeout is cut to what is left of it.
    ///
    /// `actions` (ADR-044 §2) is the code-built list of the actions Nucleus
    /// recorded ([`crate::checked_output::action_list`]); the summary turn
    /// gets it after [`SUMMARY_PROMPT`], so the summary states what was sent,
    /// scheduled or pushed from the stores. `None`: the prompt alone.
    pub async fn daily_compact(
        &self,
        agent_name: &str,
        stored: Vec<StoredSession>,
        budget: Duration,
        actions: Option<&str>,
    ) -> CompactionStats {
        let deadline = Instant::now() + budget;
        let mut stats = CompactionStats::default();
        let prompt = summary_prompt(actions);
        for s in stored {
            stats.considered += 1;
            match self.compact_one(&s, agent_name, deadline, &prompt).await {
                Ok(true) => stats.compacted += 1,
                Ok(false) => stats.skipped += 1,
                Err(e) => {
                    stats.failed += 1;
                    tracing::warn!(chat = %s.chat_key, "daily compaction failed: {e:#}");
                    let _ = crate::diary::record_observation(
                        &self.config.workspace_root,
                        agent_name,
                        &format!("daily_compact {}", s.chat_key),
                        &format!("compaction failed: {e:#}"),
                        crate::diary::Tag::Observation,
                    );
                }
            }
        }
        stats
    }

    /// One chat of [`Self::daily_compact`]. `Ok(false)` = skipped.
    async fn compact_one(&self, s: &StoredSession, agent_name: &str, deadline: Instant, prompt: &str) -> Result<bool> {
        let active = s
            .last_active
            .is_some_and(|t| chrono::Utc::now() - t <= chrono::Duration::hours(24));
        if !active {
            return Ok(false);
        }
        let transcript = transcript_path_for(&self.config.workspace_root, &s.session_id);
        let text = tokio::fs::read(&transcript)
            .await
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let turns = tokio::task::spawn_blocking(move || crate::turn_tracker::turns_since_compaction(&text))
            .await
            .unwrap_or(0);
        if turns < COMPACT_MIN_TURNS {
            return Ok(false);
        }
        let step = |max: Duration, what: &str| -> Result<Duration> {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                anyhow::bail!("the compaction's time budget ran out before {what}");
            }
            Ok(max.min(left))
        };

        let busy = step(COMPACTION_BUSY_WAIT, "the chat became idle")?;
        let (slot_arc, mut guard) = tokio::time::timeout(busy, self.claim_slot(&s.chat_key))
            .await
            .map_err(|_| anyhow::anyhow!("the chat was still busy after {} s", busy.as_secs()))?;
        let mut resumed = false;
        let live = match &guard.session {
            Some(sess) => sess.is_alive().await,
            None => false,
        };
        if !live {
            // A dead window is dropped; the stored id is resumed, as ask does.
            if let Some(dead) = guard.session.take() {
                let _ = dead.close().await;
            }
            match Session::spawn(self.spawn_options(&s.chat_key, Some(s.session_id.clone()))).await {
                Ok(sess) => {
                    guard.session = Some(sess);
                    resumed = true;
                }
                Err(e) => {
                    self.unlink_slot(&s.chat_key, &slot_arc).await;
                    drop(guard);
                    return Err(e).context("resume the stored session");
                }
            }
        }

        let result: Result<()> = async {
            let session = guard.session.as_mut().expect("session ensured above");
            let reply = session
                .ask(prompt, AskOptions {
                    max_wait: step(COMPACTION_SUMMARY_WAIT, "the summary turn")?,
                    quiescent_window: Duration::from_secs(5),
                    await_turn_complete: true,
                })
                .await
                .context("summary turn")?;
            // ADR-025 memory flush: a DURABLE section becomes its own entry; a
            // reply that ignores the format is a summary only.
            let (summary, durable) = split_rotation_reply(&reply);
            let root = &self.config.workspace_root;
            let entry = crate::diary::Entry::now(
                format!("daily_compact {}", s.chat_key),
                format!("Summary before the daily compaction:\n\n{}", summary.trim()),
            );
            let _ = crate::diary::append(root, agent_name, &entry);
            if let Some(durable) = &durable {
                let entry = crate::diary::Entry::now(
                    format!("memory_flush {}", s.chat_key),
                    format!("Durable observations flushed before the compaction:\n\n{durable}"),
                );
                let _ = crate::diary::append(root, agent_name, &entry);
            }
            session.compact(step(COMPACTION_COMPACT_WAIT, "/compact")?).await
        }
        .await;

        // Stop what may still run (a summary turn past its timeout, a
        // /compact that did not finish) before an ask can type into it.
        if result.is_err() {
            if let Some(session) = guard.session.as_mut() {
                if session.is_alive().await {
                    let _ = session.interrupt().await;
                }
            }
        }
        if resumed {
            if let Some(sess) = guard.session.take() {
                let _ = sess.close().await;
            }
            self.unlink_slot(&s.chat_key, &slot_arc).await;
            drop(guard);
        }
        result.map(|()| {
            tracing::info!(chat = %s.chat_key, turns, resumed, "session compacted in place");
            true
        })
    }

    /// Close every session and tear down the tmux session. Waits for any
    /// in-flight asks (per-slot locks) so we never kill a window mid-turn.
    pub async fn shutdown(&self) -> Result<()> {
        let drained: Vec<(String, Arc<Mutex<Slot>>)> = {
            let mut entries = self.entries.write().await;
            entries.drain().collect()
        };
        for (_key, slot_arc) in drained {
            let mut guard = slot_arc.lock().await;
            if let Some(session) = guard.session.take() {
                let _ = session.close().await;
            }
        }
        let _ = Command::new("tmux")
            .args(["kill-session", "-t", &self.config.tmux_session])
            .output()
            .await;
        Ok(())
    }
}

/// One chat session as the caller's database stores it (the input of
/// [`SessionPool::daily_compact`]).
#[derive(Debug, Clone)]
pub struct StoredSession {
    pub chat_key: String,
    pub session_id: String,
    /// When the chat was last active; `None` (unknown) skips the chat.
    pub last_active: Option<chrono::DateTime<chrono::Utc>>,
}

impl StoredSession {
    /// From the stored strings; `last_active` is RFC 3339 (unparsable =
    /// unknown).
    pub fn new(chat_key: String, session_id: String, last_active: &str) -> Self {
        let last_active = chrono::DateTime::parse_from_rfc3339(last_active)
            .ok()
            .map(|t| t.with_timezone(&chrono::Utc));
        Self { chat_key, session_id, last_active }
    }
}

/// Roll-up from one [`SessionPool::daily_compact`] pass. Callers log it.
/// Mirror of the WhatsApp bot's `CompactionStats`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CompactionStats {
    pub considered: usize,
    pub compacted: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// The slash command the daily compaction types into the session.
pub const COMPACT_COMMAND: &str = "/compact";

/// A session with fewer turns since its last compaction is not compacted.
pub const COMPACT_MIN_TURNS: usize = 10;

/// Longest wait for the chat's slot (an ask in progress) before compacting.
pub const COMPACTION_BUSY_WAIT: Duration = Duration::from_secs(10 * 60);

/// Longest summary turn.
pub const COMPACTION_SUMMARY_WAIT: Duration = Duration::from_secs(5 * 60);

/// Longest wait for `/compact`'s compact_boundary record.
pub const COMPACTION_COMPACT_WAIT: Duration = Duration::from_secs(10 * 60);

/// The turn the daily compaction asks for before `/compact` (ADR-025): two
/// labeled sections. SUMMARY goes to the diary; DURABLE is the memory flush —
/// observations worth keeping that never made it into the diary. Split by
/// [`split_rotation_reply`]; a reply that ignores the format becomes a
/// summary only. Mirror of the WhatsApp bot's `SUMMARY_PROMPT`.
const SUMMARY_PROMPT: &str =
    "This session is compacted now. Reply with exactly two sections and no other text:\n\
     SUMMARY:\n\
     5-10 bullets for the diary — ongoing tasks, decisions made, \
     key facts about the user, open threads.\n\
     DURABLE:\n\
     Bullets for observations worth keeping beyond today that are NOT yet \
     recorded anywhere: decisions, corrections, recurring user preferences, \
     unresolved threads. Write none if everything durable is already recorded.";

/// The summary turn's prompt: [`SUMMARY_PROMPT`], then the action list
/// when there is one (ADR-044 §2). Mirror of `summaryPrompt` in the
/// WhatsApp bot's chat_engine.ts.
pub fn summary_prompt(actions: Option<&str>) -> String {
    match actions.map(str::trim).filter(|a| !a.is_empty()) {
        Some(a) => format!("{SUMMARY_PROMPT}\n\n{a}"),
        None => SUMMARY_PROMPT.to_string(),
    }
}

/// Poll `path` from byte `from` until a `compact_boundary` record appears
/// (true) or `timeout` passes (false).
async fn wait_for_compaction(path: &Path, from: u64, timeout: Duration) -> bool {
    let start = Instant::now();
    let mut tracker = crate::turn_tracker::TurnTracker::new();
    let mut offset = from;
    loop {
        let mut buf = Vec::new();
        if let Ok(mut f) = tokio::fs::File::open(path).await {
            if f.seek(SeekFrom::Start(offset)).await.is_ok() {
                let _ = f.read_to_end(&mut buf).await;
            }
        }
        // Feed only complete lines; a partial last line is read again.
        if let Some(end) = buf.iter().rposition(|b| *b == b'\n') {
            offset += (end + 1) as u64;
            let compacted = tracker
                .feed(&String::from_utf8_lossy(&buf[..=end]))
                .iter()
                .any(|e| matches!(e, crate::turn_tracker::TrackEvent::Compacted { .. }));
            if compacted {
                return true;
            }
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Split the summary reply into (summary, durable). The DURABLE header is
/// matched line-anchored (last occurrence wins); a missing header, an empty
/// body, or a literal "none" yields no durable section. Mirrored in
/// messaging/whatsapp `splitRotationReply`; shared vectors in
/// `core/testdata/rotation_reply_vectors.json`.
pub(crate) fn split_rotation_reply(reply: &str) -> (String, Option<String>) {
    fn header_rest<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let t = line.trim();
        // byte-safe: get() returns None off a char boundary (e.g. a line
        // starting with a multibyte glyph), which is correctly "no header"
        let head = t.get(..name.len())?;
        if head.eq_ignore_ascii_case(name) {
            t.get(name.len()..)?.strip_prefix(':')
        } else {
            None
        }
    }
    let lines: Vec<&str> = reply.lines().collect();
    let Some(durable_idx) = (0..lines.len()).rev().find(|&i| header_rest(lines[i], "DURABLE").is_some())
    else {
        return (reply.trim().to_string(), None);
    };

    let mut durable_parts: Vec<&str> = Vec::new();
    if let Some(rest) = header_rest(lines[durable_idx], "DURABLE") {
        durable_parts.push(rest);
    }
    durable_parts.extend(&lines[durable_idx + 1..]);
    let durable = durable_parts.join("\n").trim().to_string();
    let durable = match durable.trim_end_matches('.').to_ascii_lowercase().as_str() {
        "" | "none" => None,
        _ => Some(durable),
    };

    let head = &lines[..durable_idx];
    let summary = match (0..head.len()).find(|&i| header_rest(head[i], "SUMMARY").is_some()) {
        Some(i) => {
            let mut parts: Vec<&str> = Vec::new();
            if let Some(rest) = header_rest(head[i], "SUMMARY") {
                parts.push(rest);
            }
            parts.extend(&head[i + 1..]);
            parts.join("\n").trim().to_string()
        }
        None => head.join("\n").trim().to_string(),
    };
    (summary, durable)
}

/// Resolve the operator's timezone for scheduling. Reads `NUCLEUS_TZ`,
/// then `TZ`, falling back to UTC if neither parses. In real deployments
/// `NUCLEUS_TZ` is always set (the launchd plist + dotenv populate it),
/// so the fallback only ever fires in tests.
pub fn nucleus_tz() -> chrono_tz::Tz {
    nucleus_tz_from([std::env::var("NUCLEUS_TZ").ok(), std::env::var("TZ").ok()])
}

fn nucleus_tz_from(candidates: [Option<String>; 2]) -> chrono_tz::Tz {
    for c in candidates.iter().flatten() {
        if c.is_empty() {
            continue;
        }
        if let Ok(tz) = c.parse::<chrono_tz::Tz>() {
            return tz;
        }
    }
    chrono_tz::UTC
}

/// How long from now until the next daily compaction: the next 04:00 in
/// [`nucleus_tz`]. Mirror of the WhatsApp bot's `msUntilNextCompaction`.
///
/// Testing override: `NUCLEUS_COMPACTION_TEST_DELAY_SECONDS=<n>` (a positive
/// integer) makes it n seconds, to run the compaction end to end on a live
/// bot without waiting for 04:00. Leave it unset in production.
pub fn duration_until_next_compaction() -> Duration {
    if let Ok(s) = std::env::var("NUCLEUS_COMPACTION_TEST_DELAY_SECONDS") {
        if let Ok(secs) = s.parse::<u64>() {
            if secs > 0 {
                return Duration::from_secs(secs);
            }
        }
    }
    duration_until_next_4am(chrono::Utc::now(), nucleus_tz())
}

/// Compute how long from `now_utc` until the next 04:00 in `tz`. Pulled
/// out so we can unit-test the wraparound (e.g. it's 03:30 → 30min; it's
/// 04:30 → 23h30m).
fn duration_until_next_4am(now_utc: chrono::DateTime<chrono::Utc>, tz: chrono_tz::Tz) -> Duration {
    use chrono::{Datelike, TimeZone};
    let now_local = now_utc.with_timezone(&tz);
    let today_4am = tz
        .with_ymd_and_hms(now_local.year(), now_local.month(), now_local.day(), 4, 0, 0)
        .single();
    let target_local = match today_4am {
        Some(t) if now_local < t => t,
        _ => {
            let tomorrow = now_local.date_naive() + chrono::Duration::days(1);
            tz.with_ymd_and_hms(tomorrow.year(), tomorrow.month(), tomorrow.day(), 4, 0, 0)
                .single()
                .unwrap_or_else(|| now_local + chrono::Duration::hours(24))
        }
    };
    let target_utc = target_local.with_timezone(&chrono::Utc);
    let delta = target_utc - now_utc;
    // Clamp to a sane lower bound — a negative delta would mean we
    // somehow computed a target in the past; fall back to a full day.
    if delta.num_seconds() <= 0 {
        Duration::from_secs(24 * 60 * 60)
    } else {
        Duration::from_secs(delta.num_seconds() as u64)
    }
}

/// Reduce arbitrary chat-id strings into safe tmux window names: lowercase
/// alphanumeric + dash, max 16 chars.
fn sanitize_window_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    cleaned.chars().take(16).collect()
}

// ---- internals ----

pub(crate) fn build_claude_args(
    session_id: &str,
    resuming: bool,
    opts: &SpawnOptions,
    model_override: Option<&str>,
) -> Vec<String> {
    // ADR-049 §6 step 2: in a test instance every session starts without
    // the Claude account's connector tools. Added here, where the arguments
    // of every session are built, so no caller can leave it out.
    let disallowed_tools =
        crate::instance::session_deny_rules(&opts.disallowed_tools, &opts.workspace_root, opts.state_root.as_deref());
    let mut args: Vec<String> = if resuming {
        vec!["--resume".into(), session_id.into()]
    } else {
        vec!["--session-id".into(), session_id.into()]
    };
    // The session's model parameter (ADR-049 package "runner"), replaced
    // by the fallback model on the fallback retry (fable-5 incident). Every
    // caller passes `None` today, so normal spawns pass no --model and
    // inherit the operator's configured/default model.
    if let Some(model) = model_override.or(opts.model.as_deref()) {
        args.push("--model".into());
        args.push(model.into());
    }
    if let Some(mode) = opts.permission_mode {
        args.push("--permission-mode".into());
        args.push(mode.as_arg().into());
    }
    if let Some(ref prompt) = opts.append_system_prompt {
        args.push("--append-system-prompt".into());
        args.push(prompt.clone());
    }
    // ADR-041 layer 2: the profile's write sandbox. It only narrows (or
    // keeps the sandbox off), so the no-tools session gets it too. ADR-049
    // C4: the same value carries Nucleus's status line, the skill-use hook
    // and the file-tool deny rules of the program's folder, only for a
    // session that cannot write the program (`session_settings`).
    if let Some(settings) = c4_settings(opts) {
        args.push("--settings".into());
        args.push(settings);
    }
    if opts.no_tools {
        // Nothing that grants a tool, a directory or a skill: the denylist
        // is kept (it grants nothing), everything else is left out.
        args.extend(["--tools".into(), String::new(), "--strict-mcp-config".into(), "--disable-slash-commands".into()]);
        if !disallowed_tools.is_empty() {
            args.push("--disallowed-tools".into());
            args.push(disallowed_tools.join(" "));
        }
        return args;
    }
    // A session whose working folder is not the Nucleus workspace (a run's
    // clone, a profile's question folder, any other folder a worker runs
    // in) loads no settings, hooks, skills or MCP servers of that folder:
    // only the user's (the instance's configuration folder) and the
    // `--settings` value above. Its content comes from a repository or a
    // builder, not from the operator (review of the first real run, H1/H2).
    // Checked with Claude Code 2.1.330: a SessionStart hook and a status
    // line in `<folder>/.claude/settings*.json`, a project skill and a
    // server in `<folder>/.mcp.json` (with `enableAllProjectMcpServers`)
    // were all left out.
    if outside_workspace(opts) {
        args.extend(["--setting-sources".into(), "user".into(), "--strict-mcp-config".into()]);
    }
    for dir in &opts.add_dirs {
        args.push("--add-dir".into());
        args.push(dir.to_string_lossy().into_owned());
    }
    // Operator-private skills live in `<workspace>/.nucleus/.claude/skills`;
    // Claude Code loads `.claude/skills/` from every `--add-dir` directory, so
    // every Nucleus session in the workspace (fresh and `--resume` alike)
    // gets `.nucleus` added. Skipped when the directory is absent, already
    // listed explicitly, or the session runs outside the workspace (never
    // `<clone>/.nucleus`, review M1).
    if let Some(private) = private_add_dir(opts) {
        args.push("--add-dir".into());
        args.push(private.to_string_lossy().into_owned());
    }
    if !disallowed_tools.is_empty() {
        args.push("--disallowed-tools".into());
        args.push(disallowed_tools.join(" "));
    }
    // ADR-049 package 2: a test instance's allow list holds no MCP tool.
    let allowed = crate::instance::session_allowed_tools(
        &opts.allowed_tools,
        crate::instance::session_instance(&opts.workspace_root, opts.state_root.as_deref()).test,
    );
    if !allowed.is_empty() {
        args.push("--allowed-tools".into());
        args.push(allowed.join(" "));
    }
    args
}

/// `<workspace>/.nucleus` when it exists and `opts.add_dirs` does not already
/// name it (compared after canonicalization, so `./.nucleus` and an absolute
/// path to the same directory count as one).
/// ADR-049 C4: the session's `--settings` value (see `session_settings`):
/// the program is this process's binary, the root the instance root.
pub(crate) fn c4_settings(opts: &SpawnOptions) -> Option<String> {
    let fallback = opts.state_root.as_deref().unwrap_or(&opts.workspace_root);
    let root = crate::session_settings::instance_root(fallback);
    let program = crate::session_settings::program();
    let claude_dir = opts
        .env
        .iter()
        .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        .map(|(_, v)| PathBuf::from(v))
        .unwrap_or_else(|| crate::instance::claude_home(&root));
    crate::session_settings::build(crate::session_settings::Session {
        sandbox: opts.sandbox.as_ref().map(|spec| spec.sandbox.settings_value(spec.profile)),
        program: program.as_deref(),
        root: &root,
        cwd: &opts.workspace_root,
        no_tools: opts.no_tools,
        claude_dir: Some(&claude_dir),
    })
    .settings
}

/// True when the session's working folder is not its Nucleus workspace:
/// a folder Nucleus trusts by code ([`crate::runner::trust`]), or a state
/// root (the workspace) that is another folder than the working one.
pub(crate) fn outside_workspace(opts: &SpawnOptions) -> bool {
    if opts.trust_folder.is_some() {
        return true;
    }
    let Some(state) = opts.state_root.as_deref() else { return false };
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(state) != canon(&opts.workspace_root)
}

/// The instance root and the place of a start, for
/// [`crate::runner::start_problems`].
fn start_place(opts: &SpawnOptions) -> (PathBuf, crate::runner::start_problems::StartPlace) {
    let root = crate::session_settings::instance_root(opts.state_root.as_deref().unwrap_or(&opts.workspace_root));
    let config_dir = opts
        .env
        .iter()
        .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        .map(|(_, v)| PathBuf::from(v))
        .unwrap_or_else(|| crate::instance::claude_home(&root));
    let mut added = opts.add_dirs.clone();
    added.extend(private_add_dir(opts));
    (root, crate::runner::start_problems::StartPlace { config_dir, cwd: opts.workspace_root.clone(), added })
}

fn private_add_dir(opts: &SpawnOptions) -> Option<PathBuf> {
    if outside_workspace(opts) {
        return None;
    }
    let private = crate::skills::private_dir(&opts.workspace_root);
    if !private.is_dir() {
        return None;
    }
    let canonical = std::fs::canonicalize(&private).unwrap_or_else(|_| private.clone());
    let already_listed = opts.add_dirs.iter().any(|d| {
        d == &private || std::fs::canonicalize(d).map(|c| c == canonical).unwrap_or(false)
    });
    (!already_listed).then_some(private)
}

/// The directory name Claude Code gives a working directory under
/// `~/.claude/projects/`: every character that is not an ASCII letter or digit
/// becomes `-` (so `/w/acme__widget/.x` is `-w-acme--widget--x`). Replacing
/// only `/` was enough for the workspace root, but not for the issue
/// pipeline's worktrees (ADR-036), whose paths contain `_` and `.`.
pub fn project_dir_name(dir: &Path) -> String {
    dir.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

pub(crate) fn transcript_path_for(workspace_root: &Path, session_id: &str) -> PathBuf {
    let encoded = project_dir_name(workspace_root);
    // `~/.claude/projects`, or a test instance's own configuration folder
    // (ADR-049 package 2, crate::instance::claude_home).
    crate::instance::claude_projects_dir(workspace_root).join(encoded).join(format!("{}.jsonl", session_id))
}

/// The variable that keeps Claude Code from updating itself during a
/// Nucleus session.
pub const NO_AUTO_UPDATE: (&str, &str) = ("DISABLE_AUTOUPDATER", "1");

/// The start environment of a session's `claude` process: the one
/// environment of every runner ([`crate::runner::session_env`]) with this
/// runner's own variable, `CLAUDE_CONFIG_DIR` of a test instance.
pub(crate) fn session_env(opts: &SpawnOptions) -> Result<Vec<(String, String)>> {
    session_env_with(opts, crate::runner::account::missing_in_process())
}

/// [`session_env`] with the account variables this process lacks given
/// (tests inject them).
pub(crate) fn session_env_with(opts: &SpawnOptions, account: Vec<(String, String)>) -> Result<Vec<(String, String)>> {
    // ADR-049 package 2: a test instance's sessions use their own Claude
    // Code configuration folder inside the workspace root (settings, hooks,
    // login, transcripts, skills, CLAUDE.md, .claude.json), whatever the
    // caller passed. A live session's environment is not touched (P2-07).
    let mut runner_vars = match session_config_dir(opts)? {
        Some(dir) => vec![("CLAUDE_CONFIG_DIR".to_string(), dir.to_string_lossy().into_owned())],
        None => vec![],
    };
    // Review of the first real run, M4/M5: a Nucleus session never updates
    // the shared program mid-run (2.1.327 updated itself to 2.1.330 during
    // the first run and every workspace-root start failed afterwards).
    // Claude Code documents `DISABLE_AUTOUPDATER` as the switch that turns
    // off its background auto-updates (its settings documentation; the
    // 2.1.330 program's own text: it "turns off BACKGROUND auto-updates
    // only"). The operator updates by hand (implementation notes, runbook).
    runner_vars.push((NO_AUTO_UPDATE.0.to_string(), NO_AUTO_UPDATE.1.to_string()));
    Ok(crate::runner::session_env(opts, runner_vars, account))
}

/// The `CLAUDE_CONFIG_DIR` of a session (a test instance only), created
/// with mode 0700. None for a live instance.
pub(crate) fn session_config_dir(opts: &SpawnOptions) -> Result<Option<PathBuf>> {
    let Some(dir) = crate::instance::claude_config_dir(&opts.workspace_root, opts.state_root.as_deref()) else {
        return Ok(None);
    };
    if !dir.is_dir() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    }
    Ok(Some(dir))
}

/// True when a window with id `target` (`@N`) exists on the tmux server.
/// False when it does not, or when no server is running.
pub async fn window_exists(target: &str) -> bool {
    match Command::new("tmux")
        .args(["list-windows", "-a", "-F", "#{window_id}"])
        .output()
        .await
    {
        Ok(out) if out.status.success() => window_listed(&String::from_utf8_lossy(&out.stdout), target),
        _ => false,
    }
}

/// True when `listing` (one `#{window_id}` per line) contains `target` exactly.
fn window_listed(listing: &str, target: &str) -> bool {
    listing.lines().any(|line| line.trim() == target)
}

async fn ensure_tmux_session(name: &str) -> Result<()> {
    let account = crate::runner::account::account_name();
    let has = Command::new("tmux")
        .args(["has-session", "-t", name])
        .output()
        .await?;
    if !has.status.success() {
        // The server a new session may start inherits this process's
        // environment and passes it to every window it opens; it must not carry
        // a session's identity (crate::proc_tree::SESSION_VARS). It does carry
        // USER and LOGNAME (Rule 5), from the account database when this
        // process lacks them.
        let mut cmd = Command::new("tmux");
        cmd.args(["new-session", "-d", "-s", name]);
        for var in crate::proc_tree::SESSION_VARS {
            cmd.env_remove(var);
        }
        for (k, v) in crate::runner::account::missing_account_vars(|k| std::env::var(k).ok(), account.as_deref()) {
            cmd.env(k, v);
        }
        let out = cmd.output().await?;
        // Two spawns that start at the same moment both see "no session" and
        // both run new-session; the second fails with "duplicate session". The
        // session exists either way, which is all this function promises.
        if !out.status.success()
            && !String::from_utf8_lossy(&out.stderr).contains("duplicate session")
        {
            anyhow::bail!(
                "tmux new-session failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    ensure_tmux_account_env(&[], account.as_deref()).await;
    Ok(())
}

/// A tmux server keeps the environment it started with: a server that an
/// earlier process without USER started gives every later window no USER,
/// whatever the process that opens the window has (seen on a real machine).
/// Read the server's global environment and set the missing account
/// variables in it, so this and every later window carry them. Best-effort:
/// the window's own start environment also carries them when this process
/// lacks them ([`session_env`]).
/// `server`: extra tmux arguments that select the server (none: the default
/// server, as every other tmux command here).
async fn ensure_tmux_account_env(server: &[&str], account: Option<&str>) {
    let Ok(out) = Command::new("tmux").args(server).args(["show-environment", "-g"]).output().await else { return };
    if !out.status.success() {
        return;
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    for (k, v) in crate::runner::account::missing_in_tmux_listing(&listing, account) {
        tracing::info!(var = %k, "tmux server lacks {k}; setting it from the account database");
        let _ = Command::new("tmux").args(server).args(["set-environment", "-g", &k, &v]).output().await;
    }
}

/// The longest a session's start may take on its permit: the creation of
/// its window (`tmux new-window`) or the start of a windowless runner's
/// process (package S3).
pub const SESSION_START_MAX: Duration = Duration::from_secs(10);

/// The permit of a session's start or prompt (package S3); none for a
/// session the node daemon starts for the primary (reason (b)).
pub(crate) fn session_permit(opts: &SpawnOptions, kind: crate::swarm::gate::ActionKind, max: Duration) -> Result<Option<crate::swarm::gate::Permit>> {
    if opts.local_review.is_some() {
        anyhow::ensure!(opts.no_tools && opts.runner == RunnerId::ClaudeCode, "a local review must have no tools and keep the approvals hook");
        return Ok(None);
    }
    if opts.placed_by_primary {
        return Ok(None);
    }
    crate::swarm::gate::act(&opts.workspace_root, &crate::swarm::gate::Action { kind, max }).map(Some)
}

/// The `claude` binary a session starts: the options' program (hash checked
/// right before the start) or [`claude_bin`].
fn claude_program(opts: &SpawnOptions) -> Result<String> {
    match &opts.program {
        Some(p) => Ok(p.checked_path()?.to_string_lossy().into_owned()),
        None => Ok(claude_bin()),
    }
}

fn supports_swarm_sandbox(version: &str) -> bool {
    let Some(version) = version.split_whitespace().next() else { return false };
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts.is_some_and(|parts| parts.len() == 3 && parts.as_slice() >= &[2, 1, 295])
}

async fn swarm_claude_program(name: &str) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let path = Path::new(name);
    let path = if path.is_absolute() {
        path.canonicalize().ok()
    } else if path.components().count() == 1 {
        std::env::var_os("PATH").into_iter().flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .filter(|dir| dir.is_absolute()).map(|dir| dir.join(path))
            .find(|candidate| candidate.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
            .and_then(|candidate| candidate.canonicalize().ok())
    } else {
        None
    }.context("swarm-session-sandbox-version: cannot resolve the Claude Code executable")?;
    let output = tokio::time::timeout(Duration::from_secs(5),
        Command::new(&path).arg("--version").kill_on_drop(true).output()).await
        .context("swarm-session-sandbox-version: Claude Code version check timed out")?
        .context("swarm-session-sandbox-version: Claude Code version check failed")?;
    anyhow::ensure!(output.status.success() && supports_swarm_sandbox(&String::from_utf8_lossy(&output.stdout)),
        "swarm-session-sandbox-version: Claude Code 2.1.295 or later is required");
    Ok(path.to_string_lossy().into_owned())
}

/// The `tmux new-window` arguments that start `claude` for a session: the
/// shell command `cd <root> && env <vars> <claude> <args>`.
pub(crate) fn new_window_args(
    opts: &SpawnOptions,
    session_id: &str,
    resuming: bool,
    window_name: &str,
    model_override: Option<&str>,
    env: &[(String, String)],
    bin: &str,
) -> Result<Vec<String>> {
    let claude_args = build_claude_args(session_id, resuming, opts, model_override);
    let inner = format!(
        "cd {} && {}{} {}",
        shell_quote(&opts.workspace_root.to_string_lossy()),
        env_prefix(env)?,
        shell_quote(bin),
        claude_args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
    );
    Ok(vec![
        "new-window".into(),
        "-t".into(),
        opts.tmux_session.clone(),
        "-n".into(),
        window_name.into(),
        "-P".into(),
        "-F".into(),
        "#{window_id}".into(),
        inner,
    ])
}

/// The text of the session's `.claude.json` (`$CLAUDE_CONFIG_DIR/.claude.json`
/// with the session's or this process's `CLAUDE_CONFIG_DIR`, else
/// `~/.claude.json`), or `None` when it cannot be read. Read only.
fn read_claude_json(env: &[(String, String)]) -> Option<String> {
    let dir = env
        .iter()
        .rev()
        .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|v| !v.is_empty()));
    let path = match dir {
        Some(d) => PathBuf::from(d).join(".claude.json"),
        None => PathBuf::from(std::env::var("HOME").ok()?).join(".claude.json"),
    };
    std::fs::read_to_string(path).ok()
}

/// How long the start waits for the one-time auto-mode notice to appear
/// after the input prompt showed. Claude Code 2.1.327 appends it 800 ms
/// after its screen starts, after loading two modules.
const AUTO_NOTICE_APPEAR: Duration = Duration::from_secs(8);
/// How long the screen must stay unchanged after the notice showed.
const AUTO_NOTICE_SETTLE: Duration = Duration::from_secs(1);
/// The whole wait's bound.
const AUTO_NOTICE_MAX: Duration = Duration::from_secs(15);

/// Wait until the one-time auto-mode notice has rendered and the screen has
/// been unchanged for `settle`; return `Ok(true)`. `Ok(false)` when the
/// notice did not appear within `appear` (nothing to wait for). The wait
/// ends at `max` in any case. The start has already seen a ready input
/// prompt, so no failure rule of the start-screen table is evaluated here
/// (a resumed conversation on screen can quote their texts). The notice
/// takes no key, and nothing is typed or pressed here.
async fn wait_out_auto_mode_notice(target: &str, appear: Duration, settle: Duration, max: Duration) -> Result<bool> {
    #[cfg(test)] tests::start_event("auto-enter");
    let start = Instant::now();
    let mut seen = false;
    let mut last = String::new();
    let mut last_change = Instant::now();
    loop {
        let pane = Command::new("tmux")
            .args(["capture-pane", "-t", target, "-p"])
            .output()
            .await
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if pane != last {
            last = pane;
            last_change = Instant::now();
        }
        if !seen && crate::runner::start_screens::shows_auto_mode_notice(&last) {
            #[cfg(test)] tests::start_event("auto-seen");
            seen = true;
            last_change = Instant::now();
        }
        if seen && last_change.elapsed() >= settle {
            #[cfg(test)] {
                *tests::AUTO_STILL.lock().unwrap() = Some(last_change.elapsed());
                tests::start_event("auto-settled");
            }
            return Ok(true);
        }
        if !seen && start.elapsed() >= appear {
            return Ok(false);
        }
        if start.elapsed() >= max {
            tracing::warn!(target, "the auto-mode notice screen did not settle within {max:?}; going on");
            return Ok(seen);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn send_keys(target: &str, key: &str) -> Result<()> {
    let e = Command::new("tmux")
        .args(["send-keys", "-t", target, key])
        .output()
        .await?;
    if !e.status.success() {
        anyhow::bail!(
            "tmux send-keys {key} failed: {}",
            String::from_utf8_lossy(&e.stderr).trim()
        );
    }
    Ok(())
}

/// Short recognizable prefix of the draft's first non-empty line, used to
/// tell "our text is still sitting in the input" apart from every other
/// ❯-prefixed row the TUI can show (permission pickers, placeholders).
/// Matching on OUR text matters: a naive "input row not empty → press Enter
/// again" would auto-accept the default option of a permission dialog.
pub(crate) fn draft_fragment(content: &str) -> String {
    content
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(24)
        .collect()
}

/// Text after the LAST ❯ glyph on screen (trimmed), or None when no ❯ row is
/// visible. The last one is the live input row — submitted messages re-render
/// in the scrollback with a ❯ prefix too, so anything above it is history,
/// and treating history as "the draft is still there" made the verifier
/// false-fail after every successful submit (E2E, 2026-07-18) — which would
/// have re-pasted duplicate messages via the recovery ladder.
pub(crate) fn last_prompt_row(pane: &str) -> Option<String> {
    let mut row = None;
    for line in pane.lines() {
        if let Some(rest) = line.trim_start().strip_prefix('❯') {
            row = Some(rest.trim().to_string());
        }
    }
    row
}

/// Head and tail markers for the pasted content.
///
/// The input box is a few rows tall, so a long payload scrolls and only its
/// TAIL stays on screen — the first line is never visible. Matching the head
/// alone made the verifier read every tall paste as "submit landed", so a
/// wedged fire sat with the prompt unsent while `ask` waited out its full
/// timeout (2026-08-28). Matching either end covers the short and tall shape.
pub(crate) fn draft_fragments(content: &str) -> (String, String) {
    let head = draft_fragment(content);
    let trimmed = content.trim_end();
    let n = trimmed.chars().count();
    let tail: String = trimmed.chars().skip(n.saturating_sub(24)).collect();
    (head, tail)
}

/// Drop every whitespace character.
///
/// The TUI hard-wraps a long line across pane rows, so a literal substring of
/// the payload does not survive `capture-pane` — the wrap inserts a newline
/// and an indent in the middle of it. Comparing with whitespace removed makes
/// the match immune to where the wrap lands.
pub(crate) fn squash_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The live input box: everything from the LAST ❯ row to the bottom of the
/// pane. A submitted message re-renders above that row in the scrollback, so
/// this region holds only what is still unsent.
pub(crate) fn live_input_region(pane: &str) -> Option<String> {
    let lines: Vec<&str> = pane.lines().collect();
    let idx = lines.iter().rposition(|l| l.trim_start().starts_with('❯'))?;
    let mut out = lines[idx]
        .trim_start()
        .strip_prefix('❯')
        .unwrap_or("")
        .trim()
        .to_string();
    for l in &lines[idx + 1..] {
        out.push('\n');
        out.push_str(l.trim());
    }
    Some(out)
}

/// Pure predicate behind [`wait_for_draft_gone`]: does the pane's live input
/// row still carry OUR draft? Multiline pastes can render as a
/// "[Pasted text #N +K lines]" chip instead of the literal draft — the
/// caller pasted into an empty input, so a lingering chip is equally "our
/// draft unsent". Matching on our fragment (never mere non-emptiness) is
/// what keeps the recovery ladder from pressing Enter into a permission
/// picker. Mirrored in messaging/whatsapp `draftStuck`; shared vectors in
/// `core/testdata/submit_verify_vectors.json`.
pub(crate) fn draft_stuck(pane: &str, head: &str, tail: &str) -> bool {
    let Some(region) = live_input_region(pane) else {
        return false;
    };
    if region.contains("[Pasted text") {
        return true;
    }
    let region = squash_ws(&region);
    let head = squash_ws(head);
    let tail = squash_ws(tail);
    (!head.is_empty() && region.contains(&head)) || (!tail.is_empty() && region.contains(&tail))
}

/// Poll until OUR draft is VISIBLE in the live input row — the input landed
/// and Enter will mean something. False on deadline; the caller presses on so
/// the recovery ladder still gets its turn.
async fn wait_for_draft_present(target: &str, head: &str, tail: &str, deadline: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < deadline {
        if let Ok(out) = Command::new("tmux")
            .args(["capture-pane", "-t", target, "-p"])
            .output()
            .await
        {
            let pane = String::from_utf8_lossy(&out.stdout);
            if draft_stuck(&pane, head, tail) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tracing::warn!(target, "typed input never appeared in the input row within the deadline");
    false
}

/// Poll until the LIVE INPUT ROW no longer carries the draft fragment — the
/// submit landed (or the TUI moved to turn view). False on deadline: the
/// draft is still sitting unsent in the input.
async fn wait_for_draft_gone(target: &str, head: &str, tail: &str, deadline: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < deadline {
        if let Ok(out) = Command::new("tmux")
            .args(["capture-pane", "-t", target, "-p"])
            .output()
            .await
        {
            let pane = String::from_utf8_lossy(&out.stdout);
            if !draft_stuck(&pane, head, tail) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    false
}

/// Did claude append a USER entry carrying `marker` past byte `from`?
///
/// Byte growth alone proves nothing: a transcript collects `attachment`,
/// `mode`, `permission-mode`, `atis-latch`, `file-history-snapshot`,
/// `ai-title`, `system` and `cost-state` records, and a single fire's file
/// holds far more of those than user turns. Any one of them would have
/// "confirmed" a prompt that was never sent — the exact silent loss this
/// check exists to catch. So parse the appended lines and demand our own
/// text back.
#[cfg(test)]
async fn transcript_has_user_marker(path: &Path, from: u64, marker: &str) -> bool {
    let Ok(bytes) = tokio::fs::read(path).await else {
        return false;
    };
    if bytes.len() as u64 <= from {
        return false;
    }
    let tail = String::from_utf8_lossy(&bytes[from as usize..]);
    for line in tail.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue; // a partially-written last line; the next poll retries
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("user") {
            continue;
        }
        let content = v.pointer("/message/content");
        let text = match content {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        if squash_ws(&text).contains(&squash_ws(marker)) {
            return true;
        }
    }
    false
}

/// Is OUR draft currently visible in the live input row?
async fn draft_present(target: &str, head: &str, tail: &str) -> bool {
    let Ok(out) = Command::new("tmux")
        .args(["capture-pane", "-t", target, "-p"])
        .output()
        .await
    else {
        return false;
    };
    draft_stuck(&String::from_utf8_lossy(&out.stdout), head, tail)
}

/// Markers for a TUI screen that is waiting on a keypress ANSWER rather than
/// holding a draft. Pressing Enter here picks the highlighted option.
const CHOICE_MARKERS: &[&str] = &[
    "Do you want to",
    "❯ 1.",
    "❯ 2.",
    "Yes, and don't ask again",
    "trust this folder",
    "Resume from summary",
    "Press up to edit queued messages",
];

/// `Some(marker)` when the pane is asking a question instead of showing our
/// draft. `None` means Enter is safe as far as the pane can tell.
///
/// Deliberately conservative: if our draft IS visible, nothing else on the
/// screen matters, because the input row owns the keystroke.
async fn pane_awaiting_choice(target: &str, head: &str, tail: &str) -> Option<String> {
    let out = Command::new("tmux")
        .args(["capture-pane", "-t", target, "-p"])
        .output()
        .await
        .ok()?;
    let pane = String::from_utf8_lossy(&out.stdout);
    if draft_stuck(&pane, head, tail) {
        return None;
    }
    let region = live_input_region(&pane)?;
    CHOICE_MARKERS
        .iter()
        .find(|m| region.contains(**m))
        .map(|m| (*m).to_string())
}

/// How long to wait for proof that a submit landed.
const SUBMIT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(6);

/// How long to wait for typed text to appear in the input row. Generous
/// because a TUI busy with startup work (MCP servers, a remote-control
/// handshake) can take tens of seconds to paint.
const INPUT_VISIBLE_TIMEOUT: Duration = Duration::from_secs(30);

// ---- typed input (ADR-033) ----
//
// A bracketed paste reaches the model wrapped in `<pasted_content id=…>`
// tags, and Claude Code treats pasted content as text the user may not have
// written. Typed input reaches it as a plain user prompt
// (`origin.kind = human`, `promptSource = typed`). Verified 2026-09-24 on
// Claude Code 2.1.281:
//
// - Typing the whole payload in one `send-keys` burst trips the TUI's
//   paste-detection heuristic: the first part of the text becomes a
//   collapsed paste and is dropped from the submitted prompt.
// - Typing it in chunks of up to 768 bytes with a short pause between
//   chunks submits the full text as typed input (see TYPE_CHUNK_BYTES). A
//   line feed (0x0A) inserts a newline in the input box and does not submit.
// - `send-keys -l` drops a trailing `;` from an argument (tmux parses it as a
//   command separator), so each chunk is sent as raw UTF-8 bytes with
//   `send-keys -H`.
// - `C-u` clears only the current line of a multi-line draft, so clearing a
//   draft takes `C-u` + `BSpace` once per line.

/// Bytes per typed chunk: one `send-keys -H` call, 10 ms apart. The TUI
/// treats one read of more than about 800 bytes as a paste and drops the
/// head of the text. Measured 2026-09-24 on Claude Code 2.1.281 with a
/// 64 KiB prompt on an idle machine: 64- to 768-byte chunks arrive as typed
/// input and 880-byte chunks do not; with a second session typing at the
/// same time, 512-byte chunks also turned into a paste, because chunks that
/// arrive while the TUI is busy are read together. The margin is the time
/// the TUI may stall before 800 bytes accumulate: about 140 ms at 128
/// bytes per 22 ms call. A 64 KiB prompt takes about 16 s at 128 bytes with
/// the echo check between chunks ([`type_with_flow_control`]). A chunk never
/// splits a UTF-8 character.
pub(crate) const TYPE_CHUNK_BYTES: usize = 128;
/// Pause between typed chunks.
pub(crate) const TYPE_CHUNK_PAUSE: Duration = Duration::from_millis(10);
/// Largest prompt Nucleus types into a session. Typing takes about 0.2 s
/// per KiB, and a prompt is instructions: data larger than this belongs in a
/// file the prompt names. [`Session::ask`] and [`Session::submit_typed`]
/// refuse a larger prompt.
pub const MAX_TYPED_PROMPT_BYTES: usize = 64 * 1024;
/// Largest input typed into a session by any path: a prompt of up to
/// [`MAX_TYPED_PROMPT_BYTES`] plus the date preamble and envelope headers
/// the code adds to it. [`type_and_submit_verified`] refuses more, so the
/// paths without a prompt check of their own (session-send) are bounded too.
pub const MAX_TYPED_INPUT_BYTES: usize = MAX_TYPED_PROMPT_BYTES + 1024;

/// Make `content` safe to type into the TUI: CRLF/CR become LF, a tab becomes
/// two spaces (Tab is a TUI key), and every other control character is
/// dropped (an ESC byte would start an escape sequence; ESC twice clears the
/// input, and ESC during a turn interrupts it).
pub(crate) fn sanitize_for_typing(content: &str) -> String {
    let unified = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(unified.len());
    for c in unified.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("  "),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Split `content` into chunks of at most `max_bytes` bytes, never inside a
/// UTF-8 character.
pub(crate) fn type_chunks(content: &str, max_bytes: usize) -> Vec<String> {
    let max_bytes = max_bytes.max(4);
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in content.chars() {
        if cur.len() + c.len_utf8() > max_bytes {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The tmux argument lists that type `content` into `target`, one
/// `send-keys -H` call per chunk; each chunk goes as raw UTF-8 bytes
/// because `send-keys -l` drops a trailing `;`. Pure.
pub(crate) fn type_invocations(target: &str, content: &str) -> Vec<Vec<String>> {
    type_chunks(content, TYPE_CHUNK_BYTES)
        .iter()
        .map(|chunk| {
            let mut args: Vec<String> = ["send-keys", "-t", target, "-H"].map(String::from).to_vec();
            args.extend(chunk.as_bytes().iter().map(|b| format!("{b:02x}")));
            args
        })
        .collect()
}

/// Flow control between typed chunks: after a chunk, wait until the pane
/// shows the tail of the text typed so far, so the next chunk is sent only
/// after the TUI has read the previous one. Chunks sent into a TUI that is
/// not reading them accumulate, and one read of more than about 800 bytes
/// becomes a paste. Poll interval of the echo check.
pub(crate) const TYPE_ECHO_POLL: Duration = Duration::from_millis(20);
/// Longest wait for one chunk's echo. On this bound the next chunk is sent
/// anyway and the stall is counted.
pub(crate) const TYPE_ECHO_WAIT: Duration = Duration::from_secs(2);
/// After this many stalls in one prompt, the rest is typed without waiting
/// (the pane does not show the typed text, for example because it turned
/// into a paste), so a 64 KiB prompt cannot take minutes.
pub(crate) const TYPE_ECHO_MAX_STALLS: usize = 3;
/// Characters of the typed text the pane must show.
const TYPE_ECHO_TAIL_CHARS: usize = 16;

/// What [`type_with_flow_control`] needs from tmux (a test double
/// implements it).
pub(crate) trait TypingIo {
    async fn send(&mut self, args: &[String]) -> Result<()>;
    async fn capture(&mut self) -> String;
    async fn sleep(&mut self, d: Duration);
    fn elapsed_since(&self, start: Duration) -> Duration;
    fn now(&self) -> Duration;
}

/// How a prompt was typed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypingStats {
    pub chunks: usize,
    /// Chunks whose echo did not appear within [`TYPE_ECHO_WAIT`].
    pub stalls: usize,
}

/// The last [`TYPE_ECHO_TAIL_CHARS`] non-whitespace characters of `typed`.
/// Empty when `typed` has none. Pure.
pub(crate) fn echo_tail(typed: &str) -> String {
    let squashed: Vec<char> = squash_ws(typed).chars().collect();
    squashed[squashed.len().saturating_sub(TYPE_ECHO_TAIL_CHARS)..].iter().collect()
}

/// Type `content` into `target` chunk by chunk with flow control.
pub(crate) async fn type_with_flow_control(
    target: &str,
    content: &str,
    io: &mut impl TypingIo,
) -> Result<TypingStats> {
    let invocations = type_invocations(target, content);
    let chunks = type_chunks(content, TYPE_CHUNK_BYTES);
    let mut stats = TypingStats { chunks: chunks.len(), stalls: 0 };
    let mut typed = String::new();
    for (i, (args, chunk)) in invocations.iter().zip(chunks.iter()).enumerate() {
        io.send(args).await?;
        typed.push_str(chunk);
        io.sleep(TYPE_CHUNK_PAUSE).await;
        // The last chunk needs no echo wait: the submit path waits for the
        // draft to be visible and settled.
        if i + 1 == chunks.len() || stats.stalls >= TYPE_ECHO_MAX_STALLS {
            continue;
        }
        let want = echo_tail(&typed);
        if want.is_empty() {
            continue;
        }
        let start = io.now();
        loop {
            if squash_ws(&io.capture().await).contains(&want) {
                break;
            }
            if io.elapsed_since(start) >= TYPE_ECHO_WAIT {
                stats.stalls += 1;
                break;
            }
            io.sleep(TYPE_ECHO_POLL).await;
        }
    }
    Ok(stats)
}

struct TmuxTyping<'a> {
    target: &'a str,
    origin: Instant,
}

impl TypingIo for TmuxTyping<'_> {
    async fn send(&mut self, args: &[String]) -> Result<()> {
        let out = Command::new("tmux").args(args).output().await?;
        if !out.status.success() {
            anyhow::bail!(
                "tmux send-keys -H failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
    async fn capture(&mut self) -> String {
        Command::new("tmux")
            .args(["capture-pane", "-t", self.target, "-p"])
            .output()
            .await
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }
    async fn sleep(&mut self, d: Duration) {
        tokio::time::sleep(d).await;
    }
    fn elapsed_since(&self, start: Duration) -> Duration {
        self.now().saturating_sub(start)
    }
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// Type `content` into `target` as keyboard input. Does not press Enter.
async fn type_into(target: &str, content: &str) -> Result<TypingStats> {
    let stats =
        type_with_flow_control(target, content, &mut TmuxTyping { target, origin: Instant::now() }).await?;
    if stats.stalls > 0 {
        tracing::warn!(
            target,
            stalls = stats.stalls,
            chunks = stats.chunks,
            "typed chunks were not echoed in time"
        );
    }
    Ok(stats)
}

/// Refuse a prompt over [`MAX_TYPED_PROMPT_BYTES`] with a clear error.
pub(crate) fn check_prompt_size(prompt: &str) -> Result<()> {
    check_size(prompt, MAX_TYPED_PROMPT_BYTES)
}

/// Refuse typed input over [`MAX_TYPED_INPUT_BYTES`] (a prompt with its
/// preamble and headers).
pub(crate) fn check_input_size(input: &str) -> Result<()> {
    check_size(input, MAX_TYPED_INPUT_BYTES)
}

fn check_size(text: &str, limit: usize) -> Result<()> {
    let n = text.len();
    if n > limit {
        anyhow::bail!(
            "prompt is {n} bytes; the limit for a typed prompt is {limit} bytes \
             (about {} s of typing). Split the input, or write it to a file and name the file \
             in the prompt",
            limit / 16_384
        );
    }
    Ok(())
}

/// Remove a draft of `lines` lines from the input box without ESC.
async fn clear_draft(target: &str, lines: usize) -> Result<()> {
    for _ in 0..=lines {
        send_keys(target, "C-u").await?;
        send_keys(target, "BSpace").await?;
    }
    Ok(())
}

/// How the harness accepted a submitted input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptedVia {
    /// A user prompt record.
    Prompt,
    /// Queued while the session was busy (`queue-operation` enqueue).
    Queued,
    /// Absorbed into the running turn (`queued_command` attachment).
    Absorbed,
}

/// What [`transcript_acceptance`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acceptance {
    pub via: AcceptedVia,
    /// `promptSource` of the user record carrying the marker (`typed` for
    /// typed input); `pasted` when that record has no such field and its
    /// text is wrapped in `<pasted_content`; `None` for queued or absorbed
    /// input (those records carry no source).
    pub prompt_source: Option<String>,
}

impl Acceptance {
    /// The harness recorded the prompt as something other than typed input.
    pub fn arrived_pasted(&self) -> bool {
        self.prompt_source.as_deref().is_some_and(|s| s != "typed")
    }
}

/// The first record of `appended` that carries `marker` as a prompt, a
/// queued input or an absorbed input. Pure; mirror of the WhatsApp bot's
/// `transcriptAcceptance`.
pub(crate) fn transcript_acceptance(appended: &str, marker: &str) -> Option<Acceptance> {
    let want = squash_ws(marker);
    if want.is_empty() {
        return None;
    }
    for line in appended.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let (text, via) = match v.get("type").and_then(|t| t.as_str()) {
            Some("user") => {
                let text = match v.pointer("/message/content") {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(serde_json::Value::Array(items)) => items
                        .iter()
                        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => continue,
                };
                (text, AcceptedVia::Prompt)
            }
            Some("queue-operation") => match v.get("content").and_then(|c| c.as_str()) {
                Some(t) => (t.to_string(), AcceptedVia::Queued),
                None => continue,
            },
            Some("attachment") => match v.pointer("/attachment/prompt").and_then(|c| c.as_str()) {
                Some(t) => (t.to_string(), AcceptedVia::Absorbed),
                None => continue,
            },
            _ => continue,
        };
        if !squash_ws(&text).contains(&want) {
            continue;
        }
        let prompt_source = match via {
            AcceptedVia::Prompt => v
                .get("promptSource")
                .and_then(|p| p.as_str())
                .map(str::to_string)
                .or_else(|| text.contains("<pasted_content").then(|| "pasted".to_string())),
            _ => None,
        };
        return Some(Acceptance { via, prompt_source });
    }
    None
}

/// Did the harness accept `marker` past byte `from`? See
/// [`transcript_acceptance`].
async fn transcript_accepted_marker(path: &Path, from: u64, marker: &str) -> Option<Acceptance> {
    let bytes = tokio::fs::read(path).await.ok()?;
    if bytes.len() as u64 <= from {
        return None;
    }
    transcript_acceptance(&String::from_utf8_lossy(&bytes[from as usize..]), marker)
}

/// What a verified typed submit observed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubmitOutcome {
    /// How the input was accepted; `None` without a transcript to check.
    pub acceptance: Option<Acceptance>,
    /// Typed chunks whose echo did not appear in time.
    pub typing_stalls: usize,
}

impl SubmitOutcome {
    pub fn arrived_pasted(&self) -> bool {
        self.acceptance.as_ref().is_some_and(Acceptance::arrived_pasted)
    }
}

/// Type `content` into `target` and submit it, verifying the submit landed.
///
/// Recovery ladder: Enter, a bare second Enter, then (only while our draft is
/// still visible) clear and retype. Never Enter into a picker. The
/// transcript is the proof when the caller has one: a user prompt, a
/// `queue-operation` enqueue or a `queued_command` attachment carrying the
/// draft's head. Input typed while the session is busy is queued by the
/// harness, which is the intended behavior for mid-turn messages.
///
/// Refuses content over [`MAX_TYPED_INPUT_BYTES`] before typing, whichever
/// caller submits it. A prompt the transcript records as other than typed
/// input is logged and reported in the returned [`SubmitOutcome`].
pub(crate) async fn type_and_submit_verified(
    target: &str,
    content: &str,
    transcript: Option<(&Path, u64)>,
) -> Result<SubmitOutcome> {
    let content = sanitize_for_typing(content);
    check_input_size(&content)?;
    let (head, tail) = draft_fragments(&content);
    let lines = content.lines().count();
    if let Some(dialog) = pane_awaiting_choice(target, &head, &tail).await {
        anyhow::bail!(
            "input blocked: the pane is showing a prompt ({dialog}) — refusing to type into it \
             (target {target})"
        );
    }
    let mut stalls = type_into(target, &content).await?.stalls;
    wait_for_draft_present(target, &head, &tail, INPUT_VISIBLE_TIMEOUT).await;
    wait_for_input_settled(target, Duration::from_millis(250), Duration::from_secs(10)).await?;

    for rung in 0..3u8 {
        if rung == 2 {
            if !draft_present(target, &head, &tail).await {
                anyhow::bail!(
                    "input wedged: draft is gone but the submit was never confirmed — \
                     refusing to retype and risk a duplicate (target {target})"
                );
            }
            clear_draft(target, lines).await?;
            stalls += type_into(target, &content).await?.stalls;
            wait_for_draft_present(target, &head, &tail, INPUT_VISIBLE_TIMEOUT).await;
            wait_for_input_settled(target, Duration::from_millis(250), Duration::from_secs(10))
                .await?;
        }
        if let Some(dialog) = pane_awaiting_choice(target, &head, &tail).await {
            anyhow::bail!(
                "input wedged: the pane is showing a prompt that is not our draft, so Enter \
                 would answer it — refusing (target {target}): {dialog}"
            );
        }
        let mark = match transcript {
            Some((path, from)) => Some((
                path,
                tokio::fs::metadata(path).await.map(|m| m.len()).unwrap_or(from),
            )),
            None => None,
        };
        send_keys(target, "Enter").await?;
        let landed = match mark {
            Some((path, from)) => {
                let start = Instant::now();
                let mut found = None;
                while start.elapsed() < SUBMIT_CONFIRM_TIMEOUT {
                    if let Some(a) = transcript_accepted_marker(path, from, &head).await {
                        found = Some(a);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                found.map(|a| SubmitOutcome { acceptance: Some(a), typing_stalls: stalls })
            }
            None => wait_for_draft_gone(target, &head, &tail, SUBMIT_CONFIRM_TIMEOUT)
                .await
                .then_some(SubmitOutcome { acceptance: None, typing_stalls: stalls }),
        };
        if let Some(outcome) = landed {
            if outcome.arrived_pasted() {
                tracing::warn!(
                    target,
                    prompt_source = ?outcome.acceptance.as_ref().and_then(|a| a.prompt_source.clone()),
                    stalls,
                    "the submitted prompt arrived as pasted content, not typed input"
                );
            }
            return Ok(outcome);
        }
        tracing::warn!(target, rung, "typed submit did not land — recovering");
    }
    anyhow::bail!("input wedged: typed submit did not land after 3 attempts (target {target})")
}

/// Poll the pane content; if claude's "trust this folder" prompt is showing,
/// send Enter (default answer = trust). Returns Ok whether the prompt was
/// found or not — the absence is the common case after first run.
/// `Ok(true)`: the screen showed a ready input prompt
/// ([`start_screens::assess`]), so the readiness wait is not needed.
async fn dismiss_trust_prompt_if_present(target: &str, timeout: Duration, may_trust: Option<TrustCheck<'_>>) -> Result<bool> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        let out = Command::new("tmux")
            .args(["capture-pane", "-t", target, "-p"])
            .output()
            .await?;
        let pane = String::from_utf8_lossy(&out.stdout);
        // A start screen that must fail ends the start at once, before any
        // key is sent; a ready input prompt ends the start-screen checks
        // (crate::runner::start_screens).
        let assessed = start_screens::assess(&pane);
        match assessed {
            Assessment::Ready => return Ok(true),
            Assessment::Screen(s) if s.action == ScreenAction::Fail => {
                if let Some(e) = start_screens::start_error_of(s) {
                    return Err(e.into());
                }
            }
            _ => {}
        }
        if matches!(assessed, Assessment::Screen(s) if s.action == ScreenAction::AnswerTrust) {
            // Move the highlight onto the "Yes" row before confirming. The
            // default changed between CLI versions: 2.1.263 opens with
            // "❯ No, exit" highlighted, and a blind Enter there exits claude
            // and the spawn fails as "TUI did not become ready".
            //
            // Press Enter only once the screen SHOWS the highlight on "Yes":
            // a Down sent while the picker is still starting is dropped, and
            // the Enter after it then exits (seen 2026-09-24 with 2.1.282).
            match trust_key(&pane, may_trust)? {
                Some(TrustKey::Down) => {
                    let _ = Command::new("tmux").args(["send-keys", "-t", target, "Down"]).output().await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    continue;
                }
                Some(TrustKey::Enter) => {
                    let _ = Command::new("tmux").args(["send-keys", "-t", target, "Enter"]).output().await;
                    return Ok(false);
                }
                None => {}
            }
        }
        // If the transcript-creation phase has started, the prompt didn't fire.
        if pane.contains("│") && pane.contains(">") && !pane.contains("trust") {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(false)
}

/// Poll the pane until consecutive captures stay identical for `settle_window`.
/// Used after typing to wait for the input to finish rendering before pressing
/// Enter; otherwise Enter can be consumed while the TUI still processes the
/// input and the prompt stays in the input box.
async fn wait_for_input_settled(
    target: &str,
    settle_window: Duration,
    deadline: Duration,
) -> Result<()> {
    let start = Instant::now();
    let mut last = String::new();
    let mut last_change = Instant::now();
    while start.elapsed() < deadline {
        let out = Command::new("tmux")
            .args(["capture-pane", "-t", target, "-p"])
            .output()
            .await?;
        let cur = String::from_utf8_lossy(&out.stdout).into_owned();
        if cur != last {
            last = cur;
            last_change = Instant::now();
        } else if last_change.elapsed() >= settle_window {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Best-effort: proceed even if we never hit a clean settle.
    Ok(())
}

/// Claude's TUI shows an input row (the "❯" caret) once it's done loading.
/// Poll for that marker before sending keys, otherwise the first message
/// can get eaten by the boot sequence.
///
/// Some pre-input screens look "ready" in the naive sense (they have the ❯
/// glyph) but actually want a numbered-option keypress before they yield
/// the real input prompt. The big one observed in the wild: large stored
/// sessions launch into a "Resume from summary?" picker on `--resume`.
/// Three orphan tmux windows accumulated during one chat-session outage
/// because the naive wait_for_tui_ready timed out on this picker without
/// ever detecting it. Now: detect the picker, auto-dismiss with option 1
/// (the default — "Resume from summary"), retry the readiness check. The
/// screens and their actions are the table in
/// [`crate::runner::start_screens`]: a screen that must fail ends the start
/// at once with its named [`StartError`]; any other screen that keeps the
/// prompt away fails at the timeout with [`StartError::NotReady`]. The
/// screen text of that failure goes only to this process's log, redacted
/// and bounded ([`start_screens::screen_for_log`]), never into the error.
#[cfg(test)]
async fn wait_for_tui_ready(target: &str, timeout: Duration) -> Result<()> {
    wait_for_tui_ready_trusting(target, timeout, None).await
}

/// The folder a start may confirm the trust screen for and the session's
/// working directory, both checked again before every key.
#[derive(Clone, Copy)]
struct TrustCheck<'a> {
    folder: &'a crate::runner::trust::TrustableFolder,
    cwd: &'a Path,
}

/// Whether this start may confirm Claude Code's folder trust screen: only
/// when the session's working directory, as it is now, is the folder
/// Nucleus created for it ([`crate::runner::trust::TrustableFolder`]).
fn may_answer_trust(opts: &SpawnOptions) -> Option<TrustCheck<'_>> {
    let folder = opts.trust_folder.as_ref()?;
    folder.is(&opts.workspace_root).then_some(TrustCheck { folder, cwd: &opts.workspace_root })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustKey {
    Down,
    Enter,
}

/// The key for a folder trust screen (review M2), or the refusal:
/// - no folder Nucleus may confirm, or the working directory is no longer
///   that folder: [`StartError::FolderTrustNotAllowed`];
/// - the folder the screen names, canonicalised, is not the checked folder
///   (or the screen names none): [`StartError::TrustFolderMismatch`];
/// - otherwise Down while the matched block's highlighted row is "No,
///   exit", Enter only while it is exactly "Yes, I trust this folder", and
///   no key for anything else.
fn trust_key(pane: &str, trust: Option<TrustCheck<'_>>) -> std::result::Result<Option<TrustKey>, StartError> {
    let Some(t) = trust else { return Err(StartError::FolderTrustNotAllowed) };
    if !t.folder.is(t.cwd) {
        return Err(StartError::FolderTrustNotAllowed);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let shown = start_screens::trust_screen_folder(pane, home.as_deref()).and_then(|p| std::fs::canonicalize(p).ok());
    if shown.as_deref() != Some(t.folder.path()) {
        return Err(StartError::TrustFolderMismatch);
    }
    Ok(match start_screens::highlighted_row(pane, start_screens::ScreenId::FolderTrust).as_deref() {
        Some("No, exit") => Some(TrustKey::Down),
        Some(start_screens::TRUST_YES_ROW) => Some(TrustKey::Enter),
        _ => None,
    })
}

/// [`wait_for_tui_ready`] with the trust decision of [`may_answer_trust`]:
/// without it the folder trust screen fails the start at once with
/// [`StartError::FolderTrustNotAllowed`] and no key is sent.
async fn wait_for_tui_ready_trusting(target: &str, timeout: Duration, may_trust: Option<TrustCheck<'_>>) -> Result<()> {
    let start = Instant::now();
    let mut resume_dismiss_attempts: u8 = 0;
    const MAX_RESUME_DISMISSALS: u8 = 2;
    let mut mcp_keys: u8 = 0;
    let mut last_pane = String::new();
    while start.elapsed() < timeout {
        let out = Command::new("tmux")
            .args(["capture-pane", "-t", target, "-p"])
            .output()
            .await?;
        let pane = String::from_utf8_lossy(&out.stdout).into_owned();

        // One decision per screen (crate::runner::start_screens::assess):
        // a status line of a failing screen below the input row (not logged
        // in) fails at once; a ready input prompt (the input row with a
        // marker that we're past boot: "auto mode on", a "Try ..." hint)
        // returns; a failing dialog (the login picker, a directory
        // confirmation without a rule) fails at once. The rules are bound
        // to where their screen appears, so a resumed conversation that
        // quotes their texts is not that screen.
        let assessed = start_screens::assess(&pane);
        match assessed {
            Assessment::Ready => return Ok(()),
            Assessment::Screen(s) if s.action == ScreenAction::Fail => {
                if let Some(e) = start_screens::start_error_of(s) {
                    return Err(e.into());
                }
            }
            _ => {}
        }

        let action = match assessed {
            Assessment::Screen(s) => Some(s.action),
            _ => None,
        };
        match action {
            // A cold claude can take longer than the trust-prompt dismisser's
            // window to show the trust picker; answer it here too (Down onto
            // "Yes", then Enter once the highlight is visibly there).
            Some(ScreenAction::AnswerTrust) => {
                let key = trust_key(&pane, may_trust)?.map(|k| match k {
                    TrustKey::Down => "Down",
                    TrustKey::Enter => "Enter",
                });
                if let Some(key) = key {
                    let _ = Command::new("tmux").args(["send-keys", "-t", target, key]).output().await;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                last_pane = pane;
                continue;
            }
            // "New MCP server found in this project": continue without it
            // (crate::runner::start_screens::mcp_screen_key); never a row
            // that enables a server.
            Some(ScreenAction::AnswerMcpContinueWithout) => {
                if mcp_keys < start_screens::MCP_SCREEN_KEYS {
                    if let Some(key) = start_screens::mcp_screen_key(&pane) {
                        mcp_keys += 1;
                        let _ = Command::new("tmux").args(["send-keys", "-t", target, key]).output().await;
                    }
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                last_pane = pane;
                continue;
            }
            // Resume-from-summary picker. Default option (1) is "Resume from
            // summary" — what we want for long-lived chat sessions. Send "1"
            // + Enter and let the next poll iteration see the real input row.
            Some(ScreenAction::AnswerResumeFromSummary) => {
                if resume_dismiss_attempts >= MAX_RESUME_DISMISSALS {
                    return Err(StartError::ResumePickerStuck { attempts: MAX_RESUME_DISMISSALS }.into());
                }
                resume_dismiss_attempts += 1;
                let _ = Command::new("tmux")
                    .args(["send-keys", "-t", target, "1"])
                    .output()
                    .await;
                let _ = Command::new("tmux")
                    .args(["send-keys", "-t", target, "Enter"])
                    .output()
                    .await;
                // Settle delay before the next pane capture: dismissing
                // the picker takes a beat to re-render the input row.
                tokio::time::sleep(Duration::from_millis(300)).await;
                last_pane = pane;
                continue;
            }
            _ => {}
        }
        last_pane = pane;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    #[cfg(test)] {
        *tests::READY_WAITED.lock().unwrap() = Some(start.elapsed());
        tests::start_event("ready-timeout");
    }
    // The screen goes to the local log only (review R2): it can hold an
    // account, a URL with a credential or restored conversation text.
    tracing::warn!(
        target,
        screen = %start_screens::screen_for_log(&last_pane),
        "session start: no ready input prompt within {timeout:?} (not-ready)"
    );
    Err(StartError::NotReady { waited: timeout }.into())
}

/// Poll the transcript file's size until it's been unchanged for
/// `settle_window`. Returns the byte length at that quiet moment, which
/// the caller uses as the `from_offset` for the next `wait_for_assistant`.
/// Returns `None` if the file is unreadable, so the caller can fall back
/// to its cached cursor. Bounded by an internal max-wait so a pathological
/// long-running emission can't block the call forever.
async fn wait_for_transcript_quiet(path: &Path, settle_window: Duration) -> Option<u64> {
    let mut last_size = tokio::fs::metadata(path).await.ok().map(|m| m.len())?;
    let mut last_change = Instant::now();
    let start = Instant::now();
    const MAX_WAIT: Duration = Duration::from_secs(60);
    loop {
        let size = tokio::fs::metadata(path).await.ok().map(|m| m.len())?;
        if size != last_size {
            last_size = size;
            last_change = Instant::now();
        } else if last_change.elapsed() >= settle_window {
            return Some(size);
        }
        if start.elapsed() >= MAX_WAIT {
            return Some(last_size);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Poll the transcript from `from_offset` until the assistant's turn is
/// genuinely complete, then return the text of its final message.
///
/// With `await_turn_complete` set, "complete" is decided by `stop_reason`, not a quiet transcript:
/// - `end_turn` / `stop_sequence` / `max_tokens` on the last assistant
///   message → done; return immediately (also makes normal replies snappy).
/// - `tool_use` → the model is mid-action and a tool result is coming; we
///   must NOT return, no matter how long the file stays quiet (it goes quiet
///   while the model thinks between steps). Returning here was the bug that
///   tore down daily-report skill-fires one step before they read the document dialog
///   (2026-05-26).
///
/// The `quiescent_window` survives only as a fallback for transcripts whose
/// last assistant message carries no usable `stop_reason` — and even then we
/// refuse to return while the last known reason is `tool_use`. `max_wait` is
/// the hard cap; blowing it returns an error the caller treats as a failure.
async fn wait_for_assistant(
    path: &Path,
    from_offset: u64,
    max_wait: Duration,
    quiescent_window: Duration,
    await_turn_complete: bool,
) -> Result<String> {
    let start = Instant::now();
    let mut last_change = Instant::now();
    let mut last_size: u64 = from_offset;
    let mut buffer = String::new();
    let mut have_assistant = false;

    loop {
        if start.elapsed() > max_wait {
            anyhow::bail!("timed out after {:?} waiting for assistant response", max_wait);
        }

        // File is created lazily on first message; tolerate it being absent
        // for the first few hundred ms.
        let size = match tokio::fs::metadata(path).await {
            Ok(m) => m.len(),
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if size > last_size {
            let mut file = tokio::fs::File::open(path).await?;
            file.seek(SeekFrom::Start(last_size)).await?;
            let mut new_bytes = String::new();
            file.read_to_string(&mut new_bytes).await?;
            buffer.push_str(&new_bytes);
            last_size = size;
            last_change = Instant::now();
            if !have_assistant {
                have_assistant = buffer.lines().any(|l| line_is_assistant(l));
            }
        }

        if have_assistant {
            if await_turn_complete {
                let stop = last_assistant_stop_reason(&buffer);
                let mid_action = stop.as_deref() == Some("tool_use");
                let turn_done = matches!(
                    stop.as_deref(),
                    Some("end_turn") | Some("stop_sequence") | Some("max_tokens")
                );
                // Primary signal: the model said it's finished. Return at once.
                if turn_done {
                    if let Some(text) = extract_last_assistant_text(&buffer) {
                        return Ok(text);
                    }
                }
                // Fallback for messages with no usable stop_reason — quiescent
                // behavior — but NEVER bail mid-tool_use: that pause is the
                // model thinking between steps, not the turn ending.
                if !mid_action && last_change.elapsed() > quiescent_window {
                    if let Some(text) = extract_last_assistant_text(&buffer) {
                        return Ok(text);
                    }
                }
            } else if last_change.elapsed() > quiescent_window {
                // Legacy: short interactive turns (Discord). Unchanged.
                if let Some(text) = extract_last_assistant_text(&buffer) {
                    return Ok(text);
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[derive(Deserialize)]
struct EventEnvelope {
    #[serde(rename = "type")]
    kind: String,
    message: Option<serde_json::Value>,
}

fn line_is_assistant(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() {
        return false;
    }
    serde_json::from_str::<EventEnvelope>(line)
        .map(|e| e.kind == "assistant")
        .unwrap_or(false)
}

/// The `stop_reason` of the *last* assistant message in `buffer`, if any.
///
/// Claude Code stamps each assistant message with why it stopped:
/// `"tool_use"` means it paused to call a tool and WILL continue once the
/// tool result comes back; `"end_turn"` (also `"stop_sequence"` /
/// `"max_tokens"`) means the turn is genuinely over. Completion detection
/// keys on this — a quiet transcript during a multi-step agentic task is the
/// model thinking between tools, NOT the task being done.
fn last_assistant_stop_reason(buffer: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in buffer.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<EventEnvelope>(line) else {
            continue;
        };
        if event.kind != "assistant" {
            continue;
        }
        if let Some(reason) = event
            .message
            .as_ref()
            .and_then(|m| m.get("stop_reason"))
            .and_then(|s| s.as_str())
        {
            last = Some(reason.to_string());
        }
    }
    last
}

fn extract_last_assistant_text(buffer: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in buffer.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<EventEnvelope>(line) else {
            continue;
        };
        if event.kind != "assistant" {
            continue;
        }
        let Some(msg) = event.message else { continue };
        let Some(content) = msg.get("content").and_then(|c| c.as_array()) else {
            continue;
        };
        let mut text = String::new();
        for block in content {
            if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                    text.push_str(t);
                }
            }
        }
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            last = Some(trimmed);
        }
    }
    last
}

/// Did the session end on a *clean* assistant turn — i.e. is the final
/// assistant message a text answer, with no `tool_use` block?
///
/// `extract_last_assistant_text` (and thus `ask`) returns the last *text*
/// block regardless of what events followed it. That's fine for interactive
/// callers, but unattended fire paths (the reminders skill-fire) forward the
/// reply verbatim to an external audience. When a session crashes or is cut
/// off mid-action, its final events are `tool_use` calls and the "last text"
/// is a stale mid-process narration line ("Let me click…", "I accidentally
/// opened…") — which has shipped to the operator as a "report" twice
/// (a daily-report skill-fire, 2026-05-26).
///
/// This lets a caller distinguish a finished reply from a cut-off run:
/// `true` only if the last content-bearing assistant message has text and no
/// `tool_use`. A skill that ends by stating its answer (the contract for any
/// skill-fire) passes; one still navigating when the session died fails.
/// Returns `false` if the transcript can't be read or has no assistant turn.
pub fn transcript_ends_with_clean_reply(transcript_path: &Path) -> bool {
    let Ok(buffer) = std::fs::read_to_string(transcript_path) else {
        return false;
    };
    let mut saw_assistant = false;
    let mut last_has_text = false;
    let mut last_has_tool_use = false;
    for line in buffer.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<EventEnvelope>(line) else {
            continue;
        };
        if event.kind != "assistant" {
            continue;
        }
        let Some(msg) = event.message else { continue };
        let Some(content) = msg.get("content").and_then(|c| c.as_array()) else {
            continue;
        };
        let mut has_text = false;
        let mut has_tool_use = false;
        for block in content {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if block
                        .get("text")
                        .and_then(|t| t.as_str())
                        .map(|t| !t.trim().is_empty())
                        .unwrap_or(false)
                    {
                        has_text = true;
                    }
                }
                Some("tool_use") => has_tool_use = true,
                _ => {}
            }
        }
        // Ignore content-less messages (e.g. thinking-only) — we care about
        // the last assistant message that actually said or did something.
        if !has_text && !has_tool_use {
            continue;
        }
        saw_assistant = true;
        last_has_text = has_text;
        last_has_tool_use = has_tool_use;
    }
    saw_assistant && last_has_text && !last_has_tool_use
}

/// Async wrapper for [`transcript_ends_with_clean_reply`] — transcripts can
/// be tens of MB after a long day; reading them on a runtime thread stalls
/// every other task (ADR-020).
pub async fn transcript_ends_with_clean_reply_async(transcript_path: &Path) -> bool {
    let path = transcript_path.to_path_buf();
    tokio::task::spawn_blocking(move || transcript_ends_with_clean_reply(&path))
        .await
        .unwrap_or(false)
}

/// Async wrapper for [`last_n_turns`] — same rationale as
/// [`transcript_ends_with_clean_reply_async`].
pub async fn last_n_turns_async(transcript_path: &Path, n: usize) -> Vec<Turn> {
    let path = transcript_path.to_path_buf();
    tokio::task::spawn_blocking(move || last_n_turns(&path, n))
        .await
        .unwrap_or_default()
}

/// Role of a transcript turn. Used by [`last_n_turns`] to label what came
/// from the user vs. the assistant for downstream prompt construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRole {
    User,
    Assistant,
}

/// A single user/assistant text turn extracted from a session transcript.
#[derive(Debug, Clone)]
pub struct Turn {
    pub role: TurnRole,
    pub text: String,
}

/// Read the last `n` user/assistant text turns from a session transcript
/// JSONL. Filters out non-conversational entries (tool_use, tool_result,
/// thinking blocks, file-history snapshots, etc.) and Claude Code's
/// system-injected user turns (`<ide_opened_file>`, `<system-reminder>`,
/// etc.) that aren't the operator's own words. Strips the
/// `[context: today is …]` date preamble we inject in [`with_date_preamble`]
/// so the replay reads as the user's original message.
///
/// Returns turns in chronological order — oldest first, newest last.
/// Returns an empty Vec if the transcript file is missing or unreadable;
/// callers should treat that as "nothing to replay" rather than an error.
///
/// The text turns of [`transcript_events`]: one parser for both.
pub fn last_n_turns(transcript_path: &Path, n: usize) -> Vec<Turn> {
    let Ok(read) = transcript_events(transcript_path, 0) else {
        return Vec::new();
    };
    let mut turns: Vec<Turn> = read
        .events
        .into_iter()
        .filter_map(|e| match e.kind {
            TranscriptEventKind::Text { role, text, .. } => Some(Turn { role, text }),
            _ => None,
        })
        .collect();
    if turns.len() > n {
        let drop = turns.len() - n;
        turns.drain(..drop);
    }
    turns
}

/// One conversational event of a transcript, with the 0-based line it came
/// from. See [`transcript_events`].
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptEvent {
    pub line: usize,
    pub kind: TranscriptEventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptEventKind {
    /// The text blocks of one user or assistant message, joined with `\n`,
    /// date preamble stripped and trimmed. System-injected user turns
    /// (`<system-reminder>` and the like) are left out. `meta` is true for a
    /// user message Claude Code wrote itself rather than the operator: a
    /// loaded skill's body (`isMeta`), a compaction summary
    /// (`isCompactSummary`), or a slash command line such as `/compact`,
    /// which the harness runs and which starts no turn.
    Text { role: TurnRole, text: String, meta: bool },
    /// An assistant `tool_use` block.
    ToolUse { id: String, name: String, input: serde_json::Value },
    /// A user `tool_result` block. `text` is the result's text content.
    ToolResult { tool_use_id: String, is_error: bool, text: String },
}

/// What [`transcript_events`] read.
#[derive(Debug, Clone, Default)]
pub struct TranscriptRead {
    pub events: Vec<TranscriptEvent>,
    /// Number of complete lines in the file: newline-terminated lines, plus
    /// a final unterminated line that is a whole JSON record. A partial last
    /// line, still being written, is not counted and not parsed; the next
    /// read from this position picks it up once it is complete.
    pub complete_lines: usize,
    /// The ends of completed turns from `from_line` on, in order: one entry
    /// per `{"type":"system","subtype":"turn_duration"}` record, the record
    /// Claude Code writes when a turn is over (see `turn_tracker`). A turn
    /// still running, an interrupted turn before its next prompt, and a
    /// `/compact` or other local command outside a turn have none.
    pub turn_ends: Vec<TurnEnd>,
    /// Unix seconds of the newest record with a `timestamp` from
    /// `from_line` on. The records Claude Code writes when a session closes
    /// (`last-prompt`, `cost-state`) carry none and do not count.
    pub last_activity: Option<i64>,
}

/// The end of one completed turn: its `turn_duration` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnEnd {
    /// 0-based line of the `turn_duration` record. The turn's records are
    /// the lines before it, so a reader that stops after this turn stops at
    /// `line + 1`.
    pub line: usize,
    /// Unix seconds of the record's `timestamp` (when the turn ended).
    pub at: Option<i64>,
}

/// Unix seconds of a record's `timestamp` field (RFC 3339).
fn record_time(v: &serde_json::Value) -> Option<i64> {
    let raw = v.get("timestamp")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(raw).ok().map(|t| t.timestamp())
}

/// Every conversational event of a transcript JSONL from line `from_line`
/// (0-based) on: user and assistant text, tool calls and tool results.
/// Lines that are not JSON, not a user/assistant record, or carry nothing
/// conversational are skipped. Errors only when the file cannot be opened
/// or read.
pub fn transcript_events(transcript_path: &Path, from_line: usize) -> std::io::Result<TranscriptRead> {
    use std::io::BufRead;
    let file = std::fs::File::open(transcript_path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut out = TranscriptRead::default();
    let mut buf = String::new();
    let mut line_no = 0usize;
    loop {
        buf.clear();
        let n = reader.read_line(&mut buf)?;
        if n == 0 {
            break;
        }
        if !buf.ends_with('\n') && serde_json::from_str::<serde_json::Value>(buf.trim()).is_err() {
            break; // a record still being written
        }
        let this = line_no;
        line_no += 1;
        if this < from_line {
            continue;
        }
        let line = buf.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let at = record_time(&v);
        if let Some(t) = at {
            out.last_activity = Some(out.last_activity.map_or(t, |l| l.max(t)));
        }
        if v.get("type").and_then(|t| t.as_str()) == Some("system")
            && v.get("subtype").and_then(|t| t.as_str()) == Some("turn_duration")
        {
            out.turn_ends.push(TurnEnd { line: this, at });
            continue;
        }
        parse_transcript_record(&v, this, &mut out.events);
    }
    out.complete_lines = line_no;
    Ok(out)
}

fn parse_transcript_record(v: &serde_json::Value, line_no: usize, out: &mut Vec<TranscriptEvent>) {
    let role = match v.get("type").and_then(|s| s.as_str()).unwrap_or("") {
        "user" => TurnRole::User,
        "assistant" => TurnRole::Assistant,
        _ => return,
    };
    let Some(content) = v.get("message").and_then(|m| m.get("content")) else {
        return;
    };
    let flag = |k: &str| v.get(k).and_then(|b| b.as_bool()).unwrap_or(false);
    let mut meta = role == TurnRole::User && (flag("isMeta") || flag("isCompactSummary"));
    let mut text_parts: Vec<&str> = Vec::new();
    let mut tools: Vec<TranscriptEventKind> = Vec::new();
    if let Some(s) = content.as_str() {
        text_parts.push(s);
    } else if let Some(arr) = content.as_array() {
        for item in arr {
            match item.get("type").and_then(|s| s.as_str()) {
                Some("text") => {
                    if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                        text_parts.push(t);
                    }
                }
                Some("tool_use") if role == TurnRole::Assistant => tools.push(TranscriptEventKind::ToolUse {
                    id: item.get("id").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                    name: item.get("name").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                    input: item.get("input").cloned().unwrap_or(serde_json::Value::Null),
                }),
                Some("tool_result") if role == TurnRole::User => tools.push(TranscriptEventKind::ToolResult {
                    tool_use_id: item.get("tool_use_id").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                    is_error: item.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false),
                    text: tool_result_text(item.get("content")),
                }),
                _ => {}
            }
        }
    }
    if !text_parts.is_empty() {
        let text = text_parts.join("\n");
        // A slash command line (`/compact`, `/model …`) runs in the harness
        // and starts no turn; the turn tracker does not count it either.
        meta |= role == TurnRole::User && crate::turn_tracker::local_command(v, &text);
        if !(role == TurnRole::User && is_system_injected_user_turn(&text)) {
            let text = strip_date_preamble(&text).trim().to_string();
            if !text.is_empty() {
                out.push(TranscriptEvent { line: line_no, kind: TranscriptEventKind::Text { role, text, meta } });
            }
        }
    }
    out.extend(tools.into_iter().map(|kind| TranscriptEvent { line: line_no, kind }));
}

/// The text of a `tool_result` block's content: a string, or the text items
/// of an array (images and other blocks are left out).
fn tool_result_text(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|i| i.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Claude Code injects synthetic `<…>`-wrapped user turns (IDE state,
/// system reminders, slash-command echoes) into the transcript. They show
/// up as `role: user` but the operator never typed them; replaying them
/// would confuse a fresh session.
fn is_system_injected_user_turn(text: &str) -> bool {
    let t = text.trim_start();
    const PREFIXES: &[&str] = &[
        "<ide_opened_file>",
        "<ide_diagnostics>",
        "<system-reminder>",
        "<command-message>",
        "<command-name>",
        "<command-args>",
        "<local-command-",
    ];
    PREFIXES.iter().any(|p| t.starts_with(p))
}

fn strip_date_preamble(s: &str) -> &str {
    const TAG: &str = "[context: today is ";
    if let Some(rest) = s.strip_prefix(TAG) {
        if let Some(idx) = rest.find("]\n\n") {
            return &rest[idx + 3..];
        }
    }
    s
}

/// Single-quote shell escape: `it's` → `'it'\''s'`.
/// `env K='v' … ` for the launch command, or "" when there is nothing to
/// set. Names are restricted to `[A-Z_][A-Z0-9_]*` because they are not
/// quoted; values are shell-quoted.
pub(crate) fn env_prefix(env: &[(String, String)]) -> Result<String> {
    if env.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::from("env ");
    for (k, v) in env {
        let valid = !k.is_empty()
            && k.chars().next().map(|c| c.is_ascii_uppercase() || c == '_').unwrap_or(false)
            && k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if !valid {
            anyhow::bail!("invalid environment variable name for a session: {k:?}");
        }
        out.push_str(&format!("{k}={} ", shell_quote(v)));
    }
    Ok(out)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Prepend a fresh wall-clock context line to every ask payload. Long-lived
/// `SessionPool` sessions otherwise stay anchored to spawn-day "today" — the
/// model has no internal clock and a single `date` lookup at session start
/// gets carried as the anchor across every subsequent turn. Recomputing per
/// ask() keeps "tomorrow" / "in N hours" reasoning honest. Falls back to a
/// UTC stamp if local timezone resolution fails.
fn with_date_preamble(message: &str) -> String {
    use chrono::Local;
    let now = Local::now();
    let stamp = now.format("%Y-%m-%d (%a), local %H:%M %Z").to_string();
    format!("[context: today is {stamp}]\n\n{message}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn window_listed_matches_whole_ids_only() {
        let listing = "@1\n@875\n@882\n";
        assert!(window_listed(listing, "@875"));
        assert!(!window_listed(listing, "@881"));
        assert!(!window_listed(listing, "@87"));
        assert!(!window_listed("", "@1"));
    }

    /// A killed window must read as dead. tmux 3.7 `display-message -t` exits
    /// 0 for a missing window id, which is why `is_alive` lists the windows.
    #[tokio::test]
    async fn window_exists_is_false_after_kill() {
        if isolated_tmux("window_exists_is_false_after_kill") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let name = format!("nucleus-test-alive-{}", std::process::id());
        let out = Command::new("tmux")
            .args(["new-session", "-d", "-s", &name, "-P", "-F", "#{window_id}", "sleep 60"])
            .output()
            .await
            .unwrap();
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(window_exists(&id).await);
        Command::new("tmux").args(["kill-session", "-t", &name]).output().await.unwrap();
        assert!(!window_exists(&id).await);
    }

    #[test]
    fn project_dir_names_follow_claude_code() {
        // Observed with Claude Code 2.1.x: `_` and `.` become `-` like `/`.
        assert_eq!(project_dir_name(Path::new("/w/acme__widget/item-1")), "-w-acme--widget-item-1");
        assert_eq!(project_dir_name(Path::new("/a/.claude/x")), "-a--claude-x");
        assert_eq!(project_dir_name(Path::new("/plain/Path9")), "-plain-Path9");
    }

    fn args_test_opts(workspace_root: &Path, add_dirs: Vec<PathBuf>) -> SpawnOptions {
        SpawnOptions {
            provider: None,
            placed_by_primary: false,
            local_review: None,
            recorded_choice: false,
            runner_sandbox: None,
            runner: RunnerId::ClaudeCode,
            model: None,
            program: None,
            workspace_root: workspace_root.to_path_buf(),
            append_system_prompt: None,
            permission_mode: None,
            disallowed_tools: vec![],
            allowed_tools: vec![],
            add_dirs,
            tmux_session: "test".into(),
            window_name: None,
            ready_timeout: Duration::from_secs(1),
            resume_session_id: None,
            agent_label: None,
            env: vec![],
            state_root: None,
            no_tools: false,
            sandbox: None,
            trust_folder: None,
        }
    }

    #[test]
    fn typing_chunks_stay_below_the_paste_threshold() {
        // Multi-byte characters never split; every call types at most one
        // chunk (well below the ~800-byte paste threshold); the bytes
        // reassemble to the content.
        let content = format!("{}😀é;{}", "a".repeat(1000), "b".repeat(300));
        let chunks = type_chunks(&content, TYPE_CHUNK_BYTES);
        assert!(chunks.iter().all(|c| c.len() <= TYPE_CHUNK_BYTES));
        assert_eq!(chunks.concat(), content);
        let calls = type_invocations("@1", &content);
        assert_eq!(calls.len(), chunks.len());
        let mut bytes = Vec::new();
        for args in &calls {
            assert_eq!(&args[..4], &["send-keys", "-t", "@1", "-H"]);
            assert!(args.len() - 4 <= TYPE_CHUNK_BYTES);
            bytes.extend(args[4..].iter().map(|a| u8::from_str_radix(a, 16).unwrap()));
        }
        assert_eq!(String::from_utf8(bytes).unwrap(), content);
        assert!(TYPE_CHUNK_BYTES <= 128, "see TYPE_CHUNK_BYTES: larger chunks turn into a paste under load");
    }

    #[test]
    fn prompts_over_the_cap_are_refused() {
        assert!(check_prompt_size(&"x".repeat(MAX_TYPED_PROMPT_BYTES)).is_ok());
        let err = check_prompt_size(&"x".repeat(MAX_TYPED_PROMPT_BYTES + 1)).unwrap_err();
        assert!(format!("{err:#}").contains("the limit for a typed prompt"), "{err:#}");
    }

    #[test]
    fn env_prefix_quotes_values_and_refuses_bad_names() {
        assert_eq!(env_prefix(&[]).unwrap(), "");
        let p = env_prefix(&[("NUCLEUS_TASK_SCOPE".into(), "a'b c".into())]).unwrap();
        assert_eq!(p, "env NUCLEUS_TASK_SCOPE='a'\\''b c' ");
        assert!(env_prefix(&[("A;rm".into(), "x".into())]).is_err());
        assert!(env_prefix(&[("lower".into(), "x".into())]).is_err());
        assert!(env_prefix(&[("".into(), "x".into())]).is_err());
    }

    fn add_dir_values(args: &[String]) -> Vec<String> {
        args.windows(2).filter(|w| w[0] == "--add-dir").map(|w| w[1].clone()).collect()
    }

    #[test]
    fn private_dir_is_added_when_present() {
        let ws = tempfile::tempdir().unwrap();
        let private = crate::skills::private_dir(ws.path());
        std::fs::create_dir_all(&private).unwrap();
        let extra = ws.path().join("extra");
        let opts = args_test_opts(ws.path(), vec![extra.clone()]);
        for resuming in [false, true] {
            let args = build_claude_args("sid", resuming, &opts, None);
            assert_eq!(
                add_dir_values(&args),
                vec![extra.to_string_lossy().into_owned(), private.to_string_lossy().into_owned()],
                "resuming={resuming}"
            );
        }
    }

    /// Review H2 and M1: a session in a clone (its Nucleus state root is
    /// another folder) loads no settings or MCP servers of the clone and
    /// never gets the clone's `.nucleus` as an added folder, whatever the
    /// repository or a builder put there; a workspace session keeps both.
    #[test]
    fn a_session_outside_the_workspace_loads_nothing_of_its_folder() {
        let t = tempfile::tempdir().unwrap();
        let ws = t.path().join("ws");
        let clone = t.path().join("clones/acme__widget/run-7-review");
        std::fs::create_dir_all(crate::skills::private_dir(&ws)).unwrap();
        std::fs::create_dir_all(clone.join(".nucleus/.claude/skills/x")).unwrap();
        std::fs::create_dir_all(clone.join(".claude")).unwrap();
        let mut opts = args_test_opts(&clone, vec![]);
        opts.state_root = Some(ws.clone());
        for resuming in [false, true] {
            let args = build_claude_args("sid", resuming, &opts, None);
            let at = args.iter().position(|a| a == "--setting-sources").expect("--setting-sources");
            assert_eq!(args[at + 1], "user", "{args:?}");
            assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
            assert!(add_dir_values(&args).is_empty(), "no added folder: {args:?}");
        }
        // A folder Nucleus trusts by code counts as outside even without a
        // state root.
        let mut trusted = args_test_opts(&clone, vec![]);
        trusted.trust_folder = Some(crate::runner::trust::TrustableFolder::for_test(&clone));
        let args = build_claude_args("sid", false, &trusted, None);
        assert!(args.iter().any(|a| a == "--setting-sources") && add_dir_values(&args).is_empty(), "{args:?}");
        // The workspace itself: its own settings, and its private tree.
        let mut home = args_test_opts(&ws, vec![]);
        home.state_root = Some(ws.clone());
        let args = build_claude_args("sid", false, &home, None);
        assert!(!args.iter().any(|a| a == "--setting-sources" || a == "--strict-mcp-config"), "{args:?}");
        assert_eq!(add_dir_values(&args), vec![crate::skills::private_dir(&ws).to_string_lossy().into_owned()]);
    }

    #[test]
    fn private_dir_is_not_duplicated_when_already_listed() {
        let ws = tempfile::tempdir().unwrap();
        let private = crate::skills::private_dir(ws.path());
        std::fs::create_dir_all(&private).unwrap();
        // Same directory, spelled differently (non-canonical form).
        let spelled = ws.path().join(".").join(crate::skills::PRIVATE_DIR);
        let opts = args_test_opts(ws.path(), vec![spelled.clone()]);
        let args = build_claude_args("sid", false, &opts, None);
        assert_eq!(add_dir_values(&args), vec![spelled.to_string_lossy().into_owned()]);
    }

    fn deny_value(args: &[String]) -> Option<String> {
        args.windows(2).find(|w| w[0] == "--disallowed-tools").map(|w| w[1].clone())
    }

    #[test]
    fn test_instance_sessions_start_without_connector_tools() {
        // ADR-049 §6 step 2: a working folder marked as a test instance.
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
        let mut opts = args_test_opts(ws.path(), vec![]);
        opts.disallowed_tools = vec!["WebFetch".into()];
        for no_tools in [false, true] {
            opts.no_tools = no_tools;
            for resuming in [false, true] {
                let args = build_claude_args("sid", resuming, &opts, None);
                assert_eq!(deny_value(&args).as_deref(), Some("WebFetch mcp__claude_ai_* mcp__*"), "no_tools={no_tools} resuming={resuming}");
            }
        }
        // A worktree session whose Nucleus state folder is the test instance.
        let worktree = tempfile::tempdir().unwrap();
        let mut opts = args_test_opts(worktree.path(), vec![]);
        opts.state_root = Some(ws.path().to_path_buf());
        assert_eq!(deny_value(&build_claude_args("sid", false, &opts, None)).as_deref(), Some("mcp__claude_ai_* mcp__*"));
    }

    /// ADR-049 package 2, change 4: every MCP tool is denied, and a
    /// profile's allow list cannot name one.
    #[test]
    fn test_instance_sessions_deny_every_mcp_tool() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
        let mut opts = args_test_opts(ws.path(), vec![]);
        opts.allowed_tools = vec!["mcp__playwright__browser_navigate".into(), "Bash(nucleus tasks:*)".into()];
        let args = build_claude_args("sid", false, &opts, None);
        assert!(deny_value(&args).unwrap().split(' ').any(|r| r == "mcp__*"));
        let allowed = args.windows(2).find(|w| w[0] == "--allowed-tools").map(|w| w[1].clone());
        assert_eq!(allowed.as_deref(), Some("Bash(nucleus tasks:*)"));
        // A live instance keeps its allow list.
        std::fs::write(ws.path().join("nucleus.toml"), "[instance]\ntest = false\n").unwrap();
        let args = build_claude_args("sid", false, &opts, None);
        let allowed = args.windows(2).find(|w| w[0] == "--allowed-tools").map(|w| w[1].clone());
        assert_eq!(allowed.as_deref(), Some("mcp__playwright__browser_navigate Bash(nucleus tasks:*)"));
    }

    /// ADR-049 package 2, change 5: a test instance's session gets its own
    /// CLAUDE_CONFIG_DIR inside the root, and every transcript reader looks
    /// there; a live one gets none.
    #[test]
    fn test_instance_sessions_use_their_own_claude_config_folder() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
        let opts = args_test_opts(ws.path(), vec![]);
        let dir = session_config_dir(&opts).unwrap().unwrap();
        assert_eq!(dir, ws.path().join("claude-config"));
        assert!(dir.is_dir());
        let conf = ws.path().join("claude-config/projects");
        assert!(transcript_path_for(ws.path(), "sid").starts_with(&conf));
        assert!(crate::session_index::transcripts_dir(ws.path()).starts_with(&conf));
        let cfg = crate::config::UsageConfig::default();
        assert_eq!(crate::usage::claude_projects_dir(ws.path(), &cfg), conf);
        let roots = crate::skills::LibraryRoots::for_workspace(ws.path());
        assert_eq!(roots.global.as_deref(), Some(ws.path().join("claude-config/skills").as_path()));
        // Live: no folder, the transcripts under ~/.claude.
        let live = tempfile::tempdir().unwrap();
        std::fs::write(live.path().join("nucleus.toml"), "[instance]\ntest = false\n").unwrap();
        let opts = args_test_opts(live.path(), vec![]);
        assert_eq!(session_config_dir(&opts).unwrap(), None);
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(transcript_path_for(live.path(), "sid").starts_with(std::path::Path::new(&home).join(".claude/projects")));
    }

    /// P2-07: the arguments and the environment of a live session as the
    /// commit before package 2 built them (copied from 05214ff9, where the
    /// deny list of a live session was the configured one).
    fn previous_live_args(session_id: &str, resuming: bool, opts: &SpawnOptions, model_override: Option<&str>) -> Vec<String> {
        let disallowed_tools = opts.disallowed_tools.clone();
        let mut args: Vec<String> =
            if resuming { vec!["--resume".into(), session_id.into()] } else { vec!["--session-id".into(), session_id.into()] };
        if let Some(model) = model_override {
            args.push("--model".into());
            args.push(model.into());
        }
        if let Some(mode) = opts.permission_mode {
            args.push("--permission-mode".into());
            args.push(mode.as_arg().into());
        }
        if let Some(ref prompt) = opts.append_system_prompt {
            args.push("--append-system-prompt".into());
            args.push(prompt.clone());
        }
        if let Some(spec) = &opts.sandbox {
            args.push("--settings".into());
            args.push(spec.settings_arg());
        }
        if opts.no_tools {
            args.extend(["--tools".into(), String::new(), "--strict-mcp-config".into(), "--disable-slash-commands".into()]);
            if !disallowed_tools.is_empty() {
                args.push("--disallowed-tools".into());
                args.push(disallowed_tools.join(" "));
            }
            return args;
        }
        for dir in &opts.add_dirs {
            args.push("--add-dir".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        if let Some(private) = private_add_dir(opts) {
            args.push("--add-dir".into());
            args.push(private.to_string_lossy().into_owned());
        }
        if !disallowed_tools.is_empty() {
            args.push("--disallowed-tools".into());
            args.push(disallowed_tools.join(" "));
        }
        if !opts.allowed_tools.is_empty() {
            args.push("--allowed-tools".into());
            args.push(opts.allowed_tools.join(" "));
        }
        args
    }

    fn previous_live_env(opts: &SpawnOptions) -> Vec<(String, String)> {
        let mut env = opts.env.clone();
        if let Some(agent) = &opts.agent_label {
            if !env.iter().any(|(k, _)| k == crate::agent_msg::ENV_AGENT) {
                env.push((crate::agent_msg::ENV_AGENT.to_string(), agent.clone()));
            }
        }
        if !env.iter().any(|(k, _)| k == crate::proc_tree::ENV_SESSION) {
            env.push((crate::proc_tree::ENV_SESSION.to_string(), crate::proc_tree::SESSION_AGENT.to_string()));
        }
        // The one intended change since (review of the first real run): no
        // Nucleus session lets the program update itself.
        env.retain(|(k, _)| k != NO_AUTO_UPDATE.0);
        env.push((NO_AUTO_UPDATE.0.to_string(), NO_AUTO_UPDATE.1.to_string()));
        env
    }

    #[test]
    fn live_session_arguments_and_environment_are_unchanged() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("nucleus.toml"), "[instance]\ntest = false\n").unwrap();
        std::fs::create_dir_all(crate::skills::private_dir(ws.path())).unwrap();
        let base = args_test_opts(ws.path(), vec![ws.path().join("extra")]);
        let mut cases = vec![base.clone()];
        let mut o = base.clone();
        o.disallowed_tools = vec!["Bash(rm *)".into(), "Skill(x)".into()];
        o.allowed_tools = vec!["mcp__playwright__browser_navigate".into(), "Bash(nucleus tasks:*)".into()];
        o.permission_mode = Some(PermissionMode::Auto);
        o.append_system_prompt = Some("persona".into());
        o.agent_label = Some("whatsapp".into());
        o.env = vec![("CLAUDE_CONFIG_DIR".into(), "/home/u/.claude-work".into()), ("NUCLEUS_TASK_SCOPE".into(), "s".into())];
        cases.push(o.clone());
        let mut n = o.clone();
        n.no_tools = true;
        cases.push(n);
        let mut st = o.clone();
        st.state_root = Some(ws.path().to_path_buf());
        st.env.push((crate::proc_tree::ENV_SESSION.into(), "chat".into()));
        cases.push(st);
        for (i, c) in cases.iter().enumerate() {
            for resuming in [false, true] {
                for model in [None, Some("claude-x")] {
                    assert_eq!(build_claude_args("sid", resuming, c, model), with_c4_settings(previous_live_args("sid", resuming, c, model), c), "case {i}");
                }
            }
            // A process that has USER and LOGNAME (launchd and systemd jobs)
            // adds nothing.
            assert_eq!(session_env_with(c, vec![]).unwrap(), previous_live_env(c), "case {i}");
            // Package "runner": the tmux command that starts the window.
            for resuming in [false, true] {
                for model in [None, Some("claude-x")] {
                    let env = session_env_with(c, vec![]).unwrap();
                    let new = new_window_args(c, "sid", resuming, "win", model, &env, &claude_program(c).unwrap()).unwrap();
                    assert_eq!(new, previous_new_window_args(c, "sid", resuming, "win", model), "case {i}");
                }
            }
        }
        assert!(session_env(&cases[1]).unwrap().contains(&("CLAUDE_CONFIG_DIR".into(), "/home/u/.claude-work".into())));
    }

    /// ADR-049 C4 and its fix round, changed on purpose: the only
    /// difference from the earlier arguments is the `--settings` value,
    /// which gains `statusLine`, `hooks` and `permissions.deny` for a
    /// session that cannot write the program (`session_settings::build`),
    /// and a session without a sandbox but without tools (no-tools) now
    /// gets `--settings` with those keys, after `--append-system-prompt`.
    fn with_c4_settings(mut args: Vec<String>, opts: &SpawnOptions) -> Vec<String> {
        match args.iter().position(|a| a == "--settings") {
            Some(i) => match c4_settings(opts) {
                Some(v) => args[i + 1] = v,
                None => {
                    args.drain(i..i + 2);
                }
            },
            None => {
                if let Some(v) = c4_settings(opts) {
                    let at = args
                        .iter()
                        .position(|a| a == "--append-system-prompt")
                        .map(|i| i + 2)
                        .or_else(|| args.iter().position(|a| a == "--permission-mode").map(|i| i + 2))
                        .or_else(|| args.iter().position(|a| a == "--model").map(|i| i + 2))
                        .unwrap_or(2);
                    args.splice(at..at, ["--settings".to_string(), v]);
                }
            }
        }
        args
    }

    /// The `tmux new-window` arguments as launch_window built them before
    /// package "runner" (copied from bb0b84fd).
    fn previous_new_window_args(opts: &SpawnOptions, session_id: &str, resuming: bool, window_name: &str, model_override: Option<&str>) -> Vec<String> {
        let claude_args = with_c4_settings(previous_live_args(session_id, resuming, opts, model_override), opts);
        let env = previous_live_env(opts);
        let inner = format!(
            "cd {} && {}{} {}",
            shell_quote(&opts.workspace_root.to_string_lossy()),
            env_prefix(&env).unwrap(),
            shell_quote(&claude_bin()),
            claude_args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
        );
        ["new-window", "-t", &opts.tmux_session, "-n", window_name, "-P", "-F", "#{window_id}", &inner]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// Package "runner": the model parameter reaches `--model`; the fallback
    /// retry's model replaces it.
    #[test]
    fn the_model_parameter_reaches_the_arguments() {
        let ws = tempfile::tempdir().unwrap();
        let mut o = args_test_opts(ws.path(), vec![]);
        o.model = Some("model-a".into());
        let args = build_claude_args("sid", false, &o, None);
        assert_eq!(&args[2..4], &["--model", "model-a"]);
        let args = build_claude_args("sid", false, &o, Some("fallback-b"));
        assert_eq!(&args[2..4], &["--model", "fallback-b"]);
        assert_eq!(args.iter().filter(|a| *a == "--model").count(), 1);
    }

    /// Package "runner": a process without USER or LOGNAME gives the session
    /// both, from the account database; a caller's value is kept.
    #[test]
    fn a_session_without_user_gets_it_from_the_account_database() {
        let ws = tempfile::tempdir().unwrap();
        let mut o = args_test_opts(ws.path(), vec![]);
        let account = crate::runner::account::missing_account_vars(|_| None, Some("acct"));
        let env = session_env_with(&o, account.clone()).unwrap();
        assert!(env.contains(&("USER".into(), "acct".into())));
        assert!(env.contains(&("LOGNAME".into(), "acct".into())));
        o.env = vec![("USER".into(), "caller".into())];
        let env = session_env_with(&o, account).unwrap();
        assert_eq!(env.iter().filter(|(k, _)| k == "USER").map(|(_, v)| v.as_str()).collect::<Vec<_>>(), vec!["caller"]);
        // The real rule uses this process's environment and the database.
        let real = session_env(&args_test_opts(ws.path(), vec![])).unwrap();
        let name = crate::runner::account::account_name().unwrap();
        for var in ["USER", "LOGNAME"] {
            match std::env::var(var).ok().filter(|v| !v.is_empty()) {
                Some(_) => assert!(!real.iter().any(|(k, _)| k == var)),
                None => assert!(real.contains(&(var.to_string(), name.clone()))),
            }
        }
    }

    /// P2-10: the environment the launcher starts `claude` with carries the
    /// test instance's folder, replacing a caller's value.
    #[test]
    fn test_instance_launch_environment_carries_its_config_folder() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
        let mut opts = args_test_opts(ws.path(), vec![]);
        opts.env = vec![("CLAUDE_CONFIG_DIR".into(), "/elsewhere".into())];
        let env = session_env(&opts).unwrap();
        let dirs: Vec<&String> = env.iter().filter(|(k, _)| k == "CLAUDE_CONFIG_DIR").map(|(_, v)| v).collect();
        assert_eq!(dirs, vec![&ws.path().join("claude-config").to_string_lossy().into_owned()]);
    }

    #[test]
    fn sessions_outside_a_test_instance_keep_their_deny_rules() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("nucleus.toml"), "[instance]\ntest = false\n").unwrap();
        let mut opts = args_test_opts(ws.path(), vec![]);
        assert_eq!(deny_value(&build_claude_args("sid", false, &opts, None)), None);
        opts.disallowed_tools = vec!["WebFetch".into()];
        assert_eq!(deny_value(&build_claude_args("sid", false, &opts, None)).as_deref(), Some("WebFetch"));
    }

    #[test]
    fn private_dir_is_skipped_when_absent() {
        let ws = tempfile::tempdir().unwrap();
        let opts = args_test_opts(ws.path(), vec![]);
        let args = build_claude_args("sid", false, &opts, None);
        assert!(add_dir_values(&args).is_empty(), "{args:?}");
    }

    #[test]
    fn pane_model_error_detection() {
        // The actual fable-5 boot banner.
        assert!(pane_shows_model_error(
            "Claude Fable 5 is currently unavailable. Please use Opus 4.8 or another available model."
        ));
        // The post-send error.
        assert!(pane_shows_model_error(
            "There's an issue with the selected model (claude-fable-5). It may not exist or you may not have access to it."
        ));
        // A normal ready pane must NOT trip it.
        assert!(!pane_shows_model_error(
            "❯ \n~/Development/nucleus | main | Opus 4.8\n⏵⏵ auto mode on (shift+tab to cycle)"
        ));
    }

    #[test]
    fn classify_infra_reply_catches_the_banners_that_got_posted() {
        // The exact text the 2026-08-24 13:01 fire posted to WhatsApp as if
        // it were the deliverable.
        assert_eq!(
            classify_infra_reply(
                "There's an issue with the selected model (claude-fable-5). It may not exist or you may not have access to it. Run /model to pick a different model."
            ),
            Some(InfraError::ModelUnavailable)
        );
        // Leading/trailing whitespace from the transcript must not hide it.
        assert_eq!(
            classify_infra_reply(
                "\n  Claude Fable 5 is currently unavailable. Please use Opus 4.8 or another available model.  \n"
            ),
            Some(InfraError::ModelUnavailable)
        );
        // The 09:03 fire, which then died in the outbound queue.
        assert_eq!(
            classify_infra_reply(
                "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)"
            ),
            Some(InfraError::Api)
        );
        assert_eq!(
            classify_infra_reply("API Error: 529 Overloaded"),
            Some(InfraError::Api)
        );
        // Expired credentials are fatal, never a retryable API error.
        assert_eq!(
            classify_infra_reply("Not logged in · Please run /login"),
            Some(InfraError::NotLoggedIn)
        );
        // The exact banner the heartbeat sweep posted to WhatsApp every 30
        // min on 2026-09-19 once the account hit its Max session limit.
        assert_eq!(
            classify_infra_reply("You've hit your session limit · resets 8:50pm"),
            Some(InfraError::UsageLimit)
        );
        assert_eq!(
            classify_infra_reply("Claude usage limit reached. Resets at 8:50pm."),
            Some(InfraError::UsageLimit)
        );
        // The phantom turn the respawned, still-limited session returned.
        assert_eq!(
            classify_infra_reply("No response requested."),
            Some(InfraError::NoTurn)
        );
        assert_eq!(
            classify_infra_reply("  No response requested  "),
            Some(InfraError::NoTurn)
        );
    }

    #[test]
    fn classify_infra_reply_leaves_limit_reports_alone() {
        // A genuine multi-line heartbeat report ABOUT a usage limit keeps its
        // newlines and must still deliver — only the one-line banner is a
        // failure surface.
        let report = "Heartbeat: the WhatsApp session hit its usage limit at 23:00.\n\
                      It resets at 8:50pm; reminders will queue until then.";
        assert_eq!(classify_infra_reply(report), None);
        // A report quoting the phantom string is content, not the phantom.
        let quoting = "The 23:30 fire came back with \"No response requested.\" — the session \
                       was still usage-limited and produced no turn.";
        assert_eq!(classify_infra_reply(quoting), None);
    }

    #[test]
    fn classify_infra_reply_leaves_real_answers_alone() {
        assert_eq!(
            classify_infra_reply("Switched the default to Opus. Nothing else pins a model."),
            None
        );
        // A long answer quoting the banner is content, not a failure — this
        // is what a session explaining the incident writes.
        let quoting = format!(
            "The fire failed because the pane said \"There's an issue with the selected model \
             (claude-fable-5). It may not exist or you may not have access to it.\" and the \
             spawn-time check never saw it. {}",
            "Detail follows. ".repeat(20)
        );
        assert!(quoting.len() > INFRA_ERROR_REPLY_MAX_LEN);
        assert_eq!(classify_infra_reply(&quoting), None);
        // Same for a report that mentions an API error it recovered from.
        let recovered = format!(
            "The 09:03 fire hit \"API Error: Can't reach the API server\" and retried clean. {}",
            "Detail follows. ".repeat(30)
        );
        assert!(recovered.len() > INFRA_ERROR_REPLY_MAX_LEN);
        assert_eq!(classify_infra_reply(&recovered), None);
    }

    #[test]
    fn the_fallback_model_comes_from_the_table() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(fallback_model(d.path()), None, "no nucleus.toml: no fallback");
        std::fs::write(
            d.path().join("nucleus.toml"),
            "[models]\nclaude_code_fallback = \"fb-model\"\n[[models.provider]]\nname = \"anthropic\"\nrunner = \"claude-code\"\n\
             main_vendor = true\nno_training = { checked_on = \"2026-11-20\", source = \"https://example.com/terms\" }\nallowed = [\"fb-model\"]\n",
        )
        .unwrap();
        assert_eq!(fallback_model(d.path()).as_deref(), Some("fb-model"));
        // A fallback that is not an allowed model: the table is refused, no
        // fallback.
        std::fs::write(d.path().join("nucleus.toml"), "[models]\nclaude_code_fallback = \"fb-model\"\n").unwrap();
        assert_eq!(fallback_model(d.path()), None);
    }


    pub(super) static AUTO_STILL: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);
    pub(super) static READY_WAITED: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);
    static START_EVENTS: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    pub(super) fn start_event(event: &'static str) {
        START_EVENTS.lock().unwrap().push(event);
    }

    /// Each tmux integration test runs in a child with its own socket root,
    /// account environment, UTF-8 server and no user tmux configuration.
    /// No process-wide environment changes leak into sibling tests.
    fn isolated_tmux(name: &str) -> bool {
        const CASE: &str = "NUCLEUS_ISOLATED_SESSION_TEST";
        if std::env::var(CASE).as_deref() == Ok(name) { return false; }
        // Honour an explicitly selected tmux scratch root. By default use
        // /tmp: macOS $TMPDIR can make the longer -L socket names exceed
        // the 104-byte Unix socket address limit (including /private).
        let root = std::env::var_os("TMUX_TMPDIR").unwrap_or_else(|| "/tmp".into());
        let dir = tempfile::Builder::new().prefix("nt").tempdir_in(root).unwrap();
        let configure = |cmd: &mut std::process::Command| {
            cmd.env_remove("TMUX").env("TMUX_TMPDIR", dir.path())
                .env("LANG", "en_US.UTF-8").env("LC_ALL", "en_US.UTF-8");
            if let Some(account) = crate::runner::account::account_name() {
                cmd.env("USER", &account).env("LOGNAME", account);
            }
        };
        let mut server = std::process::Command::new("tmux");
        configure(&mut server);
        let server = server.args(["-f", "/dev/null", "new-session", "-d", "-s", "harness", "sleep 180"]).output().expect("test tmux server");
        assert!(server.status.success(), "{}", String::from_utf8_lossy(&server.stderr));
        let log = std::fs::File::create(dir.path().join("test.log")).unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        configure(&mut cmd);
        let mut child = cmd.env(CASE, name)
            .args(["--exact", &format!("claude_session::tests::{name}"), "--nocapture", "--test-threads=1"])
            .stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(180);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() { break Some(s); }
            if Instant::now() >= deadline {
                let _ = child.kill(); let _ = child.wait(); break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut cleanup = std::process::Command::new("tmux");
        configure(&mut cleanup);
        let _ = cleanup.arg("kill-server").output();
        let output = std::fs::read_to_string(dir.path().join("test.log")).unwrap();
        assert!(status.is_some_and(|s|s.success()), "waiting for isolated tmux test {name} (180-second safety limit):\n{output}");
        assert!(output.contains("test result: ok. 1 passed"), "isolated tmux case {name} did not run exactly one test:
{output}");
        true
    }

    async fn wait_pane(target: &str, wanted: &str) {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if pane_content(target).await.contains(wanted) { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap_or_else(|_|panic!("waiting for test pane {target} to show {wanted:?}"));
    }

    async fn tmux_kill(session: &str) {
        let _ = Command::new("tmux")
            .args(["kill-session", "-t", session])
            .output()
            .await;
    }

    async fn pane_content(target: &str) -> String {
        let out = Command::new("tmux")
            .args(["capture-pane", "-t", target, "-p"])
            .output()
            .await
            .expect("tmux capture-pane");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Driver: synthesize a "Resume from summary" pane, then have a
    /// background task overwrite it with a ready-looking pane once we've
    /// observed the auto-dismiss keys arrive. Asserts the ready path
    /// completes within a generous timeout (well under the 60s spawn
    /// budget).
    #[tokio::test]
    async fn wait_for_tui_ready_auto_dismisses_resume_picker() {
        if isolated_tmux("wait_for_tui_ready_auto_dismisses_resume_picker") { return; }
        let session = "nucleus-tui-ready-test";
        tmux_kill(session).await;

        // tmux new-session pinning a noop shell so the pane is alive and
        // we can `respawn-window` text into it via printf.
        let out = Command::new("tmux")
            .args(["new-session", "-d", "-s", session, "cat"])
            .output()
            .await
            .expect("tmux new-session");
        assert!(out.status.success(), "tmux new-session failed");
        let target = format!("{session}:0");

        // Seed pane with the resume-picker text. We send via send-keys
        // so the bytes land in the pane buffer; the `cat` process keeps
        // them visible.
        let seed = "❯ Resume from summary?\n  1. Resume from summary\n  2. Start fresh\n";
        let _ = Command::new("tmux")
            .args(["send-keys", "-t", &target, seed])
            .output()
            .await;
        // Give tmux a moment to render before we start polling.
        wait_pane(&target, "Resume from summary?").await;

        // Background task: once the pane shows the dismissal keystrokes
        // (the test pane will literally echo "1\n" because cat is the
        // process), rewrite the pane with a ready-looking screen.
        let target_clone = target.clone();
        let painter = tokio::spawn(async move {
            loop {
                let pane = pane_content(&target_clone).await;
                if pane.contains("1\n") || pane.contains("\n1\n") {
                    // Replace pane content: clear, then write a ready frame.
                    let _ = Command::new("tmux")
                        .args(["send-keys", "-t", &target_clone, "C-l"])
                        .output()
                        .await;
                    let _ = Command::new("tmux")
                        .args([
                            "send-keys",
                            "-t",
                            &target_clone,
                            "❯ ready\nTry asking me something\nauto mode on\n",
                        ])
                        .output()
                        .await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        let res = wait_for_tui_ready(&target, Duration::from_secs(60)).await;
        let _ = painter.await;
        tmux_kill(session).await;

        assert!(res.is_ok(), "wait_for_tui_ready failed: {:?}", res);
    }

    /// When wait_for_tui_ready is pointed at a pane that's stuck on a
    /// prompt it doesn't know how to dismiss (here: a plausible-looking
    /// "Choose the credential" auth picker we haven't taught it about),
    /// it should still time out — but only after the timeout expires.
    /// We don't test the *named* prompt path here (we haven't added one
    /// beyond ResumeFromSummary); this just asserts the timeout path
    /// still bails as before.
    #[tokio::test]
    async fn wait_for_tui_ready_times_out_on_unknown_prompt() {
        if isolated_tmux("wait_for_tui_ready_times_out_on_unknown_prompt") { return; }
        let session = "nucleus-tui-ready-test-2";
        tmux_kill(session).await;
        let out = Command::new("tmux")
            .args(["new-session", "-d", "-s", session, "cat"])
            .output()
            .await
            .expect("tmux new-session");
        assert!(out.status.success());
        let target = format!("{session}:0");
        let _ = Command::new("tmux")
            .args([
                "send-keys",
                "-t",
                &target,
                "Choose the credential to use:\n  1. account-a\n  2. account-b\n",
            ])
            .output()
            .await;
        let res = wait_for_tui_ready(&target, Duration::from_millis(800)).await;
        tmux_kill(session).await;
        assert!(res.is_err(), "expected timeout, got: {:?}", res);
        let msg = res.unwrap_err().to_string();
        assert!(
            msg.contains("did not become ready"),
            "unexpected error message: {msg}"
        );
    }

    /// A fake `claude` for the start-screen tests: prints `first`, waits
    /// `pause` seconds, then (when `then` is not empty) clears the screen and
    /// prints `then`, and stays up. Every key typed into its window is
    /// recorded in `<dir>/keys` (the terminal does not echo them). Never a
    /// real session.
    fn fake_claude(dir: &Path, first: &str, pause: u32, then: &str) -> crate::runner::Program {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-claude");
        let keys = dir.join("keys");
        let redraw = if then.is_empty() {
            String::new()
        } else {
            format!("printf '\\033[H\\033[2J'\ncat <<'EOF2'\n{then}\nEOF2\n")
        };
        let script = format!(
            "#!/bin/sh\nstty -icanon -echo min 1\ncat <<'EOF1'\n{first}\nEOF1\nsleep {pause}\n{redraw}exec cat > '{}'\n",
            keys.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::runner::Program { path, sha256: None }
    }

    /// Package S3: a session's start and its prompts take a permit; a
    /// session the daemon starts for the primary takes none (reason (b)).
    #[test]
    fn a_session_start_and_its_prompts_take_a_permit_unless_placed_by_the_primary() {
        use crate::swarm::gate::ActionKind;
        use crate::swarm::test_support::{waits_code, ws, Gate, PRIMARY};
        let w = ws(Gate::NotPrimary);
        let mut o = args_test_opts(w.path(), vec![]);
        let e = session_permit(&o, ActionKind::SessionStart, SESSION_START_MAX).unwrap_err();
        assert_eq!(waits_code(&e), Some("names-other"));
        assert_eq!(waits_code(&session_permit(&o, ActionKind::SessionPrompt, Duration::ZERO).unwrap_err()), Some("names-other"));
        o.placed_by_primary = true;
        assert!(session_permit(&o, ActionKind::SessionStart, SESSION_START_MAX).unwrap().is_none());
        for g in [Gate::Off, PRIMARY] {
            let w = ws(g);
            assert!(session_permit(&args_test_opts(w.path(), vec![]), ActionKind::SessionStart, SESSION_START_MAX).unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn a_swarm_session_start_refuses_before_tmux_when_sandbox_settings_are_missing() {
        let w = crate::swarm::test_support::ws(crate::swarm::test_support::PRIMARY);
        let mut o = args_test_opts(w.path(), vec![]);
        o.placed_by_primary = true;
        o.sandbox = None;
        let error = Session::spawn(o).await.err().expect("must refuse a swarm start before launching tmux");
        assert!(format!("{error:#}").contains("swarm-session-sandbox-required"), "{error:#}");
    }

    #[test]
    fn the_required_sandbox_version_includes_repository_locks() {
        assert!(!supports_swarm_sandbox("2.1.284 (Claude Code)"));
        assert!(!supports_swarm_sandbox("2.1.294 (Claude Code)"));
        assert!(supports_swarm_sandbox("2.1.295 (Claude Code)"));
        assert!(!supports_swarm_sandbox("2.1.295-dev"));
    }

    #[test]
    fn local_reviews_are_text_only_and_outward_tools_still_need_a_permit() {
        use crate::swarm::{gate::{ActionKind, LocalReview}, test_support::{ws, Gate}};
        let w = ws(Gate::NotPrimary);
        let mut o = args_test_opts(w.path(), vec![]);
        assert!(session_permit(&o, ActionKind::SessionStart, SESSION_START_MAX).is_err());
        o.local_review = Some(LocalReview::MachineSweep);
        assert!(session_permit(&o, ActionKind::SessionStart, SESSION_START_MAX).is_err(), "tools cannot use the class");
        o.no_tools = true;
        for kind in [LocalReview::MachineSweep, LocalReview::OperatorKnowledge] {
            o.local_review = Some(kind);
            assert!(session_permit(&o, ActionKind::SessionStart, SESSION_START_MAX).unwrap().is_none());
            assert!(session_permit(&o, ActionKind::SessionPrompt, Duration::ZERO).unwrap().is_none());
            assert!(crate::approvals::outward::authorize(w.path()).is_err());
        }
        o.local_review = None;
        assert!(session_permit(&o, ActionKind::SessionStart, SESSION_START_MAX).is_err(), "other jobs still wait");
    }

    /// Package S3: a start that waits opens no window.
    #[tokio::test]
    async fn a_session_start_that_waits_opens_no_window() {
        if isolated_tmux("a_session_start_that_waits_opens_no_window") { return; }
        use crate::swarm::test_support::{waits_code, ws, Gate};
        let w = ws(Gate::NotPrimary);
        let mut o = args_test_opts(w.path(), vec![]);
        o.tmux_session = format!("nucleus-s3-gate-{}", std::process::id());
        let e = tokio::time::timeout(Duration::from_secs(30), Session::spawn(o.clone())).await.unwrap().err().expect("waits");
        assert_eq!(waits_code(&e), Some("names-other"), "{e:#}");
        let out = Command::new("tmux").args(["list-windows", "-t", &o.tmux_session, "-F", "#{window_name}"]).output().await;
        let windows = out.map(|o| String::from_utf8_lossy(&o.stdout).lines().count()).unwrap_or(0);
        let _ = Command::new("tmux").args(["kill-session", "-t", &o.tmux_session]).output().await;
        assert!(windows <= 1, "only the session's own first window, no claude window");
    }

    fn fake_opts(ws: &Path, session: &str, program: crate::runner::Program) -> SpawnOptions {
        let mut o = args_test_opts(ws, vec![]);
        o.tmux_session = session.into();
        o.program = Some(program);
        o.ready_timeout = Duration::from_secs(60);
        o
    }

    async fn window_count(session: &str) -> usize {
        let out = Command::new("tmux").args(["list-windows", "-t", session, "-F", "#{window_id}"]).output().await.unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    const READY_FRAME: &str = "❯ \n~/work/project | main | Opus 4.8\n⏵⏵ auto mode on (shift+tab to cycle)";

    /// Review C2-01: a session that starts a run task's recorded choice
    /// never relaunches on the fallback model: a model-unavailable start
    /// ends with the named reason, also when a fallback is set. A session
    /// without a level relaunches on the fallback (and here fails again).
    #[tokio::test]
    async fn a_recorded_choice_is_not_relaunched_on_the_fallback_model() {
        if isolated_tmux("a_recorded_choice_is_not_relaunched_on_the_fallback_model") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("nucleus.toml"),
            "[models]\nclaude_code_fallback = \"fb\"\n[[models.provider]]\nname = \"p\"\nrunner = \"claude-code\"\nallowed = [\"fb\", \"m-a\"]\n\
             no_training = { checked_on = \"2026-11-20\", source = \"https://example.com/terms\" }\n",
        )
        .unwrap();
        let screen = format!("{READY_FRAME}\n  Claude Fable 5 is currently unavailable. Please use Opus 4.8 or another available model.");
        for (recorded, want) in [(true, crate::models::MODEL_UNAVAILABLE), (false, "session spawn: both the configured/default model and the fallback")] {
            let session = format!("nucleus-test-runner-rc{}-{}", recorded as u8, std::process::id());
            let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), &screen, 0, ""));
            o.model = Some("m-a".into());
            o.recorded_choice = recorded;
            o.ready_timeout = Duration::from_secs(60);
            let e = Session::spawn(o).await.err().expect("the start must fail");
            let _ = Command::new("tmux").args(["kill-session", "-t", &session]).output().await;
            assert!(format!("{e:#}").contains(want), "recorded {recorded}: {e:#}");
        }
    }

    /// Package "runner": "not logged in" fails the start at once, with its
    /// named error, before the readiness timeout, and closes the window.
    #[tokio::test]
    async fn not_logged_in_fails_the_start_at_once_and_closes_the_window() {
        if isolated_tmux("not_logged_in_fails_the_start_at_once_and_closes_the_window") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let session = format!("nucleus-test-runner-nli-{}", std::process::id());
        let screen = "❯ \n  Not logged in · Please run /login\n⏵⏵ auto mode on (shift+tab to cycle)";
        let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), screen, 0, ""));
        o.ready_timeout = Duration::from_secs(30);
        let e = Session::spawn(o).await.err().expect("the start must fail");
        assert!(!START_EVENTS.lock().unwrap().contains(&"ready-timeout"), "the long readiness wait was never exhausted");
        assert_eq!(crate::runner::start_error(&e), Some(&StartError::NotLoggedIn), "{e:#}");
        assert_eq!(window_count(&session).await, 1, "only the session's first window is left");
        tmux_kill(&session).await;
    }

    /// Package "runner": a screen not in the table fails at the readiness
    /// timeout with the screen's first lines, and the window is closed.
    #[tokio::test]
    async fn an_unknown_screen_fails_at_the_timeout_with_its_first_lines() {
        if isolated_tmux("an_unknown_screen_fails_at_the_timeout_with_its_first_lines") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let session = format!("nucleus-test-runner-unk-{}", std::process::id());
        let screen = "Choose the credential to use:\n  1. account-a SECRET_SENTINEL\n  2. account-b";
        let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), screen, 0, ""));
        let timeout = Duration::from_millis(800);
        o.ready_timeout = timeout;
        let e = Session::spawn(o).await.err().expect("the start must fail");
        assert!(START_EVENTS.lock().unwrap().contains(&"ready-timeout"), "the unknown screen exhausted readiness");
        assert!(READY_WAITED.lock().unwrap().is_some_and(|actual| actual >= timeout), "readiness ended before its configured timeout");
        assert!(matches!(crate::runner::start_error(&e), Some(StartError::NotReady { .. })), "{e:#}");
        // Review R2: no screen text in the error chain (what reminders,
        // tasks, the node daemon and the logs of their callers show and
        // store) nor in the operator notice.
        let chain = format!("{e:#} / {e:?}");
        let notice = crate::runner::start_failure_notice(&e).unwrap();
        for text in [chain.as_str(), notice.as_str()] {
            assert!(!text.contains("SECRET_SENTINEL") && !text.contains("Choose the credential"), "{text}");
        }
        assert!(notice.contains("local log"), "{notice}");
        assert_eq!(window_count(&session).await, 1);
        tmux_kill(&session).await;
    }

    /// Review R1: a resumed conversation whose lines quote a failing start
    /// screen (at the start of an assistant line, an echoed input line, a
    /// quoted line), beside a ready input prompt, starts normally.
    #[tokio::test]
    async fn a_resumed_conversation_quoting_failing_screens_starts() {
        if isolated_tmux("a_resumed_conversation_quoting_failing_screens_starts") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let session = format!("nucleus-test-runner-quote-{}", std::process::id());
        let screen = format!(
            "● Not logged in · Please run /login\n❯ Select login method: showed up\n  \"Adding a new directory: /some/project\"\n\n{READY_FRAME}"
        );
        let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), &screen, 0, ""));
        o.permission_mode = Some(PermissionMode::Default);
        let s = Session::spawn(o).await.expect("a healthy resumed screen starts");
        let _ = s.close().await;
        tmux_kill(&session).await;
    }

    /// Package "runner": the added-directory confirmation fails at once.
    #[tokio::test]
    async fn the_added_directory_confirmation_fails_at_once() {
        if isolated_tmux("the_added_directory_confirmation_fails_at_once") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let session = format!("nucleus-test-runner-add-{}", std::process::id());
        let screen = " Adding a new directory:\n\n ❯ 1. Yes, add it\n   2. No, leave it out";
        let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), screen, 0, ""));
        o.ready_timeout = Duration::from_secs(30);
        let e = Session::spawn(o).await.err().expect("the start must fail");
        assert!(!START_EVENTS.lock().unwrap().contains(&"ready-timeout"), "the long readiness wait was never exhausted");
        assert_eq!(crate::runner::start_error(&e), Some(&StartError::AddedFolderConfirmation), "{e:#}");
        assert_eq!(window_count(&session).await, 1);
        tmux_kill(&session).await;
    }

    /// The folder trust screen as Claude Code 2.1.327 draws it (captured
    /// from a real session on the test instance, 2026-11-22).
    const TRUST_SCREEN: &str = " Accessing workspace:\n\n /w/acme__widget/item-6\n\n Quick safety check: Is this a project you created or one you trust? (Like your\n own code, a well-known open source project, or work from your team). If not,\n take a moment to review what's in this folder first.\n\n Claude Code'll be able to read, edit, and execute files here.\n\n Security guide\n\n ❯ No, exit\n   Yes, I trust this folder\n\n Enter to confirm · Esc to cancel";

    /// First real run: the trust screen of a folder Nucleus did not create
    /// for the session (no trust folder, or another folder) fails the start
    /// at once with its named error, and no key reaches the screen.
    #[tokio::test]
    async fn the_trust_screen_of_a_folder_nucleus_did_not_create_fails_without_a_key() {
        if isolated_tmux("the_trust_screen_of_a_folder_nucleus_did_not_create_fails_without_a_key") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        for case in ["none", "other"] {
            let ws = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let session = format!("nucleus-test-runner-trust-{}-{case}", std::process::id());
            let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), TRUST_SCREEN, 0, ""));
            o.ready_timeout = Duration::from_secs(30);
            if case == "other" {
                o.trust_folder = Some(crate::runner::trust::TrustableFolder::for_test(other.path()));
            }
            START_EVENTS.lock().unwrap().clear();
            let e = Session::spawn(o).await.err().expect("the start must fail");
            assert!(!START_EVENTS.lock().unwrap().contains(&"ready-timeout"), "{case}: no readiness wait");
            assert_eq!(crate::runner::start_error(&e), Some(&StartError::FolderTrustNotAllowed), "{case}: {e:#}");
            let keys = std::fs::read(ws.path().join("keys")).unwrap_or_default();
            assert!(keys.is_empty(), "{case}: no key was sent: {keys:?}");
            tmux_kill(&session).await;
        }
    }

    /// First real run: for the folder Nucleus created for the session, the
    /// start moves the highlight off "No, exit" (it never presses Enter on
    /// it).
    #[tokio::test]
    async fn the_trust_screen_of_a_folder_nucleus_created_is_answered() {
        if isolated_tmux("the_trust_screen_of_a_folder_nucleus_created_is_answered") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let session = format!("nucleus-test-runner-trust-yes-{}", std::process::id());
        let screen = TRUST_SCREEN.replace("/w/acme__widget/item-6", &ws.path().canonicalize().unwrap().to_string_lossy());
        let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), &screen, 0, ""));
        o.ready_timeout = Duration::from_secs(2);
        o.trust_folder = Some(crate::runner::trust::TrustableFolder::for_test(ws.path()));
        let e = Session::spawn(o).await.err().expect("the fake never becomes ready");
        assert_ne!(crate::runner::start_error(&e), Some(&StartError::FolderTrustNotAllowed), "{e:#}");
        let keys = String::from_utf8_lossy(&std::fs::read(ws.path().join("keys")).unwrap_or_default()).into_owned();
        assert!(keys.contains("\u{1b}[B") || keys.contains("\u{1b}OB"), "Down was sent: {keys:?}");
        assert!(!keys.contains('\r') && !keys.contains('\n'), "no Enter while No is highlighted: {keys:?}");
        tmux_kill(&session).await;
    }

    /// Review M2: the trust screen is confirmed only for the folder it
    /// names when that is, canonically, the checked folder, and the key
    /// comes from the matched block's own highlighted row.
    #[test]
    fn the_trust_key_needs_the_named_folder_and_the_blocks_own_highlight() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("clones/acme__widget/item-6");
        let other = t.path().join("clones/acme__widget/item-7");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let folder = crate::runner::trust::TrustableFolder::for_test(&dir);
        let check = Some(TrustCheck { folder: &folder, cwd: &dir });
        let real = dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let screen = |path: &str, yes: bool| {
            let rows = if yes { "   No, exit\n ❯ Yes, I trust this folder" } else { " ❯ No, exit\n   Yes, I trust this folder" };
            format!(" Accessing workspace:\n\n {path}\n\n Quick safety check: Is this a project you created or one you trust?\n\n Security guide\n\n{rows}\n\n Enter to confirm · Esc to cancel")
        };
        assert_eq!(trust_key(&screen(&real, false), check), Ok(Some(TrustKey::Down)));
        assert_eq!(trust_key(&screen(&real, true), check), Ok(Some(TrustKey::Enter)));
        // Another folder, a parent, a missing one, no folder line at all.
        let parent = dir.parent().unwrap().canonicalize().unwrap();
        for named in [other.canonicalize().unwrap().to_string_lossy().into_owned(), parent.to_string_lossy().into_owned(), "/nonexistent/x".into()] {
            assert_eq!(trust_key(&screen(&named, true), check), Err(StartError::TrustFolderMismatch), "{named}");
        }
        assert_eq!(trust_key(&screen(&real, true).replace("Accessing workspace:", "Elsewhere:"), check), Err(StartError::TrustFolderMismatch));
        // A long path wrapped by the pane is joined again.
        let (a, b) = real.split_at(real.len() / 2);
        assert_eq!(trust_key(&screen(&format!("{a}\n {b}"), true), check), Ok(Some(TrustKey::Enter)));
        // A `❯ Yes …` line above the dialog (an echoed message) is not the
        // highlight: the block's own row is "No, exit".
        let quoted = format!("❯ Yes, do it\n{}", screen(&real, false));
        assert_eq!(trust_key(&quoted, check), Ok(Some(TrustKey::Down)));
        // No checked folder, or the working directory changed.
        assert_eq!(trust_key(&screen(&real, true), None), Err(StartError::FolderTrustNotAllowed));
        let moved = Some(TrustCheck { folder: &folder, cwd: &other });
        assert_eq!(trust_key(&screen(&real, true), moved), Err(StartError::FolderTrustNotAllowed));
    }

    /// Package "runner": the one-time auto-mode notice takes no key. A start
    /// that can still get it waits until the notice has rendered and the
    /// screen is still; a configuration folder that recorded it does not wait.
    #[tokio::test]
    async fn the_auto_mode_notice_is_waited_out_without_a_key() {
        if isolated_tmux("the_auto_mode_notice_is_waited_out_without_a_key") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let notice = "Auto mode lets Claude handle permission prompts automatically \u{2014} Claude checks each tool call for risky actions and prompt injection before executing.";
        for seen in [false, true] {
            let ws = tempfile::tempdir().unwrap();
            let conf = ws.path().join("conf");
            std::fs::create_dir_all(&conf).unwrap();
            if seen {
                std::fs::write(conf.join(".claude.json"), "{\"hasSeenAutoModeEntryWarning\": true}").unwrap();
            }
            let session = format!("nucleus-test-runner-auto-{}-{seen}", std::process::id());
            // The input prompt is ready at once; the notice comes 3 s later,
            // drawn as the message above the input row, as Claude Code does.
            let pause = if seen { 30 } else { 3 };
            let redrawn = format!("{notice}\n\n{READY_FRAME}");
            let mut o = fake_opts(ws.path(), &session, fake_claude(ws.path(), READY_FRAME, pause, &redrawn));
            o.permission_mode = Some(PermissionMode::Auto);
            o.env = vec![("CLAUDE_CONFIG_DIR".into(), conf.to_string_lossy().into_owned())];
            START_EVENTS.lock().unwrap().clear();
            let s = Session::spawn(o).await.expect("the start succeeds");
            let pane = pane_content(s.tmux_target().unwrap()).await;
            let events = START_EVENTS.lock().unwrap().clone();
            if seen {
                assert!(!events.contains(&"auto-enter"), "a recorded notice enters no notice wait: {events:?}");
            } else {
                assert!(pane.contains("Auto mode lets"), "returned before the notice");
                assert_eq!(events, ["auto-enter", "auto-seen", "auto-settled"], "notice appeared and settled before return");
                assert!(AUTO_STILL.lock().unwrap().is_some_and(|actual| actual >= AUTO_NOTICE_SETTLE),
                    "the last screen update must be at least one second before return");
            }
            // Retain the original input-observation settling interval; it
            // is not a wall-clock assertion about the runner's speed.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let keys = std::fs::read(ws.path().join("keys")).unwrap_or_default();
            assert!(keys.is_empty(), "no key was sent: {keys:?}");
            let _ = s.close().await;
            tmux_kill(&session).await;
        }
    }

    /// Package "runner": a tmux server started without USER and LOGNAME
    /// gets both from the account database, and a window opened afterwards
    /// carries them.
    #[tokio::test]
    async fn a_tmux_server_started_without_user_gets_it() {
        if isolated_tmux("a_tmux_server_started_without_user_gets_it") { return; }
        if Command::new("tmux").arg("-V").output().await.is_err() {
            return;
        }
        let sock = format!("nucleus-test-runner-env-{}", std::process::id());
        let server = ["-L", sock.as_str(), "-f", "/dev/null"];
        let out = Command::new("tmux")
            .args(server)
            .args(["new-session", "-d", "-s", "s", "sleep 60"])
            .env_remove("USER")
            .env_remove("LOGNAME")
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let show = |var: &'static str| {
            let server = server;
            async move {
                let o = Command::new("tmux").args(server).args(["show-environment", "-g", var]).output().await.unwrap();
                String::from_utf8_lossy(&o.stdout).trim().to_string()
            }
        };
        assert!(!show("USER").await.starts_with("USER="), "the test server must start without USER");
        let account = crate::runner::account::account_name().unwrap();
        ensure_tmux_account_env(&server, Some(&account)).await;
        assert_eq!(show("USER").await, format!("USER={account}"));
        assert_eq!(show("LOGNAME").await, format!("LOGNAME={account}"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("user");
        let cmd = format!("printf '%s' \"$USER\" > '{}'; sleep 5", file.display());
        // Target the session and let tmux select a free window index.
        let out = Command::new("tmux").args(server).args(["new-window", "-t", "s:", &cmd]).output().await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let got = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let got = std::fs::read_to_string(&file).unwrap_or_default();
                if !got.is_empty() { break got; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("waiting for new tmux window to write its USER");
        let _ = Command::new("tmux").args(server).arg("kill-server").output().await;
        assert_eq!(got, account);
    }

    /// Build a transcript JSONL with a realistic mix of entries — user
    /// text, assistant text, tool_use, tool_result, system-injected user
    /// turns, and a date-preamble-wrapped user message — then assert
    /// last_n_turns returns only the operator-meaningful text turns,
    /// chronologically, capped at N.
    #[test]
    fn last_n_turns_filters_and_orders_correctly() {
        let tmp = std::env::temp_dir().join(format!(
            "nucleus-last-n-turns-{}.jsonl",
            std::process::id()
        ));
        let mut lines: Vec<String> = Vec::new();
        // Non-conversational entries that should be ignored entirely.
        lines.push(r#"{"type":"permission-mode","permissionMode":"auto"}"#.to_string());
        lines.push(r#"{"type":"file-history-snapshot","messageId":"abc"}"#.to_string());
        // System-injected user turn — must be skipped.
        lines.push(r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<ide_opened_file>some log</ide_opened_file>"}]}}"#.to_string());
        // Date-preamble wrapped real user message — preamble stripped.
        lines.push(r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[context: today is 2026-05-23 (Sat), local 09:00 BRT]\n\nhello there"}]}}"#.to_string());
        // Assistant thinking + tool_use — ignored (no text block).
        lines.push(r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"…"},{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}"#.to_string());
        // Tool result entries are tagged role:user — must be skipped.
        lines.push(r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#.to_string());
        // Assistant text reply.
        lines.push(r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"hi! how can I help?"}]}}"#.to_string());
        // Another user message (string-form content rather than array form).
        lines.push(r#"{"type":"user","message":{"role":"user","content":"second user message"}}"#.to_string());
        // Assistant reply combining thinking + text — text block kept.
        lines.push(r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"…"},{"type":"text","text":"second assistant reply"}]}}"#.to_string());
        std::fs::write(&tmp, lines.join("\n")).expect("write tmp jsonl");

        let turns = last_n_turns(&tmp, 10);
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(turns.len(), 4, "expected 4 turns, got {:?}", turns);
        assert!(matches!(turns[0].role, TurnRole::User));
        assert_eq!(turns[0].text, "hello there");
        assert!(matches!(turns[1].role, TurnRole::Assistant));
        assert_eq!(turns[1].text, "hi! how can I help?");
        assert!(matches!(turns[2].role, TurnRole::User));
        assert_eq!(turns[2].text, "second user message");
        assert!(matches!(turns[3].role, TurnRole::Assistant));
        assert_eq!(turns[3].text, "second assistant reply");
    }

    /// When the transcript has more than N text turns, we keep only the
    /// last N and drop the older ones.
    #[test]
    fn last_n_turns_caps_at_n() {
        let tmp = std::env::temp_dir().join(format!(
            "nucleus-last-n-turns-cap-{}.jsonl",
            std::process::id()
        ));
        let mut lines = Vec::new();
        for i in 0..15 {
            lines.push(format!(
                r#"{{"type":"user","message":{{"role":"user","content":"u{i}"}}}}"#
            ));
            lines.push(format!(
                r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"a{i}"}}]}}}}"#
            ));
        }
        std::fs::write(&tmp, lines.join("\n")).expect("write tmp jsonl");

        let turns = last_n_turns(&tmp, 10);
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(turns.len(), 10);
        // Last 10 of 30 turns = u10..a14 (alternating).
        assert_eq!(turns[0].text, "u10");
        assert_eq!(turns[9].text, "a14");
    }

    /// Missing transcript file returns an empty Vec — callers treat this
    /// as "nothing to replay" without crashing the rotation.
    #[test]
    fn last_n_turns_missing_file_returns_empty() {
        let tmp = std::env::temp_dir().join("nucleus-last-n-turns-nope.jsonl");
        let _ = std::fs::remove_file(&tmp);
        let turns = last_n_turns(&tmp, 10);
        assert!(turns.is_empty());
    }

    /// transcript_events keeps tool calls and results, flags Claude Code's
    /// own user texts, numbers lines from 0, and does not count a record
    /// that is still being written.
    #[test]
    fn transcript_events_reads_tools_meta_and_positions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        let lines = [
            r#"{"type":"user","message":{"role":"user","content":"[context: today is x]\n\nfix the build"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"On it."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"make"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":[{"type":"text","text":"boom"}]}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":[{"type":"text","text":"Base directory for this skill: /x/y"}]}}"#,
            r#"{"type":"user","message":{"content":"<system-reminder>ignore</system-reminder>"}}"#,
            r#"{"type":"file-history-snapshot"}"#,
        ];
        std::fs::write(&path, format!("{}\n{{\"type\":\"user\",\"mess", lines.join("\n"))).unwrap();
        let read = transcript_events(&path, 0).unwrap();
        assert_eq!(read.complete_lines, 6, "the partial last record is not counted");
        let kinds: Vec<(usize, &TranscriptEventKind)> = read.events.iter().map(|e| (e.line, &e.kind)).collect();
        assert_eq!(kinds.len(), 5, "{kinds:?}");
        assert_eq!(kinds[0], (0, &TranscriptEventKind::Text { role: TurnRole::User, text: "fix the build".into(), meta: false }));
        assert!(matches!(kinds[1], (1, TranscriptEventKind::Text { role: TurnRole::Assistant, .. })));
        assert!(matches!(kinds[2], (1, TranscriptEventKind::ToolUse { name, .. }) if name == "Bash"));
        assert_eq!(
            kinds[3],
            (2, &TranscriptEventKind::ToolResult { tool_use_id: "t1".into(), is_error: true, text: "boom".into() })
        );
        assert!(matches!(kinds[4], (3, TranscriptEventKind::Text { meta: true, .. })));
        let later = transcript_events(&path, 2).unwrap();
        assert_eq!(later.events.first().map(|e| e.line), Some(2));
        assert_eq!(later.complete_lines, 6);
        // last_n_turns is the text part of the same reader.
        let turns = last_n_turns(&path, 10);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].text, "fix the build");
        // A final record without a newline counts once it is whole JSON.
        std::fs::write(&path, lines[0]).unwrap();
        assert_eq!(transcript_events(&path, 0).unwrap().complete_lines, 1);
    }

    /// transcript_events reports each completed turn's `turn_duration` line
    /// and time, and the newest timestamped record; a `/compact` line is
    /// Claude Code's, not the operator's.
    #[test]
    fn transcript_events_reports_turn_ends_and_local_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        let lines = [
            r#"{"type":"user","origin":{"kind":"human"},"timestamp":"2026-01-02T10:00:00Z","message":{"content":"deploy it"}}"#,
            r#"{"type":"assistant","timestamp":"2026-01-02T10:00:05Z","message":{"content":[{"type":"text","text":"Done."}]}}"#,
            r#"{"type":"system","subtype":"turn_duration","timestamp":"2026-01-02T10:00:06Z"}"#,
            r#"{"type":"user","timestamp":"2026-01-03T07:00:00Z","message":{"content":"/compact"}}"#,
            r#"{"type":"last-prompt","lastPrompt":"deploy it"}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        let read = transcript_events(&path, 0).unwrap();
        let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp();
        assert_eq!(read.turn_ends, vec![TurnEnd { line: 2, at: Some(at("2026-01-02T10:00:06Z")) }]);
        assert_eq!(read.last_activity, Some(at("2026-01-03T07:00:00Z")), "close records carry no time");
        let compact = read.events.iter().find(|e| e.line == 3).unwrap();
        assert!(matches!(&compact.kind, TranscriptEventKind::Text { meta: true, text, .. } if text == "/compact"));
        assert!(matches!(&read.events[0].kind, TranscriptEventKind::Text { meta: false, .. }));
        assert!(transcript_events(&path, 3).unwrap().turn_ends.is_empty());
    }

    /// The compaction wait counts only a compact_boundary written after the
    /// offset, and a record split across two writes is read whole.
    #[tokio::test]
    async fn wait_for_compaction_sees_only_a_boundary_after_the_offset() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        std::fs::write(&p, "{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n").unwrap();
        let from = std::fs::metadata(&p).unwrap().len();
        assert!(!wait_for_compaction(&p, from, Duration::from_millis(600)).await);
        let p2 = p.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut f = std::fs::OpenOptions::new().append(true).open(&p2).unwrap();
            f.write_all(b"{\"type\":\"user\",\"message\":{\"content\":\"/compact\"}}\n{\"type\":\"system\",\"subty")
                .unwrap();
            f.flush().unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            f.write_all(b"pe\":\"compact_boundary\",\"compactMetadata\":{\"trigger\":\"manual\"}}\n").unwrap();
        });
        assert!(wait_for_compaction(&p, from, Duration::from_secs(60)).await);
        writer.await.unwrap();
    }

    #[test]
    fn stored_session_reads_rfc3339_and_treats_anything_else_as_unknown() {
        let s = StoredSession::new("1".into(), "s".into(), "2026-10-14T04:00:00+00:00");
        assert_eq!(s.last_active.unwrap().to_rfc3339(), "2026-10-14T04:00:00+00:00");
        assert!(StoredSession::new("1".into(), "s".into(), "yesterday").last_active.is_none());
    }

    /// Chats without recent activity, and sessions with too few turns since
    /// their last compaction, are skipped without spawning anything.
    #[tokio::test]
    async fn daily_compact_skips_idle_chats_and_small_sessions_without_spawning() {
        let root = tempfile::tempdir().unwrap();
        let pool = SessionPool::new(PoolConfig {
            workspace_root: root.path().to_path_buf(),
            tmux_session: "nucleus-test-compact-skip".into(),
            ..PoolConfig::default()
        });
        let old = (chrono::Utc::now() - chrono::Duration::hours(30)).to_rfc3339();
        let recent = chrono::Utc::now().to_rfc3339();
        let stored = vec![
            StoredSession::new("idle".into(), uuid::Uuid::new_v4().to_string(), &old),
            StoredSession::new("unknown".into(), uuid::Uuid::new_v4().to_string(), "not a time"),
            // Recent, but its transcript does not exist: 0 turns.
            StoredSession::new("small".into(), uuid::Uuid::new_v4().to_string(), &recent),
        ];
        let stats = pool.daily_compact("test", stored, Duration::from_secs(60), None).await;
        assert_eq!(stats, CompactionStats { considered: 3, compacted: 0, skipped: 3, failed: 0 });
        assert!(pool.entries.read().await.is_empty(), "no slot was claimed");
    }

    /// Wraparound: at 03:30 local we sleep ~30 minutes; at 04:30 local we
    /// sleep ~23h30m. Use UTC as the timezone so the test doesn't depend
    /// on chrono-tz database availability for a specific region.
    #[test]
    fn duration_until_next_4am_wraps_correctly() {
        use chrono::{TimeZone, Utc};
        let tz = chrono_tz::UTC;

        // 03:30 UTC → next 04:00 UTC is 30 minutes away.
        let at_0330 = Utc.with_ymd_and_hms(2026, 5, 23, 3, 30, 0).unwrap();
        let d = duration_until_next_4am(at_0330, tz);
        assert_eq!(d.as_secs(), 30 * 60);

        // 04:30 UTC → next 04:00 is tomorrow, 23h30m away.
        let at_0430 = Utc.with_ymd_and_hms(2026, 5, 23, 4, 30, 0).unwrap();
        let d = duration_until_next_4am(at_0430, tz);
        assert_eq!(d.as_secs(), 23 * 3600 + 30 * 60);

        // Exactly 04:00 → next 04:00 is tomorrow (24h), not "right now".
        let at_0400 = Utc.with_ymd_and_hms(2026, 5, 23, 4, 0, 0).unwrap();
        let d = duration_until_next_4am(at_0400, tz);
        assert_eq!(d.as_secs(), 24 * 3600);
    }

    /// Run the production environment reader in a child so no other test
    /// observes a changed timezone.
    #[test]
    fn nucleus_tz_reads_env() {
        const CASE: &str = "NUCLEUS_TEST_TIMEZONE_CASE";
        if let Ok(expected) = std::env::var(CASE) {
            assert_eq!(nucleus_tz().name(), expected);
            return;
        }
        for (primary, fallback, expected) in [
            (Some("Europe/Berlin"), "Europe/London", "Europe/Berlin"),
            (None, "Europe/London", "Europe/London"),
        ] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "claude_session::tests::nucleus_tz_reads_env", "--test-threads=1"])
                .env(CASE, expected).env("TZ", fallback).env_remove("NUCLEUS_TZ");
            if let Some(primary) = primary {
                cmd.env("NUCLEUS_TZ", primary);
            }
            let out = cmd.output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && stdout.contains("test result: ok. 1 passed"),
                "{stdout}{}", String::from_utf8_lossy(&out.stderr));
        }
        assert_eq!(nucleus_tz_from([Some("Europe/Berlin".into()), None]), chrono_tz::Europe::Berlin);
        assert_eq!(nucleus_tz_from([None, None]), chrono_tz::UTC);
        assert_eq!(nucleus_tz_from([Some("invalid".into()), Some("Europe/Berlin".into())]), chrono_tz::Europe::Berlin);
    }

    fn write_jsonl(name: &str, lines: &[&str]) -> std::path::PathBuf {
        let tmp = std::env::temp_dir().join(format!("{name}-{}.jsonl", std::process::id()));
        std::fs::write(&tmp, lines.join("\n")).expect("write tmp jsonl");
        tmp
    }

    /// A finished run ends on an assistant text message → clean reply.
    #[test]
    fn clean_reply_when_session_ends_on_text() {
        let tmp = write_jsonl("nucleus-clean-text", &[
            r#"{"type":"user","message":{"role":"user","content":"prep my report"}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Let me open the board."},{"type":"tool_use","id":"t1","name":"Skill","input":{}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"📋 Sample-A daily-report — …"}]}}"#,
        ]);
        let clean = transcript_ends_with_clean_reply(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert!(clean, "session ending on assistant text should be clean");
    }

    /// The narration-leak shape: the last assistant *text* is a
    /// mid-process line, but the session's final events are `tool_use`
    /// calls (it was cut off / crashed mid-action) → NOT a clean reply.
    #[test]
    fn dirty_reply_when_session_ends_on_tool_use() {
        let tmp = write_jsonl("nucleus-dirty-tooluse", &[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"I accidentally opened the add-group input. Pressing Escape to cancel."}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"mcp__playwright__browser_press_key","input":{"key":"Escape"}}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t3","name":"mcp__playwright__browser_evaluate","input":{}}]}}"#,
        ]);
        let clean = transcript_ends_with_clean_reply(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert!(!clean, "session ending on a tool_use must not be a clean reply");
    }

    /// A trailing assistant message that mixes text + tool_use is still
    /// mid-action (the tool would have produced a result it never closed) →
    /// NOT clean. Guards against a skill narrating-and-acting in one turn.
    #[test]
    fn dirty_reply_when_final_message_mixes_text_and_tool_use() {
        let tmp = write_jsonl("nucleus-dirty-mixed", &[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"📋 Sample-A daily-report — …"}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Now closing the dialog."},{"type":"tool_use","id":"t4","name":"mcp__playwright__browser_press_key","input":{"key":"Escape"}}]}}"#,
        ]);
        let clean = transcript_ends_with_clean_reply(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert!(!clean, "a final text+tool_use message is mid-action, not clean");
    }

    /// Thinking-only trailing messages don't count as the final turn; the
    /// real last content-bearing message (text) decides.
    #[test]
    fn clean_reply_ignores_trailing_thinking_only_message() {
        let tmp = write_jsonl("nucleus-clean-thinking", &[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"📋 Sample-B daily-report — …"}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"done"}]}}"#,
        ]);
        let clean = transcript_ends_with_clean_reply(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert!(clean, "a thinking-only tail should not invalidate a text reply");
    }

    /// Missing/unreadable transcript → not clean (caller suppresses forward).
    #[test]
    fn dirty_reply_when_transcript_missing() {
        let tmp = std::env::temp_dir().join("nucleus-clean-nope.jsonl");
        let _ = std::fs::remove_file(&tmp);
        assert!(!transcript_ends_with_clean_reply(&tmp));
    }

    /// stop_reason drives completion: the LAST assistant message's reason
    /// wins, and a mid-action turn reports `tool_use` so `wait_for_assistant`
    /// keeps waiting instead of tearing the session down (the daily-report-fire bug).
    #[test]
    fn last_assistant_stop_reason_tracks_final_message() {
        // Mid-action: clicked a card, result came back, no follow-up yet.
        let mid = [
            r#"{"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"text","text":"Let me click the card."},{"type":"tool_use","id":"t1","name":"browser_click","input":{}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"clicked"}]}}"#,
        ].join("\n");
        assert_eq!(last_assistant_stop_reason(&mid).as_deref(), Some("tool_use"));

        // Finished: the model emitted its final answer.
        let done = format!(
            "{mid}\n{}",
            r#"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"📋 Sample-A daily-report — …"}]}}"#
        );
        assert_eq!(last_assistant_stop_reason(&done).as_deref(), Some("end_turn"));

        // No assistant message at all → None (fall back to quiescent).
        let none = r#"{"type":"user","message":{"role":"user","content":"hi"}}"#;
        assert_eq!(last_assistant_stop_reason(none), None);
    }

    /// Shared vectors for the verified-submit helpers (ADR-021/-022 era).
    /// The SAME file drives the TS mirror's tests in
    /// messaging/whatsapp/src/claude_session.test.ts — add cases there,
    /// never fork per-language expectations.
    const SUBMIT_VERIFY_VECTORS: &str = include_str!("../testdata/submit_verify_vectors.json");

    #[test]
    fn submit_verify_vectors_last_prompt_row() {
        let v: serde_json::Value = serde_json::from_str(SUBMIT_VERIFY_VECTORS).unwrap();
        let cases = v["last_prompt_row"].as_array().expect("vector array");
        assert!(!cases.is_empty());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let pane = case["pane"].as_str().unwrap();
            let expect = case["expect"].as_str().map(str::to_string);
            assert_eq!(last_prompt_row(pane), expect, "vector: {name}");
        }
    }

    #[test]
    fn submit_verify_vectors_draft_fragment() {
        let v: serde_json::Value = serde_json::from_str(SUBMIT_VERIFY_VECTORS).unwrap();
        let cases = v["draft_fragment"].as_array().expect("vector array");
        assert!(!cases.is_empty());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let content = case["content"].as_str().unwrap();
            let expect = case["expect"].as_str().unwrap();
            assert_eq!(draft_fragment(content), expect, "vector: {name}");
        }
    }

    /// Captured from a real wedged fire window on 2026-08-28: the payload is
    /// taller than the input box, so its FIRST line scrolled out of view and
    /// only the tail is on screen. Head-only matching reported "submit
    /// landed" and the fire waited out its whole timeout, prompt never sent.
    #[test]
    fn tall_draft_is_detected_by_its_tail() {
        let pane = "\
────────────────────────────────────────────────────────────────────────────────
❯ mutations. Before reporting, read today's reminders diary
  (memory/diaries/reminders/) for what earlier heartbeats already flagged:
  report each item at most once per day unless its state has CHANGED since. If
  something genuinely needs the operator's attention, reply with a short
  plain report (2-6 lines, lead with the item). If nothing does, reply
  exactly: HEARTBEAT_OK

────────────────────────────────────────────────────────────────────────────────
  ~/Development/nucleus  |   main  |  Opus 5 (1M context)
  ⏵⏵ auto mode on (shift+tab to cycle)";
        // A preamble, then ONE long system-prompt line the TUI hard-wraps
        // across the rows above.
        let content = "[context: today is 2026-08-28 (Fri), local 12:44 -03:00]\n\n\
             Heartbeat sweep (ADR-026). Read the checklist and check each item \
             cheaply — no mutations. Before reporting, read today's reminders \
             diary (memory/diaries/reminders/) for what earlier heartbeats \
             already flagged: report each item at most once per day unless its \
             state has CHANGED since. If something genuinely needs the \
             operator's attention, reply with a short plain report (2-6 lines, \
             lead with the item). If nothing does, reply exactly: HEARTBEAT_OK";
        let (head, tail) = draft_fragments(content);
        assert!(!pane.contains(&head), "head never reaches the screen");
        assert!(draft_stuck(pane, &head, &tail), "tall draft must read as stuck");

        let sent = "\
  exactly: HEARTBEAT_OK
· Gallivanting… (3s)
────────────────────────────────────────────────────────────────────────────────
❯
────────────────────────────────────────────────────────────────────────────────
  ~/Development/nucleus  |   main";
        assert!(!draft_stuck(sent, &head, &tail), "cleared row must read as sent");
    }

    /// Byte growth is not proof. A transcript collects far more non-user
    /// records than user turns, and any of them would have "confirmed" a
    /// prompt that was never sent (2026-08-28 review finding).
    #[tokio::test]
    async fn only_a_matching_user_entry_confirms_a_submit() {
        let dir = std::env::temp_dir().join(format!("nucleus-submit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        std::fs::write(&path, "").unwrap();
        let from = 0u64;
        let marker = "[context: today is 2026";

        // Noise the TUI writes on its own must NOT confirm anything.
        let noise = [
            r#"{"type":"attachment","attachment":{"type":"hook_success"}}"#,
            r#"{"type":"file-history-snapshot","messageId":"x"}"#,
            r#"{"type":"permission-mode","permissionMode":"auto"}"#,
            r#"{"type":"ai-title","aiTitle":"[context: today is 2026 something"}"#,
            r#"{"type":"cost-state"}"#,
        ]
        .join("\n");
        std::fs::write(&path, format!("{noise}\n")).unwrap();
        assert!(
            !transcript_has_user_marker(&path, from, marker).await,
            "non-user records must never confirm a submit"
        );

        // A user entry for a DIFFERENT payload must not confirm ours.
        let other = r#"{"type":"user","message":{"content":"[context: today is 1999-01-01] oi"}}"#;
        std::fs::write(&path, format!("{noise}\n{other}\n")).unwrap();
        assert!(!transcript_has_user_marker(&path, from, marker).await);

        // Ours does, as a plain string...
        let ours = r#"{"type":"user","message":{"content":"[context: today is 2026-08-28] oi"}}"#;
        std::fs::write(&path, format!("{noise}\n{ours}\n")).unwrap();
        assert!(transcript_has_user_marker(&path, from, marker).await);

        // ...and in the content-block form.
        let blocks = r#"{"type":"user","message":{"content":[{"type":"text","text":"[context: today is 2026-08-28] oi"}]}}"#;
        std::fs::write(&path, format!("{noise}\n{blocks}\n")).unwrap();
        assert!(transcript_has_user_marker(&path, from, marker).await);

        // Anything before `from` is history and must be ignored.
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(!transcript_has_user_marker(&path, len, marker).await);

        // A half-written trailing line must not panic or confirm.
        std::fs::write(&path, format!("{noise}\n{{\"type\":\"us")).unwrap();
        assert!(!transcript_has_user_marker(&path, from, marker).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Enter must never be pressed into a screen that is asking a question:
    /// it would pick the highlighted option and lose the message.
    #[test]
    fn choice_screens_are_recognised_and_our_draft_wins() {
        let (head, tail) = draft_fragments("[context: today is 2026-08-28]\n\nfaça a coisa");
        let picker = "\
────────────────────────────────────────
❯ Do you want to allow Bash(rm -rf /)?
  1. Yes
  2. No, and tell Claude what to do differently
────────────────────────────────────────";
        assert!(live_input_region(picker).is_some());
        assert!(CHOICE_MARKERS.iter().any(|m| picker.contains(m)));
        // Our own draft on the row must NOT read as a choice screen.
        let ours = "\
────────────────────────────────────────
❯ [context: today is 2026-08-28]
  faça a coisa
────────────────────────────────────────";
        assert!(draft_stuck(ours, &head, &tail));
    }

    #[test]
    fn submit_verify_vectors_draft_stuck() {
        let v: serde_json::Value = serde_json::from_str(SUBMIT_VERIFY_VECTORS).unwrap();
        let cases = v["draft_stuck"].as_array().expect("vector array");
        assert!(!cases.is_empty());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let pane = case["pane"].as_str().unwrap();
            let fragment = case["fragment"].as_str().unwrap();
            let expect = case["expect"].as_bool().unwrap();
            // The shared vectors are single-line drafts, where head == tail.
            assert_eq!(draft_stuck(pane, fragment, fragment), expect, "vector: {name}");
        }
    }

    /// Shared vectors for the ADR-025 rotation-reply split; the SAME file
    /// drives the TS mirror's tests.
    const ROTATION_REPLY_VECTORS: &str = include_str!("../testdata/rotation_reply_vectors.json");

    #[test]
    fn rotation_reply_vectors_split() {
        let v: serde_json::Value = serde_json::from_str(ROTATION_REPLY_VECTORS).unwrap();
        let cases = v["split_rotation_reply"].as_array().expect("vector array");
        assert!(!cases.is_empty());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let (summary, durable) = split_rotation_reply(case["reply"].as_str().unwrap());
            assert_eq!(summary, case["expect_summary"].as_str().unwrap(), "summary vector: {name}");
            assert_eq!(
                durable.as_deref(),
                case["expect_durable"].as_str(),
                "durable vector: {name}"
            );
        }
    }

    /// wait_for_draft_gone against a real tmux pane: a pane still showing
    /// our draft on the live ❯ row must return false at the deadline (the
    /// 2026-07-18 eaten-Enter shape), and must flip to true as soon as the
    /// live row clears.
    #[tokio::test]
    async fn wait_for_draft_gone_detects_stuck_then_cleared() {
        if isolated_tmux("wait_for_draft_gone_detects_stuck_then_cleared") { return; }
        let session = "nucleus-draft-gone-test";
        tmux_kill(session).await;
        let out = Command::new("tmux")
            .args(["new-session", "-d", "-s", session, "cat"])
            .output()
            .await
            .expect("tmux new-session");
        assert!(out.status.success(), "tmux new-session failed");
        let target = format!("{session}:0");

        // Seed the pane with a stuck draft on the live input row. `cat`
        // echoes typed keys, so send-keys paints the pane for capture-pane.
        let _ = Command::new("tmux")
            .args(["send-keys", "-t", &target, "-l", "❯ remind me tomorrow at 9am"])
            .output()
            .await;
        wait_pane(&target, "remind me tomorrow at 9am").await;

        let stuck_result =
            wait_for_draft_gone(
                &target,
                "remind me tomorrow at 9",
                "remind me tomorrow at 9",
                Duration::from_millis(900),
            )
                .await;
        assert!(!stuck_result, "draft on the live row must report NOT gone");

        // Repaint an empty prompt row on a FRESH line (cat echoes keystrokes
        // onto the current line, so the new ❯ must not append to the stuck
        // one). The old draft line stays visible above as history — exactly
        // the post-submit pane shape, and what last_prompt_row must skip.
        let _ = Command::new("tmux")
            .args(["send-keys", "-t", &target, "Enter"])
            .output()
            .await;
        let _ = Command::new("tmux")
            .args(["send-keys", "-t", &target, "-l", "❯ "])
            .output()
            .await;
        let gone_result =
            wait_for_draft_gone(
                &target,
                "remind me tomorrow at 9",
                "remind me tomorrow at 9",
                Duration::from_secs(60),
            )
            .await;
        assert!(gone_result, "cleared live row must report gone");

        tmux_kill(session).await;
    }

    // ---- typed-input limits and flow control (ADR-033) ----

    #[tokio::test]
    async fn every_typed_submit_refuses_content_over_the_cap() {
        // The session-send path (agent_msg) calls this directly, without
        // Session::ask's check.
        let err = type_and_submit_verified("nucleus-test-no-such-session:0", &"x".repeat(MAX_TYPED_INPUT_BYTES + 1), None)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("limit for a typed prompt"), "{err:#}");
        // Multibyte: under the limit in characters, over it in bytes.
        let err = type_and_submit_verified("nucleus-test-no-such-session:0", &"é".repeat(MAX_TYPED_INPUT_BYTES / 2 + 1), None)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("limit for a typed prompt"), "{err:#}");
    }

    /// A pane that shows typed bytes `lag` captures after they were sent,
    /// on a simulated clock.
    struct LaggingPane {
        lag: usize,
        clock: Duration,
        shown: String,
        pending: Vec<(String, usize)>,
        events: Vec<String>,
    }

    impl LaggingPane {
        fn new(lag: usize) -> Self {
            Self { lag, clock: Duration::ZERO, shown: String::new(), pending: vec![], events: vec![] }
        }
    }

    impl TypingIo for LaggingPane {
        async fn send(&mut self, args: &[String]) -> Result<()> {
            let bytes: Vec<u8> = args[4..].iter().map(|h| u8::from_str_radix(h, 16).unwrap()).collect();
            let text = String::from_utf8(bytes).unwrap();
            self.events.push(format!("send:{}", text.len()));
            self.pending.push((text, self.lag));
            Ok(())
        }
        async fn capture(&mut self) -> String {
            for p in &mut self.pending {
                p.1 = p.1.saturating_sub(1);
            }
            while self.pending.first().is_some_and(|p| p.1 == 0) {
                let (t, _) = self.pending.remove(0);
                self.shown.push_str(&t);
            }
            self.events.push(format!("capture:{}", self.shown.len()));
            format!("❯ {}", self.shown)
        }
        async fn sleep(&mut self, d: Duration) {
            self.clock += d;
        }
        fn elapsed_since(&self, start: Duration) -> Duration {
            self.clock.saturating_sub(start)
        }
        fn now(&self) -> Duration {
            self.clock
        }
    }

    #[tokio::test]
    async fn typing_sends_the_next_chunk_only_after_the_pane_shows_the_previous_one() {
        let content: String = ('a'..='d').map(|c| c.to_string().repeat(TYPE_CHUNK_BYTES)).collect();
        let mut pane = LaggingPane::new(3);
        let stats = type_with_flow_control("t", &content, &mut pane).await.unwrap();
        assert_eq!(stats, TypingStats { chunks: 4, stalls: 0 });
        let mut sent = 0usize;
        let mut last_capture: Option<usize> = None;
        for e in &pane.events {
            if let Some(n) = e.strip_prefix("send:") {
                if sent > 0 {
                    assert_eq!(last_capture, Some(sent), "a chunk was sent before the previous one was echoed");
                }
                sent += n.parse::<usize>().unwrap();
            } else {
                last_capture = Some(e.strip_prefix("capture:").unwrap().parse().unwrap());
            }
        }
    }

    #[tokio::test]
    async fn a_pane_that_never_echoes_costs_a_bounded_wait_then_typing_goes_on() {
        let content = "z".repeat(TYPE_CHUNK_BYTES * 10);
        let mut pane = LaggingPane::new(usize::MAX);
        let stats = type_with_flow_control("t", &content, &mut pane).await.unwrap();
        assert_eq!(stats, TypingStats { chunks: 10, stalls: TYPE_ECHO_MAX_STALLS });
        assert_eq!(pane.events.iter().filter(|e| e.starts_with("send:")).count(), 10);
        let max_captures =
            TYPE_ECHO_MAX_STALLS * (TYPE_ECHO_WAIT.as_millis() / TYPE_ECHO_POLL.as_millis() + 1) as usize;
        assert!(pane.events.iter().filter(|e| e.starts_with("capture:")).count() <= max_captures);
    }

    #[test]
    fn transcript_acceptance_reports_the_prompt_source() {
        let typed = r#"{"type":"user","promptSource":"typed","message":{"content":"[ref:wa-1] hello"}}"#;
        let pasted = r#"{"type":"user","message":{"content":"<pasted_content id=\"1\">[ref:wa-2] hi</pasted_content>"}}"#;
        let queued = r#"{"type":"queue-operation","operation":"enqueue","content":"[ref:wa-3] later"}"#;
        let a = transcript_acceptance(typed, "ref:wa-1").unwrap();
        assert_eq!(a, Acceptance { via: AcceptedVia::Prompt, prompt_source: Some("typed".into()) });
        assert!(!a.arrived_pasted());
        let p = transcript_acceptance(pasted, "ref:wa-2").unwrap();
        assert_eq!(p.prompt_source.as_deref(), Some("pasted"));
        assert!(p.arrived_pasted());
        let q = transcript_acceptance(queued, "ref:wa-3").unwrap();
        assert_eq!(q, Acceptance { via: AcceptedVia::Queued, prompt_source: None });
        assert!(transcript_acceptance(typed, "ref:wa-9").is_none());
    }
}
