//! The signer broker (ADR-047, review M1): the only process that holds the
//! control plane's signing key.
//!
//! The key used to be a file of the operator's user, so every session that
//! user runs (a worker steered by a web page, a chat session steered by a
//! message) could read it and sign node requests itself: start sessions on
//! another machine and drive other tasks' sessions, past every ADR-033
//! process-tree check. Now:
//!
//! - `nucleus node signer` runs as **its own OS user** (it refuses to run as
//!   the workspace user) and owns the key file (mode 0600, refused if
//!   another user owns it or can read it). The workspace user cannot read
//!   the key, the broker's memory or its environment.
//! - The control plane never loads the key. [`Broker`] asks the broker over
//!   a Unix socket for each request's signature; it refuses a broker that
//!   runs as its own uid ([`check_broker_uid`]).
//! - The broker answers only processes of the configured workspace uid
//!   (peer credentials), and signs only the routes the task worker uses
//!   ([`route`]), with its own time and nonce. Its caller check, applied to
//!   every request that touches a session ([`decide`]): the requesting
//!   process is the task's own worker (`runner_pid` of a running task in
//!   tasks.db, read-only), the task is placed on the target node, and the
//!   session is the task's recorded session. Closing the session of a
//!   finished task is allowed to any workspace process (the sweep does it).
//!   Capability and health reads need no task: they change nothing.
//!
//! **Residual (documented, not isolation).** The broker trusts tasks.db,
//! which the workspace user can write: same-user code that forges a running
//! task row with its own pid can get a session started for that forged
//! task. ADR-033 records the same limit for the CLIs ("do not work around
//! these checks"). What it can no longer do: read the key, sign arbitrary
//! requests, or drive a session another task's worker started.

use super::sign::{self, Signer};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// One signature request (a JSON line on the socket).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SignRequest {
    pub target: String,
    pub caller: String,
    pub method: String,
    pub path: String,
    /// The request body (JSON, so UTF-8); empty for none.
    #[serde(default)]
    pub body: String,
    /// The task the request is for (the worker's own task).
    #[serde(default)]
    pub task_id: Option<String>,
    /// The client is a test instance (ADR-049 §6 step 2): the request is
    /// signed with the test canonical string. The broker refuses a request
    /// whose statement differs from its own instance's.
    #[serde(default)]
    pub test_instance: bool,
    /// F-B: what a primary-only request carries so that the broker can
    /// verify the role itself ([`super::signer_role`]); the client attaches
    /// it from the workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_proof: Option<super::signer_role::RoleProof>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Signed {
    pub ts: i64,
    pub nonce: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Reply {
    #[serde(default)]
    signed: Option<Signed>,
    #[serde(default)]
    error: Option<String>,
    /// A report nonce (review M1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
}

/// Signs node requests for the client.
#[async_trait]
pub trait RequestSigner: Send + Sync {
    async fn sign(&self, req: &SignRequest) -> Result<Signed>;
}

/// A key in this process. Only the broker itself and tests use it; the
/// control plane's client always goes through [`Broker`].
pub struct LocalKey(pub Arc<Signer>);

#[async_trait]
impl RequestSigner for LocalKey {
    async fn sign(&self, req: &SignRequest) -> Result<Signed> {
        Ok(sign_now(&self.0, req))
    }
}

fn sign_now(key: &Signer, req: &SignRequest) -> Signed {
    let ts = chrono::Utc::now().timestamp();
    let nonce = sign::nonce();
    let canonical =
        sign::canonical_for(req.test_instance, &req.target, &req.caller, &req.method, &req.path, ts, &nonce, req.body.as_bytes());
    Signed { ts, signature: key.sign(&canonical), nonce }
}

pub(crate) const BROKER_TIMEOUT: Duration = Duration::from_secs(10);
/// The time a request line has to arrive whole (review L1), inside
/// [`BROKER_TIMEOUT`] so the answer can still be written.
const READ_LIMIT: Duration = Duration::from_secs(5);
/// Largest request line: a body is at most `server::MAX_BODY_BYTES`.
const MAX_LINE: usize = super::server::MAX_BODY_BYTES * 2 + 4096;

/// The client side: ask the broker on its socket.
pub struct Broker {
    pub socket: PathBuf,
    /// Refuse a broker that runs as this process's uid. Only tests turn it
    /// off (they cannot run as two users).
    pub require_other_uid: bool,
    /// The workspace this client runs for (F-B): a primary-only request
    /// carries its stored answer and promises, a data clone request the
    /// candidate file's descriptor. None: nothing is attached.
    pub workspace: Option<PathBuf>,
}

/// The candidate file of a data clone request (the sender job's copy).
pub fn candidate_path(memory: &Path, peer: &str, db: &str) -> PathBuf {
    memory.join("swarm/sent").join(peer).join(crate::swarm::clone::CANDIDATE_DIR).join(db)
}

/// Send `data` on `s`, with `fd` (if any) passed in the first message.
fn send_with_fd(s: &std::os::unix::net::UnixStream, data: &[u8], fd: Option<&std::fs::File>) -> std::io::Result<()> {
    use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    use std::io::Write;
    use std::os::fd::AsFd;
    let mut rest = data;
    if let Some(f) = fd {
        let fds = [f.as_fd()];
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        control.push(SendAncillaryMessage::ScmRights(&fds));
        let n = sendmsg(s, &[std::io::IoSlice::new(rest)], &mut control, SendFlags::empty())?;
        rest = &rest[n..];
    }
    let mut w = s;
    w.write_all(rest)
}

/// Read one line from `s` (at most `max` bytes) before `deadline`, with
/// at most one descriptor passed in it (review L1): the line must arrive
/// whole before the deadline (one wall-clock limit for the whole read, so
/// a client sending a byte at a time cannot keep the reading thread), and
/// a second descriptor ends the read with an error (each one is closed as
/// it arrives, so none build up).
fn recv_line_with_fds(s: &std::os::unix::net::UnixStream, max: usize, deadline: std::time::Instant) -> std::io::Result<(Vec<u8>, Option<std::os::fd::OwnedFd>)> {
    use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
    let mut line = Vec::new();
    let mut passed: Option<std::os::fd::OwnedFd> = None;
    let mut buf = vec![0u8; 64 * 1024];
    #[cfg(target_os = "linux")]
    let flags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = RecvFlags::empty();
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the request line did not arrive within the broker's time limit"));
        }
        s.set_read_timeout(Some(left))?;
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let got = recvmsg(s, &mut [std::io::IoSliceMut::new(&mut buf)], &mut control, flags)?;
        let mut extra = false;
        for m in control.drain() {
            if let RecvAncillaryMessage::ScmRights(r) = m {
                for fd in r {
                    if passed.is_none() {
                        passed = Some(fd);
                    } else {
                        // Closed here, at once.
                        drop(fd);
                        extra = true;
                    }
                }
            }
        }
        if extra {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the request passed more than one descriptor"));
        }
        if got.bytes == 0 {
            return Ok((line, passed));
        }
        line.extend_from_slice(&buf[..got.bytes]);
        if line.contains(&b'\n') || line.len() > max {
            return Ok((line, passed));
        }
    }
}

/// The path the kernel gives an open descriptor.
fn path_of_fd(f: &std::fs::File) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        Ok(std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd()))?)
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStringExt;
        let p = rustix::fs::getpath(f)?;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(p.into_bytes())))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = f;
        bail!("this system cannot name an open descriptor's file")
    }
}

/// F-B: the data clone's candidate, verified by the broker itself through
/// the descriptor the request passed: the kernel's path of it is exactly
/// `expected`, a regular file of `owner` with one link, and its content
/// hash (read through the descriptor) is `sha256`.
pub fn check_candidate(f: &std::fs::File, expected: &Path, owner: u32, sha256: &str) -> Result<()> {
    check_candidate_until(f, expected, owner, sha256, std::time::Instant::now() + BROKER_TIMEOUT)
}

/// The largest candidate the broker hashes (review L1): far above any
/// shared database (the largest is a few MB), far below what would keep a
/// reading thread for long.
pub const MAX_CANDIDATE_BYTES: u64 = 2 << 30;

/// [`check_candidate`] with the hash ending at `deadline` (review L1): the
/// candidate must be on the file system of `memory/` (a mount in its
/// place, such as a FUSE file system that never answers, is refused before
/// anything is read), at most [`MAX_CANDIDATE_BYTES`], and hashed before
/// the deadline.
pub fn check_candidate_until(f: &std::fs::File, expected: &Path, owner: u32, sha256: &str, deadline: std::time::Instant) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let at = path_of_fd(f).context("naming the passed candidate")?;
    if at != expected {
        bail!("the passed file is not the candidate the swarm-clone job keeps ({})", expected.display());
    }
    let m = f.metadata()?;
    if !m.is_file() || m.uid() != owner || m.nlink() != 1 {
        bail!("the passed candidate is not a regular file of the workspace user with one link");
    }
    let memory = expected.ancestors().find(|a| a.file_name().is_some_and(|n| n == "memory")).context("the candidate is not under memory/")?;
    let mem = std::fs::metadata(memory).context("reading memory/")?;
    if mem.dev() != m.dev() {
        bail!("the passed candidate is not on the file system of memory/ (a mount in its place)");
    }
    if m.len() > MAX_CANDIDATE_BYTES {
        bail!("the passed candidate is larger than {MAX_CANDIDATE_BYTES} bytes");
    }
    struct Until<'a>(&'a std::fs::File, std::time::Instant);
    impl std::io::Read for Until<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if std::time::Instant::now() > self.1 {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the candidate's hash did not end within the broker's time limit"));
            }
            (&*self.0).read(buf)
        }
    }
    let mut r = f;
    r.seek(SeekFrom::Start(0))?;
    if crate::swarm::receive::content_sha256_of(&mut Until(f, deadline))? != sha256 {
        bail!("the candidate's content hash is not the request's");
    }
    Ok(())
}

/// The broker must run as another user than the client: a broker of the
/// same uid would keep the key where the client's sessions can read it.
pub fn check_broker_uid(own: u32, broker: u32) -> Result<()> {
    if own == broker {
        bail!(
            "the signer broker runs as this user (uid {own}): its key would be readable by every \
             session of this user; run `nucleus node signer` as its own OS user"
        );
    }
    Ok(())
}

