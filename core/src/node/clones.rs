//! An item's clone on a node (ADR-049 §3.2, runs package P4): the daemon's
//! clone routes.
//!
//! Every route here is in the daemon's router behind `server::auth_layer`:
//! tailnet peer, configured caller, caller's machine and instance kind are
//! checked before the body is read, then the signature. A clone belongs to
//! the caller that reserved it; another caller gets 404.
//!
//! **Folders (fix round of P4).** Two separate settings: `[nodes]
//! clone_roots` (the clones; the first is used) and `[nodes] workdir_roots`
//! (other session work). `[nodes] clone_records_dir` holds the records.
//! [`check_folders`] refuses, at the daemon's start and before every clone
//! route, a configuration where a clone root and a session root contain
//! one another, where any root contains the workspace root or the records
//! folder, where the records folder is inside the workspace, or where a
//! clone root is inside the workspace.
//!
//! **Where a clone lives.** `<root>/<owner>__<name>/mirror.git` is the
//! node's own mirror of the repository, fed only by bundles, and
//! `<root>/<owner>__<name>/clone-<id>` is the clone, with the layout of the
//! control plane (`crate::work::git`). Every route recomputes the path from
//! the configured root, the checked repository name and the id at the time
//! of its action ([`clone_path`]), never from a request or a stored path,
//! and checks that it resolves to itself (no symlink in any component),
//! lies inside the root, and (after prepare) is the directory prepare made,
//! by device and inode.
//!
//! **A session in a clone.** A worker session's folder inside a clone root
//! must be exactly the folder of a prepared clone of the same caller
//! ([`session_folder`]): never the mirror, the repository folder, the root,
//! or a folder inside a clone. Collect, run and delete are refused while a
//! session's folder is the clone, is inside it or contains it, and while a
//! run of the clone is going on.
//!
//! **The marker.** Each clone has a record in `<clone_records_dir>/<id>.json`
//! (the folder is created by the daemon with mode 0700, outside every root
//! and outside the workspace, so no session of the node's work can write
//! it), written when it is reserved and completed at prepare with the
//! directory's device and inode. Delete removes only the recomputed folder
//! of that record, and only when it is still that directory; nothing is
//! removed by a name pattern.
//!
//! **Git.** Nucleus runs git in a clone only at prepare
//! (`git::prepare_clone_at`), before any agent can work in it; prepare runs
//! once per clone. Collect reads the clone only through `git::import` (the
//! descriptor-relative, no-follow walk, the private snapshot and the import
//! limits, which the control plane sends), into the node's mirror.
//!
//! **Run.** The request names only the repository and the kind of command
//! (build or tests); the command comes from this node's own settings
//! (`[[work.repos]]`), and a request carrying a command is refused. It runs
//! as a background job (the request returns at once, the caller polls
//! `GET /v1/clones/{id}/run`), at most `[nodes] max_sessions` at once, with
//! the rules of `git::run_command`: `sh -c` of that one configured string,
//! no other argument, the environment of `git::COMMAND_ENV` plus the
//! repository's `env_pass` names, its own process group, a time limit.

use super::server::{err, write_private_json, CallerName, NodeState};
use super::{BundleChunk, CloneCollect, CloneCollected, CloneCreate, CloneCreated, ClonePrepare, ClonePrepared, CloneRan, CloneRun, RunStatus};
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

/// The marker of one clone (`<clone_records_dir>/<id>.json`). It holds no
/// path: every route recomputes the clone's folder ([`clone_path`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneRecord {
    pub id: String,
    /// The caller that reserved it.
    pub owner: String,
    pub repo: String,
    pub base_sha: String,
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

