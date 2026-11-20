//! Third runner (ADR-049 C7): the pinned V2 program, one stdin prompt,
//! JSON events on stdout, inside the C3 command sandbox. No shell at start.
use super::{AgentRun, Operation, Program, RunnerError, RunnerId, StartError, TurnMark, TurnWait};
use crate::claude_session::SpawnOptions;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const OUTPUT_MAX_BYTES: usize = 256 * 1024;
pub const HOME_DIR: &str = "opencode-home";
pub const USAGE_DIR: &str = "memory/opencode-run-usage";
/// V2's core is itself plugins. No package plugin, discovery, MCP, remote
/// configuration, update, web tool, or other provider is enabled. See the
/// per-id source/effect table in the C7 implementation notes.
pub const BUILTINS: &[&str] = &[
    "opencode.config.policy",
    "opencode.provider.opencode", // mandatory V2 built-ins
    "opencode.config.provider",
    "opencode.agent",
    "opencode.config.agent",
    "opencode.config.shell",
    "opencode.tool.read",
    "opencode.tool.write",
    "opencode.tool.edit",
    "opencode.tool.patch",
    "opencode.tool.shell",
];
pub const LIMIT_TEXTS: &[&str] = &[
    "rate limit",
    "quota exceeded",
    "too many requests",
    "usage limit",
];
pub const LOGIN_TEXTS: &[&str] = &[
    "unauthorized",
    "authentication required",
    "invalid api key",
    "api key is missing",
    "no api key",
];
pub const MODEL_TEXTS: &[&str] = &[
    "model unavailable:",
    "no model is available for session",
    "model_not_found",
];

#[derive(Debug, thiserror::Error)]
pub enum OpenCodeError {
    #[error("task-runner-time-limit: the run exceeded its runtime limit")]
    TimedOut,
    #[error("task-runner-limit: the runner program reported a usage or rate limit")]
    Limit,
    #[error("task-runner-login: the runner program needs its provider credential")]
    Login,
    #[error("task-model-unavailable: the recorded model is unavailable")]
    Model,
    #[error("task-runner-failed: the runner program failed or gave no answer")]
    Failed,
}

pub fn platform_refusal(os: &str) -> Option<&'static str> {
    (os != "linux").then_some("task-runner-platform: the program's private server needs a loopback connection that the macOS runner profile denies; this runner requires Linux")
}

pub fn validate_provider(p: &crate::models::Provider) -> std::result::Result<(), String> {
    let slug = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    };
    if !slug(&p.name)
        || p.name == "opencode"
        || p.main_vendor
        || p.allow_default
        || p.allowed.is_empty()
        || p.max_sessions == 0
    {
        return Err("a third-runner provider needs a custom name, main_vendor = false, explicit allowed models, allow_default = false and max_sessions >= 1".into());
    }
    if p.allowed.iter().any(|m| {
        m.is_empty()
            || m.len() > 100
            || !m
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
    }) {
        return Err("a third-runner model id must be 1 to 100 letters, digits, dots, underscores, slashes or hyphens".into());
    }
    let key = p.key_env.as_deref().unwrap_or_default();
    if !key.starts_with("NUCLEUS_")
        || !key.ends_with("_API_KEY")
        || !key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(
            "key_env must name a NUCLEUS_<PROVIDER>_API_KEY variable in the instance's .env".into(),
        );
    }
    let url = p
        .endpoint
        .as_deref()
        .and_then(|e| reqwest::Url::parse(e).ok())
        .filter(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.host_str().is_some()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        });
    if url.is_none() {
        return Err("a third-runner provider needs an HTTP(S) endpoint without credentials, query or fragment".into());
    }
    Ok(())
}

/// Literal localhost only: no DNS lookup, suffix match or public fallback.
pub fn local_endpoint(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint).ok().is_some_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.username().is_empty()
            && u.password().is_none()
            && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    })
}

pub fn check_endpoint(ws: &Path, endpoint: &str) -> Result<()> {
    if crate::instance::marked_test(ws) && !local_endpoint(endpoint) {
        bail!("task-runner-endpoint: a test instance permits only a localhost low-cost provider endpoint");
    }
    Ok(())
}

pub fn pinned(settings: &crate::config::AgentsConfig) -> Result<Program> {
    let path = PathBuf::from(&settings.opencode_bin);
    let sha = &settings.opencode_sha256;
    if !path.is_absolute()
        || path.canonicalize().ok().as_ref() != Some(&path)
        || sha.len() != 64
        || !sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        bail!("task-runner-pin: set [agents] opencode_bin to its canonical absolute path and opencode_sha256 to its lowercase SHA-256");
    }
    let p = Program {
        path,
        sha256: Some(sha.clone()),
    };
    p.checked_path()?;
    Ok(p)
}