#[async_trait]
impl RequestSigner for Broker {
    async fn sign(&self, req: &SignRequest) -> Result<Signed> {
        let mut req = req.clone();
        let mut candidate = None;
        if let (Some(ws), Some(r)) = (&self.workspace, route(&req.method, &req.path)) {
            if r.primary_only() && req.role_proof.is_none() {
                req.role_proof = super::signer_role::RoleProof::of_workspace(ws);
            }
            if r == Route::SwarmClone {
                let cr: crate::swarm::receive::CloneRequest = serde_json::from_str(&req.body).context("the clone request is not one")?;
                if crate::swarm::shared::shared_name(&cr.db).is_none() || !crate::swarm::clone::valid_peer(&req.target) {
                    bail!("the clone request names no shared database or peer");
                }
                let p = candidate_path(&ws.join("memory"), &req.target, &cr.db);
                candidate = Some(std::fs::File::open(&p).with_context(|| format!("opening the candidate {}", p.display()))?);
            }
        }
        let work = async {
            let s = tokio::net::UnixStream::connect(&self.socket)
                .await
                .with_context(|| format!("connecting to the signer broker at {}", self.socket.display()))?;
            if self.require_other_uid {
                let cred = s.peer_cred().context("reading the signer broker's credentials")?;
                check_broker_uid(current_uid(), cred.uid())?;
            }
            let s = s.into_std()?;
            s.set_nonblocking(false)?;
            s.set_read_timeout(Some(BROKER_TIMEOUT))?;
            s.set_write_timeout(Some(BROKER_TIMEOUT))?;
            let mut line = serde_json::to_vec(&req)?;
            line.push(b'\n');
            let out = tokio::task::spawn_blocking(move || -> Result<String> {
                use std::io::{BufRead, Read};
                send_with_fd(&s, &line, candidate.as_ref())?;
                let mut out = String::new();
                std::io::BufReader::new((&s).take(64 * 1024)).read_line(&mut out)?;
                Ok(out)
            })
            .await??;
            let reply: Reply = serde_json::from_str(out.trim()).context("the signer broker's answer is not JSON")?;
            match (reply.signed, reply.error) {
                (Some(s), None) => Ok(s),
                (_, Some(e)) => bail!("the signer broker refused: {e}"),
                _ => bail!("the signer broker gave no signature"),
            }
        };
        tokio::time::timeout(BROKER_TIMEOUT, work).await.context("the signer broker did not answer")?
    }
}

pub fn current_uid() -> u32 {
    // SAFETY: getuid has no failure mode.
    unsafe { libc::getuid() }
}

// ── broker policy ───────────────────────────────────────────────────────

/// The node routes the task worker uses; nothing else is signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Capabilities,
    Health,
    Spawn,
    SessionList,
    OwnedResult(String),
    OwnedResultReceipt(String),
    Attach(String),
    Submit(String),
    Transcript(String),
    /// The state of the session's windowless run (ADR-049 C3, review
    /// C3-04): decided as the transcript route.
    Result(String),
    Delivery(String),
    Close(String),
    /// The approval asks of the session (ADR-040 on ADR-047).
    Approvals(String),
    /// The answer to one approval ask of the session.
    Answer(String),
    // The clone routes (ADR-049 P4, signed by the P8 rule, [`decide_clone`]),
    // each with its clone id where it has one.
    CloneReserve,
    CloneUpload(String),
    ClonePrepare(String),
    CloneRun(String),
    CloneRunStatus(String),
    CloneCollect(String),
    CloneDownload(String),
    CloneDelete(String),
    /// A promise request to another node of the swarm (ADR-049 S2b).
    SwarmPromise,
    /// ADR-049 S5: the data clone's stream to a worker.
    SwarmClone,
    /// ADR-049 S5, fix round of S4b F2: the receiver's signed result.
    SwarmCloneReceipt,
    /// ADR-049 S10: a returning node's change record.
    SwarmChanges,
    SwarmReturnComplete,
    /// ADR-049 fix round of S10, H4: the primary's take-over hashes.
    SwarmTakeOver,
    /// ADR-049 S4b: a worker's command forwarded to the primary.
    SwarmForward,
}

impl Route {
    /// ADR-049 S7: a request only the primary makes: a session placed on a
    /// node and every session route, the build clones, the data clone and
    /// its receipt. A worker still asks for a node's capabilities and
    /// health, makes promise requests, forwards commands and sends change
    /// records.
    pub fn primary_only(&self) -> bool {
        !matches!(
            self,
            Route::Capabilities
                | Route::Health
                | Route::SwarmPromise
                | Route::SwarmForward
                | Route::SwarmChanges
                | Route::SwarmTakeOver
                | Route::SwarmReturnComplete
        )
    }

    /// One of the clone routes.
    pub fn is_clone(&self) -> bool {
        matches!(
            self,
            Route::CloneReserve
                | Route::CloneUpload(_)
                | Route::ClonePrepare(_)
                | Route::CloneRun(_)
                | Route::CloneRunStatus(_)
                | Route::CloneCollect(_)
                | Route::CloneDownload(_)
                | Route::CloneDelete(_)
        )
    }
}

/// Parse a clone route (`/v1/clones…`). Strict: the clone id is 32
/// lowercase hex characters, the download query exactly `offset=<digits>`.
fn clone_route(method: &str, path: &str) -> Option<Route> {
    if (method, path) == ("POST", "/v1/clones") {
        return Some(Route::CloneReserve);
    }
    let rest = path.strip_prefix("/v1/clones/")?;
    let cid = |s: &str| super::is_clone_id(s).then(|| s.to_string());
    match method {
        "POST" => {
            let (id, what) = rest.split_once('/')?;
            let id = cid(id)?;
            match what {
                "bundle" => Some(Route::CloneUpload(id)),
                "prepare" => Some(Route::ClonePrepare(id)),
                "run" => Some(Route::CloneRun(id)),
                "collect" => Some(Route::CloneCollect(id)),
                _ => None,
            }
        }
        "GET" => {
            if let Some(id) = rest.strip_suffix("/run") {
                return cid(id).map(Route::CloneRunStatus);
            }
            let (id, q) = rest.split_once("/bundle?offset=")?;
            if q.is_empty() || q.len() > 20 || !q.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            cid(id).map(Route::CloneDownload)
        }
        "DELETE" => cid(rest).map(Route::CloneDelete),
        _ => None,
    }
}

/// Parse a method and path into a [`Route`]. Strict: the transcript query
/// is exactly `offset=<digits>`, a session id is a UUID, nothing else.
pub fn route(method: &str, path: &str) -> Option<Route> {
    if path == "/v1/clones" || path.starts_with("/v1/clones/") {
        return clone_route(method, path);
    }
    let sid = |s: &str| super::is_session_id(s).then(|| s.to_string());
    match (method, path) {
        ("GET", "/v1/capabilities") => return Some(Route::Capabilities),
        ("GET", "/v1/health") => return Some(Route::Health),
        ("POST", "/v1/sessions") => return Some(Route::Spawn),
        ("GET", "/v1/sessions") => return Some(Route::SessionList),
        ("POST", "/v1/swarm/promise") => return Some(Route::SwarmPromise),
        ("POST", "/v1/swarm/clone") => return Some(Route::SwarmClone),
        ("POST", "/v1/swarm/clone/receipt") => return Some(Route::SwarmCloneReceipt),
        ("POST", crate::swarm::changes::COMPLETE_ROUTE) => return Some(Route::SwarmReturnComplete),
        ("POST", crate::swarm::changes::ROUTE) => return Some(Route::SwarmChanges),
        ("POST", crate::swarm::changes::TAKE_OVER_ROUTE) => return Some(Route::SwarmTakeOver),
        ("POST", crate::swarm::forward::ROUTE) => return Some(Route::SwarmForward),
        _ => {}
    }
    if method == "GET" && path.strip_prefix("/v1/sessions?after=")
        .is_some_and(|id| super::is_task_id(id) || super::is_session_id(id))
    {
        return Some(Route::SessionList);
    }
    let rest = path.strip_prefix("/v1/sessions/")?;
    match method {
        "POST" => {
            if let Some(id) = rest.strip_suffix("/owned-result").filter(|id| super::is_task_id(id)) {
                return Some(Route::OwnedResultReceipt(id.into()));
            }
            if let Some((id, ask)) = rest.split_once("/approvals/") {
                return crate::approvals::remote::is_ask_id(ask).then_some(()).and_then(|_| sid(id)).map(Route::Answer);
            }
            if let Some(id) = rest.strip_suffix("/attach").and_then(sid) {
                return Some(Route::Attach(id));
            }
            rest.strip_suffix("/submit").and_then(sid).map(Route::Submit)
        }
        "DELETE" => sid(rest).map(Route::Close),
        "GET" => {
            if let Some(id) = rest.strip_suffix("/delivery").and_then(sid) {
                return Some(Route::Delivery(id));
            }
            if let Some(id) = rest.strip_suffix("/owned-result").filter(|id| super::is_task_id(id)) {
                return Some(Route::OwnedResult(id.into()));
            }
            if let Some(id) = rest.strip_suffix("/approvals") {
                return sid(id).map(Route::Approvals);
            }
            if let Some(id) = rest.strip_suffix("/result") {
                return sid(id).map(Route::Result);
            }
            let (id, q) = rest.split_once("/transcript?offset=")?;
            if q.is_empty() || q.len() > 20 || !q.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            sid(id).map(Route::Transcript)
        }
        _ => None,
    }
}

/// What the broker reads about a task from tasks.db.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskFacts {
    pub status: String,
    pub runner_pid: Option<i64>,
    pub host: Option<String>,
    pub session_id: Option<String>,
    /// The task's origin (`pipeline` for the work pipeline's tasks).
    pub origin: String,
    /// The task's kind (`work-build` for a builder).
    pub kind: String,
    /// When it finished (RFC 3339), if it did.
    pub finished_at: Option<String>,
}

