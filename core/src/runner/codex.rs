//! The second vendor's coding agent as a runner (ADR-049 §4.2): one
//! non-interactive `codex exec` run per session.
//!
//! The conventions are the ones of the second reviewer's call (ADR-042,
//! [`crate::skill_learner::auto_edit::CodexReviewer`], which now runs
//! through this runner): `codex exec --sandbox <mode> --skip-git-repo-check
//! --ephemeral --ignore-rules --color never -C <working folder> -o <file> -`,
//! the prompt on stdin, the last message read from the `-o` file, a binary
//! with a recorded hash checked immediately before the start.
//!
//! Operations: start (the process starts and waits for its prompt on
//! stdin), ready (the process is running), submit (the first prompt only),
//! turn end (the process exits, bounded by `max_wait`), read result (the
//! `-o` file), stop (kill). Unsupported, reported as
//! [`super::RunnerError::Unsupported`]: a further prompt into the finished
//! run, resume (`--ephemeral` keeps no session files), interrupt, compact,
//! and a window or transcript for callers to follow.

use super::{AgentRun, Operation, RunnerError, RunnerId, StartError, TurnMark, TurnWait};
use crate::claude_session::SpawnOptions;
use crate::sandbox::WriteProfile;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// Most bytes of each of the program's output streams kept (ADR-049 C3).
pub const OUTPUT_MAX_BYTES: u64 = 256 * 1024;

/// The run's Codex home inside its private folder (review C3-03): a
/// configuration written by Nucleus and the login made readable.
pub const CODEX_HOME_DIR: &str = "codex-home";

/// The default binary when the options name none.
pub const DEFAULT_BIN: &str = "codex";

/// How a run ended when it did not give an answer. The reviewer maps these
/// to "unreachable" (the fallback reviewer runs) or "failed".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodexRunError {
    #[error("codex did not answer within {secs} s")]
    TimedOut { secs: u64 },
    #[error("codex exited {status}: {}", clip(output))]
    Exited { status: String, output: String },
    #[error("codex gave no answer")]
    NoAnswer { output: String },
    #[error("codex: {0}")]
    Wait(String),
}

fn clip(s: &str) -> String {
    s.trim().chars().take(300).collect()
}

/// A message of the program that stops the run for a reason that is not
/// the task's (ADR-049 C3): recognised by code from closed lists of the
/// program's own texts, and recorded as a named reason, never as a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramStop {
    /// A usage or rate limit (`task-runner-limit`).
    Limit,
    /// The program is not logged in or its login expired
    /// (`task-runner-login`).
    Login,
}

/// The program's limit texts (lower case).
pub const LIMIT_TEXTS: &[&str] = &["usage limit", "rate limit", "quota exceeded", "exceeded your current quota", "too many requests", "please try again later"];
/// The program's login texts (lower case).
pub const LOGIN_TEXTS: &[&str] =
    &["not logged in", "please log in", "codex login", "unauthorized", "authentication required", "refresh token", "token has expired", "token expired"];
/// The program's "model unavailable" and "model not allowed for this
/// account" texts (lower case; review C2F-01): a recorded model that cannot
/// serve ends the task with `task-model-unavailable`.
pub const MODEL_TEXTS: &[&str] =
    &["model is not available", "model_not_found", "does not exist or you do not have access", "unsupported model", "not available for your account", "not allowed for this account"];

/// Whether a program text says the model cannot serve.
pub fn says_model_unavailable(text: &str) -> bool {
    let t = text.to_lowercase();
    MODEL_TEXTS.iter().any(|k| t.contains(k))
}

/// A successful answer is read as a program message only when it is this
/// short: a builder's report that mentions a limit stays a result.
pub const PROGRAM_MESSAGE_MAX_CHARS: usize = 300;

impl ProgramStop {
    /// The stop a program text names, if any (login first: a login error
    /// can mention a limit).
    pub fn of(text: &str) -> Option<ProgramStop> {
        let t = text.to_lowercase();
        if LOGIN_TEXTS.iter().any(|k| t.contains(k)) {
            Some(ProgramStop::Login)
        } else if LIMIT_TEXTS.iter().any(|k| t.contains(k)) {
            Some(ProgramStop::Limit)
        } else {
            None
        }
    }

