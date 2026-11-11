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
//! The daemon closes every session it started when it stops: a session
//! whose daemon restarted has no reader, and the control plane marks its
//! task failed.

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

/// Starts worker sessions.
#[async_trait]
pub trait SessionHost: Send + Sync {
    async fn spawn_worker(&self, req: &SpawnWorker, workdir: &Path) -> Result<Box<dyn HostedSession>>;
}

/// The real backend: `tasks::worker_profile` + `Session`.
pub struct LiveHost {
    pub settings: Settings,
    pub workspace_root: PathBuf,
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
        let p = crate::tasks::worker_profile(&self.settings, &self.workspace_root, workdir, &req.task_id, profile);
        let (session, ask) = p.spawn().await?;
        Ok(Box::new(LiveSession { session, ask }))
    }
}

// ── state ───────────────────────────────────────────────────────────────

struct Entry {
    owner: String,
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
}

impl NodeState {
    pub fn new(
        cfg: NodesConfig,
        workspace_root: PathBuf,
        host: Arc<dyn SessionHost>,
        identity: Arc<dyn IdentityProvider>,
    ) -> Arc<Self> {
        let skew = cfg.clock_skew_secs;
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
        })
    }

    async fn active(&self) -> u32 {
        self.sessions.lock().await.len() as u32 + self.spawning.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Close every session (daemon shutdown).
    pub async fn close_all(&self) {
        let all: Vec<Arc<Entry>> = self.sessions.lock().await.drain().map(|(_, e)| e).collect();
        for e in all {
            if let Some(s) = e.session.lock().await.take() {
                s.close().await;
            }
        }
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

/// Check one request: tailnet peer, caller entry, signature, freshness.
pub async fn authenticate(
    state: &NodeState,
    peer: SocketAddr,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<String, Refusal> {
    let caller = header(headers, sign::HEADER_CALLER)?;
    let entry = state.cfg.callers.iter().find(|c| c.name == caller).ok_or(Refusal::UnknownCaller)?;
    let ts: i64 = header(headers, sign::HEADER_TIMESTAMP)?
        .parse()
        .map_err(|_| Refusal::MissingHeader(sign::HEADER_TIMESTAMP))?;
    let nonce = header(headers, sign::HEADER_NONCE)?;
    let signature = header(headers, sign::HEADER_SIGNATURE)?;
    // The tailnet identity of the connection first: a peer that is not the
    // caller's machine never reaches the signature check.
    let who = match state.identity.whois(peer).await {
        Ok(Some(w)) => w,
        Ok(None) => return Err(Refusal::NotFromTailnet),
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "node: tailnet identity lookup failed");
            return Err(Refusal::NotFromTailnet);
        }
    };
    if !who.is(&entry.tailscale_node) {
        return Err(Refusal::WrongPeer);
    }
    if let Some(login) = &entry.tailscale_login {
        if who.login.as_deref() != Some(login.as_str()) {
            return Err(Refusal::WrongPeer);
        }
    }
    let now = chrono::Utc::now().timestamp();
    let mut nonces = state.nonces.lock().unwrap();
    sign::check(
        &entry.public_key,
        &state.cfg.name,
        caller,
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
    Ok(caller.to_string())
}

async fn auth_layer(
    State(state): State<Arc<NodeState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    let path = parts.uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    match authenticate(&state, peer, &parts.method, &path, &parts.headers, &bytes).await {
        Ok(caller) => {
            parts.extensions.insert(CallerName(caller));
            next.run(Request::from_parts(parts, axum::body::Body::from(bytes))).await
        }
        Err(r) => {
            tracing::warn!(peer = %peer, reason = ?r, path = %path, "node: request refused");
            err(StatusCode::UNAUTHORIZED, "refused")
        }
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
    Json(super::capabilities::health(&state.cfg, active, state.started.elapsed().as_secs())).into_response()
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
    if crate::tasks::WorkerProfile::parse(&req.profile).is_none() {
        return err(StatusCode::BAD_REQUEST, format!("unknown worker profile {:?}", req.profile));
    }
    let workdir = match resolve_workdir(req.workdir.as_deref(), &state.cfg.workdir_root_paths(), &state.workspace_root) {
        Ok(w) => w,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    // Reserve a slot under the sessions lock, so two starts cannot both
    // take the last one.
    let _slot = {
        let map = state.sessions.lock().await;
        let used = map.len() as u32 + state.spawning.load(std::sync::atomic::Ordering::SeqCst);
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
            session: Mutex::new(Some(session)),
            transcript,
            ino: std::sync::Mutex::new(ino),
            last_seen: std::sync::Mutex::new(Instant::now()),
        }),
    );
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
            let mut ino = e.ino.lock().unwrap();
            if *ino == 0 {
                *ino = std::fs::metadata(&e.transcript).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).unwrap_or(0);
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
    if let Err(r) = entry_for(&state, &caller, &id).await {
        return r;
    }
    let e = state.sessions.lock().await.remove(&id);
    if let Some(e) = e {
        if let Some(s) = e.session.lock().await.take() {
            s.close().await;
        }
        tracing::info!(session = %id, caller = %caller, "node: session closed");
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

/// Serve on `listener` until `shutdown` resolves; then close every session.
pub async fn serve(
    state: Arc<NodeState>,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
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
    let r = axum::serve(listener, app).with_graceful_shutdown(shutdown).await;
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

    pub struct FakeHost {
        pub dir: PathBuf,
        pub spawned: AtomicUsize,
        pub alive: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl SessionHost for FakeHost {
        async fn spawn_worker(&self, _req: &SpawnWorker, _workdir: &Path) -> Result<Box<dyn HostedSession>> {
            self.spawned.fetch_add(1, Ordering::SeqCst);
            let id = uuid::Uuid::new_v4().to_string();
            Ok(Box::new(FakeSession { path: self.dir.join(format!("{id}.jsonl")), id, alive: self.alive.clone() }))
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
        cfg.callers = vec![NodeCaller {
            name: "mac".into(),
            tailscale_node: "mac.example-tailnet.ts.net".into(),
            tailscale_login: None,
            public_key: signer.public_key_b64(),
        }];
        let mut ids = Fixed::default();
        ids.peers.insert(
            CONTROL_IP.parse().unwrap(),
            PeerIdentity { node: "mac.example-tailnet.ts.net".into(), host: "mac".into(), login: None, tags: vec![] },
        );
        let host = Arc::new(FakeHost {
            dir: dir.to_path_buf(),
            spawned: AtomicUsize::new(0),
            alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        });
        (NodeState::new(cfg, dir.to_path_buf(), host.clone(), Arc::new(ids)), host)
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
        let s = host.spawn_worker(&SpawnWorker { task_id: "a".repeat(32), profile: "agentic".into(), workdir: None }, dir.path()).await.unwrap();
        let id = s.session_id().to_string();
        state.sessions.lock().await.insert(
            id.clone(),
            Arc::new(Entry {
                owner: "mac".into(),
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
}