#[async_trait]
pub trait TaskLedger: Send + Sync {
    async fn task(&self, id: &str) -> Result<Option<TaskFacts>>;
    async fn verify_forward_caller(&self, pid: i32, stated: &crate::caller::ForwardedCaller, _peer: Option<&PeerIdentity>) -> Result<()> {
        let origin = tokio::task::spawn_blocking(move || crate::proc_tree::origin_of(pid)).await?;
        crate::swarm::forward::statement_matches_origin(&origin, stated).map_err(anyhow::Error::msg)
    }
    /// The receiver has committed the exact owned-worker result.
    async fn owned_receipt(&self, _task: &str, _peer: &str, _sha256: &str) -> Result<bool> {
        Ok(false)
    }
    /// The primary has durably recorded delivery of that exact session.
    async fn session_delivery(&self, _task: &str, _peer: &str, _session: &str, _status: &str, _result: Option<&str>) -> Result<bool> {
        Ok(false)
    }
    /// ADR-049 S5 fix round M2, F-B: where the candidate file of `db` for
    /// `peer` is (the path the passed descriptor must have); None: no
    /// clone request is signed.
    fn candidate_path(&self, _peer: &str, _db: &str) -> Option<PathBuf> {
        None
    }
}

/// tasks.db, opened read-only for every lookup.
pub struct SqliteLedger {
    pub path: PathBuf,
}

#[cfg(target_os = "macos")]
static CALLER_INSPECTOR: std::sync::OnceLock<super::signer_caller::Inspector> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
pub async fn install_caller_inspector(workspace: PathBuf, client_uid: u32) -> Result<()> {
    if let Some(inspector) = super::signer_caller::Inspector::from_launchd(workspace, client_uid).await? {
        CALLER_INSPECTOR.set(inspector).map_err(|_| anyhow::anyhow!("the signer caller inspector is already installed"))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub async fn caller_inspector_lost() -> anyhow::Error {
    match CALLER_INSPECTOR.get() {
        Some(inspector) => inspector.lost().await.into(),
        None => std::future::pending().await,
    }
}

#[async_trait]
impl TaskLedger for SqliteLedger {
    #[cfg(target_os = "macos")]
    async fn verify_forward_caller(&self, pid: i32, stated: &crate::caller::ForwardedCaller, peer: Option<&PeerIdentity>) -> Result<()> {
        let inspector = CALLER_INSPECTOR.get().context("no caller inspector is attached; reload the installed macOS signer LaunchDaemon")?;
        let token = peer.and_then(|p| p.token).filter(|p| p.pid == pid).context("the requesting process's audit token could not be verified")?;
        let observed = inspector.inspect(token).await?;
        crate::swarm::forward::statement_matches_caller(observed.as_ref(), stated).map_err(anyhow::Error::msg)
    }

    #[cfg(target_os = "linux")]
    async fn verify_forward_caller(&self, pid: i32, stated: &crate::caller::ForwardedCaller, peer: Option<&PeerIdentity>) -> Result<()> {
        let peer = peer.context("the requesting process has no peer identity")?;
        peer.check_alive()?;
        let workspace = self.path.parent().and_then(Path::parent).context("cannot locate the workspace from signer_tasks_db")?;
        let (origin, env) = tokio::task::spawn_blocking(move || crate::proc_tree::peer_origin_and_env(pid)).await?;
        let result = if env.is_some() {
            let observed = crate::caller::forward_evidence(workspace, &origin, env.as_ref()).await;
            crate::swarm::forward::statement_matches_caller(observed.as_ref(), stated)
        } else {
            // The existing separate-user service cannot always read /proc
            // environments. Preserve its tree check and disallow an agent
            // identity it could not have independently observed.
            anyhow::ensure!(stated.agent.is_none(), "the requesting process's agent could not be verified");
            crate::swarm::forward::statement_matches_origin(&origin, stated)
        };
        peer.check_alive()?;
        result.map_err(anyhow::Error::msg)
    }

    async fn task(&self, id: &str) -> Result<Option<TaskFacts>> {
        use sqlx::ConnectOptions;
        let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(&self.path).read_only(true);
        let mut conn = opts.connect().await.with_context(|| format!("opening {} read-only", self.path.display()))?;
        if crate::tasks::transfer_hides(&mut conn, &self.path, id).await? {
            return Ok(None);
        }
        #[allow(clippy::type_complexity)]
        let row: Option<(String, Option<i64>, Option<String>, Option<String>, String, String, Option<String>)> =
            sqlx::query_as("SELECT status, runner_pid, host, session_id, origin, kind, finished_at FROM tasks WHERE id = ?1")
                .bind(id)
                .fetch_optional(&mut conn)
                .await?;
        Ok(row.map(|(status, runner_pid, host, session_id, origin, kind, finished_at)| TaskFacts {
            status,
            runner_pid,
            host,
            session_id,
            origin,
            kind,
            finished_at,
        }))
    }

    async fn owned_receipt(&self, task: &str, peer: &str, sha256: &str) -> Result<bool> {
        use sqlx::ConnectOptions;
        let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(&self.path).read_only(true);
        let mut conn = opts.connect().await?;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_events WHERE task_id=?1 AND kind='takeover_receipt' AND message=?2)"
        ).bind(task).bind(format!("{peer}:{sha256}")).fetch_one(&mut conn).await?)
    }

    async fn session_delivery(&self, task: &str, peer: &str, session: &str, status: &str, result: Option<&str>) -> Result<bool> {
        use sqlx::ConnectOptions;
        let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(&self.path).read_only(true);
        let mut conn = opts.connect().await?;
        if crate::tasks::transfer_hides(&mut conn, &self.path, task).await? {
            return Ok(false);
        }
        if crate::tasks::session_delivery_recorded(&mut conn, task, peer, session).await?.as_deref() != Some(status) {
            return Ok(false);
        }
        if let Some(result) = result {
            return Ok(sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND host=?2 AND session_id=?3 AND status=?4 AND result=?5)"
            ).bind(task).bind(peer).bind(session).bind(status).bind(result).fetch_one(&mut conn).await?);
        }
        Ok(true)
    }

    fn candidate_path(&self, peer: &str, db: &str) -> Option<PathBuf> {
        if !crate::swarm::clone::valid_peer(peer) || crate::swarm::shared::shared_name(db).is_none() {
            return None;
        }
        // The configured ledger's folder (the broker's root-owned copy),
        // resolved up to `memory/` (the broker may search that far).
        let memory = self.path.parent()?;
        let memory = std::fs::canonicalize(memory).unwrap_or_else(|_| memory.to_path_buf());
        Some(candidate_path(&memory, peer, db))
    }
}

fn is_finished(status: &str) -> bool {
    matches!(status, "done" | "failed" | "cancelled" | "interrupted")
}

