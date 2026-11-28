//! `nucleus node serve` — the node daemon (ADR-047 §1).
//!
//! An HTTP/JSON server on the machine's tailnet address. Every request passes
//! [`authenticate`] before any handler runs: the connection's tailnet peer
//! must be a configured caller's machine, and the request must be signed by
//! that caller's key (`super::sign`). Refusals answer 401 with a generic
//! body; the reason goes to the daemon's log only.
//!
//! Routes:
//!
//! | Route | Does |
//! |---|---|
//! | `GET /v1/capabilities` | the capability report |
//! | `GET /v1/health` | health |
//! | `POST /v1/sessions` | start a worker session ([`super::SpawnWorker`]) |
//! | `POST /v1/sessions/{id}/submit` | type a prompt, return the transcript offset |
//! | `POST /v1/sessions/{id}/ask` | type a prompt and wait for the reply |
//! | `GET /v1/sessions/{id}/transcript?offset=N` | transcript lines past `N` |
//! | `DELETE /v1/sessions/{id}` | close the session |
//! | `GET /v1/sessions/{id}/approvals` | approval asks of the session's hook, waiting for the control plane |
//! | `POST /v1/sessions/{id}/approvals/{ask}` | the control plane's answer to one ask |
//! | `POST /v1/clones` | reserve an item's clone; say which offered commits the node's mirror has |
//! | `POST /v1/clones/{id}/bundle` | one part of the bundle of the clone's base |
//! | `POST /v1/clones/{id}/prepare` | make the clone from the bundle, before any agent works in it |
//! | `POST /v1/clones/{id}/run` | start the build or test command of the clone's repository from this node's own settings, as a background job |
//! | `GET /v1/clones/{id}/run` | the state and result of that run |
//! | `POST /v1/clones/{id}/collect` | import the clone as one commit and keep its bundle |
//! | `GET /v1/clones/{id}/bundle?offset=N` | one part of the collected commit's bundle |
//! | `DELETE /v1/clones/{id}` | delete the clone this daemon made |
//!
//! The clone routes are in [`super::clones`]; they pass the same checks as
//! every other route before their body is read.
//!
//! **Approvals (ADR-040 on ADR-047).** The hook of a worker session asks
//! the daemon on a local socket (`memory/node/approvals.sock`, see
//! `crate::approvals::remote`). The daemon checks the asking process (its
//! uid and process tree: a worker of a session it runs, for that task),
//! holds the ask in memory while the hook waits, and hands it the answer the
//! session's owner posts, after checking the answer's action hash against
//! the ask. Nothing about approvals is written on the node; a restart drops
//! every ask.
//!
//! A session belongs to the caller that started it; another caller gets 404.
//! A session no caller has read for `[nodes] orphan_after_mins` is closed
//! (its control-plane worker is gone). Sessions are counted against
//! `[nodes] max_sessions`; past it, a start is refused with 503.
//!
//! **Stopping and crashing (review M2).** The daemon's windows live in its
//! own tmux session (`[nodes] tmux_session`) and every session it starts is
//! recorded in `memory/node/sessions.json`. When it stops it waits at most
//! `[nodes] shutdown_grace_secs` for in-flight requests (an `ask` can take an
//! hour), then closes every session, killing the window of one a request
//! still holds. When it starts it reconciles: a recorded session whose
//! window and transcript are still there is **adopted** (its worker can keep
//! reading it; it takes no new prompt), every other recorded session and
//! every unrecorded `task-*` window in its tmux session is **ended**. Each
//! decision is logged to `memory/node/reconcile.jsonl`; a caller that reads
//! an ended session is told it is no longer alive.
//!
//! **Before the body (review L2).** A connection from outside the tailnet,
//! an unknown caller and a peer that is not that caller's machine are
//! refused before the body is read; whois answers are cached per address
//! for a few seconds, and at most `[nodes] max_connections` requests are
//! served at once.

use super::identity::IdentityProvider;
use super::sign::{self, NonceCache, Refusal};
use super::{AskRequest, Asked, ErrorBody, SpawnWorker, Spawned, Submitted, TranscriptChunk, TypeText};
use crate::approvals::remote::{self, HookAsk, ListedAsk, RemoteAnswer, RemoteAsk};
use crate::config::{NodesConfig, Settings};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use axum::extract::{ConnectInfo, Path as AxPath, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Largest request body. A typed prompt is at most
/// `claude_session::MAX_TYPED_PROMPT_BYTES`; JSON escaping can double it.
pub const MAX_BODY_BYTES: usize = 4 * crate::claude_session::MAX_TYPED_PROMPT_BYTES;
/// Largest transcript chunk per read.
pub const MAX_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
/// Longest `ask` wait.
pub const MAX_ASK_SECS: u64 = 3600;

// ── session backend ─────────────────────────────────────────────────────

/// A session the daemon runs. The live implementation wraps
/// `claude_session::Session`; tests use a fake.
#[async_trait]
pub trait HostedSession: Send + Sync {
    fn session_id(&self) -> &str;
    fn tmux_target(&self) -> &str;
    fn transcript_path(&self) -> &Path;
    async fn submit(&mut self, text: &str) -> Result<u64>;
    async fn ask(&mut self, text: &str, max_wait: Duration) -> Result<String>;
    async fn is_alive(&self) -> bool;
    async fn close(self: Box<Self>);
    /// The state of a windowless run (ADR-049 C3); `None` for a session with
    /// a window.
    async fn result(&mut self) -> Option<super::RunResult> {
        None
    }
}

/// A session the daemon started, as recorded in `memory/node/sessions.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub task_id: String,
    pub owner: String,
    pub tmux_target: String,
    pub transcript_path: PathBuf,
    /// Inode of the transcript once it existed (0: unknown).
    pub ino: u64,
    /// The session's working directory (`None`: unknown, a record of an
    /// older build). A clone a session works in is not collected, run in or
    /// deleted (`super::clones`).
    #[serde(default)]
    pub workdir: Option<PathBuf>,
    #[serde(default)]
    pub submitted_offset: Option<u64>,
    #[serde(default)]
    pub adoption: Option<super::AdoptionTask>,
}

/// Starts worker sessions.
#[async_trait]
pub trait SessionHost: Send + Sync {
    async fn spawn_worker(&self, req: &SpawnWorker, workdir: &Path) -> Result<Box<dyn HostedSession>>;
    /// The digest of the worker posture this host gives `profile`
    /// (`tasks::worker_posture`). A start whose posture differs is refused.
    fn posture(&self, profile: crate::tasks::WorkerProfile) -> String;
    /// Running Nucleus tasks of this machine's own control plane, counted
    /// against `max_sessions` with the daemon's sessions (review L10).
    async fn local_tasks(&self) -> u32;
    /// Take over a recorded session after a daemon restart, if its window
    /// and transcript are still the recorded ones. `None`: it cannot be.
    async fn adopt(&self, rec: &SessionRecord) -> Option<Box<dyn HostedSession>>;
    /// Kill a recorded session's window, if it is still this daemon's.
    async fn end(&self, rec: &SessionRecord);
    /// Kill every worker window in the daemon's tmux session whose id is not
    /// in `keep`; return the ids killed.
    async fn end_strays(&self, keep: &[String]) -> Vec<String>;
    /// The runners this host starts with a pinned binary (ADR-049 C3).
    async fn runners(&self) -> Vec<String> {
        vec![crate::runner::RunnerId::ClaudeCode.as_str().to_string()]
    }
}

/// The longest model id a node accepts in a start request (ADR-049 C3).
pub const MAX_MODEL_ID_CHARS: usize = 100;

/// What a node checks of a start request's recorded choice (ADR-049 C3).
/// A node has no model table: the runner must be one this host starts with
/// a pinned binary ([`SessionHost::runners`]); the model id is passed as the
/// primary gave it, bounded to [`MAX_MODEL_ID_CHARS`] characters of
/// `A-Z a-z 0-9 . _ - [ ]`, starting with a letter or digit. A refusal is
/// `task-choice-on-node:`, which the pipeline does not count as an attempt.
pub fn check_choice(req: &SpawnWorker, runners: &[String]) -> std::result::Result<(crate::runner::RunnerId, Option<String>), String> {
    let refuse = |why: String| format!("{}: {why}; it is not started on another runner or model", crate::models::CHOICE_ON_NODE);
    let runner = match req.runner.as_deref() {
        None => crate::runner::RunnerId::ClaudeCode,
        Some(r) => crate::runner::RunnerId::parse(r).ok_or_else(|| refuse(format!("the runner {:?} is unknown to this node", r.chars().take(40).collect::<String>())))?,
    };
    if !runners.iter().any(|r| r == runner.as_str()) {
        return Err(refuse(format!("this node has no pinned binary of the runner {}", runner.as_str())));
    }
    let model = match req.model.as_deref() {
        None => None,
        Some(m) if m == crate::models::DEFAULT_MODEL => None,
        Some(m) => {
            let ok = m.chars().count() <= MAX_MODEL_ID_CHARS
                && m.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
                && m.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '[' | ']') || (runner == crate::runner::RunnerId::OpenCode && c == '/'));
            if !ok {
                return Err(refuse("the model id is not a model id (at most 100 characters of letters, digits, . _ - [ ])".into()));
            }
            Some(m.to_string())
        }
    };
    Ok((runner, model))
}

/// A windowless run on a node (ADR-049 C3): the run's one prompt starts it
/// in the background; `result` reads its state; `close` ends it and its
/// whole process group.
struct WindowlessSession {
    id: String,
    /// The run's private folder, removed when the session closes.
    private: Option<crate::tasks::RunnerPrivate>,
    /// The recorded model (for the named reason of a model that cannot serve).
    model: Option<String>,
    session: Option<crate::claude_session::Session>,
    max_wait: Duration,
    workspace_root: PathBuf,
    task_id: String,
    slot: Arc<std::sync::Mutex<Option<super::RunResult>>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

#[async_trait]
impl HostedSession for WindowlessSession {
    fn session_id(&self) -> &str {
        &self.id
    }
    fn tmux_target(&self) -> &str {
        ""
    }
    fn transcript_path(&self) -> &Path {
        Path::new("")
    }
    async fn submit(&mut self, text: &str) -> Result<u64> {
        let Some(mut session) = self.session.take() else { anyhow::bail!("the run already took its prompt") };
        let (slot, text, max_wait) = (self.slot.clone(), text.to_string(), self.max_wait);
        let model = self.model.clone();
        *slot.lock().unwrap() = Some(super::RunResult { state: "running".into(), text: None });
        self.handle = Some(tokio::spawn(async move {
            let opts = crate::claude_session::AskOptions { max_wait, quiescent_window: Duration::from_secs(0), await_turn_complete: true };
            let r = session.ask(&text, opts).await;
            let _ = session.close().await;
            let (state, text) = match crate::tasks::windowless_result(r, model.as_deref()) {
                Ok(t) => ("done", t),
                Err(t) => ("failed", t),
            };
            *slot.lock().unwrap() = Some(super::RunResult { state: state.into(), text: Some(text) });
        }));
        Ok(0)
    }
    async fn ask(&mut self, _: &str, _: Duration) -> Result<String> {
        anyhow::bail!("a windowless run takes its prompt with submit and is read with result")
    }
    async fn is_alive(&self) -> bool {
        self.session.is_some() || self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }
    async fn close(mut self: Box<Self>) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
        if let Some(s) = self.session.take() {
            let _ = s.close().await;
        }
        crate::tasks::end_run_group(&self.workspace_root, &self.task_id);
        if let Some(p) = self.private.take() {
            let _ = crate::usage::codex::keep_usage_lines(
                &p.0.join(crate::runner::codex::CODEX_HOME_DIR).join("sessions"),
                &self.workspace_root.join(crate::usage::codex::RUN_USAGE_DIR),
            );
        }
    }
    async fn result(&mut self) -> Option<super::RunResult> {
        Some(self.slot.lock().unwrap().clone().unwrap_or(super::RunResult { state: "running".into(), text: None }))
    }
}

/// The real backend: `tasks::worker_profile` + `Session`, in the daemon's
/// own tmux session.
pub struct LiveHost {
    settings: Settings,
    workspace_root: PathBuf,
}

impl LiveHost {
    /// The daemon's sessions go to `[nodes] tmux_session`, never to the
    /// local task workers' session.
    pub fn new(settings: &Settings, workspace_root: PathBuf) -> Self {
        let mut settings = settings.clone();
        settings.tasks.tmux_session = settings.nodes.tmux_session.clone();
        Self { settings, workspace_root }
    }

    /// `(window id, window name)` of the daemon's tmux session.
    async fn windows(&self) -> Vec<(String, String)> {
        let out = tokio::process::Command::new("tmux")
            .args(["list-windows", "-t", &self.settings.tasks.tmux_session, "-F", "#{window_id} #{window_name}"])
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string())))
                .collect(),
            _ => Vec::new(),
        }
    }

    async fn kill(target: &str) {
        let _ = tokio::process::Command::new("tmux").args(["kill-window", "-t", target]).output().await;
    }
}

fn window_name(task_id: &str) -> String {
    format!("task-{}", &task_id[..8.min(task_id.len())])
}

/// A session taken over after a daemon restart: readable, closable, but it
/// takes no new prompt (the `Session` handle that typed into it is gone).
struct AdoptedSession {
    rec: SessionRecord,
}

#[async_trait]
impl HostedSession for AdoptedSession {
    fn session_id(&self) -> &str {
        &self.rec.session_id
    }
    fn tmux_target(&self) -> &str {
        &self.rec.tmux_target
    }
    fn transcript_path(&self) -> &Path {
        &self.rec.transcript_path
    }
    async fn submit(&mut self, _: &str) -> Result<u64> {
        bail!("this session was adopted after a daemon restart; it takes no new prompt")
    }
    async fn ask(&mut self, _: &str, _: Duration) -> Result<String> {
        bail!("this session was adopted after a daemon restart; it takes no new prompt")
    }
    async fn is_alive(&self) -> bool {
        crate::claude_session::window_exists(&self.rec.tmux_target).await
    }
    async fn close(self: Box<Self>) {
        LiveHost::kill(&self.rec.tmux_target).await;
    }
}

struct LiveSession {
    session: crate::claude_session::Session,
    ask: crate::claude_session::AskOptions,
    /// The Claude Code run's window and transcript, read once at the start
    /// (a worker session needs both; another runner is refused there).
    tmux_target: String,
    transcript_path: std::path::PathBuf,
}

#[async_trait]
impl HostedSession for LiveSession {
    fn session_id(&self) -> &str {
        self.session.session_id()
    }
    fn tmux_target(&self) -> &str {
        &self.tmux_target
    }
    fn transcript_path(&self) -> &Path {
        &self.transcript_path
    }
    async fn submit(&mut self, text: &str) -> Result<u64> {
        self.session.submit_typed(text).await
    }
    async fn ask(&mut self, text: &str, max_wait: Duration) -> Result<String> {
        let mut opts = self.ask.clone();
        opts.max_wait = max_wait;
        self.session.ask(text, opts).await
    }
    async fn is_alive(&self) -> bool {
        self.session.is_alive().await
    }
    async fn close(self: Box<Self>) {
        let _ = self.session.close().await;
    }
}

#[async_trait]
impl SessionHost for LiveHost {
    async fn spawn_worker(&self, req: &SpawnWorker, workdir: &Path) -> Result<Box<dyn HostedSession>> {
        let profile = crate::tasks::WorkerProfile::parse(&req.profile)
            .with_context(|| format!("unknown worker profile {:?}", req.profile))?;
        let mut p = crate::tasks::worker_profile(
            &self.settings,
            &self.workspace_root,
            workdir,
            &req.task_id,
            profile,
            Some(&self.settings.nodes.name),
        )
        // Package S3, reason (b): the primary's call to this node was the
        // gated act; the route accepted it only from the named primary.
        .placed_by_primary();
        // The recorded choice (ADR-049 C3), checked by `check_choice` in the
        // route and again here: exactly the runner and model the primary
        // recorded.
        if req.runner.is_some() || req.model.is_some() {
            let (runner, model) = check_choice(req, &self.runners().await).map_err(|why| anyhow::anyhow!(why))?;
            p = p.runner_and_model(runner, model).provider(req.provider.clone());
        }
        if !p.spawn_options().runner.supports(crate::runner::Operation::Window) {
            let runner = p.spawn_options().runner;
            let mut p = p.program(crate::tasks::windowless_program(&self.settings, &self.workspace_root, runner).await?);
            let model = Some(p.spawn_options().model.clone().unwrap_or_else(|| crate::models::DEFAULT_MODEL.into()));
            for (k, v) in if runner == crate::runner::RunnerId::Codex {crate::runner::codex::windowless_env(&self.settings.agents.codex_env, self.settings.swarm.enabled)?} else {Vec::new()} {
                p = p.env(k, v);
            }
            // Inside Nucleus's command sandbox (review C3-03), as on the
            // control plane.
            let program = p.spawn_options().program.as_ref().map(|x| x.path.clone()).unwrap_or_default();
            let read_only = !crate::runner::codex::writes_checkout(p.spawn_options());
            let (rs, private) = if runner == crate::runner::RunnerId::OpenCode {crate::runner::opencode::sandbox(p.spawn_options())?} else {
                let use_login = !self.settings.swarm.enabled || !p.spawn_options().env.iter().any(|(key, _)| crate::runner::codex::provider_key(key));
                crate::tasks::runner_sandbox(&self.workspace_root, workdir, &program, p.spawn_options().model.as_deref(), read_only, use_login)?
            };
            let p = p.runner_sandbox(rs);
            let (session, _) = p.spawn().await?;
            if let Some(g) = session.run_group() {
                let record = crate::tasks::run_group_record(&self.workspace_root, &req.task_id);
                if let Some(dir) = record.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                g.write(&record.with_extension(""))?;
            }
            let max_wait = Duration::from_secs(u64::from(self.settings.tasks.max_runtime_hours.clamp(1, crate::tasks::WINDOWLESS_MAX_HOURS)) * 3600);
            return Ok(Box::new(WindowlessSession {
                private: Some(private),
                model,
                id: session.session_id().to_string(),
                session: Some(session),
                max_wait,
                workspace_root: self.workspace_root.clone(),
                task_id: req.task_id.clone(),
                slot: Arc::new(std::sync::Mutex::new(None)),
                handle: None,
            }));
        }
        let (session, ask) = p.spawn().await?;
        let (tmux_target, transcript_path) = match session.require_window() {
            Ok((t, p)) => (t.to_string(), p.to_path_buf()),
            Err(e) => {
                let _ = session.close().await;
                return Err(e);
            }
        };
        Ok(Box::new(LiveSession { session, ask, tmux_target, transcript_path }))
    }

