//! Runners (ADR-049 §4.2): the one interface over the programs Nucleus
//! starts agent sessions in.
//!
//! A session is started through [`crate::claude_session::Session::spawn`]
//! with a [`RunnerId`] in its options. The id selects the implementation:
//!
//! - [`RunnerId::ClaudeCode`]: Claude Code, interactive, in a tmux window
//!   ([`crate::claude_session::ClaudeCodeRun`]). Every operation.
//! - [`RunnerId::Codex`]: the second vendor's coding agent as one
//!   non-interactive run (`codex exec`, [`codex::CodexRun`]). One prompt per
//!   run; see [`RunnerId::supports`].
//!
//! [`AgentRun`] is the interface both implement. An operation a runner does
//! not have fails with [`RunnerError::Unsupported`], never silently.

pub mod account;
pub mod codex;
pub mod opencode;
pub mod start_problems;
pub mod start_screens;
pub mod trust;

use anyhow::Result;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A runner's binary and, when known, the SHA-256 it must have right before
/// it starts (the second reviewer's recorded binary, ADR-042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub path: PathBuf,
    pub sha256: Option<String>,
}

impl Program {
    /// The path to start, after the hash check. A changed binary is the
    /// named [`StartError::ProgramChanged`]; nothing is started.
    pub fn checked_path(&self) -> std::result::Result<&Path, StartError> {
        if let Some(want) = &self.sha256 {
            match crate::agents::trust::hash_file(&self.path) {
                Ok(h) if &h == want => {}
                _ => return Err(StartError::ProgramChanged { path: self.path.display().to_string() }),
            }
        }
        Ok(&self.path)
    }
}

/// Which program a session runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunnerId {
    ClaudeCode,
    Codex,
    OpenCode,
}

impl RunnerId {
    pub const ALL: [RunnerId; 3] = [Self::ClaudeCode, Self::Codex, Self::OpenCode];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// Whether this runner has `op`. The table is documented in
    /// docs/ADR-049-implementation-notes.md, "Package: runner".
    /// Whether a task session can run in this runner (ADR-049 C3): with a
    /// window, followed through its transcript, or without one: one prompt
    /// and one answer, which needs start, submit, turn end, read result and
    /// stop. The operations table itself is unchanged.
    pub fn runs_task_sessions(self) -> bool {
        self.supports(Operation::Window)
            || [Operation::Start, Operation::Submit, Operation::TurnEnd, Operation::ReadResult, Operation::Stop].into_iter().all(|op| self.supports(op))
    }

    pub fn supports(self, op: Operation) -> bool {
        match self {
            Self::ClaudeCode => true,
            Self::Codex | Self::OpenCode => matches!(
                op,
                Operation::Start
                    | Operation::Ready
                    | Operation::Submit
                    | Operation::TurnEnd
                    | Operation::ReadResult
                    | Operation::Stop
            ),
        }
    }
}

impl std::fmt::Display for RunnerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The operations of the runner interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Start the program with the session's options.
    Start,
    /// Wait until the program can take the first prompt; fail with a named
    /// [`StartError`] when it cannot.
    Ready,
    /// Give the session its first prompt.
    Submit,
    /// Give a running session a further prompt.
    SubmitFollowUp,
    /// Wait for the end of the turn a prompt started.
    TurnEnd,
    /// Read the final text of the turn that ended last.
    ReadResult,
    /// Stop the program.
    Stop,
    /// Start again from an earlier session id (`--resume`).
    Resume,
    /// Stop the running turn and keep the session.
    Interrupt,
    /// Compact the conversation (`/compact`, ADR-025).
    Compact,
    /// A terminal window and a transcript file that callers can follow
    /// themselves (the task worker, the node daemon).
    Window,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Ready => "ready",
            Self::Submit => "submit",
            Self::SubmitFollowUp => "submit a further prompt",
            Self::TurnEnd => "turn end",
            Self::ReadResult => "read result",
            Self::Stop => "stop",
            Self::Resume => "resume",
            Self::Interrupt => "interrupt",
            Self::Compact => "compact",
            Self::Window => "window and transcript",
        }
    }
}

/// Errors of the runner interface other than a failed start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunnerError {
    #[error("the {runner} runner does not support the operation \"{}\"", op.as_str())]
    Unsupported { runner: RunnerId, op: Operation },
}