/// The broker's caller check for one request. Pure.
pub fn decide(route: &Route, req: &SignRequest, peer_pid: i32, facts: Option<&TaskFacts>) -> Result<()> {
    if matches!(route, Route::Capabilities | Route::Health) {
        return Ok(());
    }
    if matches!(route, Route::SessionList) {
        anyhow::ensure!(req.task_id.is_none() && req.body.is_empty(), "a session list carries no task or body");
        return Ok(());
    }
    if let Route::OwnedResult(id) = route {
        anyhow::ensure!(req.task_id.as_ref() == Some(id) && req.body.is_empty(), "an owned result read names only its task");
        return Ok(());
    }
    if let Route::OwnedResultReceipt(id) = route {
        let receipt: super::ResultReceipt = serde_json::from_str(&req.body)?;
        let persisted = facts.is_some_and(|f| is_finished(&f.status) && f.host.as_deref() == Some(req.target.as_str()));
        anyhow::ensure!(req.task_id.as_ref() == Some(id) && persisted && crate::swarm::receive::valid_sha256(&receipt.sha256),
            "an owned result receipt requires a terminal row belonging to the target and a result hash");
        return Ok(());
    }
    // ADR-049 S2b: a promise request is authorised by the asking node's
    // reporter key inside it, which the asked node verifies against its
    // decider-signed list; the broker signs only a well-formed one, never
    // for a task.
    if matches!(route, Route::SwarmPromise) {
        let env: crate::swarm::wire::Signed = serde_json::from_str(&req.body).context("not a signed promise request")?;
        let r: crate::swarm::wire::PromiseRequest = serde_json::from_str(&env.body).context("not a promise request")?;
        if r.to != req.target {
            bail!("the promise request is for {}, not {}", r.to, req.target);
        }
        if req.task_id.is_some() {
            bail!("a promise request names no task");
        }
        return Ok(());
    }
    // ADR-049 S5: a clone request names a shared database and no task. The
    // receiver's checks are the safety half (it refuses a sender that is not
    // the primary it knows, a lower term, and while it holds a permit);
    // package S7 adds the broker's own refusal while this node is not primary.
    // ADR-049 S10: a change record names a shared database and a table
    // whose rule sends; the primary checks it again and applies it through
    // the owning module.
    if matches!(route, Route::SwarmTakeOver) {
        if req.body.trim() != "{}" || req.task_id.is_some() {
            bail!("the take-over request carries nothing");
        }
        return Ok(());
    }
    if matches!(route, Route::SwarmReturnComplete) {
        use crate::swarm::changes::CompletionRequest;
        let request: CompletionRequest = serde_json::from_str(&req.body).context("invalid return completion")?;
        if req.task_id.is_some() {
            bail!("invalid return completion");
        }
        if let CompletionRequest::Complete(completion) = request {
            if completion.databases.iter().any(|(db, hash)| {
                crate::swarm::shared::shared_name(db).is_none() || !crate::swarm::receive::valid_sha256(hash)
            }) {
                bail!("invalid return completion");
            }
        }
        return Ok(());
    }
    if matches!(route, Route::SwarmChanges) {
        let r: crate::swarm::changes::ChangeRecord = serde_json::from_str(&req.body).context("the change record is not one")?;
        if crate::swarm::shared::shared_name(&r.db).is_none() || !crate::swarm::rules::rule_of(&r.db, &r.table).is_some_and(|t| t.rule.sends()) {
            bail!("{}:{} takes no change records", r.db, r.table);
        }
        if req.task_id.is_some() {
            bail!("a change record names no task");
        }
        return Ok(());
    }
    if matches!(route, Route::SwarmCloneReceipt) {
        let r: crate::swarm::receive::ReceiptRequest = serde_json::from_str(&req.body).context("the receipt request is not one")?;
        if crate::swarm::shared::shared_name(&r.db).is_none() || !crate::swarm::receive::valid_sha256(&r.sha256) || !crate::swarm::receive::valid_nonce(&r.nonce) {
            bail!("the receipt request names no shared database, content hash and nonce");
        }
        return Ok(());
    }
    if matches!(route, Route::SwarmClone) {
        let r: crate::swarm::receive::CloneRequest = serde_json::from_str(&req.body).context("the clone request is not one")?;
        if crate::swarm::shared::shared_name(&r.db).is_none() {
            bail!("{} is not a shared database", r.db);
        }
        if !crate::swarm::receive::valid_sha256(&r.sha256) || !crate::swarm::receive::valid_nonce(&r.nonce) {
            bail!("the clone request's content hash or nonce is not one");
        }
        return Ok(());
    }
    // ADR-049 S4b: a forwarded command names no task; it is a request of
    // the listed form, within its bounds. Who may forward it was decided by
    // the caller check of the command on this worker; the primary applies
    // its own rules again to the stated caller.
    if matches!(route, Route::SwarmForward) {
        let r: crate::swarm::forward::Request = serde_json::from_str(&req.body).context("the forwarded command is not one")?;
        crate::swarm::forward::bounded(&r).map_err(|why| anyhow::anyhow!(why))?;
        if r.caller.node != req.caller {
            bail!("the forwarded command states another node");
        }
        return Ok(());
    }
    let Some(task_id) = req.task_id.as_deref().filter(|t| super::is_task_id(t)) else {
        bail!("a session request must name its task");
    };
    let Some(f) = facts else { bail!("task {task_id} is not in the ledger") };
    if f.host.as_deref() != Some(req.target.as_str()) {
        bail!("task {task_id} is not placed on {}", req.target);
    }
    if let Route::Delivery(session) = route {
        anyhow::ensure!(req.body.is_empty() && f.session_id.as_deref() == Some(session),
            "the delivery lookup must name that task's session and carry no body");
        return Ok(());
    }
    let own_worker = f.status == "running" && f.runner_pid == Some(peer_pid as i64);
    match route {
        Route::Spawn => {
            let body: super::SpawnWorker =
                serde_json::from_str(&req.body).context("the session start is not a worker start")?;
            if body.task_id != task_id {
                bail!("the session start is for another task");
            }
            if !own_worker {
                bail!("only task {task_id}'s own running worker may start its session");
            }
        }
        Route::Attach(sid) | Route::Submit(sid) | Route::Transcript(sid) | Route::Result(sid) | Route::Close(sid) | Route::Approvals(sid) | Route::Answer(sid) => {
            if matches!(route, Route::Attach(_)) && !req.body.is_empty() {
                bail!("attaching a worker has no request body");
            }
            if f.session_id.as_deref() != Some(sid.as_str()) {
                bail!("session {sid} is not task {task_id}'s session");
            }
            let closing_finished = matches!(route, Route::Close(_)) && is_finished(&f.status);
            if matches!(route, Route::Close(_)) && !req.body.is_empty() {
                let receipt: super::SessionResultRecorded = serde_json::from_str(&req.body)?;
                anyhow::ensure!(closing_finished && receipt.task_id == task_id && receipt.status == f.status,
                    "the session delivery receipt requires a terminal row for this task");
            }
            if !own_worker && !closing_finished {
                bail!("only task {task_id}'s own running worker may use its session");
            }
        }
        Route::Capabilities | Route::Health => unreachable!(),
        _ => bail!("a clone route is decided by the clone rule"),
    }
    Ok(())
}

/// The shortest window after a builder task finished as done in which its
/// clone may still be collected, its result fetched and its build check
/// run. It must exceed the build check's time limit (`[work]
/// test_timeout_minutes`) plus a few ticks: the broker uses
/// [`clone_collect_window`], which derives it from that setting when it is
/// longer.
pub const CLONE_COLLECT_WINDOW_MIN: Duration = Duration::from_secs(2 * 60 * 60);

/// The window in which a finished builder task's clone may still be
/// deleted (an item waits for its join; the run-level clean-up retries).
pub const CLONE_DELETE_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The collect window for a configured build-check time limit: at least
/// [`CLONE_COLLECT_WINDOW_MIN`], else the limit plus 30 minutes.
pub fn clone_collect_window(test_timeout_minutes: u32) -> Duration {
    CLONE_COLLECT_WINDOW_MIN.max(Duration::from_secs(test_timeout_minutes as u64 * 60 + 30 * 60))
}

/// The task kind whose node requests the clone rule signs: the work
/// pipeline's builder.
pub const BUILDER_KIND: &str = "work-build";

/// The broker's rule for a clone route (ADR-049 P8). Pure. Signed only
/// when all of these hold:
/// - the request names a task, which exists in the task ledger, has origin
///   `pipeline` and kind `work-build` (a builder; no other task kind uses
///   clone routes yet), and is placed on the request's target node;
/// - the clone is that task's own: the clone id in the route equals
///   `node::clone_id_for_task` of the named task, and a reserve's body
///   names that task (P8 fix round, M1);
/// - reserve, bundle upload and prepare: the task is queued or running;
/// - collect, the result fetch, the run (its body a build run) and the
///   run's status: the task is running, or finished as `done` at most
///   `collect_window` ago (P8 fix round, L1: not while it is queued);
/// - delete: the task is queued or running, or finished (in any state) at
///   most [`CLONE_DELETE_WINDOW`] ago.
///
/// The requesting process is not checked: the work pipeline's tick asks,
/// not the task's worker (the residual is in the ADR-049 notes, "Package
/// P8").
pub fn decide_clone(route: &Route, req: &SignRequest, facts: Option<&TaskFacts>, now: chrono::DateTime<chrono::Utc>, collect_window: Duration) -> Result<()> {
    let Some(task_id) = req.task_id.as_deref().filter(|t| super::is_task_id(t)) else {
        bail!("a clone request must name its task");
    };
    let Some(f) = facts else { bail!("task {task_id} is not in the ledger") };
    if f.origin != "pipeline" {
        bail!("task {task_id} is not a work pipeline task");
    }
    if f.kind != BUILDER_KIND {
        bail!("task {task_id} is a {} task; only a builder's clone routes are signed", f.kind);
    }
    if f.host.as_deref() != Some(req.target.as_str()) {
        bail!("task {task_id} is not placed on {}", req.target);
    }
    // The clone must be the named task's own (M1).
    let own = super::clone_id_for_task(task_id).context("not a task id")?;
    let clone_id = match route {
        Route::CloneReserve => {
            let body: super::CloneCreate = serde_json::from_str(&req.body).context("the reserve is not a clone reserve")?;
            if body.task_id != task_id {
                bail!("the reserve is for another task");
            }
            None
        }
        Route::CloneUpload(c)
        | Route::ClonePrepare(c)
        | Route::CloneRun(c)
        | Route::CloneRunStatus(c)
        | Route::CloneCollect(c)
        | Route::CloneDownload(c)
        | Route::CloneDelete(c) => Some(c.as_str()),
        _ => bail!("not a clone route"),
    };
    if clone_id.is_some_and(|c| c != own) {
        bail!("the clone is not task {task_id}'s clone");
    }
    let live = matches!(f.status.as_str(), "queued" | "running");
    let running = f.status == "running";
    let finished_ago = f
        .finished_at
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| now.signed_duration_since(t.with_timezone(&chrono::Utc)))
        .filter(|d| *d >= chrono::Duration::zero());
    let within = |w: Duration| is_finished(&f.status) && finished_ago.is_some_and(|d| d.to_std().is_ok_and(|d| d <= w));
    let ok = match route {
        Route::CloneReserve | Route::CloneUpload(_) | Route::ClonePrepare(_) => live,
        Route::CloneRun(_) => {
            let body: super::CloneRun = serde_json::from_str(&req.body).context("the run request is not a clone run")?;
            if body.kind != super::CommandKind::Build {
                bail!("a builder task's clone runs only its build command");
            }
            running || (f.status == "done" && within(collect_window))
        }
        Route::CloneCollect(_) | Route::CloneDownload(_) | Route::CloneRunStatus(_) => running || (f.status == "done" && within(collect_window)),
        Route::CloneDelete(_) => live || within(CLONE_DELETE_WINDOW),
        _ => bail!("not a clone route"),
    };
    if !ok {
        bail!("task {task_id} ({}) may no longer use this clone route", f.status);
    }
    Ok(())
}

/// What the broker serves.
pub struct BrokerPolicy {
    /// The workspace user's uid; no one else is answered.
    pub client_uid: u32,
    /// This control plane's caller name; the only one signed for.
    pub caller: String,
    /// The configured peers; the only targets signed for.
    pub peers: Vec<String>,
    pub ledger: Arc<dyn TaskLedger>,
    /// This broker's instance is a test instance (ADR-049 §6 step 2).
    pub test_instance: bool,
    /// How long after a builder finished its clone may still be collected
    /// and checked ([`clone_collect_window`]).
    pub clone_collect_window: Duration,
    /// ADR-049 S7, F-B: this node's role, verified by the broker itself
    /// from the request's proof ([`super::signer_role`]); `None` (`[swarm]`
    /// off in the broker's own configuration) signs as before. Nothing only
    /// the primary may ask for is signed without a proof that this node is
    /// the primary now ([`Route::primary_only`]).
    pub role: Option<Arc<super::signer_role::BrokerRole>>,
}

impl BrokerPolicy {
    /// Check and sign one request from the process `pid` of `uid`.
    pub async fn handle(&self, key: &Signer, uid: u32, pid: Option<i32>, req: &SignRequest) -> Result<Signed> {
        self.handle_with(key, uid, pid, req, None).await
    }

    /// A report nonce for `uid` (review M1).
    pub fn issue_nonce(&self, uid: u32) -> Result<String> {
        if uid != self.client_uid {
            bail!("uid {uid} may not ask for report nonces");
        }
        let Some(role) = &self.role else { bail!("the broker's own [swarm] is off: it issues no report nonces") };
        role.issue_nonce().map_err(anyhow::Error::msg)
    }