fn selected(opts: &SpawnOptions) -> Result<crate::models::Provider> {
    let ws = opts.state_root.as_deref().unwrap_or(&opts.workspace_root);
    let table = crate::models::table_at(ws)?;
    let p = table.providers.into_iter().find(|p| Some(p.name.as_str()) == opts.provider.as_deref() && p.runner == "opencode")
        .context("task-runner-provider: no third-runner provider matches the dispatcher's recorded choice")?;
    validate_provider(&p).map_err(anyhow::Error::msg)?;
    if !opts.recorded_choice || !opts.model.as_ref().is_some_and(|m| p.allowed.contains(m)) {
        bail!("task-model-unavailable: the recorded third-runner model is not allowed");
    }
    check_endpoint(ws, p.endpoint.as_deref().unwrap_or_default())?;
    Ok(p)
}

/// Exact controlled V2 configuration. Values are JSON-encoded, never
/// interpolated into a shell line. Policies are deny-all then exact allow.
pub fn configuration(p: &crate::models::Provider, model: &str, _checkout: &Path) -> String {
    let mut policies = vec![
        json!({"action":"plugin.use","resource":"*","effect":"deny"}),
        json!({"action":"provider.use","resource":"*","effect":"deny"}),
        json!({"action":"provider.use","resource":p.name,"effect":"allow"}),
        json!({"action":"integration.connect","resource":"*","effect":"deny"}),
        json!({"action":"integration.use","resource":"*","effect":"deny"}),
        json!({"action":"integration.use","resource":p.name,"effect":"allow"}),
        json!({"action":"mcp.use","resource":"*","effect":"deny"}),
        json!({"action":"skill.use","resource":"*","effect":"deny"}),
        json!({"action":"websearch.use","resource":"*","effect":"deny"}),
    ];
    policies.extend(
        BUILTINS
            .iter()
            .map(|id| json!({"action":"plugin.use","resource":id,"effect":"allow"})),
    );
    let plugins: Vec<&str> = std::iter::once("-*")
        .chain(BUILTINS.iter().copied())
        .collect();
    let mut permissions = vec![json!({"action":"*","resource":"*","effect":"deny"})];
    for action in ["read", "shell"] {
        permissions.push(json!({"action":action,"resource":"*","effect":"allow"}));
    }
    permissions.push(json!({"action":"edit","resource":"*","effect":"allow"}));
    // The sandbox is the boundary for shell commands and path traversal.
    let config = json!({
        "model": format!("{}/{}",p.name,model), "default_agent":"build",
        "providers": {p.name.clone(): {"name":p.name,"env":[p.key_env],
            "package":"@opencode/ai/providers/openai-compatible",
            "settings":{"baseURL":p.endpoint},"models":{model:{"name":model}}}},
        "plugins":plugins,"policies":policies,"permissions":permissions,
        "mcp":{"servers":{}},"commands":{},"agents":{},"skills":[],"instructions":[],
        "update":"disable","share":"disabled","warming":false,"snapshots":false,
        "formatter":false,"lsp":false,"websearch":false,
    });
    serde_json::to_string_pretty(&config).expect("JSON value") + "\n"
}

pub fn sandbox(
    opts: &SpawnOptions,
) -> Result<(
    crate::sandbox::command::RunnerSandbox,
    crate::tasks::RunnerPrivate,
)> {
    if let Some(why) = platform_refusal(std::env::consts::OS) {
        bail!(why);
    }
    sandbox_files(opts)
}

fn sandbox_files(
    opts: &SpawnOptions,
) -> Result<(
    crate::sandbox::command::RunnerSandbox,
    crate::tasks::RunnerPrivate,
)> {
    use std::os::unix::fs::DirBuilderExt;
    let p = selected(opts)?;
    let ws = opts.state_root.as_deref().unwrap_or(&opts.workspace_root);
    let program = opts
        .program
        .as_ref()
        .context("task-runner-pin: the program is not pinned")?
        .checked_path()?
        .canonicalize()?;
    let program_dir = program.parent().context("the program has no folder")?;
    if let Some(why) = crate::tasks::program_dir_refusal(ws, program_dir) {
        bail!("task-runner-program-folder: {why}");
    }
    let base = ws.join(crate::sandbox::RUNNER_PRIVATE_DIR);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)?;
    let dir = base.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let private = crate::tasks::RunnerPrivate(dir.canonicalize()?);
    for dir in ["tmp", HOME_DIR, "config", "data", "cache", "state"] {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(private.0.join(dir))?;
    }
    let checkout = opts.workspace_root.canonicalize()?;
    use std::os::unix::fs::PermissionsExt;
    let config = private.0.join("config/opencode.json");
    std::fs::write(
        &config,
        configuration(&p, opts.model.as_deref().unwrap_or_default(), &checkout),
    )?;
    std::fs::set_permissions(config, std::fs::Permissions::from_mode(0o600))?;
    Ok((
        crate::sandbox::command::RunnerSandbox {
            checkout,
            private: private.0.clone(),
            reads: vec![program_dir.to_path_buf()],
            ro_files: vec![],
            checkout_read_only: !crate::runner::codex::writes_checkout(opts),
        },
        private,
    ))
}

