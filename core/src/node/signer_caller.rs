//! The macOS signer cannot read KERN_PROCARGS2 across UIDs. Launchd starts
//! the bootstrap as root so it can give the signer a private socket to a
//! caller inspector running as the workspace user. Both drop root before
//! reading workspace settings or serving requests. Only the signer has
//! access to its key, and there is no named socket for the inspector.

use crate::caller::{self, ForwardedCaller};
use crate::proc_tree;
use anyhow::{ensure, Context, Result};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::{timeout_at, Instant};
use std::time::Duration;

const BOOTSTRAP: &str = "node-signer-bootstrap";
const INSPECT: &str = "node-signer-inspect";
const INHERITED: &str = "NUCLEUS_SIGNER_INSPECTOR";

struct Account {
    uid: u32,
    gid: u32,
    home: OsString,
    name: OsString,
    shell: OsString,
}

fn account(name: &OsStr) -> Result<Account> {
    let name = CString::new(name.as_bytes())?;
    // This runs before starting threads. Copy the passwd fields before the
    // next lookup, which may reuse libc's buffer.
    let account = unsafe { libc::getpwnam(name.as_ptr()).as_ref() }.context("signer setup account does not exist")?;
    let home = unsafe { CStr::from_ptr(account.pw_dir) }.to_bytes().to_vec();
    ensure!(account.pw_uid != 0 && account.pw_gid != 0, "signer setup accounts cannot use root's uid or gid");
    let name = unsafe { CStr::from_ptr(account.pw_name) }.to_bytes().to_vec();
    let shell = unsafe { CStr::from_ptr(account.pw_shell) }.to_bytes().to_vec();
    Ok(Account { uid: account.pw_uid, gid: account.pw_gid, home: OsString::from_vec(home), name: OsString::from_vec(name), shell: OsString::from_vec(shell) })
}

/// Dispatch the private launchd entry points before the CLI starts threads.
pub fn early_entry() -> Option<Result<()>> {
    let mut args = std::env::args_os().skip(1);
    match args.next()?.to_str()? {
        BOOTSTRAP => Some(match (args.next(), args.next(), args.next()) {
            (Some(signer), Some(workspace), None) => bootstrap(&signer, &workspace),
            _ => Err(anyhow::anyhow!("signer bootstrap needs the signer and workspace accounts")),
        }),
        INSPECT => Some(inspect()),
        _ => None,
    }
}

fn bootstrap(signer: &OsStr, workspace: &OsStr) -> Result<()> {
    ensure!(unsafe { libc::getuid() } == 0, "the signer bootstrap must run from the system LaunchDaemon");
    ensure!(hardened(), "the signer bootstrap needs hardened runtime without get-task-allow");
    let signer = account(signer)?;
    let workspace = account(workspace)?;
    ensure!(signer.uid != workspace.uid && signer.gid != workspace.gid, "the signer needs its own user and group");
    let binary = std::env::current_exe()?;
    let (broker, inspector) = UnixStream::pair()?;
    let mut examiner = Command::new(&binary)
        .arg(INSPECT)
        .current_dir("/")
        .env_clear()
        .env("HOME", workspace.home)
        .uid(workspace.uid)
        .gid(workspace.gid)
        .stdin(Stdio::from(OwnedFd::from(inspector)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the signer caller inspector")?;

    let error = Command::new(binary)
        .args(["node", "signer"])
        .env("HOME", signer.home)
        .env("USER", &signer.name)
        .env("LOGNAME", &signer.name)
        .env("SHELL", signer.shell)
        .env(INHERITED, workspace.uid.to_string())
        .uid(signer.uid)
        .gid(signer.gid)
        .stdin(Stdio::from(OwnedFd::from(broker)))
        .exec();
    // A successful exec keeps the launchd PID and closes the bootstrap's FDs.
    let _ = examiner.kill();
    let _ = examiner.wait();
    Err(error).context("starting the signer under its separate account")
}

fn hardened() -> bool {
    unsafe extern "C" {
        fn csops(pid: i32, operation: u32, address: *mut u32, size: usize) -> i32;
    }
    let mut flags = 0u32;
    // XNU CS_OPS_STATUS, CS_RUNTIME and CS_GET_TASK_ALLOW, respectively.
    let result = unsafe { csops(libc::getpid(), 0, &mut flags, std::mem::size_of_val(&flags)) };
    result == 0 && flags & 0x10000 != 0 && flags & 0x4 == 0
}

fn inherited_socket() -> Result<UnixStream> {
    // Duplicate stdin with close-on-exec, then seal the inherited descriptor
    // too. A command the broker launches must not inherit the private socket.
    let fd = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("opening the private caller inspection socket");
    }
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error()).context("sealing the caller inspection socket");
    }
    socket.peer_addr()?;
    Ok(socket)
}

