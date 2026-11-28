//! The macOS signer cannot read KERN_PROCARGS2 across UIDs. Launchd starts
//! the bootstrap as root so it can give the signer a private socket to a
//! caller inspector running as the workspace user. Both drop root before
//! reading workspace settings or serving requests. Only the signer has
//! access to its key, and there is no named socket for the inspector.

use crate::caller::{self, ForwardedCaller};
use crate::proc_tree::{self, Origin};
use anyhow::{ensure, Context, Result};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

const BOOTSTRAP: &str = "node-signer-bootstrap";
const INSPECT: &str = "node-signer-inspect";
const INHERITED: &str = "NUCLEUS_SIGNER_INSPECTOR";

struct Account {
    uid: u32,
    gid: u32,
    home: OsString,
}

fn account(name: &OsStr) -> Result<Account> {
    let name = CString::new(name.as_bytes())?;
    // This runs before starting threads. Copy the passwd fields before the
    // next lookup, which may reuse libc's buffer.
    let account = unsafe { libc::getpwnam(name.as_ptr()).as_ref() }.context("signer setup account does not exist")?;
    let home = unsafe { CStr::from_ptr(account.pw_dir) }.to_bytes().to_vec();
    ensure!(account.pw_uid != 0 && account.pw_gid != 0, "signer setup accounts cannot use root's uid or gid");
    Ok(Account { uid: account.pw_uid, gid: account.pw_gid, home: OsString::from_vec(home) })
}

/// Dispatch the private launchd entry points before the CLI starts threads.
pub fn early_entry() -> Option<Result<()>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.first()?.to_str()? {
        BOOTSTRAP => Some(match args.as_slice() {
            [_, signer, workspace] => bootstrap(signer, workspace),
            _ => Err(anyhow::anyhow!("signer bootstrap needs the signer and workspace accounts")),
        }),
        INSPECT => Some(inspect()),
        _ => None,
    }
}

fn bootstrap(signer: &OsStr, workspace: &OsStr) -> Result<()> {
    ensure!(unsafe { libc::getuid() } == 0, "the signer bootstrap must run from the system LaunchDaemon");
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
        .spawn()
        .context("starting the signer caller inspector")?;

    let error = Command::new(binary)
        .args(["node", "signer"])
        .env("HOME", signer.home)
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
    ensure!(unsafe { libc::getuid() } != 0, "the caller inspector must run under the workspace account");
    // The workspace owns the inspected processes. Keep it from attaching to
    // the launchd-started inspector and writing its private socket directly.
    if unsafe { libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("protecting the signer caller inspector");
    }
    let socket = inherited_socket()?;
    let mut reader = BufReader::new(&socket);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        let (pid, workspace): (i32, PathBuf) = serde_json::from_str(&line)?;
        line.clear();
        let (origin, env) = proc_tree::peer_origin_and_env(pid);
        let evidence = match (&origin, env) {
            (Origin::Terminal | Origin::OperatorSession { .. } | Origin::Detached, Some(env))
                if !env.get(proc_tree::ENV_SESSION).is_some_and(|kind| !kind.trim().is_empty()) => {
                let value = |key| env.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
                let caller = rt.block_on(caller::caller_for_environment(
                    &workspace, &origin, value(caller::ENV_CLAUDE_SESSION), value(caller::ENV_TASK_WORKER),
                ));
                ForwardedCaller::of(&caller, "")
            }
            _ => None,
        };
        serde_json::to_writer(&socket, &evidence)?;
        (&socket).write_all(b"\n")?;
    }
    Ok(())
}

pub struct Inspector {
    workspace: PathBuf,
    socket: Mutex<Option<BufReader<UnixStream>>>,
}

impl Inspector {
    pub fn from_launchd(workspace: PathBuf, client_uid: u32) -> Result<Option<Self>> {
        let Some(uid) = std::env::var_os(INHERITED) else { return Ok(None) };
        ensure!(uid == client_uid.to_string().as_str(), "the signer inspector's uid differs from signer_client_uid");
        let socket = inherited_socket()?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        socket.set_write_timeout(Some(Duration::from_secs(3)))?;
        let inspector = Self { workspace, socket: Mutex::new(Some(BufReader::new(socket))) };
        ensure!(inspector.inspect(0)?.is_none(), "invalid caller inspector startup response");
        Ok(Some(inspector))
    }

    pub fn inspect(&self, pid: i32) -> Result<Option<ForwardedCaller>> {
        let mut guard = self.socket.lock().map_err(|_| anyhow::anyhow!("the caller inspector is unavailable"))?;
        let socket = guard.as_mut().context("the caller inspector connection closed")?;
        let result = request(socket, pid, &self.workspace);
        // A partial or late response must never be read as the next peer's.
        if result.is_err() {
            *guard = None;
        }
        result
    }
}

fn request(socket: &mut BufReader<UnixStream>, pid: i32, workspace: &Path) -> Result<Option<ForwardedCaller>> {
    serde_json::to_writer(socket.get_mut(), &(pid, workspace))?;
    socket.get_mut().write_all(b"\n")?;
    let mut line = String::new();
    ensure!(socket.read_line(&mut line)? != 0, "the caller inspector exited");
    Ok(serde_json::from_str(&line)?)
}