    fn posture(&self, profile: crate::tasks::WorkerProfile) -> String {
        crate::tasks::worker_posture(&self.settings, profile)
    }

    async fn local_tasks(&self) -> u32 {
        let db = self.workspace_root.join("memory/tasks.db");
        if !db.exists() {
            return 0;
        }
        let count = async {
            use sqlx::ConnectOptions;
            let mut c = sqlx::sqlite::SqliteConnectOptions::new().filename(&db).read_only(true).connect().await?;
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM tasks WHERE status = 'running' AND (host IS NULL OR host = ?1)",
            )
            .bind(&self.settings.nodes.name)
            .fetch_one(&mut c)
            .await
        };
        match count.await {
            Ok(n) => n.max(0) as u32,
            Err(e) => {
                tracing::warn!(err = %e, "node: counting this machine's own tasks failed");
                0
            }
        }
    }

    async fn adopt(&self, rec: &SessionRecord) -> Option<Box<dyn HostedSession>> {
        let ours = self.windows().await.iter().any(|(id, n)| *id == rec.tmux_target && *n == window_name(&rec.task_id));
        if !ours {
            return None;
        }
        let ino = file_ino(&rec.transcript_path).await?;
        if rec.ino != 0 && ino != rec.ino {
            return None;
        }
        Some(Box::new(AdoptedSession { rec: SessionRecord { ino, ..rec.clone() } }))
    }

    async fn end(&self, rec: &SessionRecord) {
        let ours = self.windows().await.iter().any(|(id, n)| *id == rec.tmux_target && *n == window_name(&rec.task_id));
        if ours {
            Self::kill(&rec.tmux_target).await;
        }
        // A windowless run of an earlier daemon: its group, from its record.
        crate::tasks::end_run_group(&self.workspace_root, &rec.task_id);
    }

    async fn runners(&self) -> Vec<String> {
        let mut r = vec![crate::runner::RunnerId::ClaudeCode.as_str().to_string()];
        if crate::tasks::windowless_program(&self.settings, &self.workspace_root, crate::runner::RunnerId::Codex).await.is_ok() {
            r.push(crate::runner::RunnerId::Codex.as_str().to_string());
        }
        if crate::tasks::windowless_program(&self.settings, &self.workspace_root, crate::runner::RunnerId::OpenCode).await.is_ok() {
            r.push(crate::runner::RunnerId::OpenCode.as_str().to_string());
        }
        r
    }

    async fn end_strays(&self, keep: &[String]) -> Vec<String> {
        let mut killed = Vec::new();
        for (id, name) in self.windows().await {
            if name.starts_with("task-") && !keep.contains(&id) {
                Self::kill(&id).await;
                killed.push(id);
            }
        }
        killed
    }
}

// ── state ───────────────────────────────────────────────────────────────

struct Entry {
    owner: String,
    task_id: String,
    tmux_target: String,
    session: Mutex<Option<Box<dyn HostedSession>>>,
    transcript: PathBuf,
    /// Inode of the transcript when the session started (0: not yet there).
    ino: std::sync::Mutex<u64>,
    last_seen: std::sync::Mutex<Instant>,
    /// The session's working directory (`None`: unknown).
    workdir: Option<PathBuf>,
    submitted_offset: std::sync::Mutex<Option<u64>>,
    adoption: Option<super::AdoptionTask>,
}

/// A closed session can still have an unreplicated result. Free the
/// execution slot while retaining the transcript or windowless result.
#[derive(serde::Serialize, serde::Deserialize)]
struct ClosedSession {
    overview: super::SessionOverview,
    transcript: PathBuf,
    ino: u64,
    result: Option<super::RunResult>,
    #[serde(default)]
    workdir: Option<PathBuf>,
    #[serde(default)]
    delivery: Option<super::SessionDelivery>,
}

const CLOSED_SESSION_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Default)]
struct ArchiveIndex {
    active: std::collections::BTreeMap<String, super::SessionOverview>,
    expiry: std::collections::BTreeSet<(std::time::SystemTime, String)>,
    dates: HashMap<String, std::time::SystemTime>,
}

impl ArchiveIndex {
    fn insert(&mut self, archive: &ClosedSession, written: std::time::SystemTime) {
        let id = &archive.overview.session_id;
        if let Some(old) = self.dates.insert(id.clone(), written) {
            self.expiry.remove(&(old, id.clone()));
        }
        self.expiry.insert((written, id.clone()));
        if archive.delivery.is_some() {
            self.active.remove(id);
        } else {
            self.active.insert(id.clone(), archive.overview.clone());
        }
    }
}

pub struct NodeState {
    pub cfg: NodesConfig,
    pub workspace_root: PathBuf,
    host: Arc<dyn SessionHost>,
    identity: Arc<dyn IdentityProvider>,
    nonces: std::sync::Mutex<NonceCache>,
    started_unix: i64,
    started: Instant,
    sessions: Mutex<HashMap<String, Arc<Entry>>>,
    /// Starts in progress, counted against `max_sessions`.
    spawning: std::sync::atomic::AtomicU32,
    /// Sessions ended at the last start (reconcile), by id → owner: their
    /// worker is told they are no longer alive.
    ended: std::sync::Mutex<HashMap<String, String>>,
    /// Recent whois answers by address.
    whois_cache: std::sync::Mutex<HashMap<std::net::IpAddr, (Instant, Option<super::identity::PeerIdentity>)>>,
    /// Requests served at once.
    in_flight: Arc<tokio::sync::Semaphore>,
    /// Refuse a connection whose source is not a tailnet address. Only tests
    /// turn it off, to reach the daemon on 127.0.0.1.
    require_tailnet_peer: bool,
    /// Where `sessions.json` and `reconcile.jsonl` go.
    state_dir: PathBuf,
    archives: std::sync::Mutex<Option<ArchiveIndex>>,
    /// Approval asks of worker sessions, by ask id, while their hook waits
    /// (memory only).
    asks: std::sync::Mutex<HashMap<String, AskSlot>>,
    /// Who is asking on the approvals socket.
    askers: Arc<dyn AskerLookup>,
    /// The node's approval scope: the daemon resolves its workers' calls
    /// with it, as their hook does.
    approvals: crate::config::ApprovalsConfig,
    /// One lock per clone and per repository mirror (`super::clones`).
    pub(super) clone_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// The repositories of this node's own settings (`[[work.repos]]`):
    /// the only source of the commands a clone runs.
    pub(super) repo_commands: Vec<crate::config::WorkRepo>,
    /// Runs of clones by clone id: `None` while running, then the result.
    pub(super) runs: std::sync::Mutex<HashMap<String, Option<super::CloneRan>>>,
    /// Runs at once (`[nodes] max_sessions`), apart from the connection
    /// permits.
    pub(super) run_slots: Arc<tokio::sync::Semaphore>,
    /// The data clone's receiving side (ADR-049 S5, `POST /v1/swarm/clone`).
    clone_receiver: Arc<dyn crate::swarm::receive::CloneReceiver>,
    forward_runner: Arc<dyn crate::swarm::forward::Runner>,
}

/// One approval ask a hook waits on.
struct AskSlot {
    session_id: String,
    ask: RemoteAsk,
    /// Taken when the answer is handed over.
    tx: Option<tokio::sync::oneshot::Sender<RemoteAnswer>>,
}

/// Most asks one session may have waiting at once.
pub const MAX_ASKS_PER_SESSION: usize = 4;

/// The worker session a process on the approvals socket belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asker {
    pub task_id: String,
    pub session_id: String,
}

/// Identifies the process on the other end of the approvals socket.
#[async_trait]
pub trait AskerLookup: Send + Sync {
    async fn asker(&self, uid: u32, pid: Option<i32>) -> Result<Asker>;
}

/// The live lookup: the peer's uid must be the daemon's, and its process
/// tree a worker session this node runs (`NUCLEUS_NODE_WORKER` = this node,
/// with its task and session).
pub struct ProcTreeAskers {
    pub node: String,
    /// The daemon's uid.
    pub uid: u32,
    /// Reads the process tree of a pid (tests: a fixed answer).
    pub origin_of: Arc<dyn Fn(i32) -> crate::proc_tree::Origin + Send + Sync>,
}

impl ProcTreeAskers {
    pub fn live(node: String) -> ProcTreeAskers {
        ProcTreeAskers { node, uid: super::signer::current_uid(), origin_of: Arc::new(crate::proc_tree::origin_of) }
    }
}

#[async_trait]
impl AskerLookup for ProcTreeAskers {
    async fn asker(&self, uid: u32, pid: Option<i32>) -> Result<Asker> {
        if uid != self.uid {
            bail!("uid {uid} is not the daemon's user");
        }
        let Some(pid) = pid.filter(|p| *p > 0) else { bail!("the asking process is unknown") };
        let f = self.origin_of.clone();
        let origin = tokio::task::spawn_blocking(move || f(pid)).await?;
        asker_of(&origin, &self.node)
    }
}

/// The worker session `origin` belongs to, if it is one this node runs.
pub fn asker_of(origin: &crate::proc_tree::Origin, node: &str) -> Result<Asker> {
    let crate::proc_tree::Origin::Nucleus(n) = origin else { bail!("the asking process is not in a worker session") };
    if n.node.as_deref() != Some(node) {
        bail!("the asking session is not a worker this node runs for a control plane");
    }
    let Some(task_id) = n.worker.clone().filter(|t| super::is_task_id(t)) else { bail!("the asking session names no task") };
    let Some(session_id) = n.session_id.clone().filter(|s| super::is_session_id(s)) else {
        bail!("the asking session's id is unknown")
    };
    Ok(Asker { task_id, session_id })
}

/// Removes an ask when its hook stops waiting.
struct SlotGuard<'a> {
    state: &'a NodeState,
    id: String,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.state.asks.lock().unwrap().remove(&self.id);
    }
}

/// How long a whois answer is reused.
const WHOIS_CACHE: Duration = Duration::from_secs(5);

/// What reconcile did with one session or window.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Reconciled {
    pub session_id: Option<String>,
    pub task_id: Option<String>,
    pub tmux_target: String,
    /// `adopted` or `ended`.
    pub action: &'static str,
    pub reason: String,
}