fn inspect() -> Result<()> {
    // The workspace owns the inspected processes. Keep it from attaching to
    // the launchd-started inspector and writing its private socket directly.
    if unsafe { libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("protecting the signer caller inspector");
    }
    ensure!(unsafe { libc::getuid() } != 0, "the caller inspector must run under the workspace account");
    let socket = inherited_socket()?;
    let mut reader = BufReader::new(&socket);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        let request: Request = serde_json::from_str(&line)?;
        line.clear();
        let evidence = rt.block_on(observe(request.peer, &request.workspace));
        serde_json::to_writer(&socket, &Answer { number: request.number, evidence })?;
        (&socket).write_all(b"\n")?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PeerToken {
    pub pid: i32,
    version: u32,
}

impl PeerToken {
    pub fn of(socket: &tokio::net::UnixStream) -> Option<Self> {
        use std::os::fd::AsRawFd;
        let mut token = [0u32; 8];
        let mut len = std::mem::size_of_val(&token) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(socket.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERTOKEN, token.as_mut_ptr().cast(), &mut len)
        };
        (result == 0 && len as usize == std::mem::size_of_val(&token))
            .then(|| Self { pid: token[5] as i32, version: token[7] })
            .filter(|p| p.pid > 1)
    }

    fn still_matches(self) -> bool {
        self.pid > 1 && pid_version(self.pid) == Some(self.version)
    }
}

// XNU audit_token_t is eight u32 words. TASK_AUDIT_TOKEN uses that same
// layout as LOCAL_PEERTOKEN (pid in word 5 and pidversion in word 7).
fn pid_version(pid: i32) -> Option<u32> {
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_name_for_pid(task: u32, pid: i32, name: *mut u32) -> i32;
        fn task_info(task: u32, flavor: u32, info: *mut u32, count: *mut u32) -> i32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
    }
    let mut name = 0;
    let task = unsafe { mach_task_self_ };
    if unsafe { task_name_for_pid(task, pid, &mut name) } != 0 {
        return None;
    }
    let mut token = [0u32; 8];
    let mut count = token.len() as u32;
    let result = unsafe { task_info(name, 15 /* TASK_AUDIT_TOKEN */, token.as_mut_ptr(), &mut count) };
    unsafe { mach_port_deallocate(task, name) };
    (result == 0 && count == token.len() as u32 && token[5] == pid as u32).then_some(token[7])
}

async fn observe(peer: PeerToken, workspace: &Path) -> Option<ForwardedCaller> {
    if !peer.still_matches() {
        return None;
    }
    let (origin, env) = proc_tree::peer_origin_and_env(peer.pid);
    let evidence = caller::forward_evidence(workspace, &origin, env.as_ref()).await;
    // The connected process must survive both the tree and workspace reads.
    peer.still_matches().then_some(evidence).flatten()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Request {
    number: u64,
    peer: PeerToken,
    workspace: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Answer {
    number: u64,
    evidence: Option<ForwardedCaller>,
}

#[derive(Debug)]
pub(crate) struct Disconnected(pub String);

impl std::fmt::Display for Disconnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "caller inspector disconnected: {}", self.0)
    }
}
impl std::error::Error for Disconnected {}

pub struct Inspector {
    workspace: PathBuf,
    next: Mutex<u64>,
    requests: mpsc::Sender<Request>,
    replies: watch::Receiver<Option<std::sync::Arc<Answer>>>,
    failure: watch::Receiver<Option<String>>,
}

