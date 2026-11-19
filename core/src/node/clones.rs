//! An item's clone on a node (ADR-049 §3.2, runs package P4): the daemon's
//! clone routes.
//!
//! Every route here is in the daemon's router behind `server::auth_layer`:
//! tailnet peer, configured caller, caller's machine and instance kind are
//! checked before the body is read, then the signature. A clone belongs to
//! the caller that reserved it; another caller gets 404.
//!
//! **Where a clone lives.** In the node's first `[nodes] workdir_roots`
//! entry (canonical, outside the node's workspace root), with the layout
//! of the control plane (`crate::work::git`): `<root>/<owner>__<name>/
//! mirror.git` is the node's own mirror of the repository, fed only by
//! bundles, and `<root>/<owner>__<name>/clone-<id>` is the clone. The path
//! is derived from the clone id by the daemon, never taken from a request.
//! Before each use the daemon checks that the path resolves to itself (no
//! symlink in any component), lies inside the root, and (after prepare) is
//! the directory it made, by device and inode.
//!
//! **The marker.** Each clone has a record in `memory/node/clones/<id>.json`
//! (mode 0600, outside the roots), written when it is reserved and
//! completed at prepare with the directory's device and inode. Delete
//! removes only the directory of that record, and only when it is still
//! that directory; nothing is ever removed by a name pattern.
//!
//! **Git.** Nucleus runs git in a clone only at prepare
//! (`git::prepare_clone_at`), before any agent can work in it; prepare runs
//! once per clone. Collect reads the clone only through `git::import` (the
//! descriptor-relative, no-follow walk, the private snapshot and the import
//! limits, which the control plane sends), into the node's mirror. Run
//! names only the repository and the kind of command (build or tests); the
//! command comes from this node's own settings (`[[work.repos]]`, on an
//! installed node a root-owned file the workspace user cannot change), and
//! a request carrying a command is refused. It runs with the rules of
//! `git::run_command`: `sh -c` of that one configured string, no other
//! argument, nothing from the request in it, its own process group, the
//! session variables removed, a time limit. Collect, run and delete are refused while a session of this
//! daemon works in the clone.

use super::server::{err, write_private_json, CallerName, NodeState};
use super::{BundleChunk, CloneCollect, CloneCollected, CloneCreate, CloneCreated, ClonePrepare, ClonePrepared, CloneRan, CloneRun};
use crate::work::bundle as wb;
use crate::work::git::{self, CommitSpec, ImportRefused, Remote};
use anyhow::{bail, Context, Result};
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Most clones (reserved or made) a node keeps at once.
pub const MAX_CLONES: usize = 64;
/// Longest command run in a clone.
pub const MAX_RUN_SECS: u64 = 24 * 60 * 60;
/// Longest command text.
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
/// Longest commit message of a collect.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// A reserved clone that was never prepared is removed after this long.
pub const RESERVED_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloneState {
    /// Reserved; the bundle of the base is being received.
    Receiving,
    /// The clone exists.
    Ready,
}

/// The marker of one clone (`memory/node/clones/<id>.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneRecord {
    pub id: String,
    /// The caller that reserved it.
    pub owner: String,
    pub repo: String,
    pub base_sha: String,
    /// The clone's folder, derived from the id.
    pub path: PathBuf,
    pub state: CloneState,
    /// Bytes of the base bundle received.
    pub received: u64,
    /// Device and inode of the folder prepare made.
    #[serde(default)]
    pub dev: u64,
    #[serde(default)]
    pub ino: u64,
    /// Length of the collected commit's bundle (0: none).
    #[serde(default)]
    pub out_len: u64,
    pub created_unix: i64,
}

impl CloneRecord {
    /// The number `git::import` uses for this clone's scratch folder and
    /// mirror ref (`refs/nucleus/item-<n>`): from the random id, so two
    /// clones never share one.
    fn import_number(&self) -> i64 {
        i64::from_str_radix(&self.id[..15], 16).unwrap_or(1)
    }

    fn base_ref(&self) -> String {
        format!("refs/nucleus/base/{}", self.id)
    }
}

/// A refused clone request: status and message.
struct Refused(StatusCode, String);

