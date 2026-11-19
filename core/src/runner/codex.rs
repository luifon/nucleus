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
use anyhow::Result;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// Most bytes of each of the program's output streams kept (ADR-049 C3).
pub const OUTPUT_MAX_BYTES: u64 = 256 * 1024;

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
pub fn sandbox_mode(opts: &SpawnOptions) -> &'static str {
    match (&opts.sandbox, opts.no_tools) {
        (Some(spec), false) if spec.profile == WriteProfile::Code => "workspace-write",
        _ => "read-only",
    }
}

/// The `codex` arguments of a run (without the binary).
pub fn exec_args(opts: &SpawnOptions, out_file: &std::path::Path) -> Vec<String> {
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
    args.push("-o".into());
    args.push(out_file.to_string_lossy().into_owned());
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
    /// Holds the `-o` file; removed with the run.
    out_dir: tempfile::TempDir,
    out_file: PathBuf,
    state: State,
    /// The answer of the ended turn, until read.
    answer: Option<String>,
    ended_clean: bool,
    /// The run's process group and marker (ADR-049 C3, the P11 rule): the
    /// program starts as a group leader with the marker in
    /// [`crate::work::git::COMMAND_MARKER`]; a stop or a timeout ends the
    /// group and every process of this user that carries the marker.
    group: Option<crate::sandbox::command::CommandRecord>,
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
        let out_dir = tempfile::tempdir()?;
        let out_file = out_dir.path().join("last-message.txt");
        let token = crate::sandbox::command::new_token();
        let mut cmd = tokio::process::Command::new(&bin);
        cmd.args(exec_args(opts, &out_file))
            // Only the reduced environment (ADR-049 C3), then the one
            // session environment of every runner (review R3) with the
            // run's marker.
            .env_clear()
            .envs(passed_env(|k| std::env::var(k).ok()))
            .envs(super::session_env(opts, vec![(crate::work::git::COMMAND_MARKER.to_string(), token.clone())], account))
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
            out_dir,
            out_file,
            state: State::Waiting(child),
            answer: None,
            ended_clean: false,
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

    /// The folder that holds the run's `-o` file.
    pub fn out_dir(&self) -> &std::path::Path {
        self.out_dir.path()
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
                let mut buf = Vec::new();
                if let Some(p) = pipe {
                    let _ = p.take(OUTPUT_MAX_BYTES).read_to_end(&mut buf).await;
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
        let collect = |h: tokio::task::JoinHandle<Vec<u8>>| async move {
            tokio::time::timeout(Duration::from_secs(5), h).await.ok().and_then(Result::ok).unwrap_or_default()
        };
        let (stdout, stderr) = (collect(out_r).await, collect(err_r).await);
        let output = format!("{}\n{}", String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr));
        if !status.success() {
            return Err(CodexRunError::Exited { status: status.to_string(), output }.into());
        }
        match std::fs::read_to_string(&self.out_file) {
            Ok(m) if !m.trim().is_empty() => {
                self.answer = Some(m);
                self.ended_clean = true;
                Ok(())
            }
            _ => Err(CodexRunError::NoAnswer { output }.into()),
        }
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
            recorded_choice: false,
            runner: RunnerId::Codex,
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
        }
    }

    /// A fake `codex`: records its arguments and stdin, writes the `-o` file
    /// (or not), prints to stderr, exits with the given code.
    fn fake_codex(dir: &std::path::Path, answer: Option<&str>, stderr: &str, code: i32, sleep_s: u32) -> PathBuf {
        let bin = dir.join("codex");
        let write = match answer {
            Some(a) => format!("printf '%s' '{a}' > \"$out\""),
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
        let out = run.out_dir().join("last-message.txt");
        let want = ["exec", "--sandbox", "read-only", "--skip-git-repo-check", "--ephemeral", "--ignore-rules", "--color", "never", "-C"]
            .iter()
            .map(|s| s.to_string())
            .chain([d.path().to_string_lossy().into_owned(), "-o".into(), out.to_string_lossy().into_owned(), "-".into()])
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
        let args = exec_args(&o, std::path::Path::new("/o"));
        assert_eq!(&args[1..3], &["--sandbox", "read-only"]);
        let m = args.iter().position(|a| a == "-m").unwrap();
        assert_eq!(args[m + 1], "model-x");
        assert!(m < args.iter().position(|a| a == "-C").unwrap());
        // The code profile with tools writes in its working folder; every
        // other profile, and no tools, is read-only.
        let spec = |profile| crate::sandbox::SandboxSpec { sandbox: std::sync::Arc::new(crate::sandbox::Sandbox::default()), profile };
        o.no_tools = false;
        o.sandbox = Some(spec(WriteProfile::Code));
        assert_eq!(&exec_args(&o, std::path::Path::new("/o"))[1..3], &["--sandbox", "workspace-write"]);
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
        assert!(exec_args(&o, std::path::Path::new("/o")).contains(&"--ephemeral".to_string()));
        o.recorded_choice = true;
        assert!(!exec_args(&o, std::path::Path::new("/o")).contains(&"--ephemeral".to_string()));
        let env = passed_env(|k| (k != "TZ").then(|| format!("v-{k}")));
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(names.contains(&"HOME") && names.contains(&"CODEX_HOME") && !names.contains(&"TZ"));
        assert_eq!(names.len(), crate::work::git::COMMAND_ENV.len());
        assert_eq!(ProgramStop::of("Error: 401 Unauthorized"), Some(ProgramStop::Login));
        assert_eq!(ProgramStop::of("the build passed"), None);
    }
}