impl NodeState {
    pub fn new(
        cfg: NodesConfig,
        workspace_root: PathBuf,
        host: Arc<dyn SessionHost>,
        identity: Arc<dyn IdentityProvider>,
    ) -> Arc<Self> {
        let skew = cfg.clock_skew_secs;
        let state_dir = workspace_root.join("memory/node");
        let max_conn = cfg.max_connections.max(1);
        let max_runs = (cfg.max_sessions as usize).max(1);
        let node = cfg.name.clone();
        Arc::new(Self {
            cfg,
            workspace_root,
            host,
            identity,
            nonces: std::sync::Mutex::new(NonceCache::new(skew)),
            started_unix: chrono::Utc::now().timestamp(),
            started: Instant::now(),
            sessions: Mutex::new(HashMap::new()),
            spawning: std::sync::atomic::AtomicU32::new(0),
            ended: std::sync::Mutex::new(HashMap::new()),
            whois_cache: std::sync::Mutex::new(HashMap::new()),
            in_flight: Arc::new(tokio::sync::Semaphore::new(max_conn)),
            require_tailnet_peer: true,
            state_dir,
            archives: std::sync::Mutex::new(None),
            asks: std::sync::Mutex::new(HashMap::new()),
            askers: Arc::new(ProcTreeAskers::live(node)),
            approvals: crate::config::ApprovalsConfig::default(),
            clone_locks: std::sync::Mutex::new(HashMap::new()),
            repo_commands: Vec::new(),
            runs: std::sync::Mutex::new(HashMap::new()),
            run_slots: Arc::new(tokio::sync::Semaphore::new(max_runs)),
            clone_receiver: Arc::new(crate::swarm::receive::ProcessReceiver::default()),
            forward_runner: Arc::new(crate::swarm::forward::ProcessRunner {
                exe: std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("nucleus")),
            }),
        })
    }

    /// The clone route's receiver (tests: a fake).
    /// ADR-049 S4b: the runner of forwarded commands (tests give their own).
    pub fn with_forward_runner(self: Arc<Self>, r: Arc<dyn crate::swarm::forward::Runner>) -> Arc<Self> {
        let mut s = Arc::try_unwrap(self).ok().expect("with_forward_runner before the state is shared");
        s.forward_runner = r;
        Arc::new(s)
    }

    pub fn with_clone_receiver(self: Arc<Self>, r: Arc<dyn crate::swarm::receive::CloneReceiver>) -> Arc<Self> {
        let mut s = Arc::try_unwrap(self).ok().expect("with_clone_receiver before the state is shared");
        s.clone_receiver = r;
        Arc::new(s)
    }

    /// Resolve the workers' calls with the node's approval settings.
    pub fn with_approvals(self: Arc<Self>, cfg: crate::config::ApprovalsConfig) -> Arc<Self> {
        let mut s = Arc::try_unwrap(self).ok().expect("with_approvals before the state is shared");
        s.approvals = cfg;
        Arc::new(s)
    }

    /// Take the commands clones may run from these repositories (this
    /// node's own `[[work.repos]]`).
    pub fn with_repo_commands(self: Arc<Self>, repos: Vec<crate::config::WorkRepo>) -> Arc<Self> {
        let mut s = Arc::try_unwrap(self).ok().expect("with_repo_commands before the state is shared");
        s.repo_commands = repos;
        Arc::new(s)
    }

    /// Identify askers with `a` (tests: a fixed table).
    #[cfg(test)]
    pub(crate) fn with_askers(self: Arc<Self>, a: Arc<dyn AskerLookup>) -> Arc<Self> {
        let mut s = Arc::try_unwrap(self).ok().expect("with_askers before the state is shared");
        s.askers = a;
        Arc::new(s)
    }

    /// The working directories of the sessions this daemon runs (known
    /// ones only).
    pub(super) async fn session_workdirs(&self) -> Vec<PathBuf> {
        self.sessions.lock().await.values().filter_map(|e| e.workdir.clone()).collect()
    }

    /// Asks of session `sid` still waiting for an answer.
    fn pending_asks(&self, sid: &str) -> u32 {
        self.asks.lock().unwrap().values().filter(|a| a.session_id == sid && a.tx.is_some()).count() as u32
    }

    /// Drop the asks of a session that closed: their hooks are refused.
    fn drop_asks(&self, sid: &str) {
        self.asks.lock().unwrap().retain(|_, a| a.session_id != sid);
    }

    /// One ask of a worker session's hook: check that the session is one
    /// this daemon runs for that task, build the action's identity from the
    /// call itself (never from the asker, review H1), hold the ask until the
    /// session's owner answers or the hook's wait ends.
    pub async fn handle_ask(&self, asker: &Asker, req: HookAsk) -> RemoteAnswer {
        let not_ours = || {
            RemoteAnswer::refused(
                "Refused (ADR-040): this session is not one this node runs for a control plane; the action was not run.",
            )
        };
        let transcript = {
            let sessions = self.sessions.lock().await;
            match sessions.get(&asker.session_id).filter(|e| e.task_id == asker.task_id) {
                Some(e) => e.transcript.clone(),
                None => return not_ours(),
            }
        };
        let resolved = {
            let (cfg, node, sid) = (self.approvals.clone(), self.cfg.name.clone(), asker.session_id.clone());
            tokio::task::spawn_blocking(move || remote::resolve_on_node(&cfg, &node, &sid, Some(&transcript), req.ask)).await
        };
        let ask = match resolved {
            Ok(Ok(a)) => a,
            Ok(Err(why)) => {
                tracing::warn!(task = %asker.task_id, session = %asker.session_id, "node: an approval ask was not resolved");
                return RemoteAnswer::refused(why);
            }
            Err(_) => return RemoteAnswer::refused("Refused (ADR-040): the node daemon could not resolve the call; the action was not run."),
        };
        let Ok(id) = crate::approvals::random_hex(16) else {
            return RemoteAnswer::refused("Refused (ADR-040): no random source; the action was not run.");
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            // Inserted under the sessions lock (review L2): a close or an
            // orphan sweep removes the session first and then its asks, so
            // an ask is never left behind a closed session.
            let sessions = self.sessions.lock().await;
            if !sessions.get(&asker.session_id).is_some_and(|e| e.task_id == asker.task_id) {
                return not_ours();
            }
            let mut asks = self.asks.lock().unwrap();
            if asks.values().filter(|a| a.session_id == asker.session_id).count() >= MAX_ASKS_PER_SESSION {
                return RemoteAnswer::refused(
                    "Refused (ADR-040): too many approval requests of this session are waiting; the action was not run.",
                );
            }
            asks.insert(id.clone(), AskSlot { session_id: asker.session_id.clone(), ask, tx: Some(tx) });
            drop(asks);
            drop(sessions);
        }
        tracing::info!(task = %asker.task_id, session = %asker.session_id, ask = %id, "node: approval ask waits for the control plane");
        let _guard = SlotGuard { state: self, id };
        let wait = Duration::from_secs(req.wait_secs.max(1)).min(remote::MAX_WAIT);
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(a)) => a,
            _ => RemoteAnswer::refused(
                "This action needs the operator's approval (ADR-040). The control plane did not take this node's request \
                 in time, so the action was not run and no request is waiting. Report that this step needs the \
                 operator's approval.",
            ),
        }
    }

    /// Accept connections from any address (tests on 127.0.0.1 only).
    #[cfg(test)]
    pub(crate) fn allow_any_peer(self: Arc<Self>) -> Arc<Self> {
        let mut s = Arc::try_unwrap(self).ok().expect("allow_any_peer before the state is shared");
        s.require_tailnet_peer = false;
        Arc::new(s)
    }

    #[cfg(test)]
    pub(crate) async fn session_count(&self) -> u32 {
        self.sessions.lock().await.len() as u32
    }

    /// `(session id, task id, transcript)` of every live session.
    #[cfg(test)]
    pub(crate) async fn sessions_for_tests(&self) -> Vec<(String, String, PathBuf)> {
        self.sessions.lock().await.iter().map(|(k, e)| (k.clone(), e.task_id.clone(), e.transcript.clone())).collect()
    }

    /// Daemon sessions, starts in progress and this machine's own running
    /// tasks.
    async fn active(&self) -> u32 {
        let own = self.host.local_tasks().await;
        self.sessions.lock().await.len() as u32 + self.spawning.load(std::sync::atomic::Ordering::SeqCst) + own
    }

    fn archive_path(&self, id: &str) -> Option<PathBuf> {
        super::is_session_id(id).then(|| self.state_dir.join("closed-sessions").join(format!("{id}.json")))
    }

    fn archived_session(&self, id: &str) -> Result<Option<ClosedSession>> {
        let Some(path) = self.archive_path(id) else { return Ok(None) };
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn load_archive_index(&self) -> Result<ArchiveIndex> {
        let mut index = ArchiveIndex::default();
        let entries = match std::fs::read_dir(self.state_dir.join("closed-sessions")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(index),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".json")) else { continue };
            let Some(path) = self.archive_path(id) else { continue };
            let record = (|| -> Result<(ClosedSession, std::time::SystemTime)> {
                let written = std::fs::metadata(&path)?.modified()?;
                let archive = self.archived_session(id)?.context("closed session disappeared")?;
                anyhow::ensure!(archive.overview.session_id == id, "closed session has a different ID");
                Ok((archive, written))
            })();
            match record {
                Ok((archive, written)) => index.insert(&archive, written),
                Err(e) => tracing::warn!(session = id, error = %format!("{e:#}"), "node: unreadable closed session record retained"),
            }
        }
        Ok(index)
    }

    fn save_archive(&self, id: &str, archive: &ClosedSession) -> Result<()> {
        let path = self.archive_path(id).context("invalid closed session ID")?;
        let mut index = self.archives.lock().unwrap();
        write_private_json(&path, archive)?;
        std::fs::File::open(path.parent().context("the archive has no directory")?)?.sync_all()?;
        if let Some(index) = index.as_mut() {
            index.insert(archive, std::time::SystemTime::now());
        }
        Ok(())
    }

    fn archived_sessions(&self, after: Option<&str>, limit: usize) -> Result<Vec<super::SessionOverview>> {
        let mut index = self.archives.lock().unwrap();
        if index.is_none() {
            *index = Some(self.load_archive_index()?);
        }
        let index = index.as_mut().unwrap();
        let now = std::time::SystemTime::now();
        let expired: Vec<_> = index.expiry.iter()
            .take_while(|(written, _)| now.duration_since(*written).is_ok_and(|age| age >= CLOSED_SESSION_RETENTION))
            .cloned().collect();
        for (written, id) in expired {
            let result = std::fs::remove_file(self.archive_path(&id).expect("indexed session ID"));
            if let Err(error) = result {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(session = id, %error, "node: could not expire closed session");
                    continue;
                }
            }
            index.expiry.remove(&(written, id.clone()));
            index.dates.remove(&id);
            if let Some(record) = index.active.remove(&id) {
                tracing::warn!(session = id, task = record.task_id, "node: unconfirmed closed session expired after seven days");
            }
        }
        let lower = after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
        Ok(index.active.range::<str, _>((lower, std::ops::Bound::Unbounded))
            .take(limit).map(|(_, record)| record.clone()).collect())
    }

    fn records_path(&self) -> PathBuf {
        self.state_dir.join("sessions.json")
    }

    /// Write the record of every live session (atomically, mode 0600).
    async fn save_records(&self) {
        if let Err(error) = self.save_records_now().await {
            tracing::error!(error = %format!("{error:#}"), "node: writing the session records failed");
        }
    }

    async fn save_records_now(&self) -> Result<()> {
        let sessions = self.sessions.lock().await;
        let mut recs: Vec<SessionRecord> = sessions.iter().map(|(id, entry)| SessionRecord {
            session_id: id.clone(),
            task_id: entry.task_id.clone(),
            owner: entry.owner.clone(),
            tmux_target: entry.tmux_target.clone(),
            transcript_path: entry.transcript.clone(),
            ino: *entry.ino.lock().unwrap(),
            workdir: entry.workdir.clone(),
            submitted_offset: *entry.submitted_offset.lock().unwrap(),
            adoption: entry.adoption.clone(),
        }).collect();
        recs.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        // A workspace that no longer exists (a test's removed folder) is not
        // created again by a late write.
        if !self.state_dir.parent().and_then(Path::parent).is_some_and(Path::is_dir) {
            return Ok(());
        }
        write_private_json(&self.records_path(), &recs)?;
        std::fs::File::open(&self.state_dir)?.sync_all()?;
        Ok(())
    }

    fn load_records(&self) -> Vec<SessionRecord> {
        match std::fs::read(self.records_path()) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::error!(err = %e, "node: the session records are unreadable; every window is ended");
                Vec::new()
            }),
            Err(_) => Vec::new(),
        }
    }

    /// At start: adopt every recorded session that is still intact, end every
    /// other recorded session and every unrecorded worker window, and log
    /// each decision (review M2).
    pub async fn reconcile(&self) -> Vec<Reconciled> {
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for rec in self.load_records() {
            let valid = super::is_session_id(&rec.session_id)
                && super::is_task_id(&rec.task_id)
                && self.cfg.callers.iter().any(|c| c.name == rec.owner);
            let adopted = if valid { self.host.adopt(&rec).await } else { None };
            match adopted {
                Some(session) => {
                    keep.push(rec.tmux_target.clone());
                    self.sessions.lock().await.insert(
                        rec.session_id.clone(),
                        Arc::new(Entry {
                            owner: rec.owner.clone(),
                            task_id: rec.task_id.clone(),
                            tmux_target: rec.tmux_target.clone(),
                            transcript: rec.transcript_path.clone(),
                            ino: std::sync::Mutex::new(rec.ino),
                            session: Mutex::new(Some(session)),
                            last_seen: std::sync::Mutex::new(Instant::now()),
                            workdir: rec.workdir.clone(),
                            submitted_offset: std::sync::Mutex::new(rec.submitted_offset),
                            adoption: rec.adoption.clone(),
                        }),
                    );
                    out.push(Reconciled {
                        session_id: Some(rec.session_id),
                        task_id: Some(rec.task_id),
                        tmux_target: rec.tmux_target,
                        action: "adopted",
                        reason: "its window and transcript survived the daemon".into(),
                    });
                }
                None => {
                    if valid {
                        self.host.end(&rec).await;
                    }
                    self.ended.lock().unwrap().insert(rec.session_id.clone(), rec.owner.clone());
                    out.push(Reconciled {
                        session_id: Some(rec.session_id),
                        task_id: Some(rec.task_id),
                        tmux_target: rec.tmux_target,
                        action: "ended",
                        reason: if valid {
                            "its window or transcript is gone or not the recorded one".into()
                        } else {
                            "the record is not valid".into()
                        },
                    });
                }
            }
        }
        for target in self.host.end_strays(&keep).await {
            out.push(Reconciled {
                session_id: None,
                task_id: None,
                tmux_target: target,
                action: "ended",
                reason: "a worker window with no record".into(),
            });
        }
        self.save_records().await;
        if !out.is_empty() {
            use std::io::Write;
            let at = chrono::Utc::now().to_rfc3339();
            let log = self.state_dir.join("reconcile.jsonl");
            let written = std::fs::create_dir_all(&self.state_dir).and_then(|_| {
                let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&log)?;
                for r in &out {
                    writeln!(f, "{}", serde_json::json!({"at": at, "reconciled": r}))?;
                }
                Ok(())
            });
            if let Err(e) = written {
                tracing::error!(err = %e, "node: writing the reconcile log failed");
            }
            for r in &out {
                tracing::warn!(session = ?r.session_id, task = ?r.task_id, window = %r.tmux_target, action = r.action, reason = %r.reason, "node: reconciled at start");
            }
        }
        out
    }

    /// Close every session (daemon shutdown). A session that a request still
    /// holds has its window killed instead of waiting for the request.
    pub async fn close_all(&self) {
        let all: Vec<Arc<Entry>> = self.sessions.lock().await.drain().map(|(_, e)| e).collect();
        for e in all {
            match e.session.try_lock() {
                Ok(mut g) => {
                    if let Some(s) = g.take() {
                        s.close().await;
                    }
                }
                Err(_) => {
                    tracing::warn!(window = %e.tmux_target, "node: a request still holds a session at shutdown; killing its window");
                    let rec = SessionRecord {
                        session_id: String::new(),
                        task_id: e.task_id.clone(),
                        owner: e.owner.clone(),
                        tmux_target: e.tmux_target.clone(),
                        transcript_path: e.transcript.clone(),
                        ino: 0,
                        workdir: e.workdir.clone(),
                        submitted_offset: *e.submitted_offset.lock().unwrap(),
                        adoption: e.adoption.clone(),
                    };
                    self.host.end(&rec).await;
                }
            }
        }
        self.save_records().await;
    }

    /// Close sessions nobody read for `orphan_after_mins`.
    pub async fn reap_orphans(&self) -> usize {
        let limit = Duration::from_secs(self.cfg.orphan_after_mins.max(1) * 60);
        let stale: Vec<(String, Arc<Entry>)> = {
            let mut map = self.sessions.lock().await;
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, e)| e.last_seen.lock().unwrap().elapsed() > limit)
                .map(|(k, _)| k.clone())
                .collect();
            ids.into_iter().filter_map(|k| map.remove(&k).map(|e| (k, e))).collect()
        };
        for (id, e) in &stale {
            tracing::warn!(session = %id, owner = %e.owner, "node: closing a session no caller read");
            self.drop_asks(id);
            if let Some(s) = e.session.lock().await.take() {
                s.close().await;
            }
        }
        if !stale.is_empty() {
            self.save_records().await;
        }
        stale.len()
    }
}

// ── authentication ──────────────────────────────────────────────────────

/// The authenticated caller's name, for the handlers.
#[derive(Clone, Debug)]
pub struct CallerName(pub String);

fn header<'a>(h: &'a HeaderMap, name: &'static str) -> std::result::Result<&'a str, Refusal> {
    h.get(name).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).ok_or(Refusal::MissingHeader(name))
}

/// Before the body is read: the connection comes from the tailnet, names a
/// configured caller, and is that caller's machine (full tailnet identity:
/// MagicDNS name, login or tag, stable id when configured). Returns the
/// caller's entry.
pub async fn pre_authenticate<'a>(
    state: &'a NodeState,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> std::result::Result<&'a crate::config::NodeCaller, Refusal> {
    if state.require_tailnet_peer && !super::identity::is_tailnet_ip(peer.ip()) {
        return Err(Refusal::NotFromTailnet);
    }
    let caller = header(headers, sign::HEADER_CALLER)?;
    let entry = state.cfg.callers.iter().find(|c| c.name == caller).ok_or(Refusal::UnknownCaller)?;
    let who = match whois_cached(state, peer).await {
        Ok(Some(w)) => w,
        Ok(None) => return Err(Refusal::NotFromTailnet),
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "node: tailnet identity lookup failed");
            return Err(Refusal::NotFromTailnet);
        }
    };
    if !who.matches(&entry.expected()) {
        return Err(Refusal::WrongPeer);
    }
    check_instance(state.cfg.test_instance, headers)?;
    Ok(entry)
}

/// ADR-049 §6 step 2: the caller's statement ([`sign::HEADER_INSTANCE`];
/// none from a live instance or an older build) must equal this daemon's
/// mode. A test daemon refuses a live control plane and a live daemon a
/// test one, on every route.
pub fn check_instance(own_test: bool, headers: &HeaderMap) -> std::result::Result<(), Refusal> {
    let value = match headers.get(sign::HEADER_INSTANCE) {
        None => None,
        Some(v) => Some(v.to_str().map_err(|_| Refusal::InstanceMismatch)?),
    };
    match sign::caller_is_test(value) {
        Some(t) if t == own_test => Ok(()),
        _ => Err(Refusal::InstanceMismatch),
    }
}

async fn whois_cached(state: &NodeState, peer: SocketAddr) -> Result<Option<super::identity::PeerIdentity>> {
    let ip = peer.ip();
    if let Some((at, who)) = state.whois_cache.lock().unwrap().get(&ip) {
        if at.elapsed() < WHOIS_CACHE {
            return Ok(who.clone());
        }
    }
    let who = state.identity.whois(peer).await?;
    let mut cache = state.whois_cache.lock().unwrap();
    cache.retain(|_, (at, _)| at.elapsed() < WHOIS_CACHE);
    cache.insert(ip, (Instant::now(), who.clone()));
    Ok(who)
}

/// Check one request: tailnet peer, caller entry, signature, freshness.
pub async fn authenticate(
    state: &NodeState,
    peer: SocketAddr,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<String, Refusal> {
    let entry = pre_authenticate(state, peer, headers).await?;
    check_signature(state, entry, method, path, headers, body)
}

fn check_signature(
    state: &NodeState,
    entry: &crate::config::NodeCaller,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<String, Refusal> {
    let ts: i64 = header(headers, sign::HEADER_TIMESTAMP)?
        .parse()
        .map_err(|_| Refusal::MissingHeader(sign::HEADER_TIMESTAMP))?;
    let nonce = header(headers, sign::HEADER_NONCE)?;
    let signature = header(headers, sign::HEADER_SIGNATURE)?;
    let now = chrono::Utc::now().timestamp();
    let mut nonces = state.nonces.lock().unwrap();
    sign::check(
        state.cfg.test_instance,
        &entry.public_key,
        &state.cfg.name,
        &entry.name,
        method.as_str(),
        path,
        ts,
        nonce,
        body,
        signature,
        now,
        state.started_unix,
        state.cfg.clock_skew_secs,
        &mut nonces,
    )?;
    Ok(entry.name.clone())
}

async fn auth_layer(
    State(state): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let Ok(_permit) = state.in_flight.clone().try_acquire_owned() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "busy");
    };
    let (mut parts, body) = req.into_parts();
    let path = parts.uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let refuse = |r: Refusal| {
        tracing::warn!(peer = %peer, reason = ?r, path = %path, "node: request refused");
        err(StatusCode::UNAUTHORIZED, "refused")
    };
    // Identity first: nothing of a stranger's body is read.
    let entry = match pre_authenticate(&state, peer, &parts.headers).await {
        Ok(e) => e,
        Err(r) => return refuse(r),
    };
    let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    match check_signature(&state, entry, &parts.method, &path, &parts.headers, &bytes) {
        Ok(caller) => {
            // Package S3, reason (b): sessions and clones only for the node
            // this node's stored answer names as primary.
            if placement_route(&path) {
                if let Err(r) = crate::swarm::gate::accepts_placement(&state.workspace_root, &caller) {
                    tracing::warn!(peer = %peer, caller, reason = %r.text(), path = %path, "node: placement refused (not the primary)");
                    return err(StatusCode::CONFLICT, format!("not the primary this node's answer names: {}", r.text()));
                }
            }
            parts.extensions.insert(CallerName(caller));
            next.run(Request::from_parts(parts, axum::body::Body::from(bytes))).await
        }
        Err(r) => refuse(r),
    }
}

/// The routes that place work on this node (package S3): every session and
/// clone route; not the capabilities, the health or the promise route.
pub fn placement_route(path: &str) -> bool {
    path.starts_with("/v1/sessions") || path.starts_with("/v1/clones")
}

// ── handlers ────────────────────────────────────────────────────────────

/// ADR-049 S5: the data clone's byte stream. The request (authenticated and
/// signed like every route) names a shared database and the sender's term;
/// the receiver's checks run before the connection is taken over; then the
/// route answers 101 and carries the bytes between the connection and the
/// receiver process (`nucleus swarm receive`) until both close or the
/// receiver's time limit ends.
async fn swarm_clone(State(state): State<Arc<NodeState>>, axum::Extension(CallerName(caller)): axum::Extension<CallerName>, mut req: Request) -> Response {
    use crate::swarm::receive::{pump, CloneRequest, UPGRADE_PROTOCOL};
    let wants_upgrade = req.headers().get(axum::http::header::UPGRADE).and_then(|v| v.to_str().ok()) == Some(UPGRADE_PROTOCOL);
    if !wants_upgrade {
        return err(StatusCode::BAD_REQUEST, format!("the clone route needs `Upgrade: {UPGRADE_PROTOCOL}`"));
    }
    let on_upgrade = hyper::upgrade::on(&mut req);
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), 4096).await else {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
    };
    let Ok(r) = serde_json::from_slice::<CloneRequest>(&bytes) else {
        return err(StatusCode::BAD_REQUEST, "not a clone request");
    };
    let ws = state.workspace_root.clone();
    let db = match state.clone_receiver.check(&ws, &r.db, &caller, r.term) {
        Ok(db) => db,
        Err(why) => {
            tracing::warn!(caller = %caller, db = %r.db, why = %why, "node: clone refused");
            return err(StatusCode::FORBIDDEN, why);
        }
    };
    let mut child = match state.clone_receiver.start(&ws, db, &caller, r.term, &r.sha256, &r.nonce) {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let limit = state.clone_receiver.limit(&ws);
    tokio::spawn(async move {
        let up = match on_upgrade.await {
            Ok(u) => u,
            Err(_) => {
                let _ = child.kill().await;
                return;
            }
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill().await;
            return;
        };
        let io = hyper_util::rt::TokioIo::new(up);
        let _ = tokio::time::timeout(limit, pump(io, stdout, stdin)).await;
        if tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    });
    axum::response::Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(axum::http::header::CONNECTION, "upgrade")
        .header(axum::http::header::UPGRADE, UPGRADE_PROTOCOL)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "response"))
}