    /// [`Self::handle`] with the descriptor passed with the request, if any
    /// (a data clone's candidate).
    pub async fn handle_with(&self, key: &Signer, uid: u32, pid: Option<i32>, req: &SignRequest, passed: Option<std::fs::File>) -> Result<Signed> {
        self.handle_peer(key, uid, pid, req, passed, None).await
    }

    async fn handle_peer(&self, key: &Signer, uid: u32, pid: Option<i32>, req: &SignRequest, passed: Option<std::fs::File>, peer: Option<&PeerIdentity>) -> Result<Signed> {
        if uid != self.client_uid {
            bail!("uid {uid} may not ask for signatures");
        }
        let Some(pid) = pid.filter(|p| *p > 0) else { bail!("the requesting process is unknown") };
        if req.caller != self.caller {
            bail!("caller {:?} is not this control plane", req.caller);
        }
        if req.test_instance != self.test_instance {
            bail!(
                "the request states test instance = {}, this broker's instance is {}; a test instance and a live \
                 instance never sign for each other (ADR-049)",
                req.test_instance,
                self.test_instance
            );
        }
        if !self.peers.iter().any(|p| p == &req.target) {
            bail!("{:?} is not a configured peer", req.target);
        }
        if req.body.len() > super::server::MAX_BODY_BYTES {
            bail!("body too large");
        }
        let Some(r) = route(&req.method, &req.path) else {
            bail!("{} {} is not a route the task worker uses", req.method, req.path);
        };
        // ADR-049 S7, F-B: a worker signs nothing only the primary may ask
        // for, whatever its task ledger (a replica) shows; the broker
        // verifies the role from the request's proof itself.
        let mut proven_term = None;
        if let Some(role) = &self.role {
            if r.primary_only() {
                match role.verify(req.role_proof.as_ref()) {
                    Ok(t) => proven_term = Some(t),
                    Err(why) => bail!("this node is not the primary now ({why}): {} {} is signed only on the primary", req.method, req.path),
                }
            }
        }
        if matches!(r, Route::SessionList | Route::OwnedResult(_) | Route::OwnedResultReceipt(_) | Route::Attach(_) | Route::Delivery(_)) {
            anyhow::ensure!(self.role.is_some(), "the session inventory is signed only on an enabled swarm primary");
        }
        let facts = match (&r, req.task_id.as_deref()) {
            (Route::Capabilities | Route::Health | Route::OwnedResult(_), _) | (_, None) => None,
            (_, Some(t)) if !super::is_task_id(t) => None,
            (_, Some(t)) => self.ledger.task(t).await?,
        };
        if r.is_clone() {
            decide_clone(&r, req, facts.as_ref(), chrono::Utc::now(), self.clone_collect_window)?;
        } else {
            decide(&r, req, pid, facts.as_ref())?;
        }
        if let Route::OwnedResultReceipt(id) = &r {
            let receipt: super::ResultReceipt = serde_json::from_str(&req.body)?;
            anyhow::ensure!(self.ledger.owned_receipt(id, &req.target, &receipt.sha256).await?,
                "the receiving primary has no committed receipt for this result");
        }
        if let Route::Close(session) = &r {
            if !req.body.is_empty() {
                let receipt: super::SessionResultRecorded = serde_json::from_str(&req.body)?;
                anyhow::ensure!(
                    self.ledger.session_delivery(&receipt.task_id, &req.target, session, &receipt.status, receipt.result.as_deref()).await?,
                    "the primary has no committed delivery for this session"
                );
            }
        }
        // ADR-049 S4b fix round, review L1: a forward request states the
        // caller its process's tree shows.
        if matches!(r, Route::SwarmForward) {
            let fr: crate::swarm::forward::Request = serde_json::from_str(&req.body).context("the forwarded command is not one")?;
            self.ledger.verify_forward_caller(pid, &fr.caller, peer).await?;
        }
        // ADR-049 S5 fix round M2, F-B: a clone request only for the
        // candidate the sender job keeps, verified through the descriptor
        // the request passed (the broker reads no workspace file itself).
        if matches!(r, Route::SwarmClone) {
            let cr: crate::swarm::receive::CloneRequest = serde_json::from_str(&req.body).context("the clone request is not one")?;
            // Review M1, related gap: the clone's term is the term the
            // proof showed.
            if let Some(term) = proven_term {
                anyhow::ensure!(cr.term == term, "the clone request's term {} is not the term of the proof of the role, {term}", cr.term);
            }
            let Some(expected) = self.ledger.candidate_path(&req.target, &cr.db) else {
                bail!("{} for {} has no candidate this broker can check", cr.db, req.target);
            };
            let Some(f) = passed else { bail!("{} for {}: the request passed no candidate", cr.db, req.target) };
            let (owner, sha) = (self.client_uid, cr.sha256.clone());
            let deadline = std::time::Instant::now() + READ_LIMIT;
            tokio::task::spawn_blocking(move || check_candidate_until(&f, &expected, owner, &sha, deadline))
                .await?
                .with_context(|| format!("{} for {} is not the candidate the swarm-clone job keeps", cr.db, req.target))?;
        }
        // F-B: the broker records each promise request it signs; a promise
        // that answers it can later carry the outage path's proof.
        if let (Route::SwarmPromise, Some(role)) = (&r, &self.role) {
            if let Err(e) = role.record_promise_request(&req.target, &req.body) {
                tracing::warn!(err = %e, "signer: the promise request was not recorded");
            }
        }
        Ok(sign_now(key, req))
    }
}

/// Kernel identity bound to the connecting process rather than its PID slot.
pub struct PeerIdentity {
    #[cfg(target_os = "macos")]
    token: Option<super::signer_caller::PeerToken>,
    #[cfg(target_os = "linux")]
    pidfd: Option<std::os::fd::OwnedFd>,
}

impl PeerIdentity {
    fn of(socket: &tokio::net::UnixStream) -> Self {
        #[cfg(target_os = "linux")]
        let pidfd = {
            use std::os::fd::{AsRawFd, FromRawFd};
            let mut fd = -1i32;
            let mut len = std::mem::size_of_val(&fd) as libc::socklen_t;
            let result = unsafe {
                libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERPIDFD, (&mut fd as *mut i32).cast(), &mut len)
            };
            (result == 0 && fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
        };
        let _ = socket;
        Self {
            #[cfg(target_os = "macos")]
            token: super::signer_caller::PeerToken::of(socket),
            #[cfg(target_os = "linux")]
            pidfd,
        }
    }

    #[cfg(target_os = "linux")]
    fn check_alive(&self) -> Result<()> {
        use std::os::fd::AsRawFd;
        let fd = self.pidfd.as_ref().context("the kernel did not provide SO_PEERPIDFD for this forward")?;
        let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        anyhow::ensure!(unsafe { libc::poll(&mut poll, 1, 0) } == 0, "the requesting process exited or could not be verified");
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn linux_socket_binds_the_pidfd_to_the_connecting_process() {
    let (first, second) = tokio::net::UnixStream::pair().unwrap();
    assert_eq!(first.peer_cred().unwrap().pid(), Some(std::process::id() as i32));
    PeerIdentity::of(&second).check_alive().unwrap();
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn linux_forward_compares_the_hop_and_agent_when_observed() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path();
    std::fs::write(path.join("nucleus.toml"), "[instance]\ntest=true\n").unwrap();
    let session = "11111111-1111-4111-8111-111111111111";
    let transcript = crate::claude_session::transcript_path_for(path, session);
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(transcript, r#"{"type":"user","message":{"content":"[agent-msg from:fixture at:t hop:2]"}}"#).unwrap();
    let mut process = std::process::Command::new("sleep")
        .arg("20")
        .env(crate::caller::ENV_CLAUDE_SESSION, session)
        .spawn().unwrap();
    let pid = process.id() as i32;
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 };
    assert!(fd >= 0);
    let peer = PeerIdentity { pidfd: Some(unsafe { OwnedFd::from_raw_fd(fd) }) };
    let (origin, env) = crate::proc_tree::peer_origin_and_env(pid);
    let evidence = crate::caller::forward_evidence(path, &origin, env.as_ref()).await.unwrap();
    let ledger = SqliteLedger { path: path.join("memory/tasks.db") };
    let same = ledger.verify_forward_caller(pid, &evidence, Some(&peer)).await;
    let drop_hop = crate::caller::ForwardedCaller { inbound_hop: 0, ..evidence.clone() };
    let lower = ledger.verify_forward_caller(pid, &drop_hop, Some(&peer)).await;
    let add_agent = crate::caller::ForwardedCaller { agent: Some("fixture".into()), ..evidence.clone() };
    let forged = ledger.verify_forward_caller(pid, &add_agent, Some(&peer)).await;
    process.kill().unwrap();
    process.wait().unwrap();
    assert_eq!(evidence.inbound_hop, 2);
    assert!(same.is_ok());
    assert!(lower.is_err());
    assert!(forged.is_err());
    assert!(peer.check_alive().is_err());
}

/// The peer's process id: from the socket's credentials, or on macOS from
/// `LOCAL_PEERPID`.
fn peer_pid(s: &tokio::net::UnixStream, cred: &tokio::net::unix::UCred) -> Option<i32> {
    if let Some(p) = cred.pid() {
        return Some(p);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: pid and len describe a valid buffer for the option.
        let r = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                &mut pid as *mut libc::pid_t as *mut libc::c_void,
                &mut len,
            )
        };
        if r == 0 && pid > 0 {
            return Some(pid);
        }
    }
    let _ = s;
    None
}

/// Serve signature requests on `listener` (the broker, `nucleus node signer`).
pub async fn serve(listener: tokio::net::UnixListener, key: Arc<Signer>, policy: Arc<BrokerPolicy>) -> Result<()> {
    let limit = Arc::new(tokio::sync::Semaphore::new(16));
    loop {
        let (s, _) = listener.accept().await.context("accepting on the signer socket")?;
        let Ok(permit) = limit.clone().acquire_owned().await else { bail!("closed") };
        let (key, policy) = (key.clone(), policy.clone());
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = tokio::time::timeout(BROKER_TIMEOUT, one(s, &key, &policy)).await {
                tracing::warn!(err = %e, "signer: a request timed out");
            }
        });
    }
}