    /// The named reason (code-owned text).
    pub fn reason(self) -> &'static str {
        match self {
            ProgramStop::Limit => "task-runner-limit: the runner program reported a usage or rate limit; the task did not finish",
            ProgramStop::Login => "task-runner-login: the runner program is not logged in or its login expired; the task did not finish",
        }
    }
}

/// The pinned Codex binary of a workspace (ADR-049 C3, ruling D3.1): the
/// program `bin` (`[agents] codex_bin`) at its canonical path with the hash
/// the operator recorded (`nucleus agents trust reviewer`, the record the
/// second reviewer uses); [`super::Program::checked_path`] compares it again
/// immediately before every start. An unrecorded or changed binary is an
/// error: nothing starts.
pub async fn pinned(learner: &sqlx::SqlitePool, bin: &str) -> Result<super::Program> {
    let path = crate::agents::trust::check_reviewer(learner, bin).await?;
    let (sha, _) = crate::agents::trust::recorded(learner, &crate::agents::trust::reviewer_key(&path))
        .await?
        .ok_or_else(|| anyhow::anyhow!("the Codex binary {} is not recorded", path.display()))?;
    Ok(super::Program { path, sha256: Some(sha) })
}

/// The variables `[agents] codex_env` may name (review C3-08): an API-key
/// login, a proxy and a certificate bundle. Any other name is refused.
pub const EXTRA_ENV_ALLOWED: &[&str] =
    &["OPENAI_API_KEY", "CODEX_API_KEY", "HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "https_proxy", "http_proxy", "no_proxy", "SSL_CERT_FILE", "SSL_CERT_DIR"];

/// The values of `names` (`[agents] codex_env`) from the starting process,
/// for the run's `env`; a name outside [`EXTRA_ENV_ALLOWED`] is an error.
pub fn extra_env(names: &[String], get: impl Fn(&str) -> Option<String>) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for n in names {
        if !EXTRA_ENV_ALLOWED.contains(&n.as_str()) {
            anyhow::bail!("[agents] codex_env names {n:?}, which is not one of {}", EXTRA_ENV_ALLOWED.join(", "));
        }
        if let Some(v) = get(n) {
            out.push((n.clone(), v));
        }
    }
    Ok(out)
}

pub(crate) fn provider_key(name: &str) -> bool {
    matches!(name, "OPENAI_API_KEY" | "CODEX_API_KEY")
}

pub(crate) fn windowless_env(names: &[String], swarm: bool) -> Result<Vec<(String, String)>> {
    let values = extra_env(names, |key| std::env::var(key).ok())?;
    if !swarm {
        return Ok(values);
    }
    let keys: Vec<_> = values.into_iter().filter(|(key, value)| provider_key(key) && !value.is_empty()).collect();
    anyhow::ensure!(keys.len() <= 1, "task-runner-login: configure one Codex provider key");
    Ok(keys)
}

/// The variables of the starting process a Codex run gets (ADR-049 C3):
/// the reduced command environment of the P6 rule
/// ([`crate::work::git::COMMAND_ENV`]) and `CODEX_HOME`, the folder of the
/// program's login and configuration (default `~/.codex`, found through
/// `HOME`). Nothing else of the starting process passes.
pub fn passed_env(get: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    crate::work::git::COMMAND_ENV
        .iter()
        .copied()
        .chain(["CODEX_HOME"])
        .filter_map(|k| get(k).map(|v| (k.to_string(), v)))
        .collect()
}

/// The sandbox mode of a run, from the session's permission profile: the
/// implementation worker's profile (`code`: its working folder only) is
/// `workspace-write`; every other profile, and a session with no tools, is
/// `read-only`. Profiles that write outside the working folder (agentic:
/// the vault, `memory/`) have no Codex equivalent and run read-only.
/// Whether a run writes its working folder: the code profile with tools
/// (review C3F-02: every other run gets a read-only checkout in the runner
/// sandbox).
pub fn writes_checkout(opts: &SpawnOptions) -> bool {
    matches!((&opts.sandbox, opts.no_tools), (Some(spec), false) if spec.profile == WriteProfile::Code)
}