impl Inspector {
    pub async fn from_launchd(workspace: PathBuf, client_uid: u32) -> Result<Option<Self>> {
        let Some(uid) = std::env::var_os(INHERITED) else { return Ok(None) };
        ensure!(uid == client_uid.to_string().as_str(), "the signer inspector's uid differs from signer_client_uid");
        let socket = inherited_socket()?;
        socket.set_nonblocking(true)?;
        let inspector = Self::new(workspace, tokio::net::UnixStream::from_std(socket)?);
        let probe = PeerToken { pid: 0, version: 0 };
        ensure!(inspector.inspect(probe).await?.is_none(), "invalid caller inspector startup response");
        Ok(Some(inspector))
    }

    fn new(workspace: PathBuf, socket: tokio::net::UnixStream) -> Self {
        let (read, mut write) = socket.into_split();
        let (requests, mut pending) = mpsc::channel::<Request>(1);
        let (answers, replies) = watch::channel(None);
        let (failed, failure) = watch::channel(None);
        let writer_failed = failed.clone();
        tokio::spawn(async move {
            while let Some(request) = pending.recv().await {
                let mut frame = serde_json::to_vec(&request).expect("private request serializes");
                frame.push(b'\n');
                if let Err(error) = write.write_all(&frame).await {
                    writer_failed.send_replace(Some(error.to_string()));
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(read).lines();
            let reason = loop {
                match lines.next_line().await {
                    Ok(Some(line)) => match serde_json::from_str::<Answer>(&line) {
                        Ok(answer) => { answers.send_replace(Some(std::sync::Arc::new(answer))); }
                        Err(error) => break error.to_string(),
                    },
                    Ok(None) => break "end of file".to_string(),
                    Err(error) => break error.to_string(),
                }
            };
            failed.send_replace(Some(reason));
        });
        Self { workspace, next: Mutex::new(0), requests, replies, failure }
    }

    pub async fn lost(&self) -> Disconnected {
        let mut failure = self.failure.clone();
        let result = match failure.wait_for(Option::is_some).await {
            Ok(reason) => Disconnected(reason.as_ref().expect("a disconnect is present").clone()),
            Err(_) => Disconnected("the transport stopped".into()),
        };
        result
    }

    pub async fn inspect(&self, peer: PeerToken) -> Result<Option<ForwardedCaller>> {
        self.inspect_with_limit(peer, super::signer::BROKER_TIMEOUT).await
    }

    async fn inspect_with_limit(&self, peer: PeerToken, limit: Duration) -> Result<Option<ForwardedCaller>> {
        let deadline = Instant::now() + limit;
        let exchange = async {
            let mut next = self.next.lock().await;
            *next += 1;
            let number = *next;
            let mut replies = self.replies.clone();
            self.requests.send(Request { number, peer, workspace: self.workspace.clone() }).await
                .map_err(|_| Disconnected("the request channel closed".into()))?;
            let response = replies.wait_for(|reply| reply.as_ref().is_some_and(|answer| answer.number >= number)).await
                .map_err(|_| Disconnected("the response channel closed".into()))?;
            let response = response.as_ref().expect("a numbered response is present");
            ensure!(response.number == number, "unexpected caller inspector response number");
            Ok(response.evidence.clone())
        };
        tokio::select! {
            biased;
            error = self.lost() => Err(error.into()),
            result = timeout_at(deadline, exchange) => result.context("the caller inspection timed out")?,
        }
    }
}

// The signer alone writes this in the socket's directory. The workspace
// reporter reads only the episode timestamp, which survives launchd restarts.
const HEALTH_FILE: &str = "inspector-health.json";
const REPEAT_MS: i64 = 5 * 60 * 1000;
const QUIET_MS: i64 = 60 * 60 * 1000;
pub(crate) const EXIT_INSPECTOR_LOST: i32 = 76;

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Health {
    last_loss: i64,
    episode: Option<i64>,
}

impl Health {
    fn lose(&mut self, now: i64) {
        let gap = now.saturating_sub(self.last_loss);
        if !(0..=QUIET_MS).contains(&gap) {
            self.episode = None;
        }
        if self.last_loss > 0 && (0..=REPEAT_MS).contains(&gap) {
            self.episode.get_or_insert(self.last_loss);
        }
        self.last_loss = now;
    }

    fn active(&self, now: i64) -> Option<i64> {
        self.episode.filter(|episode| *episode > 0 && *episode <= self.last_loss
            && (0..=QUIET_MS).contains(&now.saturating_sub(self.last_loss)))
    }
}

fn read_health(dir: &Path) -> Option<Health> {
    let file = super::super::swarm::notices::read_small_file(&dir.join(HEALTH_FILE), 1024, Duration::from_millis(50))?;
    serde_json::from_slice(&file).ok()
}

pub(crate) fn active_episode(socket: &Path, now: i64) -> Option<i64> {
    read_health(socket.parent()?)?.active(now)
}

pub(crate) fn exit_after_loss(socket: &Path, error: &anyhow::Error) -> ! {
    tracing::warn!(%error, "signer: caller inspector lost, restarting the LaunchDaemon");
    if let Err(error) = record_loss(socket, chrono::Utc::now().timestamp_millis()) {
        tracing::warn!(%error, "signer: could not record caller inspector loss");
    }
    std::process::exit(EXIT_INSPECTOR_LOST);
}

fn record_loss(socket: &Path, now: i64) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = socket.parent().context("the signer socket has no directory")?;
    let mut health = read_health(dir).unwrap_or_default();
    health.lose(now);
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, &health)?;
    temp.as_file().set_permissions(std::fs::Permissions::from_mode(0o644))?;
    temp.persist(dir.join(HEALTH_FILE))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn socket_token_matches_the_live_process_version() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let peer = PeerToken::of(&server).expect("kernel peer token");
        assert_eq!(peer.pid, std::process::id() as i32);
        assert!(peer.still_matches());
        let other_version = PeerToken { version: peer.version.wrapping_add(1), ..peer };
        assert!(!other_version.still_matches());
        assert!(observe(other_version, Path::new("/")).await.is_none());
        drop(client);
    }

    #[tokio::test]
    async fn timed_out_replies_do_not_poison_the_next_request() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let inspector = Inspector::new(PathBuf::from("/"), client);
        let (read, mut write) = server.into_split();
        let mut frames = tokio::io::BufReader::new(read).lines();
        let peer = PeerToken { pid: 0, version: 0 };
        assert!(inspector.inspect_with_limit(peer, Duration::from_millis(25)).await.is_err());
        let first: Request = serde_json::from_str(&frames.next_line().await.unwrap().unwrap()).unwrap();
        let responding = tokio::spawn(async move {
            let request: Request = serde_json::from_str(&frames.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request.number, first.number + 1);
            // A late, more permissive response must not answer the new request.
            let old = ForwardedCaller::of(&caller::Caller::operator(), "");
            for answer in [Answer { number: first.number, evidence: old }, Answer { number: request.number, evidence: None }] {
                let mut line = serde_json::to_vec(&answer).unwrap();
                line.push(b'\n');
                write.write_all(&line).await.unwrap();
            }
            (frames, write)
        });
        assert!(inspector.inspect(peer).await.unwrap().is_none());
        drop(responding.await.unwrap());
        assert!(tokio::time::timeout(Duration::from_secs(1), inspector.lost()).await.is_ok());
    }

    #[test]
    fn two_losses_create_one_persisted_notice_episode() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("signer.sock");
        record_loss(&socket, 10).unwrap();
        assert_eq!(active_episode(&socket, 11), None);
        record_loss(&socket, 20).unwrap();
        assert_eq!(active_episode(&socket, 21), Some(10));
        record_loss(&socket, 30).unwrap();
        assert_eq!(active_episode(&socket, 31), Some(10));
        assert_eq!(active_episode(&socket, 30 + QUIET_MS + 1), None);
    }

    #[test]
    fn inspector_loss_returns_the_launchd_restart_status() {
        const FIXTURE: &str = "NUCLEUS_TEST_INSPECTOR_EXIT_SOCKET";
        if let Some(socket) = std::env::var_os(FIXTURE) {
            exit_after_loss(Path::new(&socket), &Disconnected("fixture EOF".into()).into());
        }
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("signer.sock");
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "node::signer_caller::tests::inspector_loss_returns_the_launchd_restart_status"])
            .env(FIXTURE, &socket).output().unwrap();
        assert_eq!(result.status.code(), Some(EXIT_INSPECTOR_LOST));
        assert!(dir.path().join(HEALTH_FILE).exists());
    }
}