/// A report nonce request line (review M1): `{"report_nonce":{}}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NonceLine {
    #[allow(dead_code)]
    report_nonce: super::signer_role::NonceRequest,
}

/// The report notice line of builds before review M1
/// (`{"report_notice":{"seq":N}}`), only to refuse it by name.
#[derive(Deserialize)]
struct OldNoticeLine {
    #[allow(dead_code)]
    report_notice: serde_json::Value,
}

async fn one(s: tokio::net::UnixStream, key: &Signer, policy: &BrokerPolicy) {
    let peer = PeerIdentity::of(&s);
    let (uid, pid) = match s.peer_cred() {
        Ok(c) => (c.uid(), peer_pid(&s, &c)),
        Err(e) => {
            tracing::warn!(err = %e, "signer: no peer credentials; refused");
            return;
        }
    };
    let Ok(s) = s.into_std().and_then(|s| {
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(BROKER_TIMEOUT))?;
        s.set_write_timeout(Some(BROKER_TIMEOUT))?;
        Ok(s)
    }) else {
        return;
    };
    let s = Arc::new(s);
    let reader = s.clone();
    // Review L1: the blocking read ends by its own deadline (inside the
    // caller's timeout), so a slow client never keeps a pool thread.
    let deadline = std::time::Instant::now() + READ_LIMIT;
    let read = tokio::task::spawn_blocking(move || recv_line_with_fds(&reader, MAX_LINE, deadline)).await;
    let (line, passed) = match read {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::warn!(uid, pid, err = %e, "signer: the request was not read");
            return;
        }
        Err(_) => return,
    };
    let passed = passed.map(std::fs::File::from);
    let line = String::from_utf8_lossy(&line[..line.len().min(MAX_LINE)]).into_owned();
    let reply = if serde_json::from_str::<NonceLine>(line.trim()).is_ok() {
        match policy.issue_nonce(uid) {
            Ok(n) => Reply { signed: None, error: None, nonce: Some(n) },
            Err(e) => {
                tracing::error!(uid, err = %format!("{e:#}"), "signer: report nonce refused");
                Reply { signed: None, error: Some(format!("{e:#}")), nonce: None }
            }
        }
    } else if serde_json::from_str::<OldNoticeLine>(line.trim()).is_ok() {
        // Review M1: an older reporter's notice is refused by name (fail
        // closed): its reports carry no nonce, so no answer to them counts.
        let e = "report notices were replaced by report nonces: the reporter is of an older build than this broker; restart it with this build";
        tracing::error!(uid, "signer: {e}");
        Reply { signed: None, error: Some(e.into()), nonce: None }
    } else { match serde_json::from_str::<SignRequest>(line.trim()).context("not a signature request") {
        Err(e) => Reply { signed: None, error: Some(format!("{e:#}")), nonce: None },
        Ok(req) => match policy.handle_peer(key, uid, pid, &req, passed, Some(&peer)).await {
            Ok(signed) => {
                tracing::info!(uid, pid, target = %req.target, method = %req.method, path = %req.path, task = ?req.task_id, "signer: signed");
                Reply { signed: Some(signed), error: None, nonce: None }
            }
            Err(e) => {
                tracing::warn!(uid, pid, target = %req.target, method = %req.method, path = %req.path, task = ?req.task_id, err = %format!("{e:#}"), "signer: refused");
                Reply { signed: None, error: Some(format!("{e:#}")), nonce: None }
            }
        },
    } };
    let mut out = serde_json::to_vec(&reply).unwrap_or_default();
    out.push(b'\n');
    let _ = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        (&*s).write_all(&out)
    })
    .await;
}

/// Bind the broker's socket: remove a stale one, bind, and let the workspace
/// user connect (the peer-credential check decides who is answered).
pub fn bind(path: &Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        std::fs::remove_file(path)?;
    }
    let l = tokio::net::UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    Ok(l)
}

