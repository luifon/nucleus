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
}

#[async_trait]
impl HostedSession for LiveSession {
    fn session_id(&self) -> &str {
        self.session.session_id()
    }
    fn tmux_target(&self) -> &str {
        self.session.tmux_target()
    }
    fn transcript_path(&self) -> &Path {
        self.session.transcript_path()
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
        let p = crate::tasks::worker_profile(
            &self.settings,
            &self.workspace_root,
            workdir,
            &req.task_id,
            profile,
            Some(&self.settings.nodes.name),
        );
        let (session, ask) = p.spawn().await?;
        Ok(Box::new(LiveSession { session, ask }))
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
        })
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

    /// Daemon sessions, starts in progress and this machine's own running
    /// tasks.
    async fn active(&self) -> u32 {
        let own = self.host.local_tasks().await;
        self.sessions.lock().await.len() as u32 + self.spawning.load(std::sync::atomic::Ordering::SeqCst) + own
    }

    fn records_path(&self) -> PathBuf {
        self.state_dir.join("sessions.json")
    }

    /// Write the record of every live session (atomically, mode 0600).
    async fn save_records(&self) {
        let recs: Vec<SessionRecord> = {
            let map = self.sessions.lock().await;
            let mut v: Vec<SessionRecord> = map
                .iter()
                .map(|(id, e)| SessionRecord {
                    session_id: id.clone(),
                    task_id: e.task_id.clone(),
                    owner: e.owner.clone(),
                    tmux_target: e.tmux_target.clone(),
                    transcript_path: e.transcript.clone(),
                    ino: *e.ino.lock().unwrap(),
                })
                .collect();
            v.sort_by(|a, b| a.session_id.cmp(&b.session_id));
            v
        };
        if let Err(e) = write_private_json(&self.records_path(), &recs) {
            tracing::error!(err = %format!("{e:#}"), "node: writing the session records failed");
        }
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
    Ok(entry)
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
            parts.extensions.insert(CallerName(caller));
            next.run(Request::from_parts(parts, axum::body::Body::from(bytes))).await
        }
        Err(r) => refuse(r),
    }
}

// ── handlers ────────────────────────────────────────────────────────────

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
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
    match tokio::task::spawn_blocking(move || super::capabilities::detect(&cfg, active)).await {
        Ok(c) => Json(c).into_response(),
        Err(e) => internal(e.into()),
    }
}

async fn health(State(state): State<Arc<NodeState>>) -> Response {
    let active = state.active().await;
    let mut h = super::capabilities::health(&state.cfg, active, state.started.elapsed().as_secs());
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
    Json(req): Json<SpawnWorker>,
) -> Response {
    if !super::is_task_id(&req.task_id) {
        return err(StatusCode::BAD_REQUEST, "task_id must be a full task id");
    }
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
    let workdir = match resolve_workdir(req.workdir.as_deref(), &state.cfg.workdir_root_paths(), &state.workspace_root) {
        Ok(w) => w,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    // Reserve a slot under the sessions lock, so two starts cannot both
    // take the last one.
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
        }),
    );
    state.save_records().await;
    Json(out).into_response()
}

/// The caller's own session, or a 404 response.
async fn entry_for(state: &NodeState, caller: &str, id: &str) -> std::result::Result<Arc<Entry>, Response> {
    let not_found = || err(StatusCode::NOT_FOUND, "no such session");
    if !super::is_session_id(id) {
        return Err(not_found());
    }
    let e = state.sessions.lock().await.get(id).cloned().ok_or_else(not_found)?;
    if e.owner != caller {
        return Err(not_found());
    }
    *e.last_seen.lock().unwrap() = Instant::now();
    Ok(e)
}