/// ADR-049 fix round of S10, H4: this node's signed take-over hashes for
/// the calling node of the list.
async fn swarm_take_over(State(state): State<Arc<NodeState>>, axum::Extension(CallerName(caller)): axum::Extension<CallerName>) -> Response {
    match crate::swarm::changes::take_over_answer(&state.workspace_root, &caller) {
        Ok(signed) => Json(serde_json::json!({ "signed": signed })).into_response(),
        Err((code, why)) => err(StatusCode::from_u16(code).unwrap_or(StatusCode::FORBIDDEN), why),
    }
}

async fn swarm_return_complete(
    State(state): State<Arc<NodeState>>,
    axum::Extension(CallerName(caller)): axum::Extension<CallerName>,
    Json(request): Json<crate::swarm::changes::CompletionRequest>,
) -> Response {
    use crate::swarm::changes::{self, CompletionRequest};
    let result = match request {
        CompletionRequest::Complete(completion) => changes::serve_completion(&state.workspace_root, &caller, completion).await,
        CompletionRequest::Discard(discard) => changes::serve_discard(&state.workspace_root, &caller, discard).await,
    };
    match result {
        Ok(signed) => Json(serde_json::json!({ "signed": signed })).into_response(),
        Err((code, why)) => err(StatusCode::from_u16(code).unwrap_or(StatusCode::FORBIDDEN), why),
    }
}

/// ADR-049 S10: one change record of a returning node, applied here by the
/// owning module when this node holds a permit; the signed answer.
async fn swarm_changes(
    State(state): State<Arc<NodeState>>,
    axum::Extension(CallerName(caller)): axum::Extension<CallerName>,
    body: axum::body::Bytes,
) -> Response {
    let Ok(rec) = serde_json::from_slice::<crate::swarm::changes::ChangeRecord>(&body) else {
        return err(StatusCode::BAD_REQUEST, "not a change record");
    };
    let id = rec.id.clone();
    match crate::swarm::changes::serve(&state.workspace_root, &caller, rec).await {
        Ok(signed) => Json(serde_json::json!({ "signed": signed })).into_response(),
        Err((code, why)) => {
            tracing::info!(caller = %caller, record = %id, why = %why, "node: change record refused");
            err(StatusCode::from_u16(code).unwrap_or(StatusCode::FORBIDDEN), why)
        }
    }
}

/// ADR-049 S5, fix round of S4b F2: the signed result of the caller's last
/// transfer of a database with a content hash (null when none is recorded).
async fn swarm_clone_receipt(
    State(state): State<Arc<NodeState>>,
    axum::Extension(CallerName(caller)): axum::Extension<CallerName>,
    body: axum::body::Bytes,
) -> Response {
    use crate::swarm::receive::{valid_nonce, valid_sha256, ReceiptRequest};
    let Ok(r) = serde_json::from_slice::<ReceiptRequest>(&body) else {
        return err(StatusCode::BAD_REQUEST, "not a receipt request");
    };
    if crate::swarm::shared::shared_name(&r.db).is_none() || !valid_sha256(&r.sha256) || !valid_nonce(&r.nonce) {
        return err(StatusCode::BAD_REQUEST, "not a shared database, a content hash and a nonce");
    }
    match crate::swarm::store::receipt(&state.workspace_root, &caller, &r.db, &r.sha256, &r.nonce).await {
        Ok(Some(text)) => match serde_json::from_str::<crate::swarm::wire::Signed>(&text) {
            Ok(s) => Json(serde_json::json!({ "signed": s })).into_response(),
            Err(e) => internal(e.into()),
        },
        Ok(None) => Json(serde_json::json!({ "signed": null })).into_response(),
        Err(e) => internal(e),
    }
}

/// ADR-049 S4b: a worker's command, run here when this node is the primary
/// (S4's rule and a permit), once per request id (`swarm::forward::serve`).
/// The sender is the authenticated caller.
async fn swarm_forward(
    State(state): State<Arc<NodeState>>,
    axum::Extension(CallerName(caller)): axum::Extension<CallerName>,
    body: axum::body::Bytes,
) -> Response {
    use crate::swarm::forward::{serve, Request, Served};
    let Ok(r) = serde_json::from_slice::<Request>(&body) else {
        return err(StatusCode::BAD_REQUEST, "not a forwarded command");
    };
    let (id, command) = (r.id.clone(), r.command);
    let served = serve(&state.workspace_root, &caller, r, state.forward_runner.clone()).await;
    tracing::info!(caller = %caller, id = %id, command = ?command, status = served.status_text().0, "node: forwarded command");
    match served {
        Served::Ok(a) => Json(a).into_response(),
        other => {
            let (code, text) = other.status_text();
            err(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), text)
        }
    }
}

pub(super) fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(ErrorBody { error: msg.into() })).into_response()
}

fn internal(e: anyhow::Error) -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

/// The directory a remote task's session runs in: the node's workspace root,
/// or an existing directory inside one of `roots`. Symlinks are resolved
/// before the check.
pub fn resolve_workdir(requested: Option<&str>, roots: &[PathBuf], workspace_root: &Path) -> Result<PathBuf> {
    let Some(req) = requested else {
        return Ok(workspace_root.to_path_buf());
    };
    let p = Path::new(req);
    if !p.is_absolute() {
        bail!("the working directory must be an absolute path");
    }
    let real = p.canonicalize().with_context(|| format!("the working directory {req} does not exist on this node"))?;
    if !real.is_dir() {
        bail!("the working directory {req} is not a directory");
    }
    let inside = roots.iter().filter_map(|r| r.canonicalize().ok()).any(|r| real.starts_with(&r));
    if !inside {
        bail!("the working directory {req} is outside this node's [nodes] workdir_roots");
    }
    Ok(real)
}

async fn capabilities(State(state): State<Arc<NodeState>>) -> Response {
    let active = state.active().await;
    let cfg = state.cfg.clone();
    // The repositories this node can build an item of: its own
    // `[[work.repos]]` with a build command, by the command's digest (P8).
    let builds: std::collections::BTreeMap<String, String> = state
        .repo_commands
        .iter()
        .filter_map(|r| r.build_check_command().map(|c| (r.repo.clone(), super::command_digest(c))))
        .collect();
    let runners = state.host.runners().await;
    match tokio::task::spawn_blocking(move || super::capabilities::detect(&cfg, active)).await {
        Ok(mut c) => {
            c.work_builds = builds;
            c.runners = runners;
            Json(c).into_response()
        }
        Err(e) => internal(e.into()),
    }
}

async fn health(State(state): State<Arc<NodeState>>) -> Response {
    let active = state.active().await;
    let mut h = super::capabilities::health(&state.cfg, active, state.started.elapsed().as_secs());
    // Review L6: a daemon whose installed binary was replaced runs the old
    // build while its children start the new one: restart needed.
    if let Some(why) = crate::swarm::receive::replaced_binary() {
        h.ok = false;
        h.problems.push(why);
    }
    if state.cfg.allow_writable_install {
        let problems = writable_install_problems(&install_paths());
        if !problems.is_empty() {
            h.ok = false;
            h.problems.extend(problems);
        }
    }
    Json(h).into_response()
}

/// The daemon's binary, its directory, and its configuration (`nucleus.toml`
/// and `.env` in the working directory, and that directory).
pub fn install_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            v.push(d.to_path_buf());
        }
        v.push(exe);
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("nucleus.toml"));
        v.push(cwd.join(".env"));
        v.push(cwd);
    }
    v
}

/// Which of `paths` this process could change (review L6): a remote worker
/// runs as the same user, so a writable binary or configuration would let it
/// change the daemon that serves every later task. A missing file counts as
/// writable when its directory is.
pub fn writable_install_problems(paths: &[PathBuf]) -> Vec<String> {
    use std::os::unix::ffi::OsStrExt;
    let writable = |p: &Path| -> bool {
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return true };
        // SAFETY: c is a valid NUL-terminated path.
        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
    };
    let mut out = Vec::new();
    for p in paths {
        let w = if p.exists() { writable(p) } else { p.parent().is_some_and(writable) };
        if w {
            out.push(format!("{} is writable by the daemon's user", p.display()));
        }
    }
    out
}

/// Releases a reserved start slot when dropped.
struct Reserved<'a>(&'a std::sync::atomic::AtomicU32);
impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn spawn_session(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    Json(super::SessionStart { worker: req, adoption }): Json<super::SessionStart>,
) -> Response {
    if !super::is_task_id(&req.task_id) {
        return err(StatusCode::BAD_REQUEST, "task_id must be a full task id");
    }
    let adoption = adoption.filter(|task| {
        task.kind.len() <= 512 && task.title.len() <= 1024 && task.origin.len() <= 32
            && task.origin_ref.as_ref().is_none_or(|value| value.len() <= 512)
            && task.requested_by.len() <= 32 && task.profile == req.profile && task.created_at.len() <= 64
    });
    let Some(profile) = crate::tasks::WorkerProfile::parse(&req.profile) else {
        return err(StatusCode::BAD_REQUEST, format!("unknown worker profile {:?}", req.profile));
    };
    // The worker posture must be the control plane's (review L5): a node
    // with a looser [claude] posture would give remote workers more than
    // local ones.
    let mine = state.host.posture(profile);
    if req.posture != mine {
        tracing::warn!(caller = %caller, "node: refused a start whose worker posture differs from this node's");
        return err(
            StatusCode::CONFLICT,
            "this node's worker posture differs from the caller's ([claude] permission_mode / disallowed_tools); align the configurations",
        );
    }
    // A folder in a clone root must be exactly a prepared clone of this
    // caller (its lock is held until the session is recorded); any other
    // folder must be inside a session root (`[nodes] workdir_roots`).
    let (workdir, _clone_guard) = match req.workdir.as_deref().map(Path::new) {
        Some(p) => match super::clones::session_folder(&state, &caller, p).await {
            Some(Ok((w, g))) => (w, Some(g)),
            Some(Err(e)) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
            None => match resolve_workdir(req.workdir.as_deref(), &state.cfg.workdir_root_paths(), &state.workspace_root) {
                Ok(w) => (w, None),
                Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
            },
        },
        None => (state.workspace_root.clone(), None),
    };
    // Reserve a slot under the sessions lock, so two starts cannot both
    // take the last one.
    // The recorded choice (ADR-049 C3): a runner this node starts with a
    // pinned binary, a bounded model id; refused otherwise, not started.
    if let Err(why) = check_choice(&req, &state.host.runners().await) {
        tracing::warn!(caller = %caller, "node: refused a start whose recorded choice this node cannot start");
        return err(StatusCode::CONFLICT, why);
    }
    let own = state.host.local_tasks().await;
    let _slot = {
        let map = state.sessions.lock().await;
        let used = map.len() as u32 + state.spawning.load(std::sync::atomic::Ordering::SeqCst) + own;
        if used >= state.cfg.max_sessions {
            return err(StatusCode::SERVICE_UNAVAILABLE, format!("node is full ({used} sessions)"));
        }
        state.spawning.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Reserved(&state.spawning)
    };
    let session = match state.host.spawn_worker(&req, &workdir).await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let out = Spawned {
        session_id: session.session_id().to_string(),
        tmux_target: session.tmux_target().to_string(),
        transcript_path: session.transcript_path().to_string_lossy().into_owned(),
    };
    let transcript = session.transcript_path().to_path_buf();
    let ino = file_ino(&transcript).await.unwrap_or(0);
    tracing::info!(session = %out.session_id, task = %req.task_id, caller = %caller, "node: worker session started");
    state.sessions.lock().await.insert(
        out.session_id.clone(),
        Arc::new(Entry {
            owner: caller,
            task_id: req.task_id.clone(),
            tmux_target: out.tmux_target.clone(),
            session: Mutex::new(Some(session)),
            transcript,
            ino: std::sync::Mutex::new(ino),
            last_seen: std::sync::Mutex::new(Instant::now()),
            workdir: Some(workdir.clone()),
            submitted_offset: std::sync::Mutex::new(None),
            adoption,
        }),
    );
    state.save_records().await;
    Json(out).into_response()
}

/// A different controller may drive an existing session after its node
/// has observed an answer naming that controller in the current term.
pub(super) fn adoption_caller(state: &NodeState, caller: &str) -> bool {
    use crate::swarm::{gate, role};
    let Ok(local) = role::Local::load(&state.workspace_root) else { return false };
    if !local.cfg.enabled || gate::accepts_placement(&state.workspace_root, caller).is_err() {
        return false;
    }
    role::load(&state.workspace_root).ok().flatten().and_then(|stored| {
        let answer = role::verified(&local, &stored).ok()?;
        (answer.term == stored.highest_term && answer.primary.as_deref() == Some(caller))
            .then(|| answer.nodes.iter().any(|node| node.name == caller))
    }).unwrap_or(false)
}

#[derive(serde::Deserialize)]
struct SessionPage {
    after: Option<String>,
}

async fn list_sessions(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    Query(page): Query<SessionPage>,
) -> Response {
    if !adoption_caller(&state, &caller) {
        return err(StatusCode::NOT_FOUND, "no session inventory for this caller");
    }
    let entries: Vec<_> = state.sessions.lock().await.iter()
        .map(|(id, entry)| (id.clone(), entry.clone())).collect();
    let mut sessions = Vec::with_capacity(entries.len());
    for (id, entry) in entries {
        let alive = match entry.session.try_lock() {
            Err(_) => true,
            Ok(g) => match g.as_ref() {
                Some(session) => session.is_alive().await,
                None => false,
            },
        };
        sessions.push(super::SessionOverview {
            session_id: id,
            task_id: entry.task_id.clone(),
            tmux_target: entry.tmux_target.clone(),
            alive,
            submitted_offset: *entry.submitted_offset.lock().unwrap(),
            task: entry.adoption.clone(),
        });
    }
    const PAGE: usize = 64;
    match state.archived_sessions(page.after.as_deref(), PAGE + 1) {
        Ok(archives) => sessions.extend(archives),
        Err(e) => return internal(e),
    }
    sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    sessions.dedup_by(|a, b| a.session_id == b.session_id);
    if !adoption_caller(&state, &caller) {
        return err(StatusCode::CONFLICT, "the primary changed while reading the session inventory");
    }
    match crate::tasks::owned_results(&state.workspace_root) {
        Ok(records) => {
            let mut owned: Vec<_> = records.into_iter().map(|record| super::OwnedTaskSummary {
                terminal: record.task.status().is_terminal(), id: record.task.id,
            }).collect();
            let after = page.after.as_deref();
            let follows = |id: &str| after.is_none_or(|bound| id > bound);
            sessions.retain(|session| follows(&session.session_id));
            owned.retain(|record| follows(&record.id));
            let after = {
                let mut ids: Vec<_> = sessions.iter().map(|session| session.session_id.as_str())
                    .chain(owned.iter().map(|record| record.id.as_str())).collect();
                ids.sort_unstable();
                (ids.len() > PAGE).then(|| ids[PAGE - 1].to_string())
            };
            if let Some(bound) = &after {
                sessions.retain(|session| &session.session_id <= bound);
                owned.retain(|record| &record.id <= bound);
            }
            Json(super::SessionInventory { sessions, owned, after }).into_response()
        }
        Err(e) => internal(e),
    }
}

async fn session_delivery(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    if !adoption_caller(&state, &caller) {
        return err(StatusCode::FORBIDDEN, "no session delivery receipt for this caller");
    }
    match state.archived_session(&id) {
        Ok(Some(archive)) if archive.delivery.is_some() => Json(archive.delivery.unwrap()).into_response(),
        Ok(_) => err(StatusCode::NOT_FOUND, "no recorded delivery"),
        Err(error) => internal(error),
    }
}

async fn owned_result(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    if !adoption_caller(&state, &caller) || !super::is_task_id(&id) {
        return err(StatusCode::NOT_FOUND, "no owned task result");
    }
    match crate::tasks::owned_result(&state.workspace_root, &id) {
        Ok(Some(record)) => Json(record).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no owned task result"),
        Err(e) => internal(e),
    }
}

async fn receipt_owned_result(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(receipt): Json<super::ResultReceipt>,
) -> Response {
    if !adoption_caller(&state, &caller) || !super::is_task_id(&id) {
        return err(StatusCode::NOT_FOUND, "no owned task result");
    }
    match crate::tasks::ack_owned_result(&state.workspace_root, &id, &receipt.sha256) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::CONFLICT, "the owned task result differs from the receipt"),
        Err(e) => internal(e),
    }
}

/// The caller's session or one that the current primary can drive.
async fn entry_for(state: &NodeState, caller: &str, id: &str, existing: bool) -> std::result::Result<Arc<Entry>, Response> {
    let not_found = || err(StatusCode::NOT_FOUND, "no such session");
    if !super::is_session_id(id) {
        return Err(not_found());
    }
    let e = state.sessions.lock().await.get(id).cloned().ok_or_else(not_found)?;
    if e.owner != caller && !(existing && adoption_caller(state, caller)) {
        return Err(not_found());
    }
    *e.last_seen.lock().unwrap() = Instant::now();
    Ok(e)
}