impl Refused {
    fn bad(m: impl Into<String>) -> Self {
        Refused(StatusCode::BAD_REQUEST, m.into())
    }
    fn conflict(m: impl Into<String>) -> Self {
        Refused(StatusCode::CONFLICT, m.into())
    }
    fn into_response(self) -> Response {
        err(self.0, self.1)
    }
}

impl From<anyhow::Error> for Refused {
    fn from(e: anyhow::Error) -> Self {
        Refused(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

type Answer<T> = std::result::Result<T, Refused>;

fn records_dir(state: &NodeState) -> PathBuf {
    state.state_dir().join("clones")
}

fn record_path(state: &NodeState, id: &str) -> PathBuf {
    records_dir(state).join(format!("{id}.json"))
}

fn in_bundle(state: &NodeState, id: &str) -> PathBuf {
    records_dir(state).join(format!("{id}.in.bundle"))
}

fn out_bundle(state: &NodeState, id: &str) -> PathBuf {
    records_dir(state).join(format!("{id}.out.bundle"))
}

fn save(state: &NodeState, rec: &CloneRecord) -> Result<()> {
    write_private_json(&record_path(state, &rec.id), rec)
}

/// The caller's own clone record, or 404.
fn load(state: &NodeState, caller: &str, id: &str) -> Answer<CloneRecord> {
    let not_found = || Refused(StatusCode::NOT_FOUND, "no such clone".into());
    if !super::is_clone_id(id) {
        return Err(not_found());
    }
    let bytes = std::fs::read(record_path(state, id)).map_err(|_| not_found())?;
    let rec: CloneRecord = serde_json::from_slice(&bytes).map_err(|e| Refused::from(anyhow::anyhow!("the clone record is unreadable: {e}")))?;
    if rec.id != id || rec.owner != caller {
        return Err(not_found());
    }
    Ok(rec)
}

fn all_records(state: &NodeState) -> Vec<CloneRecord> {
    let Ok(rd) = std::fs::read_dir(records_dir(state)) else { return vec![] };
    rd.flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<CloneRecord>(&b).ok())
        .collect()
}

/// The lock named `key` (one per clone, one per repository mirror).
fn lock_of(state: &NodeState, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut m = state.clone_locks.lock().unwrap();
    m.retain(|_, l| Arc::strong_count(l) > 1);
    m.entry(key.to_string()).or_default().clone()
}

/// The folder the node keeps clones in: its first `[nodes] workdir_roots`
/// entry, canonical, an existing directory outside the node's workspace
/// root.
pub fn clones_root(state: &NodeState) -> Result<PathBuf> {
    let roots = state.cfg.workdir_root_paths();
    let Some(first) = roots.first() else {
        bail!("this node has no [nodes] workdir_roots; it keeps no clones");
    };
    let root = first.canonicalize().with_context(|| format!("the clone root {} does not exist", first.display()))?;
    if !root.is_dir() {
        bail!("the clone root {} is not a directory", root.display());
    }
    git::check_clones_dir(&root, &state.workspace_root)?;
    Ok(root)
}

/// The node's mirror of `repo`, and the remote it records (itself: the node
/// mirror is fed only by bundles and never fetches).
fn node_mirror(root: &Path, repo: &str) -> (PathBuf, Remote) {
    let mirror = git::mirror_path(root, repo);
    let remote = Remote { url: mirror.to_string_lossy().into_owned(), gh: None };
    (mirror, remote)
}

/// The path rule of every clone route: `path` resolves to itself (no
/// symlink in any component), lies strictly inside `root`, is a directory,
/// and, when `dev_ino` is given, is that directory.
pub fn check_clone_path(path: &Path, root: &Path, dev_ino: Option<(u64, u64)>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !path.is_absolute() {
        bail!("the clone path is not absolute");
    }
    let real = path.canonicalize().with_context(|| format!("the clone {} does not exist", path.display()))?;
    if real != path {
        bail!("the clone path {} goes through a symlink; refused", path.display());
    }
    if !real.starts_with(root) || real == root {
        bail!("the clone path {} is outside this node's clone root", path.display());
    }
    let meta = std::fs::symlink_metadata(&real)?;
    if !meta.is_dir() {
        bail!("the clone path {} is not a directory", path.display());
    }
    if let Some((dev, ino)) = dev_ino {
        if (meta.dev(), meta.ino()) != (dev, ino) {
            bail!("the folder at {} is not the clone this node made; refused", path.display());
        }
    }
    Ok(())
}

/// Refuse when a session of this daemon works in the clone.
async fn not_busy(state: &NodeState, rec: &CloneRecord) -> Answer<()> {
    if state.session_workdirs().await.iter().any(|w| w.starts_with(&rec.path)) {
        return Err(Refused::conflict("a worker session works in this clone"));
    }
    Ok(())
}

/// The record's folder, checked against the path rule.
fn checked_ready(state: &NodeState, rec: &CloneRecord) -> Answer<PathBuf> {
    if rec.state != CloneState::Ready {
        return Err(Refused::conflict("the clone is not prepared"));
    }
    let root = clones_root(state)?;
    check_clone_path(&rec.path, &root, Some((rec.dev, rec.ino))).map_err(|e| Refused(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")))?;
    Ok(rec.path.clone())
}

fn reply<T: Serialize>(r: Answer<T>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── handlers ────────────────────────────────────────────────────────────

pub async fn create(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    Json(req): Json<CloneCreate>,
) -> Response {
    reply(create_in(&state, &caller, req).await)
}

async fn create_in(state: &NodeState, caller: &str, req: CloneCreate) -> Answer<CloneCreated> {
    git::check_repo_name(&req.repo).map_err(|e| Refused::bad(format!("{e:#}")))?;
    if !wb::is_oid(&req.base_sha) || req.candidates.len() > wb::MAX_CANDIDATES || req.candidates.iter().any(|c| !wb::is_oid(c)) {
        return Err(Refused::bad("the base and the candidates must be object ids"));
    }
    let root = clones_root(state).map_err(|e| Refused::conflict(format!("{e:#}")))?;
    sweep_reserved(state);
    if all_records(state).len() >= MAX_CLONES {
        return Err(Refused(StatusCode::SERVICE_UNAVAILABLE, format!("this node keeps {MAX_CLONES} clones already")));
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let repo_dir = git::repo_dir(&root, &req.repo);
    if std::fs::symlink_metadata(&repo_dir).is_ok() && repo_dir.canonicalize().ok().as_deref() != Some(repo_dir.as_path()) {
        return Err(Refused(StatusCode::UNPROCESSABLE_ENTITY, format!("{} goes through a symlink; refused", repo_dir.display())));
    }
    let path = repo_dir.join(format!("clone-{id}"));
    let (mirror, remote) = node_mirror(&root, &req.repo);
    let (has_base, have) = {
        let lock = lock_of(state, &format!("repo:{}", req.repo));
        let _g = lock.lock().await;
        if mirror.join("objects").is_dir() {
            git::reset_mirror(&mirror, &remote).await?;
            let has = !wb::have_commits(&mirror, std::slice::from_ref(&req.base_sha)).await?.is_empty();
            (has, wb::have_commits(&mirror, &req.candidates).await?)
        } else {
            (false, vec![])
        }
    };
    let rec = CloneRecord {
        id: id.clone(),
        owner: caller.to_string(),
        repo: req.repo,
        base_sha: req.base_sha,
        path: path.clone(),
        state: CloneState::Receiving,
        received: 0,
        dev: 0,
        ino: 0,
        out_len: 0,
        created_unix: chrono::Utc::now().timestamp(),
    };
    save(state, &rec)?;
    tracing::info!(clone = %id, caller = %caller, "node: clone reserved");
    Ok(CloneCreated { clone_id: id, path: path.to_string_lossy().into_owned(), has_base, have })
}

/// Remove reserved clones that were never prepared (their bundle file and
/// record; they have no folder).
fn sweep_reserved(state: &NodeState) {
    let now = chrono::Utc::now().timestamp();
    for rec in all_records(state) {
        if rec.state == CloneState::Receiving && now - rec.created_unix > RESERVED_MAX_AGE.as_secs() as i64 && super::is_clone_id(&rec.id) {
            let _ = std::fs::remove_file(in_bundle(state, &rec.id));
            let _ = std::fs::remove_file(record_path(state, &rec.id));
        }
    }
}

pub async fn upload(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(chunk): Json<BundleChunk>,
) -> Response {
    reply(upload_in(&state, &caller, &id, chunk).await)
}

async fn upload_in(state: &NodeState, caller: &str, id: &str, chunk: BundleChunk) -> Answer<serde_json::Value> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let lock = lock_of(state, &format!("clone:{id}"));
    let _g = lock.lock().await;
    let mut rec = load(state, caller, id)?;
    if rec.state != CloneState::Receiving {
        return Err(Refused::conflict("the clone is already prepared"));
    }
    if chunk.offset != rec.received {
        return Err(Refused::conflict(format!("expected the part at offset {}", rec.received)));
    }
    let data = B64.decode(chunk.data.as_bytes()).map_err(|_| Refused::bad("the part is not base64"))?;
    if data.is_empty() || data.len() > wb::UPLOAD_CHUNK_BYTES {
        return Err(Refused::bad("the part is empty or too large"));
    }
    if rec.received + data.len() as u64 > wb::MAX_BASE_BUNDLE_BYTES {
        return Err(Refused::bad("the bundle is larger than this node accepts"));
    }
    let path = in_bundle(state, id);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(rec.received == 0)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .context("opening the bundle file")?;
    if f.metadata().context("reading the bundle file")?.len() != rec.received {
        return Err(Refused::conflict("the bundle file does not match the record"));
    }
    f.write_all(&data).context("writing the bundle file")?;
    rec.received += data.len() as u64;
    save(state, &rec)?;
    Ok(serde_json::json!({ "received": rec.received }))
}

pub async fn prepare(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(req): Json<ClonePrepare>,
) -> Response {
    reply(prepare_in(&state, &caller, &id, req).await)
}

async fn prepare_in(state: &NodeState, caller: &str, id: &str, req: ClonePrepare) -> Answer<ClonePrepared> {
    let lock = lock_of(state, &format!("clone:{id}"));
    let _g = lock.lock().await;
    let mut rec = load(state, caller, id)?;
    // Once per clone: git runs in the folder only here, before any agent.
    if rec.state != CloneState::Receiving {
        return Err(Refused::conflict("the clone is already prepared; prepare runs once"));
    }
    if let Some(b) = &req.branch {
        git::check_branch_name(b).map_err(|e| Refused::bad(format!("{e:#}")))?;
    }
    let bundle = in_bundle(state, id);
    if req.bundle_len != rec.received {
        return Err(Refused::bad(format!("{} bundle bytes were received, not {}", rec.received, req.bundle_len)));
    }
    if req.bundle_len > 0 && sha256_file(&bundle)? != req.bundle_sha256 {
        return Err(Refused::bad("the received bundle does not match its digest"));
    }
    let root = clones_root(state).map_err(|e| Refused::conflict(format!("{e:#}")))?;
    let (mirror, remote) = node_mirror(&root, &rec.repo);
    let repo_dir = git::repo_dir(&root, &rec.repo);
    let rlock = lock_of(state, &format!("repo:{}", rec.repo));
    let _rg = rlock.lock().await;
    std::fs::create_dir_all(&repo_dir).context("creating the repository folder")?;
    if repo_dir.canonicalize().ok().as_deref() != Some(repo_dir.as_path()) {
        return Err(Refused(StatusCode::UNPROCESSABLE_ENTITY, format!("{} goes through a symlink; refused", repo_dir.display())));
    }
    git::reset_mirror(&mirror, &remote).await?;
    if req.bundle_len > 0 {
        wb::receive_base(&mirror, &bundle, &rec.base_sha, &rec.base_ref()).await.map_err(|e| Refused::bad(format!("{e:#}")))?;
    } else if wb::have_commits(&mirror, std::slice::from_ref(&rec.base_sha)).await?.is_empty() {
        return Err(Refused::bad("this node's mirror lacks the base and no bundle was sent"));
    } else {
        wb::set_ref(&mirror, &rec.base_ref(), Some(&rec.base_sha)).await?;
    }
    // The clone of an item, as the control plane makes one
    // (`git::prepare_clone_at`: detached at the base), then the requested
    // branch at the base; all before any agent works in it.
    let made = match git::prepare_clone_at(&mirror, &rec.path, &rec.base_sha, &rec.base_ref()).await {
        Ok(()) => match &req.branch {
            Some(b) => match git::git(&rec.path, &["switch", "--quiet", "-c", b]).await {
                Ok(o) if o.ok => Ok(()),
                Ok(o) => Err(anyhow::anyhow!("creating the branch failed: {}", o.stderr)),
                Err(e) => Err(e),
            },
            None => Ok(()),
        },
        Err(e) => Err(e),
    };
    let checked = made.and_then(|_| check_clone_path(&rec.path, &root, None));
    if let Err(e) = checked {
        // Only the folder this call made, at the derived path.
        if std::fs::symlink_metadata(&rec.path).map(|m| m.is_dir()).unwrap_or(false) {
            let _ = git::remove_clone(&rec.path);
        }
        return Err(Refused::from(e));
    }
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&rec.path).context("reading the clone folder")?;
        rec.dev = meta.dev();
        rec.ino = meta.ino();
    }
    rec.state = CloneState::Ready;
    save(state, &rec)?;
    let _ = std::fs::remove_file(&bundle);
    tracing::info!(clone = %id, caller = %caller, "node: clone prepared");
    Ok(ClonePrepared { path: rec.path.to_string_lossy().into_owned(), base_sha: rec.base_sha })
}

pub async fn collect(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(req): Json<CloneCollect>,
) -> Response {
    reply(collect_in(&state, &caller, &id, req).await)
}

/// A text for a commit identity: no control character, no `<` or `>`.
fn ident_ok(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(|c| c.is_control() || c == '<' || c == '>')
}

async fn collect_in(state: &NodeState, caller: &str, id: &str, req: CloneCollect) -> Answer<CloneCollected> {
    if !ident_ok(&req.author_name) || !ident_ok(&req.author_email) {
        return Err(Refused::bad("the commit identity is not usable"));
    }
    if req.message.trim().is_empty() || req.message.len() > MAX_MESSAGE_BYTES || req.message.contains('\0') {
        return Err(Refused::bad("the commit message is empty, too long or has a NUL"));
    }
    let lock = lock_of(state, &format!("clone:{id}"));
    let _g = lock.lock().await;
    let mut rec = load(state, caller, id)?;
    let path = checked_ready(state, &rec)?;
    not_busy(state, &rec).await?;
    let root = clones_root(state)?;
    let (mirror, remote) = node_mirror(&root, &rec.repo);
    let rlock = lock_of(state, &format!("repo:{}", rec.repo));
    let _rg = rlock.lock().await;
    let spec = CommitSpec { author_name: req.author_name, author_email: req.author_email, message: req.message };
    let limits = wb::import_limits(&req.limits);
    let out = out_bundle(state, id);
    let _ = std::fs::remove_file(&out);
    rec.out_len = 0;
    let imported = git::import(&mirror, &remote, &path, &rec.base_sha, rec.import_number(), &spec, &limits).await;
    let answer = match imported {
        Err(e) => match e.downcast_ref::<ImportRefused>() {
            Some(r) => CloneCollected { commit: None, bundle_len: 0, bundle_sha256: String::new(), refused: Some(r.0.clone()) },
            None => return Err(Refused::from(e)),
        },
        Ok(None) => CloneCollected { commit: None, bundle_len: 0, bundle_sha256: String::new(), refused: None },
        Ok(Some(_)) => {
            let commit = wb::commit_bundle(&mirror, &git::item_ref(rec.import_number()), &rec.base_sha, &out).await?;
            rec.out_len = std::fs::metadata(&out).context("reading the bundle")?.len();
            CloneCollected { commit: Some(commit), bundle_len: rec.out_len, bundle_sha256: sha256_file(&out)?, refused: None }
        }
    };
    save(state, &rec)?;
    Ok(answer)
}

#[derive(Debug, Deserialize)]
pub struct OffsetQuery {
    offset: u64,
}

pub async fn download(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Query(q): Query<OffsetQuery>,
) -> Response {
    reply(download_in(&state, &caller, &id, q.offset).await)
}

async fn download_in(state: &NodeState, caller: &str, id: &str, offset: u64) -> Answer<BundleChunk> {
    use std::io::{Read, Seek, SeekFrom};
    let lock = lock_of(state, &format!("clone:{id}"));
    let _g = lock.lock().await;
    let rec = load(state, caller, id)?;
    if rec.out_len == 0 {
        return Err(Refused::conflict("no collected bundle"));
    }
    if offset > rec.out_len {
        return Err(Refused::bad("the offset is past the bundle"));
    }
    let mut f = std::fs::File::open(out_bundle(state, id)).context("opening the bundle")?;
    if f.metadata().context("reading the bundle")?.len() != rec.out_len {
        return Err(Refused::conflict("the bundle file does not match the record"));
    }
    f.seek(SeekFrom::Start(offset)).context("reading the bundle")?;
    let mut buf = Vec::new();
    f.take(wb::DOWNLOAD_CHUNK_BYTES as u64).read_to_end(&mut buf).context("reading the bundle")?;
    let last = offset + buf.len() as u64 >= rec.out_len;
    Ok(BundleChunk { offset, data: B64.encode(&buf), last })
}

pub async fn run(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
    Json(req): Json<CloneRun>,
) -> Response {
    reply(run_in(&state, &caller, &id, req).await)
}

async fn run_in(state: &NodeState, caller: &str, id: &str, req: CloneRun) -> Answer<CloneRan> {
    if req.timeout_secs == 0 || req.timeout_secs > MAX_RUN_SECS {
        return Err(Refused::bad(format!("the time limit must be 1 to {MAX_RUN_SECS} seconds")));
    }
    let lock = lock_of(state, &format!("clone:{id}"));
    let _g = lock.lock().await;
    let rec = load(state, caller, id)?;
    if req.repo != rec.repo {
        return Err(Refused::bad("the request names another repository than the clone's"));
    }
    let Some((command, env_pass)) = super::configured_command(&state.repo_commands, &rec.repo, req.kind) else {
        return Err(Refused::conflict(format!("this node's settings have no {:?} command for {}", req.kind, rec.repo)));
    };
    if command.len() > MAX_COMMAND_BYTES || command.contains('\0') {
        return Err(Refused::conflict("the configured command is too long or has a NUL"));
    }
    let path = checked_ready(state, &rec)?;
    not_busy(state, &rec).await?;
    // The command's environment: the main rule of `git::run_command`
    // (`git::COMMAND_ENV` and the repository's `env_pass`).
    let r = git::run_command(&path, Some(&command), Duration::from_secs(req.timeout_secs), &env_pass).await?;
    Ok(CloneRan { status: r.status.to_string(), output: r.output })
}

pub async fn delete(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    match delete_in(&state, &caller, &id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn delete_in(state: &NodeState, caller: &str, id: &str) -> Answer<()> {
    let lock = lock_of(state, &format!("clone:{id}"));
    let _g = lock.lock().await;
    let rec = load(state, caller, id)?;
    not_busy(state, &rec).await?;
    if rec.state == CloneState::Ready {
        // Only the folder prepare made, and only when it is still that
        // folder at the derived path; a symlink or another folder there is
        // left alone and the delete is refused.
        let path = checked_ready(state, &rec)?;
        std::fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    if let Ok(root) = clones_root(state) {
        let (mirror, _) = node_mirror(&root, &rec.repo);
        if mirror.join("objects").is_dir() {
            let rlock = lock_of(state, &format!("repo:{}", rec.repo));
            let _rg = rlock.lock().await;
            let _ = wb::set_ref(&mirror, &rec.base_ref(), None).await;
            let _ = wb::set_ref(&mirror, &git::item_ref(rec.import_number()), None).await;
        }
    }
    let _ = std::fs::remove_file(in_bundle(state, id));
    let _ = std::fs::remove_file(out_bundle(state, id));
    std::fs::remove_file(record_path(state, id)).context("removing the clone record")?;
    tracing::info!(clone = %id, caller = %caller, "node: clone deleted");
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