/// The records folder: `[nodes] clone_records_dir`, created by the daemon
/// with mode 0700 (and set to it), a real directory of this user.
fn records_dir(state: &NodeState) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let Some(dir) = state.cfg.clone_records_path() else {
        bail!("this node has no [nodes] clone_records_dir; it keeps no clones");
    };
    if std::fs::symlink_metadata(&dir).is_err() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != super::signer::current_uid() {
        bail!("the clone records folder {} is not a directory of this user", dir.display());
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

fn record_path(state: &NodeState, id: &str) -> Result<PathBuf> {
    Ok(records_dir(state)?.join(format!("{id}.json")))
}

fn in_bundle(state: &NodeState, id: &str) -> Result<PathBuf> {
    Ok(records_dir(state)?.join(format!("{id}.in.bundle")))
}

fn out_bundle(state: &NodeState, id: &str) -> Result<PathBuf> {
    Ok(records_dir(state)?.join(format!("{id}.out.bundle")))
}

fn save(state: &NodeState, rec: &CloneRecord) -> Result<()> {
    write_private_json(&record_path(state, &rec.id)?, rec)
}

/// The caller's own clone record, or 404.
fn load(state: &NodeState, caller: &str, id: &str) -> Answer<CloneRecord> {
    let not_found = || Refused(StatusCode::NOT_FOUND, super::client::NO_SUCH_CLONE.into());
    if !super::is_clone_id(id) {
        return Err(not_found());
    }
    let bytes = std::fs::read(record_path(state, id)?).map_err(|_| not_found())?;
    let rec: CloneRecord = serde_json::from_slice(&bytes).map_err(|e| Refused::from(anyhow::anyhow!("the clone record is unreadable: {e}")))?;
    if rec.id != id || rec.owner != caller || git::check_repo_name(&rec.repo).is_err() {
        return Err(not_found());
    }
    Ok(rec)
}

fn all_records(state: &NodeState) -> Vec<CloneRecord> {
    let Ok(dir) = records_dir(state) else { return vec![] };
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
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

/// `p` canonical where it exists (the rest appended).
fn canon(p: &Path) -> PathBuf {
    let mut existing = p.to_path_buf();
    let mut rest = Vec::new();
    while std::fs::symlink_metadata(&existing).is_err() {
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
            (Some(n), Some(parent)) => {
                rest.push(n);
                existing = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
    let mut out = existing.canonicalize().unwrap_or(existing);
    for n in rest.into_iter().rev() {
        out.push(n);
    }
    out
}

/// One of `a`, `b` contains the other (or they are equal).
pub fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The folder rules of a node's settings (checked at the daemon's start and
/// before every clone route). Pure apart from resolving symlinks.
pub fn check_folders(cfg: &crate::config::NodesConfig, workspace_root: &Path) -> Result<()> {
    let ws = canon(workspace_root);
    let clone_roots: Vec<PathBuf> = cfg.clone_root_paths().iter().map(|p| canon(p)).collect();
    let session_roots: Vec<PathBuf> = cfg.workdir_root_paths().iter().map(|p| canon(p)).collect();
    let records = cfg.clone_records_path().map(|p| canon(&p));
    for r in clone_roots.iter().chain(&session_roots) {
        if !r.is_absolute() {
            bail!("[nodes] root {} is not an absolute path", r.display());
        }
        if ws.starts_with(r) {
            bail!("[nodes] root {} contains the workspace root {}; choose a folder that does not", r.display(), ws.display());
        }
        if let Some(rec) = &records {
            if rec.starts_with(r) {
                bail!("[nodes] root {} contains clone_records_dir {}; choose a folder outside every root", r.display(), rec.display());
            }
        }
    }
    for c in &clone_roots {
        if let Some(s) = session_roots.iter().find(|s| overlaps(c, s)) {
            bail!("[nodes] clone root {} and workdir root {} contain one another; keep them apart", c.display(), s.display());
        }
        if c.starts_with(&ws) {
            bail!("[nodes] clone root {} is inside the workspace root; choose a folder outside it", c.display());
        }
    }
    match &records {
        Some(rec) if !rec.is_absolute() || rec.starts_with(&ws) => {
            bail!("[nodes] clone_records_dir {} must be an absolute folder outside the workspace root", rec.display())
        }
        None if !clone_roots.is_empty() => bail!("[nodes] clone_roots needs [nodes] clone_records_dir"),
        _ => {}
    }
    Ok(())
}

/// The folder the node keeps clones in: its first `[nodes] clone_roots`
/// entry, canonical, an existing directory, with the folder rules holding.
pub fn clones_root(state: &NodeState) -> Result<PathBuf> {
    check_folders(&state.cfg, &state.workspace_root)?;
    let roots = state.cfg.clone_root_paths();
    let Some(first) = roots.first() else {
        bail!("this node has no [nodes] clone_roots; it keeps no clones");
    };
    let root = first.canonicalize().with_context(|| format!("the clone root {} does not exist", first.display()))?;
    if !root.is_dir() {
        bail!("the clone root {} is not a directory", root.display());
    }
    git::check_clones_dir(&root, &state.workspace_root)?;
    Ok(root)
}

/// The clone's folder, recomputed from the root, the checked repository name
/// and the id.
pub fn clone_path(root: &Path, rec: &CloneRecord) -> Result<PathBuf> {
    git::check_repo_name(&rec.repo)?;
    if !super::is_clone_id(&rec.id) {
        bail!("not a clone id");
    }
    Ok(git::repo_dir(root, &rec.repo).join(format!("clone-{}", rec.id)))
}

/// The node's mirror of `repo`, and the remote it records (itself: the node
/// mirror is fed only by bundles and never fetches).
fn node_mirror(root: &Path, repo: &str) -> (PathBuf, Remote) {
    let mirror = git::mirror_path(root, repo);
    let remote = Remote { url: mirror.to_string_lossy().into_owned(), gh: None, gate_root: None };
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

/// A run of the clone is going on.
fn run_active(state: &NodeState, id: &str) -> bool {
    state.runs.lock().unwrap().get(id).is_some_and(|j| j.is_none())
}

/// Refuse when a session of this daemon works in the clone (its folder is
/// the clone, inside it, or contains it) or a run of it is going on.
async fn not_busy(state: &NodeState, id: &str, path: &Path) -> Answer<()> {
    if state.session_workdirs().await.iter().any(|w| overlaps(&canon(w), path)) {
        return Err(Refused::conflict("a worker session works in this clone"));
    }
    if run_active(state, id) {
        return Err(Refused::conflict("a run of this clone is going on"));
    }
    Ok(())
}

/// The clone's folder, recomputed and checked against the path rule now.
fn checked_ready(state: &NodeState, rec: &CloneRecord) -> Answer<PathBuf> {
    if rec.state != CloneState::Ready {
        return Err(Refused::conflict("the clone is not prepared"));
    }
    let root = clones_root(state)?;
    let path = clone_path(&root, rec)?;
    check_clone_path(&path, &root, Some((rec.dev, rec.ino))).map_err(|e| Refused(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")))?;
    Ok(path)
}

/// The folder a worker session of `caller` may start in when it asked for
/// `requested`: `None` when `requested` is not inside a clone root (the
/// session-root rule applies, `server::resolve_workdir`); otherwise it must
/// be exactly the folder of a prepared clone of `caller` that no run uses.
/// The returned guard holds the clone's lock until the session is recorded,
/// so a collect, run or delete cannot pass its busy check meanwhile.
pub async fn session_folder(state: &NodeState, caller: &str, requested: &Path) -> Option<Result<(PathBuf, tokio::sync::OwnedMutexGuard<()>)>> {
    let real = canon(requested);
    let roots: Vec<PathBuf> = state.cfg.clone_root_paths().iter().map(|p| canon(p)).collect();
    let root = roots.iter().find(|r| real.starts_with(r))?.clone();
    let work = async {
        let first = clones_root(state)?;
        if root != first {
            bail!("{} is in a clone root this node does not use", requested.display());
        }
        let rel: Vec<_> = real.strip_prefix(&root)?.components().collect();
        let id = match rel.as_slice() {
            [_, std::path::Component::Normal(leaf)] => leaf.to_string_lossy().strip_prefix("clone-").map(str::to_string),
            _ => None,
        };
        let Some(id) = id.filter(|i| super::is_clone_id(i)) else {
            bail!("a session in {} must start at exactly a prepared clone's folder", root.display());
        };
        let guard = lock_of(state, &format!("clone:{id}")).lock_owned().await;
        let rec = load(state, caller, &id).map_err(|r| anyhow::anyhow!("{}", r.1))?;
        let path = checked_ready(state, &rec).map_err(|r| anyhow::anyhow!("{}", r.1))?;
        if path != real {
            bail!("a session must start at exactly the clone's folder {}", path.display());
        }
        if run_active(state, &id) {
            bail!("a run of this clone is going on");
        }
        Ok((path, guard))
    };
    Some(work.await)
}

/// Transfer only the prepared clone of an already authenticated session.
/// The regular clone routes continue to require the owner in its record.
pub(super) async fn adopt_session_clone(state: &NodeState, caller: &str, task: &str, workdir: &Path) -> Result<()> {
    let Some(id) = super::clone_id_for_task(task) else { bail!("the session has no valid task id") };
    if state.cfg.clone_roots.is_empty() {
        return Ok(());
    }
    let guard = lock_of(state, &format!("clone:{id}"));
    let _held = guard.lock().await;
    let _role = crate::swarm::state::role_lock(&state.workspace_root)?;
    anyhow::ensure!(super::server::adoption_caller(state, caller), "the primary changed before attaching the clone");
    let path = record_path(state, &id)?;
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut record: CloneRecord = serde_json::from_reader(file)?;
    anyhow::ensure!(record.id == id && git::check_repo_name(&record.repo).is_ok(), "the session clone record is invalid");
    let folder = checked_ready(state, &record).map_err(|e| anyhow::anyhow!("{}", e.1))?;
    anyhow::ensure!(workdir == folder, "the session's recorded folder differs from the prepared clone");
    if record.owner != caller {
        record.owner = caller.to_string();
        save(state, &record)?;
    }
    Ok(())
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
    // The clone's id is derived from its task's id (P8 fix round, M1): one
    // clone per task, and the signer binds every clone route to it.
    let Some(id) = super::clone_id_for_task(&req.task_id) else {
        return Err(Refused::bad("the reserve must name the task the clone is for"));
    };
    let root = clones_root(state).map_err(|e| Refused::conflict(format!("{e:#}")))?;
    sweep_reserved(state);
    if record_path(state, &id).map(|p| std::fs::symlink_metadata(p).is_ok()).unwrap_or(false) {
        return Err(Refused::conflict("this task already has a clone on this node"));
    }
    if all_records(state).len() >= MAX_CLONES {
        return Err(Refused(StatusCode::SERVICE_UNAVAILABLE, format!("this node keeps {MAX_CLONES} clones already")));
    }
    let repo_dir = git::repo_dir(&root, &req.repo);
    if std::fs::symlink_metadata(&repo_dir).is_ok() && repo_dir.canonicalize().ok().as_deref() != Some(repo_dir.as_path()) {
        return Err(Refused(StatusCode::UNPROCESSABLE_ENTITY, format!("{} goes through a symlink; refused", repo_dir.display())));
    }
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
        state: CloneState::Receiving,
        received: 0,
        dev: 0,
        ino: 0,
        out_len: 0,
        created_unix: chrono::Utc::now().timestamp(),
    };
    let path = clone_path(&root, &rec)?;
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
            if let (Ok(b), Ok(r)) = (in_bundle(state, &rec.id), record_path(state, &rec.id)) {
                let _ = std::fs::remove_file(b);
                let _ = std::fs::remove_file(r);
            }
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
    let path = in_bundle(state, id)?;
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
    let bundle = in_bundle(state, id)?;
    if req.bundle_len != rec.received {
        return Err(Refused::bad(format!("{} bundle bytes were received, not {}", rec.received, req.bundle_len)));
    }
    if req.bundle_len > 0 && sha256_file(&bundle)? != req.bundle_sha256 {
        return Err(Refused::bad("the received bundle does not match its digest"));
    }
    let root = clones_root(state).map_err(|e| Refused::conflict(format!("{e:#}")))?;
    let (mirror, remote) = node_mirror(&root, &rec.repo);
    let repo_dir = git::repo_dir(&root, &rec.repo);
    let path = clone_path(&root, &rec)?;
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
    let made = match git::prepare_clone_at(&mirror, &path, &rec.base_sha, &rec.base_ref()).await {
        Ok(()) => match &req.branch {
            Some(b) => match git::git(&path, &["switch", "--quiet", "-c", b]).await {
                Ok(o) if o.ok => Ok(()),
                Ok(o) => Err(anyhow::anyhow!("creating the branch failed: {}", o.stderr)),
                Err(e) => Err(e),
            },
            None => Ok(()),
        },
        Err(e) => Err(e),
    };
    let checked = made.and_then(|_| check_clone_path(&path, &root, None));
    if let Err(e) = checked {
        // Only the folder this call made, at the derived path.
        if std::fs::symlink_metadata(&path).map(|m| m.is_dir()).unwrap_or(false) {
            let _ = git::remove_clone(&path);
        }
        return Err(Refused::from(e));
    }
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&path).context("reading the clone folder")?;
        rec.dev = meta.dev();
        rec.ino = meta.ino();
    }
    rec.state = CloneState::Ready;
    save(state, &rec)?;
    let _ = std::fs::remove_file(&bundle);
    tracing::info!(clone = %id, caller = %caller, "node: clone prepared");
    Ok(ClonePrepared { path: path.to_string_lossy().into_owned(), base_sha: rec.base_sha })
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
    not_busy(state, id, &path).await?;
    let root = clones_root(state)?;
    let (mirror, remote) = node_mirror(&root, &rec.repo);
    let rlock = lock_of(state, &format!("repo:{}", rec.repo));
    let _rg = rlock.lock().await;
    let spec = CommitSpec { author_name: req.author_name, author_email: req.author_email, message: req.message };
    let limits = wb::import_limits(&req.limits);
    let out = out_bundle(state, id)?;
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
    let mut f = std::fs::File::open(out_bundle(state, id)?).context("opening the bundle")?;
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
    match run_start(&state, &caller, &id, req).await {
        Ok(v) => (StatusCode::ACCEPTED, Json(v)).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Start the run as a background job and answer at once: a long run holds
/// no connection permit of the daemon. At most `[nodes] max_sessions` runs
/// at once; the clone is busy until the run ends.
async fn run_start(state: &Arc<NodeState>, caller: &str, id: &str, req: CloneRun) -> Answer<RunStatus> {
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
    not_busy(state, id, &path).await?;
    // A build run checks exactly the collected commit (P8 fix round, H1):
    // it needs a collect first, and runs in a fresh checkout of that commit
    // that this route makes and removes, never in the builder's clone.
    let build = req.kind == super::CommandKind::Build;
    if build && rec.out_len == 0 {
        return Err(Refused::conflict("a build run needs a collected commit; collect the clone first"));
    }
    let root = clones_root(state)?;
    let check_dir = git::repo_dir(&root, &rec.repo).join(format!("check-{id}"));
    let Ok(slot) = state.run_slots.clone().try_acquire_owned() else {
        return Err(Refused(StatusCode::SERVICE_UNAVAILABLE, "this node runs as many commands as it allows; try again later".into()));
    };
    state.runs.lock().unwrap().insert(id.to_string(), None);
    let (st, key) = (state.clone(), id.to_string());
    let timeout = Duration::from_secs(req.timeout_secs);
    let (repo, import_number) = (rec.repo.clone(), rec.import_number());
    tokio::spawn(async move {
        let _slot = slot;
        // The same sandbox wrapper as on the control plane (package
        // "sandboxed commands"), in the one place the command starts: the
        // build check in the fresh checkout of the collected commit (P8's fix
        // round), the tests in the clone; this node's default policy (no
        // listed paths, no network, no unsandboxed run). `sandboxed` is this
        // node's statement that its wrapper started the sandbox and saw it
        // apply.
        let policy = crate::sandbox::command::CommandPolicy::default();
        let ran = if build {
            match build_checkout(&st, &root, &repo, import_number, &key, &check_dir).await {
                Ok((dir, commit)) => match git::run_command(&dir.0, Some(&command), timeout, &env_pass, &policy).await {
                    Ok(r) => CloneRan { status: r.status.to_string(), output: r.output, commit: Some(commit), sandboxed: r.sandboxed, sandbox_rule: Some(crate::work::gates::SANDBOX_PROOF_VERSION) },
                    Err(e) => CloneRan { status: "failed".into(), output: format!("the run did not start: {e:#}"), commit: Some(commit), sandboxed: false, sandbox_rule: None },
                },
                Err(e) => CloneRan { status: "failed".into(), output: format!("the checkout of the collected commit failed: {e:#}"), commit: None, sandboxed: false, sandbox_rule: None },
            }
        } else {
            match git::run_command(&path, Some(&command), timeout, &env_pass, &policy).await {
                Ok(r) => CloneRan { status: r.status.to_string(), output: r.output, commit: None, sandboxed: r.sandboxed, sandbox_rule: Some(crate::work::gates::SANDBOX_PROOF_VERSION) },
                Err(e) => CloneRan { status: "failed".into(), output: format!("the run did not start: {e:#}"), commit: None, sandboxed: false, sandbox_rule: None },
            }
        };
        if let Some(j) = st.runs.lock().unwrap().get_mut(&key) {
            *j = Some(ran);
        }
    });
    Ok(RunStatus { running: true, result: None })
}

/// A fresh checkout of the clone's collected commit (the node mirror's
/// ref `git::item_ref(import_number)`, set by the collect) in `dir`, under
/// the clone root, removed when the returned guard is dropped. Returns the
/// guard and the commit.
async fn build_checkout(state: &NodeState, root: &Path, repo: &str, import_number: i64, id: &str, dir: &Path) -> Result<(git::RemoveOnDrop, String)> {
    let (mirror, remote) = node_mirror(root, repo);
    let rlock = lock_of(state, &format!("repo:{repo}"));
    let _rg = rlock.lock().await;
    git::reset_mirror(&mirror, &remote).await?;
    let commit = wb::ref_commit(&mirror, &git::item_ref(import_number)).await?.context("no collected commit in this node's mirror")?;
    let guard = git::RemoveOnDrop(dir.to_path_buf());
    git::prepare_clone_at(&mirror, dir, &commit, &format!("refs/nucleus/check/{id}")).await?;
    let _ = wb::set_ref(&mirror, &format!("refs/nucleus/check/{id}"), None).await;
    check_clone_path(dir, root, None)?;
    Ok((guard, commit))
}

pub async fn run_status(
    State(state): State<Arc<NodeState>>,
    Extension(CallerName(caller)): Extension<CallerName>,
    AxPath(id): AxPath<String>,
) -> Response {
    let r = (|| {
        load(&state, &caller, &id)?;
        match state.runs.lock().unwrap().get(&id) {
            None => Err(Refused(StatusCode::NOT_FOUND, "no run of this clone".into())),
            Some(None) => Ok(RunStatus { running: true, result: None }),
            Some(Some(r)) => Ok(RunStatus { running: false, result: Some(r.clone()) }),
        }
    })();
    reply(r)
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
    if rec.state == CloneState::Ready {
        // Only the folder prepare made, recomputed and checked now, and only
        // when it is still that folder; a symlink or another folder there is
        // left alone and the delete is refused.
        let path = checked_ready(state, &rec)?;
        not_busy(state, id, &path).await?;
        std::fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
    } else if run_active(state, id) {
        return Err(Refused::conflict("a run of this clone is going on"));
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
    let _ = std::fs::remove_file(in_bundle(state, id)?);
    let _ = std::fs::remove_file(out_bundle(state, id)?);
    std::fs::remove_file(record_path(state, id)?).context("removing the clone record")?;
    state.runs.lock().unwrap().remove(id);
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


#[cfg(test)]
mod takeover_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[tokio::test]
    async fn the_adopted_builder_can_use_the_same_clone_through_the_existing_owner_check() {
        use crate::node::{server::tests::test_node_cfg, sign::Signer};
        use crate::swarm::test_support::{set_gate, Gate};
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let ws = home.join("ws");
        let clones = home.join("clones");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&clones).unwrap();
        set_gate(&ws, Gate::Names("node-b"), "");
        let signer = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let (state, _) = test_node_cfg(&ws, &ws, &signer, 1, true, |cfg| {
            cfg.clone_roots = vec![clones.to_str().unwrap().into()];
            cfg.clone_records_dir = Some(home.join("records").to_str().unwrap().into());
        });
        let task = "a".repeat(32);
        let id = crate::node::clone_id_for_task(&task).unwrap();
        let mut record = CloneRecord {
            id: id.clone(), owner: "node-a".into(), repo: "test/repo".into(), base_sha: "b".repeat(40),
            state: CloneState::Ready, received: 0, dev: 0, ino: 0, out_len: 0, created_unix: 0,
        };
        let path = clone_path(&clones, &record).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        let metadata = path.metadata().unwrap();
        (record.dev, record.ino) = (metadata.dev(), metadata.ino());
        save(&state, &record).unwrap();
        assert!(load(&state, "node-a", &id).is_ok());
        assert!(adopt_session_clone(&state, "node-a", &task, &path).await.is_err());
        adopt_session_clone(&state, "node-b", &task, &path).await.unwrap();
        assert!(load(&state, "node-a", &id).is_err());
        assert!(load(&state, "node-b", &id).is_ok());
    }
}