async fn attach_session(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    if !adoption_caller(&state, &caller) {
        return err(StatusCode::NOT_FOUND, "there is no adoptable session");
    }
    let session = state.sessions.lock().await.get(&id).cloned();
    let (task, workdir) = if let Some(entry) = session {
        *entry.last_seen.lock().unwrap() = Instant::now();
        (entry.task_id.clone(), entry.workdir.clone())
    } else {
        match state.archived_session(&id) {
            Ok(Some(archive)) => (archive.overview.task_id, archive.workdir),
            Ok(None) => return err(StatusCode::NOT_FOUND, "there is no adoptable session"),
            Err(e) => return internal(e),
        }
    };
    if let Some(workdir) = workdir {
        if let Err(e) = super::clones::adopt_session_clone(&state, &caller, &task, &workdir).await {
            return internal(e);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn submit(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(req): Json<TypeText>,
) -> Response {
    let e = match entry_for(&state, &caller, &id, false).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let mut guard = e.session.lock().await;
    let Some(s) = guard.as_mut() else { return err(StatusCode::NOT_FOUND, "no such session") };
    match s.submit(&req.text).await {
        Ok(offset) => {
            // The transcript exists once the session took a prompt.
            let learned = {
                let mut ino = e.ino.lock().unwrap();
                let was = *ino;
                if *ino == 0 {
                    *ino = std::fs::metadata(&e.transcript).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).unwrap_or(0);
                }
                was == 0 && *ino != 0
            };
            drop(guard);
            let swarm = crate::swarm::role::Local::load(&state.workspace_root).is_ok_and(|l| l.cfg.enabled);
            if swarm {
                *e.submitted_offset.lock().unwrap() = Some(offset);
                if let Err(error) = state.save_records_now().await {
                    tracing::error!(session = %id, error = %format!("{error:#}"), "node: the brief ran but its recovery offset could not be stored");
                    return err(StatusCode::CONFLICT, "the brief may have started, and its recovery offset could not be stored");
                }
            } else if learned {
                state.save_records().await;
            }
            Json(Submitted { offset }).into_response()
        }
        Err(x) => internal(x),
    }
}

async fn ask(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(req): Json<AskRequest>,
) -> Response {
    let e = match entry_for(&state, &caller, &id, false).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let mut guard = e.session.lock().await;
    let Some(s) = guard.as_mut() else { return err(StatusCode::NOT_FOUND, "no such session") };
    let wait = Duration::from_secs(req.max_wait_secs.clamp(1, MAX_ASK_SECS));
    let r = s.ask(&req.text, wait).await;
    *e.last_seen.lock().unwrap() = Instant::now();
    match r {
        Ok(reply) => Json(Asked { reply }).into_response(),
        Err(x) => internal(x),
    }
}

/// The state of a windowless run (ADR-049 C3).
async fn run_result(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    if adoption_caller(&state, &caller) {
        match state.archived_session(&id) {
            Ok(Some(closed)) => return match closed.result {
                Some(result) => Json(result).into_response(),
                None => err(StatusCode::NOT_FOUND, "the closed session has no windowless result"),
            },
            Ok(None) => {}
            Err(e) => return internal(e),
        }
    }
    let e = match entry_for(&state, &caller, &id, true).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let mut guard = e.session.lock().await;
    let Some(s) = guard.as_mut() else { return err(StatusCode::NOT_FOUND, "no such session") };
    *e.last_seen.lock().unwrap() = Instant::now();
    match s.result().await {
        Some(r) => Json(r).into_response(),
        None => err(StatusCode::BAD_REQUEST, "this session has a window; read its transcript"),
    }
}

#[derive(serde::Deserialize)]
struct OffsetQuery {
    #[serde(default)]
    offset: u64,
}

async fn transcript(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Query(q): Query<OffsetQuery>,
) -> Response {
    if adoption_caller(&state, &caller) {
        match state.archived_session(&id) {
            Ok(Some(closed)) => return match read_chunk(&closed.transcript, q.offset, closed.ino, MAX_CHUNK_BYTES).await {
                Ok(mut chunk) => {
                    chunk.alive = false;
                    Json(chunk).into_response()
                }
                Err(e) => internal(e),
            },
            Ok(None) => {}
            Err(e) => return internal(e),
        }
    }
    // A session ended at the daemon's start: its worker learns it at once.
    if state.ended.lock().unwrap().get(&id).is_some_and(|o| *o == caller) {
        return Json(TranscriptChunk { chunk: String::new(), end: q.offset, replaced: false, alive: false, pending_asks: 0 })
            .into_response();
    }
    let e = match entry_for(&state, &caller, &id, true).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let alive = match e.session.try_lock() {
        // An ask in progress holds the session: it is alive.
        Err(_) => true,
        Ok(g) => match g.as_ref() {
            Some(s) => s.is_alive().await,
            None => false,
        },
    };
    let ino = *e.ino.lock().unwrap();
    match read_chunk(&e.transcript, q.offset, ino, MAX_CHUNK_BYTES).await {
        Ok(mut c) => {
            c.alive = alive;
            c.pending_asks = state.pending_asks(&id);
            Json(c).into_response()
        }
        Err(x) => internal(x),
    }
}

async fn close(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let receipt = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<super::SessionResultRecorded>(&body) {
            Ok(receipt) if super::is_task_id(&receipt.task_id) && adoption_caller(&state, &caller)
                && crate::tasks::TaskStatus::parse(&receipt.status).is_some_and(|status| status.is_terminal()) => Some(super::SessionDelivery {
                    session_id: id.clone(), task_id: receipt.task_id, status: receipt.status, recorded_at: crate::timestamp::now(), result: receipt.result,
                }),
            _ => return err(StatusCode::FORBIDDEN, "a session delivery receipt requires the serving primary and a task ID"),
        }
    };
    {
        let mut ended = state.ended.lock().unwrap();
        if receipt.is_none() && ended.get(&id).is_some_and(|o| *o == caller) {
            ended.remove(&id);
            return StatusCode::NO_CONTENT.into_response();
        }
    }
    let entry = match entry_for(&state, &caller, &id, true).await {
        Ok(entry) => entry,
        Err(error) if adoption_caller(&state, &caller) => {
            return match state.archived_session(&id) {
                Ok(Some(mut archive)) => {
                    if let Some(receipt) = &receipt {
                        if receipt.task_id != archive.overview.task_id {
                            return err(StatusCode::CONFLICT, "the receipt names another archived task");
                        }
                        if archive.delivery.is_none() {
                            archive.delivery = Some(receipt.clone());
                            if let Err(error) = state.save_archive(&id, &archive) {
                                return internal(error);
                            }
                        }
                    }
                    StatusCode::NO_CONTENT.into_response()
                }
                Ok(None) => error,
                Err(e) => internal(e),
            };
        }
        Err(error) => return error,
    };
    if receipt.as_ref().is_some_and(|receipt| receipt.task_id != entry.task_id) {
        return err(StatusCode::CONFLICT, "the receipt names another task");
    }
    let mut current = entry.session.lock().await;
    if receipt.is_some() && !adoption_caller(&state, &caller) {
        return err(StatusCode::CONFLICT, "the primary changed while recording delivery");
    }
    if current.is_none() && receipt.is_some() {
        match state.archived_session(&id) {
            Ok(Some(mut archive)) if archive.delivery.is_none() => {
                archive.delivery = receipt.clone();
                if let Err(error) = state.save_archive(&id, &archive) {
                    return internal(error);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => return err(StatusCode::NOT_FOUND, "the closed session record is absent"),
            Err(error) => return internal(error),
        }
    }
    if let Some(session) = current.as_mut() {
        if crate::swarm::role::Local::load(&state.workspace_root).is_ok_and(|l| l.cfg.enabled) {
            let submitted_offset = *entry.submitted_offset.lock().unwrap();
            let ino = *entry.ino.lock().unwrap();
            let result = session.result().await.map(|result| {
                if result.state != "running" { return result; }
                super::RunResult { state: "failed".into(), text: Some("the node closed the session before it returned a result".into()) }
            });
            if receipt.is_some() && !adoption_caller(&state, &caller) {
                return err(StatusCode::CONFLICT, "the primary changed while recording delivery");
            }
            let archive = ClosedSession {
                overview: super::SessionOverview {
                    session_id: id.clone(), task_id: entry.task_id.clone(), tmux_target: entry.tmux_target.clone(),
                    alive: false, submitted_offset, task: entry.adoption.clone(),
                },
                transcript: entry.transcript.clone(), ino, result, workdir: entry.workdir.clone(), delivery: receipt,
            };
            if let Err(error) = state.save_archive(&id, &archive) {
                return internal(error);
            }
        }
    }
    if let Some(session) = current.take() {
        state.sessions.lock().await.remove(&id);
        state.drop_asks(&id);
        session.close().await;
        tracing::info!(session = %id, caller = %caller, "node: session closed");
        state.save_records().await;
    }
    StatusCode::NO_CONTENT.into_response()
}

/// The approval asks of the caller's session that wait for an answer.
async fn list_asks(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(r) = entry_for(&state, &caller, &id, true).await {
        return r;
    }
    let mut out: Vec<ListedAsk> = state
        .asks
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, a)| a.session_id == id && a.tx.is_some())
        .map(|(k, a)| ListedAsk { id: k.clone(), ask: a.ask.clone() })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Json(out).into_response()
}

/// The control plane's answer to one ask of the caller's session, bound to
/// the ask's action hash (and manifest hash).
async fn answer_ask(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath((id, ask_id)): AxPath<(String, String)>,
    Json(ans): Json<RemoteAnswer>,
) -> Response {
    if let Err(r) = entry_for(&state, &caller, &id, true).await {
        return r;
    }
    if !matches!(ans.outcome.as_str(), "granted" | "pending" | "refused") {
        return err(StatusCode::BAD_REQUEST, "unknown outcome");
    }
    if ans.message.len() > 16 * 1024 {
        return err(StatusCode::BAD_REQUEST, "message too long");
    }
    let tx = {
        let mut asks = state.asks.lock().unwrap();
        let Some(slot) = asks.get_mut(&ask_id).filter(|a| a.session_id == id) else {
            return err(StatusCode::GONE, "no such approval request (its hook stopped waiting)");
        };
        let (ah, mh) = remote::ask_hashes(&slot.ask);
        if ah.is_some() && (ans.action_hash != ah || ans.manifest_hash != mh) {
            tracing::warn!(session = %id, ask = %ask_id, "node: refused an approval answer for another action");
            return err(StatusCode::CONFLICT, "the answer is for another action");
        }
        let Some(tx) = slot.tx.take() else { return err(StatusCode::GONE, "the request was already answered") };
        tx
    };
    tracing::info!(session = %id, ask = %ask_id, outcome = %ans.outcome, request = ?ans.request, "node: approval answer handed to the hook");
    let _ = tx.send(ans);
    StatusCode::NO_CONTENT.into_response()
}

/// Bind the approvals socket: its folder 0700, the socket 0600; a stale
/// socket is replaced, anything else refused.
pub fn bind_asks(path: &Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        std::fs::remove_file(path)?;
    }
    let l = tokio::net::UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// Serve the approvals socket: one ask per connection. The connections are
/// owned by this future: when it stops (the daemon stops), every waiting
/// hook's connection closes and its action is refused.
///
/// A connection takes a slot of [`ASK_GATE`] only while its asker is
/// identified and its line is read (at most [`ASK_READ`]); the wait for the
/// control plane holds none, and it is limited per session
/// ([`MAX_ASKS_PER_SESSION`]). So one session's idle connections cannot
/// keep every other task's hook out (review L3).
pub async fn serve_asks(state: Arc<NodeState>, listener: tokio::net::UnixListener) {
    let gate = Arc::new(tokio::sync::Semaphore::new(ASK_GATE));
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((s, _)) = accepted else {
                    tracing::error!("node: accepting on the approvals socket failed");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                };
                let (state, gate) = (state.clone(), gate.clone());
                conns.spawn(async move { one_ask(&state, s, &gate).await });
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

/// Connections identified and read at once on the approvals socket.
pub const ASK_GATE: usize = 16;
/// How long a connection may take to send its ask line.
pub const ASK_READ: Duration = Duration::from_secs(5);

async fn one_ask(state: &NodeState, s: tokio::net::UnixStream, gate: &tokio::sync::Semaphore) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let (uid, pid) = match s.peer_cred() {
        Ok(c) => (c.uid(), c.pid()),
        Err(e) => {
            tracing::warn!(err = %e, "node: an approval ask without peer credentials; refused");
            return;
        }
    };
    let (r, mut w) = s.into_split();
    // Identify the asker and read its line, holding a gate slot.
    let read = async {
        let Ok(Ok(_permit)) = tokio::time::timeout(ASK_READ, gate.acquire()).await else {
            return Err(RemoteAnswer::refused("Refused (ADR-040): the node daemon is busy; the action was not run."));
        };
        let asker = match state.askers.asker(uid, pid).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(uid, pid = ?pid, err = %format!("{e:#}"), "node: refused an approval ask");
                return Err(RemoteAnswer::refused(
                    "Refused (ADR-040): this process is not a worker session of this node; the action was not run.",
                ));
            }
        };
        let mut reader = tokio::io::BufReader::new(r.take(remote::MAX_ASK_BYTES as u64 + 1));
        let mut line = String::new();
        let got = tokio::time::timeout(ASK_READ, reader.read_line(&mut line)).await;
        let unreadable = || RemoteAnswer::refused("Refused (ADR-040): the approval request could not be read; the action was not run.");
        if !matches!(got, Ok(Ok(n)) if n > 0 && line.ends_with('\n')) {
            return Err(unreadable());
        }
        let Ok(req) = serde_json::from_str::<HookAsk>(line.trim()) else { return Err(unreadable()) };
        // The probe below reads the socket itself, not the size-limited
        // reader: a line of exactly the limit has used it up (review L4).
        Ok((asker, req, reader.into_inner().into_inner()))
    };
    let answer = match read.await {
        Err(a) => a,
        Ok((asker, req, mut raw)) => {
            // A hook that stops waiting (its connection closes) drops its
            // ask at once.
            let mut probe = [0u8; 1];
            tokio::select! {
                a = state.handle_ask(&asker, req) => a,
                _ = raw.read(&mut probe) => return,
            }
        }
    };
    let mut out = serde_json::to_vec(&answer).unwrap_or_default();
    out.push(b'\n');
    let _ = w.write_all(&out).await;
}

async fn file_ino(p: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    tokio::fs::metadata(p).await.ok().map(|m| m.ino())
}

/// Complete lines of `path` past `offset`, at most `cap` bytes. `ino` is the
/// transcript's inode when the session started (0: unknown yet).
pub async fn read_chunk(path: &Path, offset: u64, ino: u64, cap: u64) -> Result<TranscriptChunk> {
    use std::os::unix::fs::MetadataExt;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let none = |replaced| TranscriptChunk { chunk: String::new(), end: offset, replaced, alive: true, pending_asks: 0 };
    let Ok(meta) = tokio::fs::metadata(path).await else { return Ok(none(false)) };
    let len = meta.len();
    if len < offset || (ino != 0 && meta.ino() != ino) {
        return Ok(none(true));
    }
    if len == offset {
        return Ok(none(false));
    }
    let want = (len - offset).min(cap);
    let mut f = tokio::fs::File::open(path).await?;
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut buf = Vec::with_capacity(want as usize);
    f.take(want).read_to_end(&mut buf).await?;
    let Some(cut) = buf.iter().rposition(|b| *b == b'\n').map(|i| i + 1) else {
        if want == cap {
            bail!("a transcript line is longer than {cap} bytes");
        }
        return Ok(none(false));
    };
    buf.truncate(cut);
    Ok(TranscriptChunk {
        chunk: String::from_utf8_lossy(&buf).into_owned(),
        end: offset + cut as u64,
        replaced: false,
        alive: true,
        pending_asks: 0,
    })
}

// ── router and serve ────────────────────────────────────────────────────

/// ADR-049 S2b (decision D-S2b.2): a node of the list asks this node for a
/// promise to take no permit. Behind the node protocol's checks (the
/// caller's signature, the instance kind, the time window, the nonce, the
/// body limit); the request itself is signed with the asking node's
/// reporter key, verified against the keys in this node's decider-signed
/// answer. With `[swarm]` off this node does nothing and says so.
async fn swarm_promise(State(s): State<Arc<NodeState>>, body: axum::body::Bytes) -> axum::response::Response {
    use axum::response::IntoResponse;
    let ws = s.workspace_root.clone();
    let local = match crate::swarm::role::Local::load(&ws) {
        Ok(l) => l,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    };
    if !local.cfg.enabled {
        return (axum::http::StatusCode::NOT_FOUND, "[swarm] is off on this node").into_response();
    }
    let Ok(req) = serde_json::from_slice::<crate::swarm::wire::Signed>(&body) else {
        return (axum::http::StatusCode::BAD_REQUEST, "not a signed promise request").into_response();
    };
    let key = match swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)) {
        Ok(k) => k,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let probe = || crate::swarm::report::probe(&ws, &local);
    match crate::swarm::promise::answer_request(&ws, &local, &swarm_proto::clock::SystemClock, &key, &req, probe).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => (axum::http::StatusCode::CONFLICT, format!("{e:#}")).into_response(),
    }
}

pub fn router(state: Arc<NodeState>) -> Router {
    Router::new()
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/health", get(health))
        .route("/v1/sessions", post(spawn_session).get(list_sessions))
        .route("/v1/sessions/{id}/submit", post(submit))
        .route("/v1/sessions/{id}/attach", post(attach_session))
        .route("/v1/sessions/{id}/ask", post(ask))
        .route("/v1/sessions/{id}/transcript", get(transcript))
        .route("/v1/sessions/{id}/result", get(run_result))
        .route("/v1/sessions/{id}/delivery", get(session_delivery))
        .route("/v1/sessions/{id}/owned-result", get(owned_result).post(receipt_owned_result))
        .route("/v1/sessions/{id}", axum::routing::delete(close))
        .route("/v1/sessions/{id}/approvals", get(list_asks))
        .route("/v1/sessions/{id}/approvals/{ask}", post(answer_ask))
        .route("/v1/swarm/promise", post(swarm_promise))
        .route("/v1/clones", post(super::clones::create))
        .route("/v1/clones/{id}/bundle", post(super::clones::upload).get(super::clones::download))
        .route("/v1/clones/{id}/prepare", post(super::clones::prepare))
        .route("/v1/clones/{id}/collect", post(super::clones::collect))
        .route("/v1/clones/{id}/run", post(super::clones::run).get(super::clones::run_status))
        .route("/v1/clones/{id}", axum::routing::delete(super::clones::delete))
        .route("/v1/swarm/clone", post(swarm_clone))
        .route("/v1/swarm/clone/receipt", post(swarm_clone_receipt))
        .route(crate::swarm::changes::ROUTE, post(swarm_changes))
        .route(crate::swarm::changes::COMPLETE_ROUTE, post(swarm_return_complete))
        .route(crate::swarm::changes::TAKE_OVER_ROUTE, post(swarm_take_over))
        .route(crate::swarm::forward::ROUTE, post(swarm_forward))
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth_layer))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