/// Where a submitted turn starts.
#[derive(Debug, Clone)]
pub struct TurnMark {
    /// Byte offset of the session's record (Claude Code: the transcript)
    /// that the turn's records follow. 0 for a runner without a record.
    pub offset: u64,
    /// When the turn started.
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// How long and how a turn end is awaited (from `AskOptions`).
#[derive(Debug, Clone, Copy)]
pub struct TurnWait {
    pub max_wait: Duration,
    pub quiescent_window: Duration,
    pub await_turn_complete: bool,
}

/// The runner interface: what every implementation does for one started
/// session. Starting and readiness are [`crate::claude_session::Session::spawn`]
/// with the runner id; a returned run is ready for its first prompt.
#[async_trait]
pub trait AgentRun: Send {
    fn runner(&self) -> RunnerId;
    fn session_id(&self) -> &str;
    /// Give the session one prompt and confirm the program took it.
    /// `settle`: how long its record must be quiet before the prompt goes in.
    async fn submit(&mut self, prompt: &str, settle: Duration) -> Result<TurnMark>;
    /// Wait for the end of the turn `mark` started.
    async fn wait_turn_end(&mut self, mark: &TurnMark, wait: TurnWait) -> Result<()>;
    /// The final text of the turn that ended last.
    async fn read_result(&mut self) -> Result<String>;
    /// True while the program runs.
    async fn is_alive(&self) -> bool;
    /// Stop the program. Idempotent.
    async fn stop(&mut self);
}

/// The named reasons a session start fails. Every start that fails closes
/// what it opened (the tmux window, the child process) before it returns
/// one of these, so no prompt is ever typed into a waiting session.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    /// Claude Code's start screen says it is not logged in.
    #[error("session start failed (not-logged-in): {}", self.operator_text())]
    NotLoggedIn,
    /// Claude Code shows its login method picker.
    #[error("session start failed (login-picker): {}", self.operator_text())]
    LoginPicker,
    /// Claude Code asks to confirm a directory given with `--add-dir`; no
    /// code rule answers it.
    #[error("session start failed (added-folder-confirmation): {}", self.operator_text())]
    AddedFolderConfirmation,
    /// Claude Code asks whether to trust the session's working folder, and
    /// the folder is not one Nucleus created for its sessions
    /// ([`trust::TrustableFolder`]): Nucleus never confirms it.
    #[error("session start failed (folder-trust-not-allowed): {}", self.operator_text())]
    FolderTrustNotAllowed,
    /// The folder trust screen names another folder than the one Nucleus
    /// checked (compared canonically), or names none it can read (review
    /// M2): no key is sent.
    #[error("session start failed (trust-folder-mismatch): {}", self.operator_text())]
    TrustFolderMismatch,
    /// The resume-from-summary picker came back after the allowed answers.
    #[error("TUI blocked at interactive prompt: ResumeFromSummary (auto-dismiss failed after {attempts} attempts)")]
    ResumePickerStuck { attempts: u8 },
    /// No input prompt within the readiness timeout. The screen text is
    /// never part of the error: it goes, redacted and bounded, only to the
    /// local log of the process that started the session
    /// ([`start_screens::screen_for_log`]).
    #[error("TUI did not become ready within {} s (not-ready); its screen is in the local log of the process that started the session", waited.as_secs())]
    NotReady { waited: Duration },
    /// The runner's program could not be started.
    #[error("session start failed (program-not-started): {detail}")]
    ProgramNotStarted { detail: String },
    /// The program's binary is not the one whose hash was recorded.
    #[error("{path} changed since it was checked; it was not started")]
    ProgramChanged { path: String },
}

impl StartError {
    /// The name callers and logs use.
    pub fn name(&self) -> &'static str {
        match self {
            Self::NotLoggedIn => "not-logged-in",
            Self::LoginPicker => "login-picker",
            Self::AddedFolderConfirmation => "added-folder-confirmation",
            Self::FolderTrustNotAllowed => "folder-trust-not-allowed",
            Self::TrustFolderMismatch => "trust-folder-mismatch",
            Self::ResumePickerStuck { .. } => "resume-from-summary-stuck",
            Self::NotReady { .. } => "not-ready",
            Self::ProgramNotStarted { .. } => "program-not-started",
            Self::ProgramChanged { .. } => "program-changed",
        }
    }

    /// Code-owned English text for the operator.
    pub fn operator_text(&self) -> String {
        match self {
            Self::NotLoggedIn => "Claude Code says it is not logged in for this session's configuration folder; \
                                  log in there with /login (on macOS also check that the session has USER set)"
                .into(),
            Self::LoginPicker => "Claude Code shows its login method picker; log in once in this session's \
                                  configuration folder"
                .into(),
            Self::AddedFolderConfirmation => "Claude Code asks to confirm a directory added with --add-dir, and an \
                                              answer there holds for one session only; start Claude Code once in that \
                                              directory with this session's configuration folder and trust it there, \
                                              answer \"Continue without using this MCP server\" if it asks about a new \
                                              MCP server, then /exit"
                .into(),
            Self::FolderTrustNotAllowed => "Claude Code asks whether to trust this session's working folder; Nucleus \
                                            confirms that only for folders it created for its sessions, so answer it \
                                            once by hand in this session's configuration folder"
                .into(),
            Self::TrustFolderMismatch => "Claude Code's folder trust screen named another folder than the one Nucleus \
                                          checked for this session, so it was not confirmed"
                .into(),
            Self::ResumePickerStuck { attempts } => {
                format!("the resume-from-summary screen came back after {attempts} answers")
            }
            Self::NotReady { waited } => format!(
                "the session did not become ready within {} s; its screen, redacted, is in the local log of the \
                 process that started it",
                waited.as_secs()
            ),
            Self::ProgramNotStarted { detail } => format!("the program could not be started: {detail}"),
            Self::ProgramChanged { path } => format!("{path} changed since its hash was recorded, so it was not started"),
        }
    }

    /// The message for an operator-facing failure notice (reminder alerts,
    /// task results, bot notes): the name and the code-owned text.
    pub fn notice(&self) -> String {
        format!("The session did not start ({}): {}.", self.name(), self.operator_text())
    }
}