/// Every passed variable is listed here. Host HOME, XDG paths, proxy and
/// provider keys are never inherited. The credential comes only from this
/// instance's .env through the settings loader's reader.
fn environment(opts: &SpawnOptions, token: &str) -> Result<Vec<(String, String)>> {
    let rs = opts
        .runner_sandbox
        .as_ref()
        .context("task-runner-sandbox: the third runner requires Nucleus's command sandbox")?;
    let p = selected(opts)?;
    let ws = opts.state_root.as_deref().unwrap_or(&opts.workspace_root);
    let expected = configuration(&p, opts.model.as_deref().unwrap_or_default(), &rs.checkout);
    if std::fs::read_to_string(rs.private.join("config/opencode.json"))
        .ok()
        .as_deref()
        != Some(expected.as_str())
    {
        bail!(
            "task-runner-provider: the private configuration no longer matches the recorded choice"
        );
    }
    let key_env = p.key_env.as_deref().unwrap_or_default();
    let credential = crate::config::env_file_value(&ws.join(".env"), key_env)
        .context("task-runner-login: the provider key is absent from this instance's .env")?;
    let mut env: Vec<(String, String)> = [
        ("PATH", "/usr/bin:/bin".to_string()),
        ("HOME", rs.private.join(HOME_DIR).display().to_string()),
        ("TMPDIR", rs.private.join("tmp").display().to_string()),
        (
            "XDG_CONFIG_HOME",
            rs.private.join("config").display().to_string(),
        ),
        (
            "XDG_DATA_HOME",
            rs.private.join("data").display().to_string(),
        ),
        (
            "XDG_CACHE_HOME",
            rs.private.join("cache").display().to_string(),
        ),
        (
            "XDG_STATE_HOME",
            rs.private.join("state").display().to_string(),
        ),
        (
            "OPENCODE_CONFIG_DIR",
            rs.private.join("config").display().to_string(),
        ),
        ("OPENCODE_DISABLE_PROJECT_CONFIG", "1".into()),
        ("OPENCODE_DISABLE_CLAUDE_CODE", "1".into()),
        ("OPENCODE_DISABLE_MODELS_FETCH", "1".into()),
        ("LANG", "C.UTF-8".into()),
        (crate::work::git::COMMAND_MARKER, token.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    // Use the shared builder for identity markers and the account variables;
    // filter caller env to these names, so it cannot introduce a credential.
    let shared = super::session_env(opts, vec![], super::account::missing_in_process());
    for key in [
        "USER",
        "LOGNAME",
        crate::proc_tree::ENV_SESSION,
        crate::agent_msg::ENV_AGENT,
    ] {
        if let Some((_, v)) = shared.iter().find(|(k, _)| k == key) {
            env.push((key.into(), v.clone()));
        } else if matches!(key, "USER" | "LOGNAME") {
            if let Ok(v) = std::env::var(key) {
                env.push((key.into(), v));
            }
        }
    }
    env.push((key_env.to_string(), credential));
    Ok(env)
}

fn args(opts: &SpawnOptions) -> Vec<String> {
    vec![
        "run".into(),
        "--standalone".into(),
        "--format".into(),
        "json".into(),
        "--model".into(),
        format!(
            "{}/{}",
            opts.provider.as_deref().unwrap_or_default(),
            opts.model.as_deref().unwrap_or_default()
        ),
    ]
}

/// One guarded start site, also for --version: hash checked immediately
/// before spawn, no shell, marker and group, identical reduced environment.
fn spawn(opts: &SpawnOptions, args: &[String], token: &str) -> Result<tokio::process::Child> {
    let rs = opts
        .runner_sandbox
        .as_ref()
        .context("task-runner-sandbox: the third runner needs a sandbox")?;
    let mechanism = crate::sandbox::command::mechanism()
        .context("task-runner-sandbox: no command sandbox is available")?;
    let wrapper = mechanism.program()?;
    let env = environment(opts, token)?;
    let pin = opts.program.as_ref().context("task-runner-pin: no pin")?;
    if pin.sha256.is_none() || pin.path.canonicalize().ok().as_ref() != Some(&pin.path) {
        bail!("task-runner-pin: a canonical pinned binary is required");
    }
    let _permit = crate::claude_session::session_permit(
        opts,
        crate::swarm::gate::ActionKind::SessionStart,
        crate::claude_session::SESSION_START_MAX,
    )?;
    let bin = pin.checked_path()?;
    let (_, argv) = crate::sandbox::command::wrapped_program(&mechanism, rs, bin, args);
    let mut cmd = tokio::process::Command::new(&wrapper);
    cmd.args(argv)
        .current_dir(&opts.workspace_root)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    cmd.spawn().map_err(|_| {
        StartError::ProgramNotStarted {
            detail: "task-runner-failed: the third-runner process could not be started".into(),
        }
        .into()
    })
}

fn record(
    child: &tokio::process::Child,
    token: &str,
) -> Option<crate::sandbox::command::CommandRecord> {
    child.id().map(|pid| {
        let mut r = crate::sandbox::command::CommandRecord::new(pid as i32);
        r.token = token.to_string();
        r
    })
}
fn end(group: &Option<crate::sandbox::command::CommandRecord>) {
    if let Some(g) = group {
        crate::sandbox::command::end_marked(g);
    }
}

pub fn version_ok(text: &str) -> bool {
    let t = text.trim();
    let Some(rest) = t.strip_prefix("2.") else {
        return false;
    };
    let mut parts = rest.split('.');
    parts
        .next()
        .is_some_and(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
        && parts
            .next()
            .is_some_and(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
        && parts.next().is_none()
}

enum State {
    Waiting(tokio::process::Child),
    Running(tokio::process::Child),
    Ended,
}
pub struct OpenCodeRun {
    id: String,
    system: Option<String>,
    state: State,
    group: Option<crate::sandbox::command::CommandRecord>,
    answer: Option<String>,
    clean: bool,
    opts: SpawnOptions,
}
impl OpenCodeRun {
    pub async fn start(opts: &SpawnOptions) -> Result<Self> {
        if let Some(why) = platform_refusal(std::env::consts::OS) {
            bail!(why);
        }
        Self::start_checked(opts).await
    }
    async fn start_checked(opts: &SpawnOptions) -> Result<Self> {
        if opts.resume_session_id.is_some() {
            return Err(RunnerError::Unsupported {
                runner: RunnerId::OpenCode,
                op: Operation::Resume,
            }
            .into());
        }
        let token = crate::sandbox::command::new_token();
        let mut child = spawn(opts, &["--version".into()], &token)?;
        let group = record(&child, &token);
        child.stdin.take();
        let out = child.stdout.take().context("no version pipe")?;
        let read = tokio::spawn(async move {
            let mut v = Vec::new();
            let _ = out.take(1025).read_to_end(&mut v).await;
            v
        });
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        end(&group);
        drop(child);
        let output = tokio::time::timeout(Duration::from_secs(1), read)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        if !matches!(status,Ok(Ok(s)) if s.success())
            || !version_ok(&String::from_utf8_lossy(&output))
        {
            bail!("task-runner-version: the pinned third runner must report a stable V2 version");
        }
        let token = crate::sandbox::command::new_token();
        let child = spawn(opts, &args(opts), &token)?;
        let group = record(&child, &token);
        Ok(Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            system: opts.append_system_prompt.clone(),
            state: State::Waiting(child),
            group,
            answer: None,
            clean: false,
            opts: opts.clone(),
        })
    }
    pub fn group(&self) -> Option<&crate::sandbox::command::CommandRecord> {
        self.group.as_ref()
    }
    pub fn ended_clean(&self) -> bool {
        self.clean
    }
}
impl Drop for OpenCodeRun {
    fn drop(&mut self) {
        end(&self.group);
    }
}

/// Streaming stdout reader: discard tool events; keep bounded text, named
/// error signals and only normalized usage metadata, never prompts/tools.
#[derive(Default)]
struct Output {
    answer: String,
    error: Option<String>,
    usage: Vec<Value>,
    failed: bool,
}
impl Output {
    fn line(&mut self, line: &[u8], session: &str, model: &str, cwd: &Path) {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            self.failed = true;
            return;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = v.pointer("/part/text").and_then(Value::as_str) {
                    let remaining = OUTPUT_MAX_BYTES.saturating_sub(self.answer.len());
                    let mut n = t.len().min(remaining);
                    while !t.is_char_boundary(n) {
                        n -= 1;
                    }
                    self.answer.push_str(&t[..n]);
                }
            }
            Some("error") => {
                self.failed = true;
                self.error = Some(
                    v.pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .chars()
                        .take(1024)
                        .collect(),
                );
            }
            Some("step_finish") if self.usage.len() < 4096 => {
                if let Some(line) = crate::usage::opencode::keep_event(&v, session, model, cwd) {
                    self.usage.push(line);
                }
            }
            _ => (),
        }
    }
}
async fn stdout(
    mut pipe: tokio::process::ChildStdout,
    session: String,
    model: String,
    cwd: PathBuf,
    usage_root: PathBuf,
) -> Output {
    let mut output = Output::default();
    let mut line = Vec::new();
    let mut chunk = [0; 8192];
    let mut oversized = false;
    loop {
        let n = match pipe.read(&mut chunk).await {
            Ok(n) => n,
            Err(_) => {
                output.failed = true;
                break;
            }
        };
        if n == 0 {
            break;
        }
        for b in &chunk[..n] {
            if *b == b'\n' {
                if !oversized {
                    let before = output.usage.len();
                    output.line(&line, &session, &model, &cwd);
                    if let Some(row) = output.usage.get(before) {
                        if let Err(e) = crate::usage::opencode::append(&usage_root, &session, row) {
                            tracing::warn!(err=%e,"keeping third-runner usage failed");
                        }
                    }
                } else {
                    output.failed = true;
                }
                line.clear();
                oversized = false;
            } else if line.len() < OUTPUT_MAX_BYTES {
                line.push(*b);
            } else {
                oversized = true;
            }
        }
    }
    if oversized {
        output.failed = true;
    } else if !line.is_empty() {
        let before = output.usage.len();
        output.line(&line, &session, &model, &cwd);
        if let Some(row) = output.usage.get(before) {
            let _ = crate::usage::opencode::append(&usage_root, &session, row);
        }
    }
    output
}
fn failure(text: &str) -> OpenCodeError {
    let t = text.to_lowercase();
    if LOGIN_TEXTS.iter().any(|s| t.contains(s)) {
        OpenCodeError::Login
    } else if LIMIT_TEXTS.iter().any(|s| t.contains(s)) {
        OpenCodeError::Limit
    } else if MODEL_TEXTS.iter().any(|s| t.contains(s)) {
        OpenCodeError::Model
    } else {
        OpenCodeError::Failed
    }
}
#[async_trait::async_trait]
impl AgentRun for OpenCodeRun {
    fn runner(&self) -> RunnerId {
        RunnerId::OpenCode
    }
    fn session_id(&self) -> &str {
        &self.id
    }
    async fn submit(&mut self, prompt: &str, _settle: Duration) -> Result<TurnMark> {
        // As in C3/S3, each submitted prompt has its own maximum-zero permit.
        let _permit = crate::claude_session::session_permit(
            &self.opts,
            crate::swarm::gate::ActionKind::SessionPrompt,
            Duration::ZERO,
        )?;
        let State::Waiting(mut child) = std::mem::replace(&mut self.state, State::Ended) else {
            return Err(RunnerError::Unsupported {
                runner: RunnerId::OpenCode,
                op: Operation::SubmitFollowUp,
            }
            .into());
        };
        let text = crate::runner::codex::stdin_text(self.system.as_deref(), prompt);
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes()).await;
        }
        self.state = State::Running(child);
        Ok(TurnMark {
            offset: 0,
            started_at: chrono::Utc::now(),
        })
    }
    async fn wait_turn_end(&mut self, _mark: &TurnMark, wait: TurnWait) -> Result<()> {
        let State::Running(mut child) = std::mem::replace(&mut self.state, State::Ended) else {
            bail!("no third-runner turn is running");
        };
        let out = child.stdout.take().context("no stdout")?;
        let reader = tokio::spawn(stdout(
            out,
            self.id.clone(),
            self.opts.model.clone().unwrap_or_default(),
            self.opts.workspace_root.clone(),
            self.opts
                .state_root
                .clone()
                .unwrap_or_else(|| self.opts.workspace_root.clone()),
        ));
        let err = child.stderr.take().context("no stderr")?;
        let errors = tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut pipe = err;
            let mut chunk = [0; 8192];
            while let Ok(n) = pipe.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let room = OUTPUT_MAX_BYTES.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
            buf
        });
        let status = tokio::time::timeout(wait.max_wait, child.wait()).await;
        end(&self.group);
        drop(child);
        if status.is_err() {
            reader.abort();
            errors.abort();
            return Err(OpenCodeError::TimedOut.into());
        }
        let mut reader = reader;
        let mut errors = errors;
        let output = match tokio::time::timeout(Duration::from_secs(5), &mut reader).await {
            Ok(Ok(v)) => v,
            _ => {
                reader.abort();
                errors.abort();
                return Err(OpenCodeError::Failed.into());
            }
        };
        let error = match tokio::time::timeout(Duration::from_secs(5), &mut errors).await {
            Ok(Ok(v)) => v,
            _ => {
                errors.abort();
                Vec::new()
            }
        };
        if output.failed || !matches!(status,Ok(Ok(s)) if s.success()) {
            return Err(failure(
                output
                    .error
                    .as_deref()
                    .unwrap_or(&String::from_utf8_lossy(&error)),
            )
            .into());
        }
        if output.answer.trim().is_empty() {
            return Err(OpenCodeError::Failed.into());
        }
        self.answer = Some(output.answer);
        self.clean = true;
        Ok(())
    }
    async fn read_result(&mut self) -> Result<String> {
        self.answer.take().context("no third-runner answer")
    }
    async fn is_alive(&self) -> bool {
        !matches!(self.state, State::Ended)
    }
    async fn stop(&mut self) {
        if let State::Waiting(mut c) | State::Running(mut c) =
            std::mem::replace(&mut self.state, State::Ended)
        {
            let _ = c.kill().await;
        }
        end(&self.group);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) fn fixture(
        body: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        tempfile::TempDir,
        SpawnOptions,
    ) {
        let ws = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("nucleus.toml"),
            r#"
[agents]
windowless_runners_on_macos = true
[[models.provider]]
name = "fictional"
runner = "opencode"
main_vendor = false
no_training = { checked_on = "2026-11-20", source = "http://localhost/terms" }
allowed = ["model-x"]
max_sessions = 1
endpoint = "http://localhost:12345/v1"
key_env = "NUCLEUS_FICTIONAL_API_KEY"
"#,
        )
        .unwrap();
        std::fs::write(
            ws.path().join(".env"),
            "NUCLEUS_FICTIONAL_API_KEY=fixture-credential\nNUCLEUS_OTHER_API_KEY=not-passed\n",
        )
        .unwrap();
        let path = bin.path().join("opencode");
        std::fs::write(&path,format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo 2.2.3; exit 0; fi\ncat > stdin\nprintf '%s\\n' \"$@\" > args\nenv > env\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = SpawnOptions {
            runner: RunnerId::OpenCode,
            provider: Some("fictional".into()),
            model: Some("model-x".into()),
            program: Some(Program {
                path: path.canonicalize().unwrap(),
                sha256: Some(crate::agents::trust::hash_file(&path).unwrap()),
            }),
            workspace_root: work.path().to_path_buf(),
            state_root: Some(ws.path().to_path_buf()),
            placed_by_primary: false,
            recorded_choice: true,
            runner_sandbox: None,
            append_system_prompt: None,
            permission_mode: None,
            disallowed_tools: vec![],
            allowed_tools: vec![],
            add_dirs: vec![],
            tmux_session: String::new(),
            window_name: None,
            ready_timeout: Duration::from_secs(1),
            resume_session_id: None,
            agent_label: Some("builder".into()),
            env: vec![
                ("UNLISTED".into(), "not-passed".into()),
                ("USER".into(), "fixture-account".into()),
                ("LOGNAME".into(), "fixture-account".into()),
            ],
            no_tools: false,
            sandbox: Some(crate::sandbox::SandboxSpec {
                sandbox: std::sync::Arc::new(crate::sandbox::Sandbox::default()),
                profile: crate::sandbox::WriteProfile::Code,
            }),
        };
        (ws, work, bin, opts)
    }
    fn answer() -> &'static str {
        r#"printf '%s\n' '{"type":"text","part":{"text":"built it"}}'"#
    }
    fn wait() -> TurnWait {
        TurnWait {
            max_wait: Duration::from_secs(5),
            quiescent_window: Duration::ZERO,
            await_turn_complete: true,
        }
    }
    async fn run(opts: &SpawnOptions) -> Result<String> {
        let mut run = OpenCodeRun::start_checked(opts).await?;
        let mark = run
            .submit("brief $(touch injected)", Duration::ZERO)
            .await?;
        run.wait_turn_end(&mark, wait()).await?;
        let answer = run.read_result().await;
        run.stop().await;
        answer
    }
    #[tokio::test]
    async fn pinned_fake_gets_stdin_exact_config_and_only_listed_environment() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (_ws, work, _bin, mut opts) =
                fixture(&format!("{}\nprintf 'not the answer' >&2", answer()));
            let (rs, private) = sandbox_files(&opts).unwrap();
            opts.runner_sandbox = Some(rs);
            let p = selected(&opts).unwrap();
            let expected = include_str!("../../testdata/opencode-config.json").replace(
                "__CHECKOUT__",
                &work.path().canonicalize().unwrap().display().to_string(),
            );
            assert_eq!(
                configuration(&p, "model-x", &work.path().canonicalize().unwrap()),
                expected
            );
            assert_eq!(
                std::fs::read_to_string(private.0.join("config/opencode.json")).unwrap(),
                expected
            );
            let env = environment(&opts, "marker").unwrap();
            let names: std::collections::BTreeSet<_> =
                env.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(
                names,
                [
                    "PATH",
                    "HOME",
                    "TMPDIR",
                    "XDG_CONFIG_HOME",
                    "XDG_DATA_HOME",
                    "XDG_CACHE_HOME",
                    "XDG_STATE_HOME",
                    "OPENCODE_CONFIG_DIR",
                    "OPENCODE_DISABLE_PROJECT_CONFIG",
                    "OPENCODE_DISABLE_CLAUDE_CODE",
                    "OPENCODE_DISABLE_MODELS_FETCH",
                    "LANG",
                    "NUCLEUS_WORK_COMMAND",
                    "USER",
                    "LOGNAME",
                    "NUCLEUS_SESSION",
                    "NUCLEUS_AGENT",
                    "NUCLEUS_FICTIONAL_API_KEY"
                ]
                .into_iter()
                .collect()
            );
            assert_eq!(run(&opts).await.unwrap(), "built it");
            assert_eq!(
                std::fs::read_to_string(work.path().join("stdin")).unwrap(),
                "brief $(touch injected)"
            );
            assert!(!work.path().join("injected").exists());
            assert_eq!(
                std::fs::read_to_string(work.path().join("args")).unwrap(),
                "run\n--standalone\n--format\njson\n--model\nfictional/model-x\n"
            );
            let actual = std::fs::read_to_string(work.path().join("env")).unwrap();
            let mut actual: std::collections::BTreeMap<_, _> =
                actual.lines().map(|l| l.split_once('=').unwrap()).collect();
            assert_eq!(
                actual.remove("PWD"),
                Some(work.path().canonicalize().unwrap().to_str().unwrap())
            );
            // The script's shell sets these itself; neither was inherited.
            if let Some(value) = actual.remove("_") {
                assert_eq!(value, "/usr/bin/env");
            }
            if let Some(value) = actual.remove("SHLVL") {
                assert_eq!(value, "1");
            }
            let token = actual.get("NUCLEUS_WORK_COMMAND").unwrap().to_string();
            let expected = environment(&opts, &token)
                .unwrap()
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(
                actual
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<std::collections::BTreeMap<_, _>>(),
                expected
            );
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn fake_errors_version_pin_timeout_and_cancel_are_named() {
        tokio::time::timeout(Duration::from_secs(45),async {
            for (message,reason) in [("rate limit exceeded","task-runner-limit:"),("invalid api key","task-runner-login:"),("Model unavailable: fictional/model-x","task-model-unavailable:")] {
                let body=format!("printf '%s\\n' '{{\"type\":\"error\",\"error\":{{\"message\":\"{message}\"}}}}'\nexit 1");
                let (_ws,_work,_bin,mut o)=fixture(&body);let(rs,_private)=sandbox_files(&o).unwrap();o.runner_sandbox=Some(rs);
                assert!(run(&o).await.unwrap_err().to_string().starts_with(reason));
            }
            let (_ws,work,_bin,mut o)=fixture("echo $$ > pid\nsleep 40 &\necho $! > child\nwait");let(rs,_private)=sandbox_files(&o).unwrap();o.runner_sandbox=Some(rs);
            let mut r=OpenCodeRun::start_checked(&o).await.unwrap();let mark=r.submit("brief",Duration::ZERO).await.unwrap();
            let result=r.wait_turn_end(&mark,TurnWait{max_wait:Duration::from_secs(1),..wait()}).await;
            assert!(matches!(result.unwrap_err().downcast_ref::<OpenCodeError>(),Some(OpenCodeError::TimedOut)));
            assert!(!r.is_alive().await);
            for name in ["pid","child"] {let pid:i32=std::fs::read_to_string(work.path().join(name)).unwrap().trim().parse().unwrap();for _ in 0..50 {if unsafe{libc::kill(pid,0)}!=0 {break;}tokio::time::sleep(Duration::from_millis(20)).await;}assert_ne!(unsafe{libc::kill(pid,0)},0);}
            let mut r=OpenCodeRun::start_checked(&o).await.unwrap();r.submit("brief",Duration::ZERO).await.unwrap();tokio::time::sleep(Duration::from_millis(100)).await;r.stop().await;assert!(!r.is_alive().await);
            let bin=o.program.as_ref().unwrap().path.clone();std::fs::write(&bin,"#!/bin/sh\necho 1.2.3\n").unwrap();
            assert_eq!(super::super::start_error(&OpenCodeRun::start_checked(&o).await.err().unwrap()).unwrap().name(),"program-changed");
            o.program.as_mut().unwrap().sha256=Some(crate::agents::trust::hash_file(&bin).unwrap());
            assert!(OpenCodeRun::start_checked(&o).await.err().unwrap().to_string().starts_with("task-runner-version:"));
        }).await.unwrap();
    }
    #[tokio::test]
    async fn stdout_text_is_bounded_and_successful_limit_words_stay_text() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let chunk = "rate limit is a phrase in this successful answer. ".repeat(200);
            let event = serde_json::json!({"type":"text","part":{"text":chunk}}).to_string();
            let body = format!(
                r#"i=0; while [ "$i" -lt 32 ]; do printf '%s\n' '{event}'; i=$((i+1)); done"#
            );
            let (_ws, _work, _bin, mut opts) = fixture(&body);
            let (rs, _private) = sandbox_files(&opts).unwrap();
            opts.runner_sandbox = Some(rs);
            let text = run(&opts).await.unwrap();
            assert_eq!(text.len(), OUTPUT_MAX_BYTES);
            let kept = crate::tasks::windowless_result(Ok(text), Some("model-x")).unwrap();
            assert!(kept.contains("[Nucleus: the result was cut at 60000"));
            // A valid answer before a broken final record must not hide it,
            // including an oversized record with no terminating newline.
            for suffix in [
                "printf malformed",
                "head -c 270000 /dev/zero | tr '\\000' x",
            ] {
                let (_ws, _work, _bin, mut opts) = fixture(&format!("{}\n{suffix}", answer()));
                let (rs, _private) = sandbox_files(&opts).unwrap();
                opts.runner_sandbox = Some(rs);
                assert!(matches!(
                    run(&opts)
                        .await
                        .unwrap_err()
                        .downcast_ref::<OpenCodeError>(),
                    Some(OpenCodeError::Failed)
                ));
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn versions_platform_and_local_endpoint_are_closed_lists() {
        for v in ["2.2.3\n", "2.0.0"] {
            assert!(version_ok(v));
        }
        for v in [
            "1.2.3",
            "3.0.0",
            "2.2",
            "opencode 2.2.3",
            "2.2.3-beta",
            "2.2.3\nextra",
        ] {
            assert!(!version_ok(v));
        }
        assert!(platform_refusal("macos")
            .unwrap()
            .starts_with("task-runner-platform:"));
        assert_eq!(platform_refusal("linux"), None);
        for e in [
            "http://localhost:1/v1",
            "http://127.0.0.1:22",
            "http://[::1]:33/v1",
        ] {
            assert!(local_endpoint(e));
        }
        for e in [
            "http://localhost.example/v1",
            "https://example.com/v1",
            "http://127.0.0.2/v1",
            "file:///tmp/x",
        ] {
            assert!(!local_endpoint(e));
        }
    }
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_is_refused_even_with_the_windowless_opt_in() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (ws, _work, _bin, o) = fixture(answer());
            for setting in [false, true] {
                let text = std::fs::read_to_string(ws.path().join("nucleus.toml"))
                    .unwrap()
                    .replace(
                        &format!("windowless_runners_on_macos = {}", !setting),
                        &format!("windowless_runners_on_macos = {setting}"),
                    );
                std::fs::write(ws.path().join("nucleus.toml"), text).unwrap();
                assert!(sandbox(&o)
                    .err()
                    .unwrap()
                    .to_string()
                    .starts_with("task-runner-platform:"));
                assert!(OpenCodeRun::start(&o)
                    .await
                    .err()
                    .unwrap()
                    .to_string()
                    .starts_with("task-runner-platform:"));
            }
        })
        .await
        .unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    /// The fake process starts a TCP listener, as the real private server
    /// does. Normal completion, timeout and cancel must all end that child.
    #[tokio::test]
    async fn linux_private_listener_ends_on_completion_timeout_and_cancel() {
        tokio::time::timeout(Duration::from_secs(45),async {
            for mode in ["done","timeout","cancel"] {
                let after=if mode=="done" {r#"sleep 1; printf '%s\n' '{"type":"text","part":{"text":"done"}}'"#} else {"sleep 40"};
                let body=format!("/usr/bin/python3 -c 'import socket,time; s=socket.socket(); s.bind((\"127.0.0.1\",0)); s.listen(); print(s.getsockname()[1],flush=True); time.sleep(40)' > listener-port &\necho $! > listener-pid\n{after}");
                let (_ws,work,_bin,mut opts)=tests::fixture(&body);
                let (rs,_private)=sandbox(&opts).unwrap();opts.runner_sandbox=Some(rs);
                let mut run=OpenCodeRun::start(&opts).await.unwrap();let mark=run.submit("brief",Duration::ZERO).await.unwrap();
                let task=async {
                    let wait=TurnWait {max_wait:Duration::from_secs(if mode=="timeout" {2}else{5}),quiescent_window:Duration::ZERO,await_turn_complete:true};
                    run.wait_turn_end(&mark,wait).await
                };
                if mode=="cancel" {tokio::select! {_=task=>panic!("the listener ended before cancel"),_=tokio::time::sleep(Duration::from_secs(1))=>{}};run.stop().await;}
                else {let r=task.await;assert_eq!(r.is_ok(),mode=="done");}
                let port:u16=std::fs::read_to_string(work.path().join("listener-port")).unwrap().trim().parse().unwrap();
                for _ in 0..50 {if tokio::net::TcpStream::connect(("127.0.0.1",port)).await.is_err(){break;}tokio::time::sleep(Duration::from_millis(20)).await;}
                assert!(tokio::net::TcpStream::connect(("127.0.0.1",port)).await.is_err(),"listener survived {mode}");
            }
        }).await.unwrap();
    }
}
