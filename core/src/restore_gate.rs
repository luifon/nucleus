//! The restore gate and the writers lock (ADR-043 §4).
//!
//! While a rollback restores database snapshots, nothing may write to the
//! databases: a write made during the restore is either overwritten without
//! appearing in the lost-writes list, or it lands in a half-restored state.
//!
//! Two files under `<root>/memory/` enforce this for every process that
//! opens a database of that root through [`crate::db::open`] (and for the
//! backup copies of `backup::sqlite::snapshot`):
//!
//! - **The writers lock** (`memory/writers.lock`, `flock`). The first time a
//!   process opens a database under `<root>/memory/`, it takes a SHARED lock
//!   on this file and keeps it until it exits. A restore takes the EXCLUSIVE
//!   lock ([`acquire_exclusive`]) before it copies anything, so it waits
//!   until every process that has a database of this root open has exited,
//!   whatever its command line, executable path or parent (launchd job,
//!   terminal, task worker, a detached child). The lock is found from the
//!   database path itself, so a process that names its root through
//!   `--workspace-root`, `.env` or a relative path takes the right one.
//! - **The gate file** (`memory/restore-in-progress.json`). The rollback
//!   writes it (synced) after the writers are stopped, in the same call
//!   that then waits for the exclusive lock ([`acquire_exclusive`]), and
//!   removes it only after the restored databases are reconciled and every
//!   open confirmation is closed. A process that asks for the shared lock
//!   while the gate is closed, or while a restore holds the exclusive lock,
//!   is refused. A process admitted earlier checks the gate again before
//!   every connection it takes from its pool, that is before every
//!   transaction ([`admit`] from the pool hooks in [`crate::db`]); when the
//!   gate is closed it exits at once (status 75) instead of writing. Its
//!   writes committed before that precede the restore's copies, because
//!   the restore takes the exclusive lock only after the process is gone.
//!
//! - **The writer registry** (`memory/writers.d/<pid>.lock`, review r3 M2).
//!   Before it takes the shared lock, a process creates its own file there,
//!   writes its pid and command line into it, and holds an exclusive `flock`
//!   on it for as long as it holds the shared lock. A registry file whose
//!   lock can be taken belongs to a process that has exited. So the restore
//!   can name every process that still holds the shared lock, wherever it
//!   was started (launchd, a terminal, a detached child), without a process
//!   scan. A writer that neither exits nor starts another transaction
//!   within the wait (idle or hung) is sent SIGTERM, then SIGKILL, and the
//!   restore reports which processes it stopped; the wait is bounded.
//!
//! The `nucleus` binary also refuses every command but the ones the rollback
//! and the window need ([`EXEMPT`]) at start ([`check`]); that early check
//! gives a clear message, and the lock is the barrier.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const GATE_PATH: &str = "memory/restore-in-progress.json";

/// The writers lock of a workspace root.
pub const WRITERS_LOCK: &str = "memory/writers.lock";

/// Commands that run while the gate is closed: the generations commands
/// (the rollback and its recovery), the checks of a build, help, and
/// `deploy` (ADR-047: a machine the control plane moved out of keeps the
/// gate closed as its fence; `deploy move` checks the gate's owner itself).
pub const EXEMPT: &[&str] = &[
    "generations",
    "rollback",
    "self-test",
    "schema-versions",
    "sandbox",
    "deploy",
    "--version",
    "-V",
    "version",
    "-h",
    "--help",
    "help",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Gate {
    /// The rollback transaction that holds the gate.
    pub txn: String,
    pub since: String,
    pub reason: String,
}

pub fn path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(GATE_PATH)
}