#[cfg(test)]
#[path = "signer_role_proof_tests.rs"]
mod role_proof_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// ADR-049 S2b: the broker signs a well-formed promise request to the
    /// node it names, for no task; anything else on that route is refused.
    #[test]
    fn the_broker_signs_only_well_formed_promise_requests() {
        assert_eq!(route("POST", "/v1/swarm/promise"), Some(Route::SwarmPromise));
        let inner = crate::swarm::wire::PromiseRequest {
            node: "node-a".into(),
            to: "node-b".into(),
            instance_kind: crate::swarm::wire::InstanceKind::Test,
            term: 3,
            list_version: "v".into(),
            sent_at_wall: 0,
            nonce: "n".into(),
        };
        let env = crate::swarm::wire::Signed { body: serde_json::to_string(&inner).unwrap(), sig: "s".into() };
        let req = |target: &str, body: String, task: Option<&str>| SignRequest {
            target: target.into(),
            caller: "node-a".into(),
            method: "POST".into(),
            path: "/v1/swarm/promise".into(),
            body,
            task_id: task.map(String::from),
            ..serde_json::from_str("{\"target\":\"x\",\"caller\":\"x\",\"method\":\"x\",\"path\":\"x\"}").unwrap()
        };
        let ok = serde_json::to_string(&env).unwrap();
        assert!(decide(&Route::SwarmPromise, &req("node-b", ok.clone(), None), 1, None).is_ok());
        assert!(decide(&Route::SwarmPromise, &req("node-c", ok.clone(), None), 1, None).is_err(), "another target");
        assert!(decide(&Route::SwarmPromise, &req("node-b", ok, Some("t-1")), 1, None).is_err(), "for a task");
        assert!(decide(&Route::SwarmPromise, &req("node-b", "{}".into(), None), 1, None).is_err(), "not a promise request");
    }
    use std::collections::HashMap;

    pub(crate) struct FixedLedger(pub std::sync::Mutex<HashMap<String, TaskFacts>>);

    #[async_trait]
    impl TaskLedger for FixedLedger {
        async fn task(&self, id: &str) -> Result<Option<TaskFacts>> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }
    }

    const TASK: &str = "0123456789abcdef0123456789abcdef";
    const SID: &str = "11111111-2222-3333-4444-555555555555";

    fn req(method: &str, path: &str, body: &str, task: Option<&str>) -> SignRequest {
        SignRequest {
            target: "homelab".into(),
            caller: "mac".into(),
            method: method.into(),
            path: path.into(),
            body: body.into(),
            task_id: task.map(str::to_string),
            test_instance: false,
            role_proof: None,
        }
    }

    fn running(pid: i64) -> TaskFacts {
        TaskFacts { status: "running".into(), runner_pid: Some(pid), host: Some("homelab".into()), session_id: Some(SID.into()), ..Default::default() }
    }

    #[test]
    fn only_worker_routes() {
        assert_eq!(route("GET", "/v1/capabilities"), Some(Route::Capabilities));
        assert_eq!(route("POST", "/v1/sessions"), Some(Route::Spawn));
        assert_eq!(route("POST", &format!("/v1/sessions/{SID}/submit")), Some(Route::Submit(SID.into())));
        assert_eq!(route("GET", &format!("/v1/sessions/{SID}/transcript?offset=12")), Some(Route::Transcript(SID.into())));
        assert_eq!(route("DELETE", &format!("/v1/sessions/{SID}")), Some(Route::Close(SID.into())));
        // `ask`, odd queries, bad ids and other methods are never signed.
        assert_eq!(route("POST", &format!("/v1/sessions/{SID}/ask")), None);
        assert_eq!(route("GET", &format!("/v1/sessions/{SID}/transcript?offset=1&x=2")), None);
        assert_eq!(route("GET", &format!("/v1/sessions/{SID}/transcript?offset=")), None);
        assert_eq!(route("DELETE", "/v1/sessions/../x"), None);
        assert_eq!(route("PUT", "/v1/sessions"), None);
        assert_eq!(route("GET", "/v1/capabilities?x"), None);
    }

    /// ADR-040 on ADR-047: the approval routes of a session, for its own
    /// worker only, with a well-formed ask id.
    #[test]
    fn approval_routes_are_the_own_workers() {
        let ask = "ab".repeat(16);
        assert_eq!(route("GET", &format!("/v1/sessions/{SID}/approvals")), Some(Route::Approvals(SID.into())));
        assert_eq!(route("POST", &format!("/v1/sessions/{SID}/approvals/{ask}")), Some(Route::Answer(SID.into())));
        assert_eq!(route("POST", &format!("/v1/sessions/{SID}/approvals/../x")), None);
        assert_eq!(route("POST", &format!("/v1/sessions/{SID}/approvals/{}", "AB".repeat(16))), None);
        assert_eq!(route("GET", &format!("/v1/sessions/{SID}/approvals?x=1")), None);
        assert_eq!(route("DELETE", &format!("/v1/sessions/{SID}/approvals/{ask}")), None);
        let f = running(4242);
        let list = req("GET", &format!("/v1/sessions/{SID}/approvals"), "", Some(TASK));
        assert!(decide(&Route::Approvals(SID.into()), &list, 4242, Some(&f)).is_ok());
        assert!(decide(&Route::Approvals(SID.into()), &list, 999, Some(&f)).is_err(), "another process");
        let answer = req("POST", &format!("/v1/sessions/{SID}/approvals/{ask}"), "{}", Some(TASK));
        assert!(decide(&Route::Answer(SID.into()), &answer, 4242, Some(&f)).is_ok());
        assert!(decide(&Route::Answer(SID.into()), &answer, 999, Some(&f)).is_err(), "another process");
        let done = TaskFacts { status: "done".into(), ..f.clone() };
        assert!(decide(&Route::Answer(SID.into()), &answer, 4242, Some(&done)).is_err(), "a finished task");
        let other_sid = "99999999-2222-3333-4444-555555555555";
        assert!(decide(&Route::Answer(other_sid.into()), &answer, 4242, Some(&f)).is_err(), "another task's session");
    }

    /// Review M1: a session that is not the task's own worker cannot get a
    /// session started or driven, even for a real task.
    #[test]
    fn only_the_tasks_own_worker_drives_its_session() {
        let spawn_body = serde_json::json!({"task_id": TASK, "profile": "agentic"}).to_string();
        let f = running(4242);
        let spawn = req("POST", "/v1/sessions", &spawn_body, Some(TASK));
        assert!(decide(&Route::Spawn, &spawn, 4242, Some(&f)).is_ok());
        // Another process of the same user (a chat session, a worker).
        assert!(decide(&Route::Spawn, &spawn, 999, Some(&f)).is_err());
        // No task, an unknown task, a task placed elsewhere, a finished task.
        assert!(decide(&Route::Spawn, &req("POST", "/v1/sessions", &spawn_body, None), 4242, Some(&f)).is_err());
        assert!(decide(&Route::Spawn, &spawn, 4242, None).is_err());
        let elsewhere = TaskFacts { host: Some("other".into()), ..f.clone() };
        assert!(decide(&Route::Spawn, &spawn, 4242, Some(&elsewhere)).is_err());
        let done = TaskFacts { status: "done".into(), ..f.clone() };
        assert!(decide(&Route::Spawn, &spawn, 4242, Some(&done)).is_err());
        // A body for another task under this task's name.
        let other_body = serde_json::json!({"task_id": "f".repeat(32), "profile": "agentic"}).to_string();
        assert!(decide(&Route::Spawn, &req("POST", "/v1/sessions", &other_body, Some(TASK)), 4242, Some(&f)).is_err());

        let sub = req("POST", &format!("/v1/sessions/{SID}/submit"), "{}", Some(TASK));
        assert!(decide(&Route::Submit(SID.into()), &sub, 4242, Some(&f)).is_ok());
        assert!(decide(&Route::Submit(SID.into()), &sub, 999, Some(&f)).is_err());
        // Another task's session.
        let other_sid = "99999999-2222-3333-4444-555555555555";
        assert!(decide(&Route::Submit(other_sid.into()), &sub, 4242, Some(&f)).is_err());
        // Closing a finished task's session is anyone's (the sweep), a
        // running one's only the worker's.
        let close = req("DELETE", &format!("/v1/sessions/{SID}"), "", Some(TASK));
        assert!(decide(&Route::Close(SID.into()), &close, 999, Some(&done)).is_ok());
        assert!(decide(&Route::Close(SID.into()), &close, 999, Some(&f)).is_err());
        // Reads of capabilities need no task.
        assert!(decide(&Route::Capabilities, &req("GET", "/v1/capabilities", "", None), 1, None).is_ok());
    }

    #[tokio::test]
    async fn the_broker_checks_uid_caller_and_target() {
        let key = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let ledger = Arc::new(FixedLedger(std::sync::Mutex::new(HashMap::from([(TASK.to_string(), running(77))]))));
        let p = BrokerPolicy { client_uid: 501, caller: "mac".into(), peers: vec!["homelab".into()], ledger, test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None };
        let caps = req("GET", "/v1/capabilities", "", None);
        assert!(p.handle(&key, 501, Some(1), &caps).await.is_ok());
        assert!(p.handle(&key, 502, Some(1), &caps).await.is_err());
        assert!(p.handle(&key, 501, None, &caps).await.is_err());
        assert!(p.handle(&key, 501, Some(1), &SignRequest { caller: "laptop".into(), ..caps.clone() }).await.is_err());
        assert!(p.handle(&key, 501, Some(1), &SignRequest { target: "far".into(), ..caps.clone() }).await.is_err());
        let ask = req("POST", &format!("/v1/sessions/{SID}/ask"), "{}", Some(TASK));
        assert!(p.handle(&key, 501, Some(77), &ask).await.is_err());
        // A signature it gives verifies with the broker's public key.
        let s = p.handle(&key, 501, Some(77), &req("POST", &format!("/v1/sessions/{SID}/submit"), "{}", Some(TASK))).await.unwrap();
        let c = sign::canonical("homelab", "mac", "POST", &format!("/v1/sessions/{SID}/submit"), s.ts, &s.nonce, b"{}");
        assert!(sign::verify(&key.public_key_b64(), &c, &s.signature));
    }

    #[tokio::test]
    async fn test_instance_broker_signs_only_test_requests() {
        let key = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let ledger = Arc::new(FixedLedger(std::sync::Mutex::new(HashMap::new())));
        let live = BrokerPolicy { client_uid: 501, caller: "mac".into(), peers: vec!["homelab".into()], ledger: ledger.clone(), test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None };
        let test = BrokerPolicy { test_instance: true, ..live_clone(&live) };
        let caps = req("GET", "/v1/capabilities", "", None);
        let caps_test = SignRequest { test_instance: true, ..caps.clone() };
        // Live broker: refuses a test request; test broker: refuses a live one
        // (an older client sends no field: live).
        assert!(live.handle(&key, 501, Some(1), &caps_test).await.is_err());
        assert!(test.handle(&key, 501, Some(1), &caps).await.is_err());
        // Test with test: signed over the test canonical string.
        let s = test.handle(&key, 501, Some(1), &caps_test).await.unwrap();
        let c = sign::canonical_for(true, "homelab", "mac", "GET", "/v1/capabilities", s.ts, &s.nonce, b"");
        assert!(sign::verify(&key.public_key_b64(), &c, &s.signature));
        let live_c = sign::canonical("homelab", "mac", "GET", "/v1/capabilities", s.ts, &s.nonce, b"");
        assert!(!sign::verify(&key.public_key_b64(), &live_c, &s.signature));
        let old: SignRequest = serde_json::from_str(r#"{"target":"homelab","caller":"mac","method":"GET","path":"/v1/capabilities"}"#).unwrap();
        assert!(!old.test_instance);
    }

    /// ADR-049 S7: the routes only the primary may ask for; a worker's own
    /// requests (capabilities, promise, forward, changes) are not among
    /// them. The broker's refusal on a worker and its signing on the
    /// primary are in `role_proof_tests` (F-B).
    #[test]
    fn the_routes_only_the_primary_may_ask_for() {
        for r in [Route::SwarmPromise, Route::SwarmForward, Route::SwarmChanges, Route::SwarmTakeOver, Route::SwarmReturnComplete, Route::Health, Route::Capabilities] {
            assert!(!r.primary_only(), "{r:?}");
        }
        for r in [Route::Spawn, Route::SwarmClone, Route::SwarmCloneReceipt, Route::CloneReserve, Route::Close(SID.into())] {
            assert!(r.primary_only(), "{r:?}");
        }
    }

    fn live_clone(p: &BrokerPolicy) -> BrokerPolicy {
        BrokerPolicy { client_uid: p.client_uid, caller: p.caller.clone(), peers: p.peers.clone(), ledger: p.ledger.clone(), test_instance: p.test_instance, clone_collect_window: p.clone_collect_window, role: p.role.clone() }
    }

    /// The socket round trip, with the real peer credentials of this test
    /// process (same uid, so the client's other-uid check is off here; it is
    /// tested by [`check_broker_uid`] below).
    #[tokio::test]
    async fn over_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signer.sock");
        let key = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let me = std::process::id() as i64;
        let ledger = Arc::new(FixedLedger(std::sync::Mutex::new(HashMap::from([(TASK.to_string(), running(me))]))));
        let policy = Arc::new(BrokerPolicy { client_uid: current_uid(), caller: "mac".into(), peers: vec!["homelab".into()], ledger, test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None });
        let l = bind(&path).unwrap();
        tokio::spawn(serve(l, key.clone(), policy));
        let b = Broker { socket: path.clone(), require_other_uid: false, workspace: None };
        let sub = req("POST", &format!("/v1/sessions/{SID}/submit"), "{}", Some(TASK));
        assert!(b.sign(&sub).await.is_ok());
        let e = b.sign(&req("POST", &format!("/v1/sessions/{SID}/ask"), "{}", Some(TASK))).await.unwrap_err();
        assert!(format!("{e:#}").contains("refused"), "{e:#}");
        // The client refuses a broker of its own uid.
        let strict = Broker { socket: path, require_other_uid: true, workspace: None };
        assert!(format!("{:#}", strict.sign(&sub).await.unwrap_err()).contains("own OS user"));
        assert!(check_broker_uid(501, 502).is_ok());
    }

    /// Review C3-04: the result read of a windowless run on a node goes
    /// through the broker, for the task's own running worker and its own
    /// session only, over the socket.
    #[tokio::test]
    async fn the_broker_signs_the_result_read_of_the_tasks_own_session() {
        assert_eq!(route("GET", &format!("/v1/sessions/{SID}/result")), Some(Route::Result(SID.into())));
        assert_eq!(route("GET", "/v1/sessions/not-a-uuid/result"), None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signer.sock");
        let key = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let me = std::process::id() as i64;
        let ledger = Arc::new(FixedLedger(std::sync::Mutex::new(HashMap::from([(TASK.to_string(), running(me))]))));
        let policy = Arc::new(BrokerPolicy { client_uid: current_uid(), caller: "mac".into(), peers: vec!["homelab".into()], ledger, test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None });
        let l = bind(&path).unwrap();
        tokio::spawn(serve(l, key.clone(), policy));
        let b = Broker { socket: path, require_other_uid: false, workspace: None };
        let s = b.sign(&req("GET", &format!("/v1/sessions/{SID}/result"), "", Some(TASK))).await.unwrap();
        let c = sign::canonical("homelab", "mac", "GET", &format!("/v1/sessions/{SID}/result"), s.ts, &s.nonce, b"");
        assert!(sign::verify(&key.public_key_b64(), &c, &s.signature));
        let other = "99999999-2222-3333-4444-555555555555";
        assert!(b.sign(&req("GET", &format!("/v1/sessions/{other}/result"), "", Some(TASK))).await.is_err(), "another task's session");
    }

    #[tokio::test]
    async fn the_ledger_reads_tasks_db_read_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = crate::tasks::open(dir.path()).await.unwrap();
        sqlx::query("INSERT INTO tasks (id, kind, title, brief, origin, requested_by, status, created_at, runner_pid, host, session_id)
                     VALUES (?1, 'general', 't', 'b', 'cli', 'operator', 'running', '2026-01-01T00:00:00Z', 77, 'homelab', ?2)")
            .bind(TASK)
            .bind(SID)
            .execute(&pool)
            .await
            .unwrap();
        let l = SqliteLedger { path: dir.path().join("memory/tasks.db") };
        assert_eq!(l.task(TASK).await.unwrap(), Some(TaskFacts { origin: "cli".into(), kind: "general".into(), ..running(77) }));
        assert_eq!(l.task(&"e".repeat(32)).await.unwrap(), None);
    }

    // ── the clone rule (ADR-049 P8) ────────────────────────────────────

    /// The clone id of the test builder task (P8 fix round, M1).
    fn cid() -> String {
        super::super::clone_id_for_task(BTASK).unwrap()
    }
    const BTASK: &str = "fedcba9876543210fedcba9876543210";

    fn clone_req(method: &str, path: &str, body: &str) -> SignRequest {
        SignRequest {
            target: "homelab".into(),
            caller: "mac".into(),
            method: method.into(),
            path: path.into(),
            body: body.into(),
            task_id: Some(BTASK.into()),
            test_instance: false,
            role_proof: None,
        }
    }

    fn builder(status: &str, finished_ago: Option<i64>) -> TaskFacts {
        let now = chrono::Utc::now();
        TaskFacts {
            status: status.into(),
            runner_pid: None,
            host: Some("homelab".into()),
            session_id: None,
            origin: "pipeline".into(),
            kind: BUILDER_KIND.into(),
            finished_at: finished_ago.map(|s| (now - chrono::Duration::seconds(s)).to_rfc3339()),
        }
    }

    fn reserve_body(task: &str) -> String {
        serde_json::json!({"task_id": task, "repo": "acme/widget", "base_sha": "a".repeat(40), "candidates": []}).to_string()
    }

    fn build_body() -> String {
        serde_json::json!({"repo": "acme/widget", "kind": "build", "timeout_secs": 60}).to_string()
    }

    /// Every clone route, with its method, path and a body.
    fn clone_routes() -> Vec<(&'static str, Route, SignRequest)> {
        vec![
            ("reserve", Route::CloneReserve, clone_req("POST", "/v1/clones", &reserve_body(BTASK))),
            ("upload", Route::CloneUpload(cid()), clone_req("POST", &format!("/v1/clones/{}/bundle", cid()), "{}")),
            ("prepare", Route::ClonePrepare(cid()), clone_req("POST", &format!("/v1/clones/{}/prepare", cid()), "{}")),
            ("run", Route::CloneRun(cid()), clone_req("POST", &format!("/v1/clones/{}/run", cid()), &build_body())),
            ("run status", Route::CloneRunStatus(cid()), clone_req("GET", &format!("/v1/clones/{}/run", cid()), "")),
            ("collect", Route::CloneCollect(cid()), clone_req("POST", &format!("/v1/clones/{}/collect", cid()), "{}")),
            ("fetch", Route::CloneDownload(cid()), clone_req("GET", &format!("/v1/clones/{}/bundle?offset=0", cid()), "")),
            ("delete", Route::CloneDelete(cid()), clone_req("DELETE", &format!("/v1/clones/{}", cid()), "")),
        ]
    }

    fn signs(r: &Route, req: &SignRequest, f: &TaskFacts) -> bool {
        decide_clone(r, req, Some(f), chrono::Utc::now(), CLONE_COLLECT_WINDOW_MIN).is_ok()
    }

    #[test]
    fn clone_routes_parse_strictly() {
        for (name, want, req) in clone_routes() {
            assert_eq!(route(&req.method, &req.path), Some(want.clone()), "{name}");
            assert!(want.is_clone(), "{name}");
        }
        for (m, p) in [
            ("POST", "/v1/clones/ABC/prepare"),
            ("POST", "/v1/clones/0123/prepare"),
            ("GET", &*format!("/v1/clones/{}/bundle?offset=1&x=2", cid())),
            ("GET", &*format!("/v1/clones/{}/bundle", cid())),
            ("POST", &*format!("/v1/clones/{}/write", cid())),
            ("PUT", &*format!("/v1/clones/{}", cid())),
            ("DELETE", "/v1/clones"),
        ] {
            assert_eq!(route(m, p), None, "{m} {p}");
        }
    }

    /// Each route per state of a builder task, as the ruling sets them.
    #[test]
    fn the_clone_rule_per_route_and_task_state() {
        let window = CLONE_COLLECT_WINDOW_MIN.as_secs() as i64;
        // (state, finished seconds ago) → routes signed
        let cases: Vec<(TaskFacts, &[&str])> = vec![
            // L1: a queued builder only makes its clone (and may delete it).
            (builder("queued", None), &["reserve", "upload", "prepare", "delete"]),
            (builder("running", None), &["reserve", "upload", "prepare", "run", "run status", "collect", "fetch", "delete"]),
            (builder("done", Some(60)), &["run", "run status", "collect", "fetch", "delete"]),
            (builder("done", Some(window + 60)), &["delete"]),
            (builder("done", Some(8 * 24 * 3600)), &[]),
            (builder("failed", Some(60)), &["delete"]),
            (builder("cancelled", Some(60)), &["delete"]),
            (builder("interrupted", Some(6 * 24 * 3600)), &["delete"]),
            (builder("interrupted", Some(8 * 24 * 3600)), &[]),
            (builder("done", None), &[]),
        ];
        for (f, allowed) in cases {
            for (name, r, req) in clone_routes() {
                assert_eq!(signs(&r, &req, &f), allowed.contains(&name), "{name} for {} {:?}", f.status, f.finished_at);
            }
        }
    }

    /// The task conditions: named, in the ledger, a pipeline builder, on the
    /// target node; a run of the test command is never signed for a builder.
    #[test]
    fn the_clone_rule_checks_the_task() {
        let ok = builder("running", None);
        for (name, r, req) in clone_routes() {
            assert!(signs(&r, &req, &ok), "{name}");
            let unnamed = SignRequest { task_id: None, ..req.clone() };
            assert!(decide_clone(&r, &unnamed, Some(&ok), chrono::Utc::now(), CLONE_COLLECT_WINDOW_MIN).is_err(), "{name}: no task");
            assert!(decide_clone(&r, &req, None, chrono::Utc::now(), CLONE_COLLECT_WINDOW_MIN).is_err(), "{name}: not in the ledger");
            for bad in [
                TaskFacts { origin: "operator".into(), ..ok.clone() },
                TaskFacts { origin: "whatsapp-dm".into(), ..ok.clone() },
                TaskFacts { kind: "work-review".into(), ..ok.clone() },
                TaskFacts { kind: "general".into(), ..ok.clone() },
                TaskFacts { host: Some("laptop".into()), ..ok.clone() },
                TaskFacts { host: None, ..ok.clone() },
            ] {
                assert!(!signs(&r, &req, &bad), "{name}: {bad:?}");
            }
        }
        // M1: another task's clone, and a reserve for another task.
        let other = super::super::clone_id_for_task("00000000000000000000000000000000").unwrap();
        for (m, p) in [("POST", format!("/v1/clones/{other}/collect")), ("DELETE", format!("/v1/clones/{other}")), ("POST", format!("/v1/clones/{other}/run"))] {
            let req = clone_req(m, &p, &build_body());
            let r = route(m, &p).unwrap();
            assert!(!signs(&r, &req, &ok), "{m} {p}: another task's clone was signed");
        }
        let foreign = clone_req("POST", "/v1/clones", &reserve_body("00000000000000000000000000000000"));
        assert!(!signs(&Route::CloneReserve, &foreign, &ok));
        let run = Route::CloneRun(cid());
        let tests = clone_req("POST", &format!("/v1/clones/{}/run", cid()), &serde_json::json!({"repo": "acme/widget", "kind": "tests", "timeout_secs": 60}).to_string());
        assert!(!signs(&run, &tests, &ok));
        let with_command =
            clone_req("POST", &format!("/v1/clones/{}/run", cid()), &serde_json::json!({"repo": "acme/widget", "kind": "build", "timeout_secs": 60, "command": "x"}).to_string());
        assert!(!signs(&run, &with_command, &ok));
        // The window follows a longer configured build-check limit.
        assert_eq!(clone_collect_window(30), CLONE_COLLECT_WINDOW_MIN);
        assert_eq!(clone_collect_window(240), Duration::from_secs(240 * 60 + 30 * 60));
    }

    /// Through the broker: a clone route of a live builder is signed, any
    /// other task's is refused.
    #[tokio::test]
    async fn the_broker_signs_clone_routes_by_the_rule() {
        let ledger = Arc::new(FixedLedger(std::sync::Mutex::new(Default::default())));
        ledger.0.lock().unwrap().insert(BTASK.to_string(), builder("running", None));
        let p = BrokerPolicy { client_uid: 501, caller: "mac".into(), peers: vec!["homelab".into()], ledger: ledger.clone(), test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None };
        let key = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let req = clone_req("POST", &format!("/v1/clones/{}/prepare", cid()), "{}");
        assert!(p.handle(&key, 501, Some(4242), &req).await.is_ok());
        ledger.0.lock().unwrap().insert(BTASK.to_string(), TaskFacts { origin: "operator".into(), ..builder("running", None) });
        assert!(p.handle(&key, 501, Some(4242), &req).await.is_err());
    }

    #[test]
    fn the_signer_binds_an_adopting_driver_to_its_claimed_session() {
        let id = "a".repeat(32);
        let sid = uuid::Uuid::new_v4().to_string();
        let request = SignRequest {
            target: "session-node".into(), caller: "new-primary".into(), method: "GET".into(),
            path: format!("/v1/sessions/{sid}/result"), body: String::new(),
            task_id: Some(id), test_instance: true, role_proof: None,
        };
        let facts = TaskFacts {
            status: "running".into(),
            runner_pid: Some(713),
            host: Some("session-node".into()),
            session_id: Some(sid),
            ..Default::default()
        };
        let route = route(&request.method, &request.path).unwrap();
        assert!(decide(&route, &request, 713, Some(&facts)).is_ok());
        assert!(decide(&route, &request, 714, Some(&facts)).is_err());
    }

}