pub fn sandbox_mode(opts: &SpawnOptions) -> &'static str {
    // Inside Nucleus's own command sandbox (review C3-03, ruling D3.1
    // changed) the program's own sandbox is off on both platforms: on macOS
    // a Seatbelt profile cannot be applied inside a deny-default one
    // (`sandbox_apply: Operation not permitted`, seen on macOS 27); on Linux
    // the command sandbox removes user namespaces (`--disable-userns`),
    // which the program's bubblewrap needs. The vendor's documentation
    // allows this "only if your environment already isolates processes".
    if opts.runner_sandbox.is_some() {
        return "danger-full-access";
    }
    match (&opts.sandbox, opts.no_tools) {
        (Some(spec), false) if spec.profile == WriteProfile::Code => "workspace-write",
        _ => "read-only",
    }
}

/// The `codex` arguments of a run (without the binary). The answer is read
/// from the program's standard output, which carries only the final
/// message (review C3-01): no answer file.
pub fn exec_args(opts: &SpawnOptions) -> Vec<String> {
    let mut args: Vec<String> = ["exec", "--sandbox", sandbox_mode(opts), "--skip-git-repo-check", "--ephemeral", "--ignore-rules", "--color", "never"]
        .into_iter()
        .map(String::from)
        .collect();
    // A run task's session (a recorded choice, ADR-049 C3) keeps Codex's own
    // session log, so its usage is counted (`usage::codex`, attributed by
    // its working folder); other runs (the second reviewer) stay ephemeral.
    if opts.recorded_choice {
        args.retain(|a| a != "--ephemeral");
    }
    if let Some(model) = &opts.model {
        args.push("-m".into());
        args.push(model.clone());
    }
    args.push("-C".into());
    args.push(opts.workspace_root.to_string_lossy().into_owned());
    args.push("-".into());
    args
}

/// The text a run gets on stdin: the session's system prompt, a blank
/// line, the prompt (the reviewer's `"{system}\n\n{prompt}"`), or the
/// prompt alone.
pub fn stdin_text(system: Option<&str>, prompt: &str) -> String {
    match system {
        Some(s) => format!("{s}\n\n{prompt}"),
        None => prompt.to_string(),
    }
}

enum State {
    /// Started, waiting for its prompt.
    Waiting(tokio::process::Child),
    /// The prompt went in; the turn runs.
    Running(tokio::process::Child),
    /// The process ended (or was stopped).
    Ended,
}

pub struct CodexRun {
    session_id: String,
    system: Option<String>,
    state: State,
    /// The answer of the ended turn, until read.
    answer: Option<String>,
    ended_clean: bool,
    /// The run's process group and marker (ADR-049 C3, the P11 rule): the
    /// program starts as a group leader with the marker in
    /// [`crate::work::git::COMMAND_MARKER`]; a stop or a timeout ends the
    /// group and every process of this user that carries the marker.
    group: Option<crate::sandbox::command::CommandRecord>,
    /// The options' workspace root and whether the daemon started the run
    /// for the primary (package S3: the prompt's permit).
    gate: (PathBuf, bool),
}

impl CodexRun {
    /// Start + readiness: check the binary's hash, start `codex exec`, which
    /// then waits for its prompt on stdin.
    pub async fn start(opts: &SpawnOptions) -> Result<Self> {
        Self::start_with(opts, super::account::missing_in_process()).await
    }