/// Close the gate. Written to a temporary file, synced and renamed.
pub fn close(workspace_root: &Path, gate: &Gate) -> Result<()> {
    let path = path(workspace_root);
    let dir = path.parent().context("gate path has no parent")?;
    let tmp = dir.join(format!(".restore-in-progress.json.tmp.{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(serde_json::to_string_pretty(gate)?.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    std::fs::File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("syncing {}", dir.display()))
}

/// Open the gate again. A missing file is already open.
pub fn open(workspace_root: &Path) -> Result<()> {
    let path = path(workspace_root);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    let dir = path.parent().context("gate path has no parent")?;
    std::fs::File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("syncing {}", dir.display()))
}

/// The closed gate, if any. A file that cannot be read or parsed counts as
/// closed (fail closed), with its error as the reason.
pub fn closed(workspace_root: &Path) -> Option<Gate> {
    let path = path(workspace_root);
    match std::fs::read_to_string(&path) {
        Ok(text) => Some(serde_json::from_str(&text).unwrap_or_else(|e| Gate {
            txn: "unknown".into(),
            since: String::new(),
            reason: format!("{} cannot be parsed: {e}", path.display()),
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Gate { txn: "unknown".into(), since: String::new(), reason: format!("{} cannot be read: {e}", path.display()) }),
    }
}

/// The workspace roots a process of the binary may write to: the checkout
/// whose `target/release/nucleus` it runs (every launchd job), and
/// `NUCLEUS_WORKSPACE_ROOT` when set. Used only by the early check.
pub fn roots_of_this_process() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(root) = exe.parent().filter(|p| p.ends_with("target/release")).and_then(|p| p.parent()).and_then(|p| p.parent()) {
            out.push(root.to_path_buf());
        }
    }
    if let Ok(r) = std::env::var("NUCLEUS_WORKSPACE_ROOT") {
        let r = PathBuf::from(r);
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

/// Refuse `command` while a restore holds the gate in any of `roots` (the
/// early check at the start of the binary).
pub fn check(command: &str, roots: &[PathBuf]) -> Result<()> {
    if EXEMPT.contains(&command) {
        return Ok(());
    }
    for root in roots {
        if let Some(g) = closed(root) {
            bail!(
                "a database restore is in progress in {} (rollback {}, since {}: {}); `nucleus {command}` does not run until it ends",
                root.display(),
                g.txn,
                g.since,
                g.reason
            );
        }
    }
    Ok(())
}

// ── the writers lock ───────────────────────────────────────────────────────

/// The directory of the writer registry.
pub const WRITERS_DIR: &str = "memory/writers.d";

/// How long a writer has to exit after SIGTERM, and then after SIGKILL,
/// once the restore's wait has run out.
pub const TERM_GRACE: Duration = Duration::from_secs(10);
pub const KILL_GRACE: Duration = Duration::from_secs(5);

/// This process's entry in the writer registry; removed when dropped.
struct Registration {
    _file: File,
    path: PathBuf,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

enum Hold {
    /// This process writes to the root's databases: the shared writers
    /// lock, and its registry entry.
    Shared(#[allow(dead_code)] File, #[allow(dead_code)] Registration),
    /// This process restores the root's databases. `None` while it waits
    /// for the other writers to exit; then nothing else writes.
    Restorer(#[allow(dead_code)] Option<File>),
}

/// The writers locks this process holds, by canonical root.
static HOLDS: Mutex<BTreeMap<PathBuf, Hold>> = Mutex::new(BTreeMap::new());

/// Exit status of a writer stopped by a restore (`EX_TEMPFAIL`).
pub const STOPPED_BY_RESTORE: i32 = 75;

fn key(root: &Path) -> PathBuf {
    let r = if root.as_os_str().is_empty() { Path::new(".") } else { root };
    std::fs::canonicalize(r).unwrap_or_else(|_| r.to_path_buf())
}

fn lock_file(root: &Path) -> Result<File> {
    let path = root.join(WRITERS_LOCK);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).with_context(|| format!("creating {}", p.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

/// `flock` without waiting; Ok(false) when another process holds a
/// conflicting lock.
fn try_flock(f: &File, op: i32) -> Result<bool> {
    // SAFETY: flock on a descriptor owned by `f`.
    if unsafe { libc::flock(f.as_raw_fd(), op | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(false);
    }
    Err(e).context("flock")
}

fn refused(root: &Path, why: &str) -> anyhow::Error {
    anyhow::anyhow!("a database restore is in progress in {} ({why}); no database of it is written until the restore ends", root.display())
}

/// The workspace root of a database at `<root>/memory/<file>`; None for a
/// database elsewhere (tests, in-memory databases).
pub fn root_of_db(db: &Path) -> Option<PathBuf> {
    let dir = db.parent()?;
    if dir.file_name()? != "memory" {
        return None;
    }
    Some(dir.parent().map(Path::to_path_buf).unwrap_or_default())
}

/// Admit this process as a writer of `root`'s databases, or refuse it.
///
/// The first call takes the shared writers lock and keeps it until the
/// process exits; it is refused (an error, nothing held) while a restore
/// holds the lock exclusively or the gate is closed. A later call by a
/// process that holds the shared lock finds the gate closed only because a
/// restore started after it was admitted: the process exits at once with
/// [`STOPPED_BY_RESTORE`], so it neither writes nor keeps the restore
/// waiting. The restoring process is always admitted.
pub fn admit(root: &Path) -> Result<()> {
    let k = key(root);
    let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    match holds.get(&k) {
        Some(Hold::Restorer(_)) => return Ok(()),
        Some(Hold::Shared(..)) => {
            return match closed(&k) {
                Some(g) => {
                    eprintln!(
                        "{:#}; this process stops now (exit {STOPPED_BY_RESTORE}) so the restore can run",
                        refused(&k, &format!("rollback {}, since {}", g.txn, g.since))
                    );
                    std::process::exit(STOPPED_BY_RESTORE);
                }
                None => Ok(()),
            };
        }
        None => {}
    }
    // The registry entry first: every holder of the shared lock has one.
    let reg = register(&k)?;
    let f = lock_file(&k)?;
    if !try_flock(&f, libc::LOCK_SH)? {
        return Err(refused(&k, "the restore holds the writers lock"));
    }
    if let Some(g) = closed(&k) {
        return Err(refused(&k, &format!("rollback {}, since {}", g.txn, g.since)));
    }
    holds.insert(k, Hold::Shared(f, reg));
    Ok(())
}

/// One process that holds the shared writers lock of a root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Writer {
    pub pid: i32,
    pub command: String,
    pub since: String,
}

impl std::fmt::Display for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {} `{}` (since {})", self.pid, self.command, self.since)
    }
}

/// Create and lock this process's registry entry under `root`.
fn register(root: &Path) -> Result<Registration> {
    let dir = root.join(WRITERS_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{}.lock", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    if !try_flock(&f, libc::LOCK_EX)? {
        bail!("{} is locked by another process", path.display());
    }
    let me = Writer {
        pid: std::process::id() as i32,
        command: std::env::args().collect::<Vec<_>>().join(" "),
        since: chrono::Utc::now().to_rfc3339(),
    };
    f.write_all(serde_json::to_string(&me)?.as_bytes())?;
    f.sync_all()?;
    Ok(Registration { _file: f, path })
}

/// The processes registered as writers of `root` that are still running
/// (their entry is locked). Entries of exited processes are removed.
pub fn live_writers(root: &Path) -> Vec<Writer> {
    let dir = key(root).join(WRITERS_DIR);
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else { return out };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("lock") {
            continue;
        }
        let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&path) else { continue };
        match try_flock(&f, libc::LOCK_EX) {
            // Its process has exited.
            Ok(true) => {
                let _ = std::fs::remove_file(&path);
            }
            Ok(false) => {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let pid_from_name = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<i32>().ok());
                let w = serde_json::from_str::<Writer>(&text).ok().or_else(|| {
                    pid_from_name.map(|pid| Writer { pid, command: "(unknown)".into(), since: String::new() })
                });
                if let Some(w) = w {
                    out.push(w);
                }
            }
            Err(_) => {}
        }
    }
    out.sort_by_key(|w| w.pid);
    out
}

/// Send `signal` to `w` if its registry entry is still locked (its process
/// still runs). Returns true when the signal was sent.
fn signal_writer(root: &Path, w: &Writer, signal: i32) -> bool {
    if w.pid <= 1 || w.pid == std::process::id() as i32 {
        return false;
    }
    let path = key(root).join(WRITERS_DIR).join(format!("{}.lock", w.pid));
    let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&path) else { return false };
    if try_flock(&f, libc::LOCK_EX).unwrap_or(true) {
        // Exited meanwhile; the pid may already belong to another process.
        let _ = std::fs::remove_file(&path);
        return false;
    }
    // SAFETY: kill with a pid read from a registry entry that its process
    // still holds locked.
    unsafe { libc::kill(w.pid, signal) == 0 }
}

/// What [`acquire_exclusive`] had to do to get the writers lock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Acquired {
    /// Writers that had not exited within the wait and were sent SIGTERM
    /// (and SIGKILL when they did not exit after it).
    pub terminated: Vec<Writer>,
}

/// [`admit`] for the root of the database at `db`; a database outside a
/// `memory/` directory needs no admission.
pub fn admit_db(db: &Path) -> Result<()> {
    match root_of_db(db) {
        Some(root) => admit(&root),
        None => Ok(()),
    }
}

/// Become the restorer of `root`: close the gate with `gate`, then wait
/// until no other process has a database of `root` open (each holds the
/// shared lock until it exits, and an admitted one exits at its next
/// transaction), at most `timeout`. A writer still registered after that
/// (idle or hung, review r3 M2) is sent SIGTERM and given [`TERM_GRACE`],
/// then SIGKILL and [`KILL_GRACE`]; the processes signalled are returned.
/// When the lock still cannot be taken (a holder that is not registered),
/// the error names what is known. This process is admitted throughout.
/// Kept until [`release_exclusive`] or the end of the process; on an error
/// the caller opens the gate and calls [`release_exclusive`].
pub fn acquire_exclusive(root: &Path, gate: &Gate, timeout: Duration) -> Result<Acquired> {
    let k = key(root);
    {
        let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(holds.get(&k), Some(Hold::Restorer(Some(_)))) {
            drop(holds);
            close(&k, gate)?;
            return Ok(Acquired::default());
        }
        // This process's own shared lock (and registry entry) would block
        // its exclusive one, and its own pools must not stop it when the
        // gate closes.
        holds.insert(k.clone(), Hold::Restorer(None));
    }
    close(&k, gate)?;
    let f = lock_file(&k)?;
    let wait = |until: Duration| -> Result<bool> {
        let deadline = Instant::now() + until;
        loop {
            if try_flock(&f, libc::LOCK_EX)? {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let mut acquired = Acquired::default();
    let mut got = wait(timeout)?;
    if !got {
        for (signal, grace) in [(libc::SIGTERM, TERM_GRACE), (libc::SIGKILL, KILL_GRACE)] {
            let live = live_writers(&k);
            if live.is_empty() {
                // Nothing registered to stop: waiting longer would not help.
                break;
            }
            for w in &live {
                if signal_writer(&k, w, signal) && !acquired.terminated.iter().any(|t| t.pid == w.pid) {
                    eprintln!("stopping {w}: it kept databases of {} open past the restore's wait", k.display());
                    acquired.terminated.push(w.clone());
                }
            }
            got = wait(grace)?;
            if got {
                break;
            }
        }
    }
    if !got {
        let live = live_writers(&k);
        let who = if live.is_empty() {
            "no registered process holds it; a process that took it without registering (not through nucleus_core) keeps it".to_string()
        } else {
            live.iter().map(|w| w.to_string()).collect::<Vec<_>>().join("; ")
        };
        bail!(
            "a process still has databases of {} open after {}s and SIGTERM and SIGKILL (it holds {} shared): {who}; every writer must exit before a restore",
            k.display(),
            timeout.as_secs(),
            WRITERS_LOCK
        );
    }
    HOLDS.lock().unwrap_or_else(|e| e.into_inner()).insert(k, Hold::Restorer(Some(f)));
    Ok(acquired)
}

/// Give up this process's shared writers lock of `root`. Only for a caller
/// that has closed every database of `root` it opened (the window
/// supervisor after it delivers an alert), so a long-running process does
/// not keep a restore waiting. A later open takes the lock again.
pub fn release_shared(root: &Path) {
    let k = key(root);
    let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(holds.get(&k), Some(Hold::Shared(..))) {
        holds.remove(&k);
    }
}

/// Stop being the restorer of `root`, if this process is.
pub fn release_exclusive(root: &Path) {
    let k = key(root);
    let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(holds.get(&k), Some(Hold::Restorer(_))) {
        holds.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_gate_refuses_writers_and_lets_the_rollback_run() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("memory")).unwrap();
        let roots = vec![t.path().to_path_buf()];
        assert!(check("reminders", &roots).is_ok());
        close(t.path(), &Gate { txn: "r-1".into(), since: "now".into(), reason: "restore".into() }).unwrap();
        let e = check("reminders", &roots).unwrap_err();
        assert!(format!("{e}").contains("restore is in progress"), "{e}");
        assert!(check("tasks", &roots).is_err());
        assert!(check("generations", &roots).is_ok());
        assert!(check("rollback", &roots).is_ok());
        std::fs::write(path(t.path()), "{broken").unwrap();
        assert!(check("work", &roots).is_err(), "an unreadable gate counts as closed");
        open(t.path()).unwrap();
        assert!(check("reminders", &roots).is_ok());
        open(t.path()).unwrap();
    }

    #[test]
    fn a_new_writer_is_refused_while_the_gate_is_closed_and_the_restorer_is_not() {
        // A process admitted before the gate closed exits at its next
        // transaction; that path runs in a child process in
        // chores/generations/tests/flow_it.rs (r2_h3_*).
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        let db = root.join("memory/x.db");
        assert_eq!(root_of_db(&db).as_deref(), Some(root.as_path()));
        assert_eq!(root_of_db(Path::new("memory/x.db")).as_deref(), Some(Path::new("")));
        assert_eq!(root_of_db(&t.path().join("x.db")), None);
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let gate = Gate { txn: "r-1".into(), since: "now".into(), reason: "restore".into() };
        close(&root, &gate).unwrap();
        assert!(admit_db(&db).is_err(), "a new writer is refused and holds nothing");
        open(&root).unwrap();
        admit_db(&db).unwrap();
        assert_eq!(live_writers(&root).len(), 1, "this process is registered");
        acquire_exclusive(&root, &gate, Duration::from_secs(1)).unwrap();
        assert!(live_writers(&root).is_empty(), "the restorer is not a writer");
        assert!(closed(&root).is_some());
        assert!(admit_db(&db).is_ok(), "the restorer writes");
        release_exclusive(&root);
        open(&root).unwrap();
        admit_db(&db).unwrap();
    }
}