/// The start environment of a session, for every runner (review R3): the
/// caller's `env`; `NUCLEUS_AGENT` from the agent label and the session
/// marker `NUCLEUS_SESSION=agent` unless the caller set them (the operator
/// CLIs attribute and scope a session's commands by them,
/// [`crate::caller`], [`crate::proc_tree`]); then `runner_vars`, the
/// runner's own variables, which replace a caller's value; then each
/// account variable of `account` (the ones the starting process lacks,
/// [`account::missing_in_process`]) only when the caller did not supply it.
/// Precedence for `USER` and `LOGNAME`: the caller's `env`, then the
/// starting process's environment (inherited), then the account database.
pub fn session_env(
    opts: &crate::claude_session::SpawnOptions,
    runner_vars: Vec<(String, String)>,
    account: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut env = opts.env.clone();
    if let Some(agent) = &opts.agent_label {
        if !env.iter().any(|(k, _)| k == crate::agent_msg::ENV_AGENT) {
            env.push((crate::agent_msg::ENV_AGENT.to_string(), agent.clone()));
        }
    }
    if !env.iter().any(|(k, _)| k == crate::proc_tree::ENV_SESSION) {
        env.push((crate::proc_tree::ENV_SESSION.to_string(), crate::proc_tree::SESSION_AGENT.to_string()));
    }
    for (k, v) in runner_vars {
        env.retain(|(e, _)| *e != k);
        env.push((k, v));
    }
    for (k, v) in account {
        if !env.iter().any(|(e, _)| *e == k) {
            env.push((k, v));
        }
    }
    env
}

/// The [`StartError`] in `e`'s chain, if a failed start caused it.
pub fn start_error(e: &anyhow::Error) -> Option<&StartError> {
    e.chain().find_map(|c| c.downcast_ref::<StartError>())
}

/// The operator-facing text of a failure: the named start reason when a
/// failed start caused it, else `None` (the caller keeps its own text).
pub fn start_failure_notice(e: &anyhow::Error) -> Option<String> {
    start_error(e).map(StartError::notice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_ids_round_trip_and_codex_reports_what_it_lacks() {
        for r in RunnerId::ALL {
            assert_eq!(RunnerId::parse(r.as_str()), Some(r));
        }
        assert_eq!(RunnerId::parse("third"), None);
        assert!(RunnerId::ClaudeCode.supports(Operation::SubmitFollowUp));
        for op in [Operation::SubmitFollowUp, Operation::Resume, Operation::Interrupt, Operation::Compact, Operation::Window] {
            assert!(!RunnerId::Codex.supports(op), "{op:?}");
        }
        for op in [Operation::Start, Operation::Ready, Operation::Submit, Operation::TurnEnd, Operation::ReadResult, Operation::Stop] {
            assert!(RunnerId::Codex.supports(op), "{op:?}");
        }
    }

    #[test]
    fn a_failed_start_is_found_in_the_error_chain_and_named() {
        let e = anyhow::Error::new(StartError::NotLoggedIn).context("spawning session (reminders)").context("fire session for reminder #4");
        assert_eq!(start_error(&e), Some(&StartError::NotLoggedIn));
        let n = start_failure_notice(&e).unwrap();
        assert!(n.starts_with("The session did not start (not-logged-in): Claude Code says it is not logged in"), "{n}");
        assert_eq!(start_failure_notice(&anyhow::anyhow!("other")), None);
        let nr = StartError::NotReady { waited: Duration::from_secs(60) };
        assert!(nr.to_string().contains("did not become ready within 60 s"));
        assert_eq!(
            nr.notice(),
            "The session did not start (not-ready): the session did not become ready within 60 s; its screen, \
             redacted, is in the local log of the process that started it."
        );
    }
}