/// The bind address, which must be a tailnet address (never a wildcard, a
/// LAN or a loopback address).
pub fn check_bind(bind: Option<&str>) -> Result<SocketAddr> {
    let Some(b) = bind else {
        bail!("[nodes] bind is not set: give the daemon this machine's tailnet address and a port");
    };
    let addr: SocketAddr = b.parse().with_context(|| format!("[nodes] bind = {b:?} is not an address:port"))?;
    if !super::identity::is_tailnet_ip(addr.ip()) {
        bail!("[nodes] bind = {b}: the daemon listens only on a Tailscale address (100.64.0.0/10 or fd7a:115c:a1e0::/48)");
    }
    Ok(addr)
}

pub(super) fn write_private_json<T: serde::Serialize>(path: &Path, v: &T) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(v)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Serve on `listener` until `shutdown` resolves; then wait at most
/// `[nodes] shutdown_grace_secs` for in-flight requests and close every
/// session. Reconcile first ([`NodeState::reconcile`]).
pub async fn serve(
    state: Arc<NodeState>,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    // The folder rules of the clone and session roots (fix round of P4).
    super::clones::check_folders(&state.cfg, &state.workspace_root)?;
    state.reconcile().await;
    // Approvals of the workers (ADR-040 on ADR-047): without the socket
    // their actions that need the operator are refused, so a daemon that
    // cannot bind it does not start.
    let asks_path = remote::socket_path(&state.workspace_root);
    let asks = tokio::spawn(serve_asks(state.clone(), bind_asks(&asks_path)?));
    // Finding 8: `swarm status` says when this daemon's file was replaced.
    if let Err(e) = crate::swarm::receive::record_daemon_start(&state.workspace_root) {
        tracing::warn!(err = %format!("{e:#}"), "node: the daemon's start record was not written; swarm status cannot say when its binary is replaced");
    }
    let grace = Duration::from_secs(state.cfg.shutdown_grace_secs);
    let reaper = {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                state.reap_orphans().await;
            }
        })
    };
    let app = router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let stopping = Arc::new(tokio::sync::Notify::new());
    let signal = {
        let stopping = stopping.clone();
        async move {
            shutdown.await;
            stopping.notify_one();
        }
    };
    let server = axum::serve(listener, app).with_graceful_shutdown(signal);
    let r = tokio::select! {
        r = server => r.map_err(anyhow::Error::from),
        _ = async { stopping.notified().await; tokio::time::sleep(grace).await } => {
            tracing::warn!(secs = grace.as_secs(), "node: requests still in flight after the grace period; closing the sessions anyway");
            Ok(())
        }
    };
    reaper.abort();
    asks.abort();
    let _ = std::fs::remove_file(&asks_path);
    state.close_all().await;
    r.context("node daemon server")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::NodeCaller;
    use crate::node::identity::{Fixed, PeerIdentity};
    use crate::node::sign::Signer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub const FAKE_POSTURE: &str = "fake-posture";

    /// A session that writes a transcript line per prompt.
    pub struct FakeSession {
        id: String,
        path: PathBuf,
        alive: Arc<std::sync::atomic::AtomicBool>,
        /// Scripted: a prompt is recorded and written as a user line only;
        /// the test writes the session's turns itself.
        quiet: Arc<std::sync::atomic::AtomicBool>,
        typed: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl HostedSession for FakeSession {
        fn session_id(&self) -> &str {
            &self.id
        }
        fn tmux_target(&self) -> &str {
            "@1"
        }
        fn transcript_path(&self) -> &Path {
            &self.path
        }
        async fn submit(&mut self, text: &str) -> Result<u64> {
            use std::io::Write;
            let off = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
            let mid = uuid::Uuid::new_v4().to_string();
            self.typed.lock().unwrap().push(text.to_string());
            writeln!(f, "{}", serde_json::json!({"type":"user","origin":{"kind":"human"},"message":{"content":text}}))?;
            if self.quiet.load(Ordering::SeqCst) {
                return Ok(off);
            }
            writeln!(f, "{}", serde_json::json!({"type":"assistant","message":{"id":mid,"stop_reason":"end_turn","content":[{"type":"text","text":format!("echo: {text}")}]}}))?;
            writeln!(f, "{}", serde_json::json!({"type":"system","subtype":"turn_duration"}))?;
            Ok(off)
        }
        async fn ask(&mut self, text: &str, _: Duration) -> Result<String> {
            if text == "slow" {
                tokio::time::sleep(Duration::from_secs(600)).await;
            }
            self.submit(text).await?;
            Ok(format!("echo: {text}"))
        }
        async fn is_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }
        async fn close(self: Box<Self>) {
            self.alive.store(false, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    pub struct FakeHost {
        pub dir: PathBuf,
        pub spawned: AtomicUsize,
        pub alive: Arc<std::sync::atomic::AtomicBool>,
        /// This machine's own running tasks (review L10).
        pub local: std::sync::atomic::AtomicU32,
        /// Session ids whose window survived (adoptable).
        pub survivors: std::sync::Mutex<Vec<String>>,
        /// Windows ended by `end` / `end_strays`.
        pub ended: std::sync::Mutex<Vec<String>>,
        /// Unrecorded worker windows.
        pub strays: std::sync::Mutex<Vec<String>>,
        /// Answer a malformed session id and window (review L3).
        pub bad_ids: std::sync::atomic::AtomicBool,
        /// Sessions are scripted by the test (see [`FakeSession`]).
        pub quiet: Arc<std::sync::atomic::AtomicBool>,
        /// Every prompt typed into a session of this host.
        pub typed: Arc<std::sync::Mutex<Vec<String>>>,
        /// The runners this host reports (ADR-049 C3); empty: Claude Code.
        pub runners: std::sync::Mutex<Vec<String>>,
        /// The recorded choices the host was asked to start.
        pub choices: std::sync::Mutex<Vec<(Option<String>, Option<String>)>>,
    }

    /// A windowless run of the fake host: its prompt is its answer.
    pub struct FakeWindowless {
        id: String,
        result: Option<super::super::RunResult>,
        typed: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl HostedSession for FakeWindowless {
        fn session_id(&self) -> &str {
            &self.id
        }
        fn tmux_target(&self) -> &str {
            ""
        }
        fn transcript_path(&self) -> &Path {
            Path::new("")
        }
        async fn submit(&mut self, text: &str) -> Result<u64> {
            self.typed.lock().unwrap().push(text.to_string());
            self.result = Some(super::super::RunResult { state: "done".into(), text: Some(format!("ran: {text}")) });
            Ok(0)
        }
        async fn ask(&mut self, _: &str, _: Duration) -> Result<String> {
            anyhow::bail!("windowless")
        }
        async fn is_alive(&self) -> bool {
            true
        }
        async fn close(self: Box<Self>) {}
        async fn result(&mut self) -> Option<super::super::RunResult> {
            Some(self.result.clone().unwrap_or(super::super::RunResult { state: "running".into(), text: None }))
        }
    }

    impl FakeHost {
        pub fn new(dir: &Path) -> Self {
            Self { dir: dir.to_path_buf(), alive: Arc::new(std::sync::atomic::AtomicBool::new(true)), ..Default::default() }
        }
    }

    #[async_trait]
    impl SessionHost for FakeHost {
        async fn spawn_worker(&self, req: &SpawnWorker, _workdir: &Path) -> Result<Box<dyn HostedSession>> {
            self.spawned.fetch_add(1, Ordering::SeqCst);
            self.choices.lock().unwrap().push((req.runner.clone(), req.model.clone()));
            if req.runner.as_deref() == Some("codex") {
                return Ok(Box::new(FakeWindowless { id: uuid::Uuid::new_v4().to_string(), result: None, typed: self.typed.clone() }));
            }
            self.alive.store(true, Ordering::SeqCst);
            let id = if self.bad_ids.load(Ordering::SeqCst) {
                "../../etc/passwd".to_string()
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            Ok(Box::new(FakeSession {
                path: self.dir.join(format!("{}.jsonl", id.replace('/', "_"))),
                id,
                alive: self.alive.clone(),
                quiet: self.quiet.clone(),
                typed: self.typed.clone(),
            }))
        }
        fn posture(&self, _: crate::tasks::WorkerProfile) -> String {
            FAKE_POSTURE.into()
        }
        async fn local_tasks(&self) -> u32 {
            self.local.load(Ordering::SeqCst)
        }
        async fn adopt(&self, rec: &SessionRecord) -> Option<Box<dyn HostedSession>> {
            if !self.survivors.lock().unwrap().contains(&rec.session_id) {
                return None;
            }
            Some(Box::new(FakeSession {
                id: rec.session_id.clone(),
                path: rec.transcript_path.clone(),
                alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                quiet: self.quiet.clone(),
                typed: self.typed.clone(),
            }))
        }
        async fn end(&self, rec: &SessionRecord) {
            self.ended.lock().unwrap().push(rec.tmux_target.clone());
            self.alive.store(false, Ordering::SeqCst);
        }
        async fn end_strays(&self, keep: &[String]) -> Vec<String> {
            let strays: Vec<String> = self.strays.lock().unwrap().iter().filter(|s| !keep.contains(s)).cloned().collect();
            self.ended.lock().unwrap().extend(strays.clone());
            strays
        }
        async fn runners(&self) -> Vec<String> {
            let r = self.runners.lock().unwrap().clone();
            if r.is_empty() {
                vec!["claude-code".to_string()]
            } else {
                r
            }
        }
    }

    /// ADR-049 C3: what a node validates of a recorded choice.
    #[test]
    fn a_node_validates_the_runner_and_bounds_the_model_id() {
        let req = |r: Option<&str>, m: Option<&str>| SpawnWorker {
            runner: r.map(Into::into),
            model: m.map(Into::into),
            provider: None,
            task_id: "0".repeat(32),
            profile: "code".into(),
            workdir: None,
            posture: String::new(),
        };
        let both = vec!["claude-code".to_string(), "codex".to_string()];
        let cc = vec!["claude-code".to_string()];
        assert_eq!(check_choice(&req(None, None), &cc), Ok((crate::runner::RunnerId::ClaudeCode, None)));
        assert_eq!(check_choice(&req(Some("claude-code"), Some("default")), &cc), Ok((crate::runner::RunnerId::ClaudeCode, None)));
        assert_eq!(check_choice(&req(Some("codex"), Some("gpt-x.1[1m]")), &both), Ok((crate::runner::RunnerId::Codex, Some("gpt-x.1[1m]".into()))));
        for (r, m, runners) in [
            (Some("codex"), None, &cc),
            (Some("other"), None, &both),
            (None, Some("m; rm -rf /"), &cc),
            (None, Some("-m"), &cc),
            (None, Some("m x"), &cc),
        ] {
            let e = check_choice(&req(r, m), runners).unwrap_err();
            assert!(e.starts_with(crate::models::CHOICE_ON_NODE), "{e}");
        }
        let long = "m".repeat(MAX_MODEL_ID_CHARS + 1);
        assert!(check_choice(&req(None, Some(&long)), &cc).is_err());
    }

    pub const CONTROL_IP: &str = "127.0.0.1";

    /// A node named `homelab` that accepts the caller `mac` from
    /// 127.0.0.1 (as the fake tailnet identity `mac.example-tailnet.ts.net`).
    /// ADR-049 S2b: on a node whose [swarm] setting is off, a promise
    /// request does nothing (404, no promise stored).
    #[tokio::test]
    async fn a_promise_request_does_nothing_with_swarm_off() {
        use axum::response::IntoResponse;
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let (state, _) = test_node(dir.path(), &signer, 1);
        let body = serde_json::to_vec(&crate::swarm::wire::Signed { body: "{}".into(), sig: "x".into() }).unwrap();
        let res = swarm_promise(State(state.clone()), axum::body::Bytes::from(body)).await.into_response();
        assert_eq!(res.status(), axum::http::StatusCode::NOT_FOUND);
        assert!(!state.workspace_root.join(crate::swarm::PROMISE_FILE).exists());
        // The route is behind the node protocol's checks like every other: an
        // unsigned request is refused before the handler.
        let addr = crate::node::client::tests::start(state).await;
        let res = reqwest::Client::new().post(format!("http://{addr}/v1/swarm/promise")).body("{}").send().await.unwrap();
        assert!(res.status().is_client_error() && res.status() != reqwest::StatusCode::NOT_FOUND, "{}", res.status());
    }

    pub fn test_node(dir: &Path, signer: &Signer, max_sessions: u32) -> (Arc<NodeState>, Arc<FakeHost>) {
        test_node_of(dir, signer, max_sessions, false)
    }

    /// [`test_node`] of a test instance (`test_instance`) or a live one.
    pub fn test_node_of(dir: &Path, signer: &Signer, max_sessions: u32, test_instance: bool) -> (Arc<NodeState>, Arc<FakeHost>) {
        test_node_roots(dir, dir, signer, max_sessions, test_instance, vec![])
    }

    /// [`test_node_of`] with its workspace root `ws` (records under
    /// `ws/memory/node`), fake transcripts in `dir`, and `[nodes]
    /// workdir_roots`.
    pub fn test_node_roots(
        dir: &Path,
        ws: &Path,
        signer: &Signer,
        max_sessions: u32,
        test_instance: bool,
        roots: Vec<String>,
    ) -> (Arc<NodeState>, Arc<FakeHost>) {
        test_node_cfg(dir, ws, signer, max_sessions, test_instance, |c| c.workdir_roots = roots)
    }

    /// A test node whose settings `f` changes last.
    pub fn test_node_cfg(
        dir: &Path,
        ws: &Path,
        signer: &Signer,
        max_sessions: u32,
        test_instance: bool,
        f: impl FnOnce(&mut NodesConfig),
    ) -> (Arc<NodeState>, Arc<FakeHost>) {
        let mut cfg = NodesConfig::default();
        cfg.test_instance = test_instance;
        cfg.enabled = true;
        cfg.name = "homelab".into();
        cfg.max_sessions = max_sessions;
        cfg.callers = vec![test_caller(signer)];
        f(&mut cfg);
        let host = Arc::new(FakeHost::new(dir));
        (NodeState::new(cfg, ws.to_path_buf(), host.clone(), Arc::new(control_identity())).allow_any_peer(), host)
    }

    pub const OPERATOR_LOGIN: &str = "op@example.com";

    pub fn test_caller(signer: &Signer) -> NodeCaller {
        NodeCaller {
            name: "mac".into(),
            tailscale_node: "mac.example-tailnet.ts.net".into(),
            tailscale_stable_id: None,
            tailscale_login: Some(OPERATOR_LOGIN.into()),
            tailscale_tag: None,
            public_key: signer.public_key_b64(),
        }
    }

    /// 127.0.0.1 is the control plane `mac`, owned by the operator.
    pub fn control_identity() -> Fixed {
        let mut ids = Fixed::default();
        ids.peers.insert(
            CONTROL_IP.parse().unwrap(),
            PeerIdentity {
                node: "mac.example-tailnet.ts.net".into(),
                stable_id: "nMAC".into(),
                host: "mac".into(),
                login: Some(OPERATOR_LOGIN.into()),
                tags: vec![],
            },
        );
        ids
    }

    #[test]
    fn bind_must_be_a_tailnet_address() {
        assert!(check_bind(None).is_err());
        assert!(check_bind(Some("0.0.0.0:7787")).is_err());
        assert!(check_bind(Some("127.0.0.1:7787")).is_err());
        assert!(check_bind(Some("192.168.1.10:7787")).is_err());
        assert!(check_bind(Some("[::]:7787")).is_err());
        assert!(check_bind(Some("100.100.1.2:7787")).is_ok());
        assert!(check_bind(Some("[fd7a:115c:a1e0::5]:7787")).is_ok());
    }

    #[test]
    fn workdir_stays_inside_the_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        let inside = root.join("repo");
        let outside = dir.path().join("elsewhere");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let ws = dir.path().join("ws");
        let roots = vec![root.clone()];
        assert_eq!(resolve_workdir(None, &roots, &ws).unwrap(), ws);
        assert!(resolve_workdir(Some(inside.to_str().unwrap()), &roots, &ws).is_ok());
        assert!(resolve_workdir(Some(outside.to_str().unwrap()), &roots, &ws).is_err());
        // A symlink out of the root is resolved first.
        assert!(resolve_workdir(Some(root.join("link").to_str().unwrap()), &roots, &ws).is_err());
        assert!(resolve_workdir(Some("relative/dir"), &roots, &ws).is_err());
        assert!(resolve_workdir(Some(&format!("{}/../elsewhere", root.display())), &roots, &ws).is_err());
        assert!(resolve_workdir(Some(inside.to_str().unwrap()), &[], &ws).is_err());
    }

    #[tokio::test]
    async fn chunks_end_at_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        assert_eq!(read_chunk(&p, 0, 0, 100).await.unwrap().end, 0);
        std::fs::write(&p, "{\"a\":1}\n{\"b\":").unwrap();
        let c = read_chunk(&p, 0, 0, 100).await.unwrap();
        assert_eq!((c.chunk.as_str(), c.end, c.replaced), ("{\"a\":1}\n", 8, false));
        assert_eq!(read_chunk(&p, 8, 0, 100).await.unwrap().end, 8);
        assert!(read_chunk(&p, 100, 0, 100).await.unwrap().replaced);
        assert!(read_chunk(&p, 0, 1, 100).await.unwrap().replaced);
        assert!(read_chunk(&p, 0, 0, 4).await.is_err());
    }

    #[tokio::test]
    async fn a_new_primary_collects_a_result_on_a_third_node_without_restarting_its_session() {
        use crate::node::client::tests::{client, start};
        use crate::swarm::test_support::{self, Gate};
        let daemon = test_support::ws(Gate::Names("node-a"));
        let old_key = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let new_key = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node_cfg(daemon.path(), daemon.path(), &old_key, 2, true, |cfg| {
            cfg.callers[0].name = "node-a".into();
            let mut next = test_caller(&new_key);
            next.name = "node-b".into();
            cfg.callers.push(next);
        });
        *host.runners.lock().unwrap() = vec!["codex".into()];
        let addr = start(state).await;
        let identity = "homelab.example-tailnet.ts.net";
        let old = client(addr, old_key, identity, "node-a").with_instance(true);
        let next = client(addr, new_key, identity, "node-b").with_instance(true);
        let id = "a".repeat(32);
        let request = SpawnWorker {
            task_id: id.clone(), profile: "code".into(), workdir: None, posture: FAKE_POSTURE.into(),
            runner: Some("codex".into()), model: Some("fixture".into()), provider: None,
        };
        let session = old.for_task(&id).spawn_worker(&request).await.unwrap();
        old.for_task(&id).submit(&session.session_id, "builder result").await.unwrap();
        assert!(next.session_inventory().await.is_err());
        test_support::set_gate(daemon.path(), Gate::Names("node-b"), "");
        assert!(old.for_task(&id).run_result(&session.session_id).await.is_err());
        let intake = next.session_inventory().await.unwrap();
        let listed = &intake.sessions[0];
        assert_eq!((listed.task_id.as_str(), listed.session_id.as_str()), (id.as_str(), session.session_id.as_str()));
        assert_eq!(listed.submitted_offset, Some(0));
        next.for_task(&id).attach_session(&session.session_id).await.unwrap();
        let outcome = next.for_task(&id).run_result(&session.session_id).await.unwrap();
        assert_eq!(outcome.text.as_deref(), Some("ran: builder result"));
        next.for_task(&id).close(&session.session_id).await.unwrap();
        let inventory = next.session_inventory().await.unwrap();
        assert!(!inventory.sessions[0].alive, "a closed session retains its result");
        let archived = next.for_task(&id).run_result(&session.session_id).await.unwrap();
        assert_eq!(archived.text.as_deref(), Some("ran: builder result"));
        // With no receipt, a successor whose clone predates this task can
        // recover it. Once delivery was recorded, the same archive is
        // remembered locally but cannot be offered to any later primary.
        assert!(old.for_task(&id).record_session_delivery(&session.session_id, &id, "done", None).await.is_err());
        assert!(next.for_task(&id).record_session_delivery(&session.session_id, &"b".repeat(32), "done", None).await.is_err());
        next.for_task(&id).record_session_delivery(&session.session_id, &id, "done", None).await.unwrap();
        next.for_task(&id).record_session_delivery(&session.session_id, &id, "done", None).await.unwrap();
        assert!(next.session_inventory().await.unwrap().sessions.is_empty());
        test_support::set_gate(daemon.path(), Gate::Names("node-a"), "");
        assert!(old.session_inventory().await.unwrap().sessions.is_empty());
        let receipt = old.for_task(&id).session_delivery(&session.session_id).await.unwrap().unwrap();
        assert_eq!((receipt.task_id.as_str(), receipt.status.as_str()), (id.as_str(), "done"));
        assert_eq!(host.spawned.load(Ordering::SeqCst), 1);
        assert_eq!(host.typed.lock().unwrap().as_slice(), &["builder result"]);
    }

    #[test]
    fn the_closed_session_index_paginates_and_expires_old_records() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let (state, _) = test_node(dir.path(), &signer, 2);
        let ids: Vec<_> = (0..5).map(|n| uuid::Uuid::from_u128(n + 1).to_string()).collect();
        for (n, id) in ids.iter().enumerate() {
            state.save_archive(id, &ClosedSession {
                overview: super::super::SessionOverview {
                    session_id: id.clone(), task_id: "a".repeat(32), tmux_target: String::new(),
                    alive: false, submitted_offset: Some(0), task: None,
                },
                transcript: dir.path().join("fixture.jsonl"), ino: 0, result: None,
                workdir: None, delivery: (n == 2).then(|| super::super::SessionDelivery {
                    session_id: id.clone(), task_id: "a".repeat(32), status: "done".into(),
                    recorded_at: crate::timestamp::now(), result: None,
                }),
            }).unwrap();
        }
        let expired = state.archive_path(&ids[0]).unwrap();
        let file = std::fs::File::open(&expired).unwrap();
        file.set_times(std::fs::FileTimes::new()
            .set_modified(std::time::SystemTime::now() - CLOSED_SESSION_RETENTION - Duration::from_secs(60))).unwrap();
        let listed = |after: Option<&str>| state.archived_sessions(after, 2).unwrap().into_iter()
            .map(|item| item.session_id).collect::<Vec<_>>();
        assert_eq!(listed(None), [ids[1].clone(), ids[3].clone()]);
        assert!(!expired.exists());
        assert_eq!(listed(Some(&ids[3])), [ids[4].clone()]);
        assert!(state.archive_path(&ids[2]).unwrap().exists(), "the receipt survives to the cutoff");
    }

    #[tokio::test]
    async fn orphans_are_reaped_and_shutdown_closes_all() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let (state, host) = test_node(dir.path(), &signer, 2);
        let s = host.spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: "a".repeat(32), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() }, dir.path()).await.unwrap();
        let id = s.session_id().to_string();
        state.sessions.lock().await.insert(
            id.clone(),
            Arc::new(Entry {
                owner: "mac".into(),
                task_id: "a".repeat(32),
                tmux_target: "@1".into(),
                session: Mutex::new(Some(s)),
                transcript: dir.path().join("x"),
                ino: std::sync::Mutex::new(0),
                last_seen: std::sync::Mutex::new(Instant::now() - Duration::from_secs(3600)),
                workdir: None,
                submitted_offset: std::sync::Mutex::new(None),
                adoption: None,
            }),
        );
        assert_eq!(state.reap_orphans().await, 1);
        assert!(!host.alive.load(Ordering::SeqCst));
        assert_eq!(state.active().await, 0);
    }

    fn record(sid: &str, target: &str, dir: &Path) -> SessionRecord {
        SessionRecord {
            session_id: sid.into(),
            task_id: "b".repeat(32),
            owner: "mac".into(),
            tmux_target: target.into(),
            transcript_path: dir.join(format!("{sid}.jsonl")),
            ino: 0,
            workdir: None,
            submitted_offset: None,
            adoption: None,
        }
    }

    /// Review M2: after a crash the restarted daemon adopts the sessions
    /// whose window survived, ends the others and every unrecorded worker
    /// window, logs each decision, and tells a reader of an ended session
    /// that it is gone.
    #[tokio::test]
    async fn a_restart_adopts_or_ends_every_session() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let survivor = "11111111-0000-0000-0000-000000000001";
        let dead = "11111111-0000-0000-0000-000000000002";
        std::fs::write(dir.path().join(format!("{survivor}.jsonl")), "{\"type\":\"user\"}\n").unwrap();
        // The crashed daemon's records.
        write_private_json(
            &dir.path().join("memory/node/sessions.json"),
            &vec![record(survivor, "@5", dir.path()), record(dead, "@6", dir.path())],
        )
        .unwrap();
        let (state, host) = test_node(dir.path(), &signer, 4);
        host.survivors.lock().unwrap().push(survivor.into());
        host.strays.lock().unwrap().push("@9".into());
        let r = state.reconcile().await;
        let by = |a: &str| r.iter().filter(|x| x.action == a).map(|x| x.tmux_target.clone()).collect::<Vec<_>>();
        assert_eq!(by("adopted"), vec!["@5"]);
        assert_eq!(by("ended"), vec!["@6", "@9"]);
        assert_eq!(*host.ended.lock().unwrap(), vec!["@6".to_string(), "@9".to_string()]);
        let log = std::fs::read_to_string(dir.path().join("memory/node/reconcile.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 3);
        assert!(log.contains("adopted") && log.contains("a worker window with no record"));
        // The records now hold the adopted session only.
        let recs: Vec<SessionRecord> =
            serde_json::from_slice(&std::fs::read(dir.path().join("memory/node/sessions.json")).unwrap()).unwrap();
        assert_eq!(recs.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), vec![survivor]);
        assert_eq!(state.active().await, 1);

        // Its worker keeps reading the adopted session; the ended one reads
        // as no longer alive (the worker fails at once, not after minutes).
        let addr = crate::node::client::tests::start(state.clone()).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let t = c.transcript(survivor, 0).await.unwrap();
        assert!(t.alive && t.chunk.contains("user"));
        let t = c.transcript(dead, 0).await.unwrap();
        assert!(!t.alive);
        c.close(dead).await.unwrap();
    }

    /// Review M2: a stop does not wait for an hour-long `ask`; it closes the
    /// sessions after the grace period, killing the window a request holds.
    #[tokio::test]
    async fn a_stop_does_not_wait_for_a_long_request() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let mut cfg = NodesConfig::default();
        cfg.enabled = true;
        cfg.name = "homelab".into();
        cfg.shutdown_grace_secs = 1;
        cfg.callers = vec![test_caller(&signer)];
        let host = Arc::new(FakeHost::new(dir.path()));
        let state = NodeState::new(cfg, dir.path().to_path_buf(), host.clone(), Arc::new(control_identity())).allow_any_peer();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let served = tokio::spawn(serve(state.clone(), listener, async move {
            let _ = rx.await;
        }));
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let s = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: "c".repeat(32), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
            .await
            .unwrap();
        let sid = s.session_id.clone();
        let slow = tokio::spawn(async move { c.ask(&sid, "slow", Duration::from_secs(600)).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let t0 = Instant::now();
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), served).await.expect("serve returned").unwrap().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(*host.ended.lock().unwrap(), vec!["@1".to_string()]);
        assert_eq!(state.sessions.lock().await.len(), 0);
        slow.abort();
    }

    /// Review L2: a connection from outside the tailnet and an unknown caller
    /// are refused before any whois or body read; whois answers are cached.
    #[tokio::test]
    async fn strangers_are_refused_before_the_body() {
        struct Counting(Fixed, AtomicUsize);
        #[async_trait]
        impl IdentityProvider for Counting {
            async fn whois(&self, a: SocketAddr) -> Result<Option<PeerIdentity>> {
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0.whois(a).await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let mut cfg = NodesConfig::default();
        cfg.name = "homelab".into();
        cfg.callers = vec![test_caller(&signer)];
        let ids = Arc::new(Counting(control_identity(), AtomicUsize::new(0)));
        let host = Arc::new(FakeHost::new(dir.path()));
        // The real setting: tailnet sources only.
        let strict = NodeState::new(cfg.clone(), dir.path().to_path_buf(), host.clone(), ids.clone());
        let mut h = HeaderMap::new();
        h.insert(sign::HEADER_CALLER, "mac".parse().unwrap());
        let lan: SocketAddr = "192.168.1.5:5000".parse().unwrap();
        assert_eq!(pre_authenticate(&strict, lan, &h).await.unwrap_err(), Refusal::NotFromTailnet);
        assert_eq!(ids.1.load(Ordering::SeqCst), 0);
        let loose = NodeState::new(cfg, dir.path().to_path_buf(), host, ids.clone()).allow_any_peer();
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let mut unknown = HeaderMap::new();
        unknown.insert(sign::HEADER_CALLER, "laptop".parse().unwrap());
        assert_eq!(pre_authenticate(&loose, local, &unknown).await.unwrap_err(), Refusal::UnknownCaller);
        assert_eq!(ids.1.load(Ordering::SeqCst), 0);
        assert!(pre_authenticate(&loose, local, &h).await.is_ok());
        assert!(pre_authenticate(&loose, local, &h).await.is_ok());
        assert_eq!(ids.1.load(Ordering::SeqCst), 1, "the second lookup comes from the cache");
    }

    /// Review M3 at the daemon: a tailnet peer with the caller's short name
    /// but another MagicDNS name or login is refused.
    #[tokio::test]
    async fn a_look_alike_peer_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let mut cfg = NodesConfig::default();
        cfg.name = "homelab".into();
        cfg.callers = vec![test_caller(&signer)];
        let mut h = HeaderMap::new();
        h.insert(sign::HEADER_CALLER, "mac".parse().unwrap());
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        for who in [
            PeerIdentity { node: "phone.example-tailnet.ts.net".into(), stable_id: "nX".into(), host: "mac".into(), login: Some(OPERATOR_LOGIN.into()), tags: vec![] },
            PeerIdentity { node: "mac.example-tailnet.ts.net".into(), stable_id: "nX".into(), host: "mac".into(), login: Some("guest@example.com".into()), tags: vec![] },
            PeerIdentity { node: "mac.example-tailnet.ts.net".into(), stable_id: "nX".into(), host: "mac".into(), login: None, tags: vec!["tag:x".into()] },
        ] {
            let mut ids = Fixed::default();
            ids.peers.insert(CONTROL_IP.parse().unwrap(), who.clone());
            let st = NodeState::new(cfg.clone(), dir.path().to_path_buf(), Arc::new(FakeHost::new(dir.path())), Arc::new(ids)).allow_any_peer();
            assert_eq!(pre_authenticate(&st, local, &h).await.unwrap_err(), Refusal::WrongPeer, "{who:?}");
        }
    }

    /// Review L10: the node's own running tasks count against max_sessions.
    #[tokio::test]
    async fn own_tasks_use_slots() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        host.local.store(2, Ordering::SeqCst);
        assert_eq!(state.active().await, 2);
        let addr = crate::node::client::tests::start(state).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        assert_eq!(c.capabilities().await.unwrap().free_sessions(), 0);
        let e = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: "d".repeat(32), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("503"), "{e:#}");
        assert_eq!(host.spawned.load(Ordering::SeqCst), 0);
    }

    /// Review L5: a start whose posture differs from the node's is refused.
    #[tokio::test]
    async fn a_posture_mismatch_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        let addr = crate::node::client::tests::start(state).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let e = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: "d".repeat(32), profile: "agentic".into(), workdir: None, posture: "looser".into() })
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("409"), "{e:#}");
        assert_eq!(host.spawned.load(Ordering::SeqCst), 0);
    }

    /// Review L7: the unit template does not pretend to order on system
    /// units, keeps the tmux server alive across a stop (reconcile handles
    /// it), and stops within the daemon's grace.
    #[test]
    fn the_unit_template() {
        let unit = include_str!("../../../tools/systemd/nucleus-node.service.example");
        let directives: Vec<&str> = unit.lines().filter(|l| !l.trim_start().starts_with('#')).collect();
        assert!(!directives.iter().any(|l| l.contains("tailscaled.service") || l.contains("network-online")));
        assert!(directives.contains(&"KillMode=process"));
        assert!(directives.iter().any(|l| l.starts_with("TimeoutStopSec=")));
        assert!(!directives.iter().any(|l| l.contains("target/release")), "the binary is installed read-only, not run from a checkout");
    }

    // ── approvals (ADR-040 on ADR-047) ──────────────────────────────────

    const TASK: &str = "0123456789abcdef0123456789abcdef";

    /// The asker the test says is on the socket.
    struct SharedAsker(std::sync::Mutex<Option<Asker>>);

    #[async_trait]
    impl AskerLookup for SharedAsker {
        async fn asker(&self, _: u32, _: Option<i32>) -> Result<Asker> {
            self.0.lock().unwrap().clone().context("not a worker session")
        }
    }

    pub fn push_identity(sid: &str) -> crate::approvals::ActionIdentity {
        crate::approvals::ActionIdentity {
            kind: crate::approvals::ActionKind::GitPush,
            tool: "Bash".into(),
            input: serde_json::json!({"command": "git push origin main"}),
            destinations: vec!["url https://example.invalid/acme/widget.git".into()],
            payload: vec![],
            cwd: "/srv/work/widget".into(),
            session_id: sid.into(),
            agent: crate::tasks::TASKS_AGENT_LABEL.into(),
            site: None,
            fields_hash: None,
            notes: vec![],
            automation: None,
        }
    }

    /// A delete the guard escalates; `claimed`: the session its request
    /// names (the daemon uses the asker's, whatever it says).
    pub fn delete_ask(claimed: Option<&str>, wait_secs: u64) -> HookAsk {
        HookAsk {
            ask: remote::NodeAsk::Delete {
                request: crate::approvals::DeleteRequest {
                    command: "rm -r /srv/work/old".into(),
                    cwd: "/srv/work".into(),
                    session_id: claimed.map(str::to_string),
                    manifest: vec!["/srv/work/old/b".into(), "/srv/work/old/a".into()],
                    request: None,
                    reasons: vec!["recursive delete".into()],
                },
            },
            wait_secs,
        }
    }

    async fn listed(c: &crate::node::client::NodeClient, sid: &str, n: usize) -> Vec<ListedAsk> {
        for _ in 0..500 {
            let l = c.approvals(sid).await.unwrap();
            if l.len() >= n {
                return l;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the asks did not arrive");
    }

    fn worker_origin(sid: &str, node: Option<&str>) -> crate::proc_tree::Origin {
        crate::proc_tree::Origin::Nucleus(crate::proc_tree::NucleusSession {
            pid: 5,
            kind: "worker".into(),
            agent: None,
            scope: None,
            worker: Some(TASK.into()),
            session_id: Some(sid.into()),
            automation: None,
            node: node.map(str::to_string), forwarded: None })
    }

    #[test]
    fn askers_are_worker_sessions_this_node_runs() {
        use crate::proc_tree::Origin;
        let sid = "11111111-2222-3333-4444-555555555555";
        let n = |node: Option<&str>| worker_origin(sid, node);
        assert_eq!(asker_of(&n(Some("homelab")), "homelab").unwrap(), Asker { task_id: TASK.into(), session_id: sid.into() });
        assert!(asker_of(&n(None), "homelab").is_err(), "a worker of this machine's own control plane");
        assert!(asker_of(&n(Some("other")), "homelab").is_err());
        assert!(asker_of(&Origin::Terminal, "homelab").is_err());
        assert!(asker_of(&Origin::Detached, "homelab").is_err());
        assert!(asker_of(&Origin::OperatorSession { session_id: Some(sid.into()) }, "homelab").is_err());
    }

    /// The live lookup (review, untested before): the uid and the pid come
    /// from the socket's peer credentials, and the process tree of that
    /// pid decides.
    #[tokio::test]
    async fn the_daemon_identifies_the_asker_from_its_credentials_and_process_tree() {
        let sid = "11111111-2222-3333-4444-555555555555";
        let (a, _b) = tokio::net::UnixStream::pair().unwrap();
        let cred = a.peer_cred().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let tree = Arc::new(std::sync::Mutex::new(worker_origin(sid, Some("homelab"))));
        let lookup = {
            let (seen, tree) = (seen.clone(), tree.clone());
            ProcTreeAskers {
                node: "homelab".into(),
                uid: super::super::signer::current_uid(),
                origin_of: Arc::new(move |pid| {
                    *seen.lock().unwrap() = Some(pid);
                    tree.lock().unwrap().clone()
                }),
            }
        };
        let got = lookup.asker(cred.uid(), cred.pid()).await.unwrap();
        assert_eq!(got, Asker { task_id: TASK.into(), session_id: sid.into() });
        assert_eq!(*seen.lock().unwrap(), Some(std::process::id() as i32), "the tree of the peer's own pid");
        // Another user, an unknown pid, a process outside a node worker.
        assert!(lookup.asker(cred.uid() + 1, cred.pid()).await.is_err());
        assert!(lookup.asker(cred.uid(), None).await.is_err());
        assert!(lookup.asker(cred.uid(), Some(0)).await.is_err());
        *tree.lock().unwrap() = crate::proc_tree::Origin::OperatorSession { session_id: Some(sid.into()) };
        assert!(lookup.asker(cred.uid(), cred.pid()).await.is_err());
        *tree.lock().unwrap() = worker_origin(sid, Some("elsewhere"));
        assert!(lookup.asker(cred.uid(), cred.pid()).await.is_err());
    }

    #[tokio::test]
    async fn approval_asks_wait_in_memory_and_take_only_their_own_answer() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, _host) = test_node(dir.path(), &signer, 4);
        let addr = crate::node::client::tests::start(state.clone()).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let s = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: TASK.into(), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
            .await
            .unwrap();
        let sid = s.session_id.clone();
        let asker = Asker { task_id: TASK.into(), session_id: sid.clone() };

        // Not a session of this node, or another task's: refused at once,
        // nothing waits.
        let stranger = Asker { task_id: TASK.into(), session_id: uuid::Uuid::new_v4().to_string() };
        assert_eq!(state.handle_ask(&stranger, delete_ask(None, 20)).await.outcome, "refused");
        let other_task = Asker { task_id: "f".repeat(32), session_id: sid.clone() };
        assert_eq!(state.handle_ask(&other_task, delete_ask(None, 20)).await.outcome, "refused");
        assert!(c.approvals(&sid).await.unwrap().is_empty());

        // A real ask waits: the transcript read counts it, the list shows the
        // identity the daemon built (review H1, M3, L6): the asker's session
        // whatever the request names, the worker's agent, the node's note.
        let spawn_ask = |wait| {
            let (st, a, req) = (state.clone(), asker.clone(), delete_ask(Some(&stranger.session_id), wait));
            tokio::spawn(async move { st.handle_ask(&a, req).await })
        };
        let waiting = spawn_ask(20);
        let l = listed(&c, &sid, 1).await;
        assert_eq!(l.len(), 1);
        assert_eq!(c.transcript(&sid, 0).await.unwrap().pending_asks, 1);
        let RemoteAsk::Action { identity, manifest, .. } = &l[0].ask else { panic!("not an action") };
        assert_eq!(identity.session_id, sid, "the daemon's session, not the request's");
        assert_eq!(identity.agent, crate::tasks::TASKS_AGENT_LABEL);
        assert_eq!(identity.automation, None);
        assert_eq!(identity.kind, crate::approvals::ActionKind::Delete);
        assert_eq!(identity.notes, vec!["recursive delete".to_string(), remote::node_note("homelab")]);
        assert_eq!(manifest.as_deref(), Some(&["/srv/work/old/a".to_string(), "/srv/work/old/b".to_string()][..]));
        // An answer for another action is refused; the hook keeps waiting.
        let mut answer = RemoteAnswer {
            outcome: "granted".into(),
            request: Some(1),
            message: String::new(),
            action_hash: Some("0".repeat(64)),
            manifest_hash: remote::ask_hashes(&l[0].ask).1,
        };
        let e = c.answer(&sid, &l[0].id, &answer).await.unwrap_err();
        assert!(format!("{e:#}").contains("409"), "{e:#}");
        // The ask's own answer reaches the hook, once.
        answer.action_hash = remote::ask_hashes(&l[0].ask).0;
        c.answer(&sid, &l[0].id, &answer).await.unwrap();
        assert_eq!(waiting.await.unwrap(), answer);
        let e = c.answer(&sid, &l[0].id, &answer).await.unwrap_err();
        assert!(format!("{e:#}").contains("410"), "{e:#}");
        assert!(c.approvals(&sid).await.unwrap().is_empty());
        assert_eq!(c.transcript(&sid, 0).await.unwrap().pending_asks, 0);

        // Not answered in time: refused, and the ask is gone.
        assert_eq!(state.handle_ask(&asker, delete_ask(None, 1)).await.outcome, "refused");
        assert!(c.approvals(&sid).await.unwrap().is_empty());

        // At most MAX_ASKS_PER_SESSION wait; closing the session refuses them.
        let held: Vec<_> = (0..MAX_ASKS_PER_SESSION).map(|_| spawn_ask(30)).collect();
        listed(&c, &sid, MAX_ASKS_PER_SESSION).await;
        assert_eq!(state.handle_ask(&asker, delete_ask(None, 30)).await.outcome, "refused");
        c.close(&sid).await.unwrap();
        for h in held {
            assert_eq!(h.await.unwrap().outcome, "refused");
        }
        // An ask after the close is refused at once, not held (review L2).
        assert_eq!(state.handle_ask(&asker, delete_ask(None, 30)).await.outcome, "refused");
        assert_eq!(state.pending_asks(&sid), 0);
        // Nothing about approvals was written on the node.
        assert!(!dir.path().join("memory/approvals.db").exists());
    }

    /// Review H1: the daemon resolves a tool call itself, with the hook's
    /// resolver; a call it resolves differently from the hook, or one out
    /// of scope, is refused.
    #[tokio::test]
    async fn the_daemon_resolves_a_push_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, url, head) = crate::approvals::remote::tests::push_repo(dir.path());
        let sid = "11111111-2222-3333-4444-555555555555";
        let cfg = crate::config::ApprovalsConfig::default();
        let input = serde_json::json!({"command": "git push origin main"});
        let cwd = repo.to_string_lossy().to_string();
        let tool = |resolution: String, input: serde_json::Value| remote::NodeAsk::Tool {
            tool: "Bash".into(),
            input,
            cwd: cwd.clone(),
            resolution,
        };
        let good = crate::approvals::remote::tests::hook_resolution("Bash", &input, &repo);
        let RemoteAsk::Action { identity, .. } = remote::resolve_on_node(&cfg, "homelab", sid, None, tool(good.clone(), input.clone())).unwrap()
        else {
            panic!("not an action")
        };
        assert_eq!(identity.kind, crate::approvals::ActionKind::GitPush);
        assert_eq!(identity.session_id, sid);
        assert!(identity.destinations.contains(&format!("url {url}")), "{:?}", identity.destinations);
        assert!(identity.notes.contains(&crate::approvals::prepush::target_note(&url, &head, "refs/heads/main")));
        assert_eq!(identity.notes.last().unwrap(), &remote::node_note("homelab"));
        assert!(crate::approvals::prepush::targets_consistent(&identity));
        // The hook resolved something else (a file changed in between): refused.
        let e = remote::resolve_on_node(&cfg, "homelab", sid, None, tool("0".repeat(64), input.clone())).unwrap_err();
        assert!(e.contains("changed"), "{e}");
        // A call out of scope, or one the resolver cannot resolve: refused.
        let e = remote::resolve_on_node(&cfg, "homelab", sid, None, tool(good.clone(), serde_json::json!({"command": "ls"}))).unwrap_err();
        assert!(e.contains("no action"), "{e}");
        let e = remote::resolve_on_node(&cfg, "homelab", sid, None, tool(good, serde_json::json!({"command": "git push nowhere main"})))
            .unwrap_err();
        assert!(e.contains("Refused"), "{e}");
    }

    /// The hook's whole path on a node: `pre_tool_use` of a worker sends
    /// the call to the daemon's socket, the daemon lists the identity it
    /// built, and the control plane's answer is the hook's reply.
    #[tokio::test]
    async fn the_hook_of_a_node_worker_sends_the_call_and_the_daemon_resolves_it() {
        use crate::approvals::hook::{self, HookInput, Reply};
        let dir = tempfile::tempdir().unwrap();
        let (repo, url, _) = crate::approvals::remote::tests::push_repo(dir.path());
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, _host) = test_node(dir.path(), &signer, 4);
        let askers = Arc::new(SharedAsker(std::sync::Mutex::new(None)));
        let state = state.with_askers(askers.clone());
        let addr = crate::node::client::tests::start(state.clone()).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let s = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: TASK.into(), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
            .await
            .unwrap();
        let sid = s.session_id.clone();
        *askers.0.lock().unwrap() = Some(Asker { task_id: TASK.into(), session_id: sid.clone() });
        let server = tokio::spawn(serve_asks(state.clone(), bind_asks(&remote::socket_path(dir.path())).unwrap()));
        let mut hs = hook::HookSettings::new(crate::config::ApprovalsConfig::default(), None);
        hs.copies_dir = dir.path().join("copies");
        let ctx = hook::CallerContext {
            route: crate::approvals::Route::Background,
            agent: crate::tasks::TASKS_AGENT_LABEL.into(),
            delivery: crate::approvals::Delivery::Task(TASK.into()),
            operator: false,
            automation: None,
            tree_session: Some(sid.clone()),
            terminal: false,
        };
        let input = HookInput {
            // Whatever Claude Code says the session is, the daemon uses its own.
            session_id: Some("forged".into()),
            cwd: Some(repo.to_string_lossy().to_string()),
            hook_event_name: Some("PreToolUse".into()),
            tool_name: Some("Bash".into()),
            tool_input: Some(serde_json::json!({"command": "git push origin main"})),
            ..Default::default()
        };
        let hook_call = {
            let (ws, hs, input, ctx) = (dir.path().to_path_buf(), hs.clone(), input.clone(), ctx.clone());
            tokio::spawn(async move { hook::pre_tool_use(&ws, &hs, &input, &ctx).await })
        };
        let l = listed(&c, &sid, 1).await;
        let RemoteAsk::Action { identity, .. } = &l[0].ask else { panic!("not an action") };
        assert_eq!(identity.session_id, sid);
        assert!(identity.destinations.contains(&format!("url {url}")));
        let answer = RemoteAnswer {
            outcome: "pending".into(),
            request: Some(3),
            message: "Approval needed (ADR-040): request #3. End your turn now with exactly: waiting for approval #3".into(),
            action_hash: remote::ask_hashes(&l[0].ask).0,
            manifest_hash: None,
        };
        c.answer(&sid, &l[0].id, &answer).await.unwrap();
        assert_eq!(hook_call.await.unwrap(), Reply::Deny(answer.message.clone()));
        // A worker's identity never reaches the daemon through `submit`.
        let id = push_identity(&sid);
        let o = hook::submit(dir.path(), &crate::config::ApprovalsConfig::default(), &id, None, None, &ctx).await.unwrap();
        assert!(matches!(o, crate::approvals::Outcome::Refused { request: None, .. }), "{o:?}");
        assert!(c.approvals(&sid).await.unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn the_hook_reaches_the_daemon_on_its_socket_and_a_stop_refuses_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, _host) = test_node(dir.path(), &signer, 4);
        let tree = Arc::new(std::sync::Mutex::new(crate::proc_tree::Origin::OperatorSession { session_id: None }));
        // The daemon's live lookup, on the test's own process: its peer
        // credentials are real, its tree is the one this test sets.
        let askers = {
            let tree = tree.clone();
            Arc::new(ProcTreeAskers {
                node: "homelab".into(),
                uid: super::super::signer::current_uid(),
                origin_of: Arc::new(move |pid| {
                    assert_eq!(pid, std::process::id() as i32);
                    tree.lock().unwrap().clone()
                }),
            })
        };
        let state = state.with_askers(askers);
        let addr = crate::node::client::tests::start(state.clone()).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let s = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: TASK.into(), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
            .await
            .unwrap();
        let sid = s.session_id.clone();
        let path = remote::socket_path(dir.path());
        // The serve loop of the test daemon already bound it; bind again
        // for a server this test controls.
        let l = bind_asks(&path).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let server = tokio::spawn(serve_asks(state.clone(), l));
        let ask = delete_ask(None, 20).ask;
        let daemon = remote::ServerCheck {
            uid: super::super::signer::current_uid(),
            origin_of: Arc::new(|pid| {
                assert_eq!(pid, std::process::id() as i32, "the server's own pid");
                crate::proc_tree::Origin::Detached
            }),
        };

        // A process that is not a worker session of this node is refused.
        let r = remote::ask_at(&path, &ask, Duration::from_secs(5), &daemon).await.unwrap();
        assert_eq!(r.outcome, "refused");

        // The session's hook waits until the control plane answers.
        *tree.lock().unwrap() = worker_origin(&sid, Some("homelab"));
        let hook = {
            let (p, a, d) = (path.clone(), ask.clone(), daemon.clone());
            tokio::spawn(async move { remote::ask_at(&p, &a, Duration::from_secs(20), &d).await })
        };
        let l = listed(&c, &sid, 1).await;
        let answer = RemoteAnswer {
            outcome: "pending".into(),
            request: Some(7),
            message: "Approval needed (ADR-040): request #7. End your turn now with exactly: waiting for approval #7".into(),
            action_hash: remote::ask_hashes(&l[0].ask).0,
            manifest_hash: remote::ask_hashes(&l[0].ask).1,
        };
        c.answer(&sid, &l[0].id, &answer).await.unwrap();
        let got = hook.await.unwrap().unwrap();
        assert_eq!(got.outcome(), crate::approvals::Outcome::Pending { request: 7, created: false });

        // The daemon stops while a hook waits: the hook's action is refused
        // and nothing of the ask remains.
        let hook = {
            let (p, a, d) = (path.clone(), ask.clone(), daemon.clone());
            tokio::spawn(async move { remote::ask_at(&p, &a, Duration::from_secs(20), &d).await })
        };
        listed(&c, &sid, 1).await;
        server.abort();
        let e = hook.await.unwrap().unwrap_err();
        assert!(remote::unreachable_text(&e).contains("was not run"));
        assert!(c.approvals(&sid).await.unwrap().is_empty());
    }

    /// The hook's check of the socket's server (review: never run in a
    /// test before): a server of another uid, or one inside a session (a
    /// listener the worker started), gets nothing; the ask is not sent.
    #[tokio::test]
    async fn the_hook_refuses_a_socket_the_daemon_does_not_serve() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.sock");
        let l = bind_asks(&path).unwrap();
        let got = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let server = {
            let got = got.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                loop {
                    let (s, _) = l.accept().await.unwrap();
                    let mut line = String::new();
                    let mut r = tokio::io::BufReader::new(s);
                    let _ = tokio::time::timeout(Duration::from_millis(500), r.read_line(&mut line)).await;
                    got.lock().unwrap().push(line);
                }
            })
        };
        let ask = delete_ask(None, 5).ask;
        let me = super::super::signer::current_uid();
        let check = |uid, origin: crate::proc_tree::Origin| remote::ServerCheck {
            uid,
            origin_of: Arc::new(move |pid| {
                assert_eq!(pid, std::process::id() as i32);
                origin.clone()
            }),
        };
        let e = remote::ask_at(&path, &ask, Duration::from_secs(2), &check(me + 1, crate::proc_tree::Origin::Detached))
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("another user"), "{e:#}");
        let e = remote::ask_at(&path, &ask, Duration::from_secs(2), &check(me, worker_origin("s", Some("homelab"))))
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("inside a session"), "{e:#}");
        let e = remote::ask_at(&path, &ask, Duration::from_secs(2), &check(me, crate::proc_tree::Origin::Unknown("x".into())))
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("could not be identified"), "{e:#}");
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(got.lock().unwrap().iter().all(|l| l.is_empty()), "the ask reached a server the hook refused");
        server.abort();
    }

    /// Review L4: an ask line of exactly the size limit is read and held,
    /// not dropped by the probe.
    #[tokio::test]
    async fn an_ask_of_the_largest_size_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, _host) = test_node(dir.path(), &signer, 4);
        let askers = Arc::new(SharedAsker(std::sync::Mutex::new(None)));
        let state = state.with_askers(askers.clone());
        let addr = crate::node::client::tests::start(state.clone()).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let s = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: TASK.into(), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
            .await
            .unwrap();
        let sid = s.session_id.clone();
        *askers.0.lock().unwrap() = Some(Asker { task_id: TASK.into(), session_id: sid.clone() });
        let path = remote::socket_path(dir.path());
        let server = tokio::spawn(serve_asks(state.clone(), bind_asks(&path).unwrap()));
        // Pad the delete's reasons until the line is exactly the limit.
        let mut req = delete_ask(None, 20);
        let base = serde_json::to_vec(&req).unwrap().len();
        let remote::NodeAsk::Delete { request } = &mut req.ask else { unreachable!() };
        request.reasons[0].push_str(&"x".repeat(remote::MAX_ASK_BYTES - base));
        assert_eq!(serde_json::to_vec(&req).unwrap().len(), remote::MAX_ASK_BYTES);
        let hook = {
            let (p, a) = (path.clone(), req.ask.clone());
            let check = remote::ServerCheck { origin_of: Arc::new(|_| crate::proc_tree::Origin::Detached), ..remote::ServerCheck::live() };
            tokio::spawn(async move { remote::ask_at(&p, &a, Duration::from_secs(20), &check).await })
        };
        let l = listed(&c, &sid, 1).await;
        let (ah, mh) = remote::ask_hashes(&l[0].ask);
        let answer = RemoteAnswer { outcome: "refused".into(), request: None, message: "no".into(), action_hash: ah, manifest_hash: mh };
        c.answer(&sid, &l[0].id, &answer).await.unwrap();
        assert_eq!(hook.await.unwrap().unwrap(), answer);
        server.abort();
    }

}