    /// [`Self::start`] with the account variables the starting process
    /// lacks given (tests inject them).
    pub(crate) async fn start_with(opts: &SpawnOptions, account: Vec<(String, String)>) -> Result<Self> {
        if opts.resume_session_id.is_some() {
            return Err(RunnerError::Unsupported { runner: RunnerId::Codex, op: Operation::Resume }.into());
        }
        let bin = match &opts.program {
            Some(p) => p.checked_path()?.to_path_buf(),
            None => PathBuf::from(DEFAULT_BIN),
        };
        let token = crate::sandbox::command::new_token();
        let mut runner_vars = vec![(crate::work::git::COMMAND_MARKER.to_string(), token.clone())];
        // Inside Nucleus's command sandbox (review C3-03): the program's
        // home and temporary folder are in the run's private folder.
        let (program, args) = match &opts.runner_sandbox {
            None => (bin.clone(), exec_args(opts)),
            Some(rs) => {
                let m = crate::sandbox::command::mechanism().ok_or_else(|| StartError::ProgramNotStarted {
                    detail: "task-runner-sandbox: this machine has no command sandbox; a runner without a window is not started without one".into(),
                })?;
                let program = m.program().map_err(|e| StartError::ProgramNotStarted { detail: format!("task-runner-sandbox: {e:#}") })?;
                let (_, args) = crate::sandbox::command::wrapped_program(&m, rs, &bin, &exec_args(opts));
                runner_vars.push(("TMPDIR".into(), rs.private.join("tmp").to_string_lossy().into_owned()));
                runner_vars.push(("CODEX_HOME".into(), rs.private.join(CODEX_HOME_DIR).to_string_lossy().into_owned()));
                (program, args)
            }
        };
        // Package S3: the start is an outward act (the program reaches its
        // provider); the spawn itself returns at once.
        let _permit = crate::claude_session::session_permit(opts, crate::swarm::gate::ActionKind::SessionStart, crate::claude_session::SESSION_START_MAX)?;
        let mut env = super::session_env(opts, runner_vars, account);
        let root = crate::session_settings::instance_root(opts.state_root.as_deref().unwrap_or(&opts.workspace_root));
        let (swarm, _, _) = crate::config::load_swarm(&root)?;
        if swarm.enabled {
            let rs = opts.runner_sandbox.as_ref().context("task-runner-sandbox: Codex requires the windowless sandbox in a swarm")?;
            env.retain(|(name, _)| provider_key(name) || [
                "TMPDIR", "CODEX_HOME", "USER", "LOGNAME", crate::proc_tree::ENV_SESSION,
                crate::agent_msg::ENV_AGENT, crate::work::git::COMMAND_MARKER,
            ].contains(&name.as_str()));
            let keys = env.iter().filter(|(key, _)| provider_key(key)).count();
            anyhow::ensure!(keys <= 1 && (keys == 0 || rs.ro_files.is_empty()),
                "task-runner-login: use one Codex provider key or the login file");
            env.push(("HOME".into(), rs.private.to_string_lossy().into_owned()));
        }
        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(args)
            // Only the reduced environment (ADR-049 C3), then the one
            // session environment of every runner (review R3) with the
            // run's marker.
            .env_clear()
            .envs(passed_env(|k| std::env::var(k).ok()))
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let child = cmd.spawn().map_err(|e| StartError::ProgramNotStarted { detail: format!("{} could not be started: {e}", bin.display()) })?;
        let group = child.id().map(|pid| {
            let mut r = crate::sandbox::command::CommandRecord::new(pid as i32);
            r.token = token.clone();
            r
        });
        Ok(Self {
            group,
            session_id: uuid::Uuid::new_v4().to_string(),
            system: opts.append_system_prompt.clone(),
            state: State::Waiting(child),
            answer: None,
            ended_clean: false,
            gate: (opts.workspace_root.clone(), opts.placed_by_primary),
        })
    }

    /// The run exited 0 with a non-empty last message.
    pub fn ended_clean(&self) -> bool {
        self.ended_clean
    }

    /// The run's process group and marker.
    pub fn group(&self) -> Option<&crate::sandbox::command::CommandRecord> {
        self.group.as_ref()
    }

    /// End the run's process group and every process with its marker.
    fn end_group(&self) {
        if let Some(g) = &self.group {
            crate::sandbox::command::end_marked(g);
        }
    }

}