async fn submit(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(req): Json<TypeText>,
) -> Response {
    let e = match entry_for(&state, &caller, &id).await {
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
            if learned {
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
    let e = match entry_for(&state, &caller, &id).await {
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
    // A session ended at the daemon's start: its worker learns it at once.
    if state.ended.lock().unwrap().get(&id).is_some_and(|o| *o == caller) {
        return Json(TranscriptChunk { chunk: String::new(), end: q.offset, replaced: false, alive: false })
            .into_response();
    }
    let e = match entry_for(&state, &caller, &id).await {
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
            Json(c).into_response()
        }
        Err(x) => internal(x),
    }
}

async fn close(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    {
        let mut ended = state.ended.lock().unwrap();
        if ended.get(&id).is_some_and(|o| *o == caller) {
            ended.remove(&id);
            return StatusCode::NO_CONTENT.into_response();
        }
    }
    if let Err(r) = entry_for(&state, &caller, &id).await {
        return r;
    }
    let e = state.sessions.lock().await.remove(&id);
    if let Some(e) = e {
        if let Some(s) = e.session.lock().await.take() {
            s.close().await;
        }
        tracing::info!(session = %id, caller = %caller, "node: session closed");
        state.save_records().await;
    }
    StatusCode::NO_CONTENT.into_response()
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
    let none = |replaced| TranscriptChunk { chunk: String::new(), end: offset, replaced, alive: true };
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
    })
}

// ── router and serve ────────────────────────────────────────────────────

pub fn router(state: Arc<NodeState>) -> Router {
    Router::new()
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/health", get(health))
        .route("/v1/sessions", post(spawn_session))
        .route("/v1/sessions/{id}/submit", post(submit))
        .route("/v1/sessions/{id}/ask", post(ask))
        .route("/v1/sessions/{id}/transcript", get(transcript))
        .route("/v1/sessions/{id}", axum::routing::delete(close))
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

fn write_private_json<T: serde::Serialize>(path: &Path, v: &T) -> Result<()> {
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
    state.reconcile().await;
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
            writeln!(f, "{}", serde_json::json!({"type":"user","origin":{"kind":"human"},"message":{"content":text}}))?;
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
    }

    impl FakeHost {
        pub fn new(dir: &Path) -> Self {
            Self { dir: dir.to_path_buf(), alive: Arc::new(std::sync::atomic::AtomicBool::new(true)), ..Default::default() }
        }
    }

    #[async_trait]
    impl SessionHost for FakeHost {
        async fn spawn_worker(&self, _req: &SpawnWorker, _workdir: &Path) -> Result<Box<dyn HostedSession>> {
            self.spawned.fetch_add(1, Ordering::SeqCst);
            self.alive.store(true, Ordering::SeqCst);
            let id = if self.bad_ids.load(Ordering::SeqCst) {
                "../../etc/passwd".to_string()
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            Ok(Box::new(FakeSession { path: self.dir.join(format!("{}.jsonl", id.replace('/', "_"))), id, alive: self.alive.clone() }))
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
    }

    pub const CONTROL_IP: &str = "127.0.0.1";

    /// A node named `homelab` that accepts the caller `mac` from
    /// 127.0.0.1 (as the fake tailnet identity `mac.example-tailnet.ts.net`).
    pub fn test_node(dir: &Path, signer: &Signer, max_sessions: u32) -> (Arc<NodeState>, Arc<FakeHost>) {
        let mut cfg = NodesConfig::default();
        cfg.enabled = true;
        cfg.name = "homelab".into();
        cfg.max_sessions = max_sessions;
        cfg.callers = vec![test_caller(signer)];
        let host = Arc::new(FakeHost::new(dir));
        (NodeState::new(cfg, dir.to_path_buf(), host.clone(), Arc::new(control_identity())).allow_any_peer(), host)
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
    async fn orphans_are_reaped_and_shutdown_closes_all() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let (state, host) = test_node(dir.path(), &signer, 2);
        let s = host.spawn_worker(&SpawnWorker { task_id: "a".repeat(32), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() }, dir.path()).await.unwrap();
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
            .spawn_worker(&SpawnWorker { task_id: "c".repeat(32), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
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
            .spawn_worker(&SpawnWorker { task_id: "d".repeat(32), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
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
            .spawn_worker(&SpawnWorker { task_id: "d".repeat(32), profile: "agentic".into(), workdir: None, posture: "looser".into() })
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
}