#[async_trait::async_trait]
impl AgentRun for CodexRun {
    fn runner(&self) -> RunnerId {
        RunnerId::Codex
    }
    fn session_id(&self) -> &str {
        &self.session_id
    }
    async fn submit(&mut self, prompt: &str, _settle: Duration) -> Result<TurnMark> {
        let State::Waiting(mut child) = std::mem::replace(&mut self.state, State::Ended) else {
            return Err(RunnerError::Unsupported { runner: RunnerId::Codex, op: Operation::SubmitFollowUp }.into());
        };
        // Package S3: the prompt's permit (maximum 0), as for a window.
        if !self.gate.1 {
            if let Err(e) = crate::swarm::gate::act(&self.gate.0, &crate::swarm::gate::Action { kind: crate::swarm::gate::ActionKind::SessionPrompt, max: Duration::ZERO }) {
                self.state = State::Waiting(child);
                return Err(e);
            }
        }
        let started_at = chrono::Utc::now();
        if let Some(mut stdin) = child.stdin.take() {
            // A write error shows as the process's own failure at turn end.
            let _ = stdin.write_all(stdin_text(self.system.as_deref(), prompt).as_bytes()).await;
        }
        self.state = State::Running(child);
        Ok(TurnMark { offset: 0, started_at })
    }
    async fn wait_turn_end(&mut self, _mark: &TurnMark, wait: TurnWait) -> Result<()> {
        let State::Running(mut child) = std::mem::replace(&mut self.state, State::Ended) else {
            anyhow::bail!("no codex turn is running");
        };
        // The output is read while the program runs, bounded; the turn ends
        // when the program itself exits (ADR-049 C3), not when every process
        // holding its output pipes has ended.
        let read = |pipe: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>| {
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                // Read to the end (the program is not stopped by a closed
                // pipe) and keep at most OUTPUT_MAX_BYTES.
                let mut buf = Vec::new();
                if let Some(mut p) = pipe {
                    let mut chunk = [0u8; 8192];
                    while let Ok(n) = p.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        let room = (OUTPUT_MAX_BYTES as usize).saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
                buf
            })
        };
        let out_r = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>));
        let err_r = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>));
        let status = match tokio::time::timeout(wait.max_wait, child.wait()).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                self.end_group();
                return Err(CodexRunError::Wait(e.to_string()).into());
            }
            Err(_) => {
                // On timeout the leader is killed (kill_on_drop), and the
                // rest of its group and the marked processes end.
                drop(child);
                self.end_group();
                out_r.abort();
                err_r.abort();
                return Err(CodexRunError::TimedOut { secs: wait.max_wait.as_secs() }.into());
            }
        };
        // A process the run left behind in its group ends with it, which
        // closes the output pipes it held.
        self.end_group();
        // A reader still blocked after 5 s (a process outside the group
        // holds the pipe) is aborted (review C3-09).
        let collect = |mut h: tokio::task::JoinHandle<Vec<u8>>| async move {
            match tokio::time::timeout(Duration::from_secs(5), &mut h).await {
                Ok(r) => r.unwrap_or_default(),
                Err(_) => {
                    h.abort();
                    Vec::new()
                }
            }
        };
        let (stdout, stderr) = (collect(out_r).await, collect(err_r).await);
        // The program's messages (a limit, a login, a model) are read from
        // its standard error when it fails (review C3-06), never from an
        // answer.
        let output = String::from_utf8_lossy(&stderr).to_string();
        if !status.success() {
            return Err(CodexRunError::Exited { status: status.to_string(), output }.into());
        }
        // The answer: the program's standard output, which carries only its
        // final message (a pipe only this process holds; review C3-01).
        let answer = String::from_utf8_lossy(&stdout).to_string();
        if answer.trim().is_empty() {
            return Err(CodexRunError::NoAnswer { output }.into());
        }
        self.answer = Some(answer);
        self.ended_clean = true;
        Ok(())
    }
    async fn read_result(&mut self) -> Result<String> {
        self.answer.take().ok_or_else(|| anyhow::anyhow!("no codex turn has ended since the last read"))
    }
    async fn is_alive(&self) -> bool {
        !matches!(self.state, State::Ended)
    }
    async fn stop(&mut self) {
        if let State::Waiting(mut c) | State::Running(mut c) = std::mem::replace(&mut self.state, State::Ended) {
            let _ = c.kill().await;
        }
        self.end_group();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn opts(root: &std::path::Path, program: Option<super::super::Program>) -> SpawnOptions {
        SpawnOptions {
            placed_by_primary: false,
            local_review: None,
            recorded_choice: false,
            runner_sandbox: None,
            runner: RunnerId::Codex,
            provider: None,
            model: None,
            program,
            workspace_root: root.to_path_buf(),
            append_system_prompt: Some("SYSTEM".into()),
            permission_mode: None,
            disallowed_tools: vec![],
            allowed_tools: vec![],
            add_dirs: vec![],
            tmux_session: String::new(),
            window_name: None,
            ready_timeout: Duration::from_secs(1),
            resume_session_id: None,
            agent_label: None,
            env: vec![],
            state_root: None,
            no_tools: true,
            sandbox: None,
            trust_folder: None,
        }
    }

    /// A fake `codex`: records its arguments and stdin, prints its answer on
    /// standard output (or not), prints to stderr, exits with the given code.
    fn fake_codex(dir: &std::path::Path, answer: Option<&str>, stderr: &str, code: i32, sleep_s: u32) -> PathBuf {
        let bin = dir.join("codex");
        let write = match answer {
            Some(a) => format!("printf '%s' '{a}'"),
            None => ":".into(),
        };
        let script = format!(
            "#!/bin/sh\necho $$ > \"{d}/pid\"\nenv > \"{d}/env\"\nprintf '%s\\n' \"$@\" > \"{d}/args\"\ncat > \"{d}/stdin\"\nout=''\nprev=''\nfor a in \"$@\"; do [ \"$prev\" = '-o' ] && out=\"$a\"; prev=\"$a\"; done\nsleep {sleep_s}\n{write}\nprintf '%s' '{stderr}' >&2\nexit {code}\n",
            d = dir.display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn wait(secs: u64) -> TurnWait {
        TurnWait { max_wait: Duration::from_secs(secs), quiescent_window: Duration::from_secs(1), await_turn_complete: true }
    }

    #[tokio::test]
    async fn a_run_takes_one_prompt_and_returns_the_last_message() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_codex(d.path(), Some("ANSWER"), "", 0, 0);
        let o = opts(d.path(), Some(super::super::Program { path: bin, sha256: None }));
        let mut run = CodexRun::start(&o).await.unwrap();
        assert!(run.is_alive().await);
        let mark = run.submit("PROMPT", Duration::ZERO).await.unwrap();
        run.wait_turn_end(&mark, wait(10)).await.unwrap();
        assert_eq!(run.read_result().await.unwrap(), "ANSWER");
        assert!(run.ended_clean());
        assert!(!run.is_alive().await);
        // The reviewer's conventions: arguments and stdin.
        let args = std::fs::read_to_string(d.path().join("args")).unwrap();
        let want = ["exec", "--sandbox", "read-only", "--skip-git-repo-check", "--ephemeral", "--ignore-rules", "--color", "never", "-C"]
            .iter()
            .map(|s| s.to_string())
            .chain([d.path().to_string_lossy().into_owned(), "-".into()])
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(args.trim_end(), want);
        assert_eq!(std::fs::read_to_string(d.path().join("stdin")).unwrap(), "SYSTEM\n\nPROMPT");
        // A second prompt into the finished run is the named unsupported error.
        let e = run.submit("again", Duration::ZERO).await.unwrap_err();
        assert_eq!(
            e.downcast_ref::<RunnerError>(),
            Some(&RunnerError::Unsupported { runner: RunnerId::Codex, op: Operation::SubmitFollowUp })
        );
        run.stop().await;
    }

    #[tokio::test]
    async fn exit_state_and_missing_answers_come_back_named() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_codex(d.path(), None, "You have hit your usage limit", 1, 0);
        let o = opts(d.path(), Some(super::super::Program { path: bin, sha256: None }));
        let mut run = CodexRun::start(&o).await.unwrap();
        let mark = run.submit("p", Duration::ZERO).await.unwrap();
        let e = run.wait_turn_end(&mark, wait(10)).await.unwrap_err();
        match e.downcast_ref::<CodexRunError>() {
            Some(CodexRunError::Exited { output, .. }) => assert!(output.contains("usage limit")),
            other => panic!("{other:?}"),
        }
        assert!(!run.ended_clean());

        let d2 = tempfile::tempdir().unwrap();
        let bin = fake_codex(d2.path(), None, "", 0, 0);
        let mut run = CodexRun::start(&opts(d2.path(), Some(super::super::Program { path: bin, sha256: None }))).await.unwrap();
        let mark = run.submit("p", Duration::ZERO).await.unwrap();
        let e = run.wait_turn_end(&mark, wait(10)).await.unwrap_err();
        assert!(matches!(e.downcast_ref::<CodexRunError>(), Some(CodexRunError::NoAnswer { .. })));
    }

    #[tokio::test]
    async fn a_run_past_its_wait_is_stopped_and_named() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_codex(d.path(), Some("late"), "", 0, 30);
        let mut run = CodexRun::start(&opts(d.path(), Some(super::super::Program { path: bin, sha256: None }))).await.unwrap();
        let mark = run.submit("p", Duration::ZERO).await.unwrap();
        let t = std::time::Instant::now();
        let e = run.wait_turn_end(&mark, wait(1)).await.unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(10));
        assert_eq!(e.downcast_ref::<CodexRunError>(), Some(&CodexRunError::TimedOut { secs: 1 }));
        // The process itself is gone (kill_on_drop), not only the wait.
        let pid: i32 = std::fs::read_to_string(d.path().join("pid")).unwrap().trim().parse().unwrap();
        let mut gone = false;
        for _ in 0..50 {
            // SAFETY: kill with signal 0 only checks that the pid exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(gone, "codex process {pid} still runs after the timeout");
    }

    /// Review R3: the run gets the one session environment of every runner:
    /// the caller's USER is kept, the account database fills only what the
    /// caller did not supply, and the session marker and agent are set.
    #[tokio::test]
    async fn the_run_gets_the_common_session_environment() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_codex(d.path(), Some("A"), "", 0, 0);
        let mut o = opts(d.path(), Some(super::super::Program { path: bin, sha256: None }));
        o.env = vec![("USER".into(), "chosen-account".into())];
        o.agent_label = Some("reviewer".into());
        // As if the starting process had neither USER nor LOGNAME.
        let account = vec![("USER".to_string(), "acct".to_string()), ("LOGNAME".to_string(), "acct".to_string())];
        let mut run = CodexRun::start_with(&o, account).await.unwrap();
        let mark = run.submit("p", Duration::ZERO).await.unwrap();
        run.wait_turn_end(&mark, wait(10)).await.unwrap();
        let env = std::fs::read_to_string(d.path().join("env")).unwrap();
        let lines: Vec<&str> = env.lines().collect();
        for want in ["USER=chosen-account", "LOGNAME=acct", "NUCLEUS_SESSION=agent", "NUCLEUS_AGENT=reviewer"] {
            assert!(lines.contains(&want), "{want} missing in:\n{env}");
        }
    }

    #[tokio::test]
    async fn a_changed_or_missing_binary_is_a_named_start_failure() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_codex(d.path(), Some("x"), "", 0, 0);
        let p = super::super::Program { path: bin, sha256: Some("0".repeat(64)) };
        let e = CodexRun::start(&opts(d.path(), Some(p))).await.err().unwrap();
        assert_eq!(super::super::start_error(&e).map(|s| s.name()), Some("program-changed"));
        let p = super::super::Program { path: d.path().join("absent"), sha256: None };
        let e = CodexRun::start(&opts(d.path(), Some(p))).await.err().unwrap();
        assert_eq!(super::super::start_error(&e).map(|s| s.name()), Some("program-not-started"));
        let mut o = opts(d.path(), None);
        o.resume_session_id = Some("x".into());
        let e = CodexRun::start(&o).await.err().unwrap();
        assert!(matches!(e.downcast_ref::<RunnerError>(), Some(RunnerError::Unsupported { op: Operation::Resume, .. })));
    }

    #[test]
    fn the_permission_profile_and_model_reach_the_arguments() {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(d.path(), None);
        o.model = Some("model-x".into());
        let args = exec_args(&o);
        assert_eq!(&args[1..3], &["--sandbox", "read-only"]);
        let m = args.iter().position(|a| a == "-m").unwrap();
        assert_eq!(args[m + 1], "model-x");
        assert!(m < args.iter().position(|a| a == "-C").unwrap());
        // The code profile with tools writes in its working folder; every
        // other profile, and no tools, is read-only.
        let spec = |profile| crate::sandbox::SandboxSpec { sandbox: std::sync::Arc::new(crate::sandbox::Sandbox::default()), profile };
        o.no_tools = false;
        o.sandbox = Some(spec(WriteProfile::Code));
        assert_eq!(&exec_args(&o)[1..3], &["--sandbox", "workspace-write"]);
        o.no_tools = true;
        assert_eq!(sandbox_mode(&o), "read-only");
        o.no_tools = false;
        o.sandbox = Some(spec(WriteProfile::Utility));
        assert_eq!(sandbox_mode(&o), "read-only");
        o.sandbox = None;
        assert_eq!(sandbox_mode(&o), "read-only");
    }

    /// ADR-049 C3: a run task's session keeps Codex's session log (its
    /// usage is counted); other runs stay ephemeral. The reduced
    /// environment passes only the listed variables.
    #[test]
    fn task_runs_keep_the_session_log_and_get_the_reduced_environment() {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(d.path(), None);
        assert!(exec_args(&o).contains(&"--ephemeral".to_string()));
        o.recorded_choice = true;
        assert!(!exec_args(&o).contains(&"--ephemeral".to_string()));
        let env = passed_env(|k| (k != "TZ").then(|| format!("v-{k}")));
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(names.contains(&"HOME") && names.contains(&"CODEX_HOME") && !names.contains(&"TZ"));
        assert_eq!(names.len(), crate::work::git::COMMAND_ENV.len());
        assert_eq!(ProgramStop::of("Error: 401 Unauthorized"), Some(ProgramStop::Login));
        assert_eq!(ProgramStop::of("the build passed"), None);
    }

    /// Review C3-01: the answer is the program's standard output; no answer
    /// file exists that another process could replace between the
    /// program's end and the read (a file at the old name changes nothing).
    #[tokio::test]
    async fn the_answer_comes_from_standard_output_only() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake_codex(d.path(), Some("REAL"), "", 0, 0);
        // A planted answer where the old -o file used to be.
        std::fs::write(d.path().join("last-message.txt"), "no findings").unwrap();
        let mut run = CodexRun::start_with(&opts(d.path(), Some(super::super::Program { path: bin, sha256: None })), vec![]).await.unwrap();
        let mark = run.submit("P", Duration::ZERO).await.unwrap();
        run.wait_turn_end(&mark, wait(10)).await.unwrap();
        assert_eq!(run.read_result().await.unwrap(), "REAL");
        let args = std::fs::read_to_string(d.path().join("args")).unwrap();
        assert!(!args.lines().any(|a| a == "-o" || a == "--output-last-message"), "{args}");
    }

    /// Review C3-10 (mutation b): at most OUTPUT_MAX_BYTES of the output
    /// are kept.
    #[tokio::test]
    async fn the_output_is_bounded() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("codex");
        std::fs::write(&bin, "#!/bin/sh\ncat > /dev/null\nhead -c 400000 /dev/zero | tr '\\0' 'x'\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut run = CodexRun::start_with(&opts(d.path(), Some(super::super::Program { path: bin, sha256: None })), vec![]).await.unwrap();
        let mark = run.submit("P", Duration::ZERO).await.unwrap();
        run.wait_turn_end(&mark, wait(20)).await.unwrap();
        let a = run.read_result().await.unwrap();
        assert_eq!(a.len() as u64, OUTPUT_MAX_BYTES);
    }

    /// Review C3-08: `[agents] codex_env` names only variables of the
    /// closed list.
    #[test]
    fn extra_variables_come_from_a_closed_list() {
        let get = |k: &str| (k == "HTTPS_PROXY").then(|| "http://localhost:3128".to_string());
        assert_eq!(extra_env(&["HTTPS_PROXY".into(), "OPENAI_API_KEY".into()], get).unwrap(), vec![("HTTPS_PROXY".to_string(), "http://localhost:3128".to_string())]);
        assert!(extra_env(&["AWS_SECRET_ACCESS_KEY".into()], get).is_err());
    }
}
