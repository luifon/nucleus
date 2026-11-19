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
//!
//! **Ownership.** The gate file names the transaction that closed it. Only
//! that transaction opens it again ([`open`] takes the txn and leaves a
//! gate of another one in place), and [`acquire_exclusive`] refuses while
//! another transaction holds it (review H1: a rollback could otherwise take
//! over, and then remove, a gate it did not close).
//!
//! **The move fence** (`memory/move-fence.json`, ADR-047). A machine the
//! control plane moved out of, or that an import is moving into, is fenced.
//! The fence is a file of its own, not the gate file: [`open`] never
//! removes it, [`acquire_exclusive`] refuses while it is there (so an
//! ADR-043 rollback cannot restore snapshots on a fenced machine), and only
//! [`clear_fence`], called by `nucleus deploy move` with the fence's own
//! move id, removes it. For every writer it counts as a closed gate:
//! [`closed`], [`check`] and [`admit`] report it, and the WhatsApp scripts
//! read it too.
//!
//! **A retired control plane** (`memory/control-plane-elsewhere.json`,
//! ADR-047 review N-M4). `nucleus deploy move retire` writes it on the
//! machine the control plane left, once that machine runs as a node. It is
//! not a closed gate: the node's own jobs run. Everything else is refused
//! there (review M-D: allow lists, so a new command or database is refused
//! until someone decides it belongs on a node): every command but
//! [`NODE_JOB_COMMANDS`] and [`NODE_TOOL_COMMANDS`] (refused by [`check`])
//! and every open of a database
//! under `memory/` but [`NODE_DBS`] (refused by [`admit_db`], which every
//! Rust open goes through). A reminder, task, skill suggestion or WhatsApp
//! message written by a session on the node fails loudly instead of landing
//! in a database that nothing reads. The WhatsApp scripts treat it as a
//! closed gate. The import of a later move back to this machine removes it.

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

/// The ADR-047 move fence (see the module documentation).
pub const FENCE_PATH: &str = "memory/move-fence.json";

/// The writers lock of a workspace root.
pub const WRITERS_LOCK: &str = "memory/writers.lock";

/// Commands that run while the gate is closed: the generations commands
/// (the rollback and its recovery), the checks of a build, help, and
/// `deploy move` (ADR-047: the move sets and lifts the fence and checks the
/// gate's owner itself; the binary passes `deploy move` as the command name
/// for it, so `deploy units` is not exempt, review M4).
pub const EXEMPT: &[&str] = &[
    "generations",
    "rollback",
    "self-test",
    "schema-versions",
    "sandbox",
    "deploy move",
    "--version",
    "-V",
    "version",
    "-h",
    "--help",
    "help",
];

/// The marker of a machine the control plane moved away from for good
/// (see the module documentation).
pub const ELSEWHERE_PATH: &str = "memory/control-plane-elsewhere.json";

// The restore-gate command of every job of the node role in
// `tools/jobs.toml` (`NODE_JOB_COMMANDS`), generated by `nucleus deploy units
// write` (review r4 M3: a node job is never refused on a retired machine).
include!("restore_gate_node_jobs.rs");

/// The operator's commands a retired machine (a node) still runs, besides
/// [`EXEMPT`] and its jobs ([`NODE_JOB_COMMANDS`], from `tools/jobs.toml`):
/// the tools that read or keep only this machine's own state
/// (`vault-search`, `session-search` over this machine's transcripts,
/// `secrets` scans and redactions, `deploy units`), and the ADR-040 and
/// ADR-041 hooks of its interactive sessions (`approvals`, `delete-guard`).
/// Every other command is refused there (review M-D).
pub const NODE_TOOL_COMMANDS: &[&str] = &[
    "vault-search",
    "session-search",
    "secrets",
    "deploy",
    "approvals",
    "delete-guard",
];

/// The databases under `memory/` a retired machine still opens: the ones
/// that never move ([`NODE_DBS`] includes every per-machine database of
/// `nucleus deploy move`'s local list: the vault sync ledger and index, the
/// off-site backup observations, this machine's job watermarks
/// (`machine_state.db`, review r4 L3) and the index of its own transcripts
/// (`session_index.db`)) and the ones its node commands keep for this machine
/// alone: the ADR-040 store of its sessions' hook (`approvals.db`) and the
/// chores' state (`chore_state.db`, whose per-machine keys live in
/// `machine_state.db`). Every other database moved with the control plane and
/// is refused there (review M-D).
pub const NODE_DBS: &[&str] = &[
    "vault_sync.db",
    "vault_index.db",
    "backup_offsite.db",
    "machine_state.db",
    "session_index.db",
    "approvals.db",
    "chore_state.db",
];

/// Whether `command` runs on a retired machine.
pub fn runs_on_a_node(command: &str) -> bool {
    EXEMPT.contains(&command) || NODE_JOB_COMMANDS.contains(&command) || NODE_TOOL_COMMANDS.contains(&command)
}

/// Whether the database file `name` (under `memory/`) opens on a retired
/// machine.
pub fn opens_on_a_node(name: &str) -> bool {
    NODE_DBS.contains(&name)
}

/// The alert channels a node job uses here (review r4 M3). On a retired
/// machine the WhatsApp DM is out of reach (its outbound queue moved with
/// the control plane and is refused here), so `whatsapp-dm` becomes `ntfy`,
/// which a node reaches directly. Elsewhere the configured channels, in
/// order, without duplicates.
pub fn alert_channels_here(workspace_root: &Path, configured: &[String]) -> Vec<String> {
    let retired = elsewhere(workspace_root).is_some();
    let mut out: Vec<String> = Vec::new();
    for c in configured {
        let c = if retired && c == "whatsapp-dm" { "ntfy".to_string() } else { c.clone() };
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Elsewhere {
    /// The move that took the control plane away (`retire` of that move).
    pub move_id: String,
    /// Where it runs now, as the operator named the target.
    pub peer: String,
    pub since: String,
}

pub fn elsewhere_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(ELSEWHERE_PATH)
}

/// The retired-control-plane marker, if any. Unreadable counts as present
/// (peer `unknown`), so the control commands stay refused.
pub fn elsewhere(workspace_root: &Path) -> Option<Elsewhere> {
    read_json(&elsewhere_path(workspace_root), |reason| Elsewhere {
        move_id: "unknown".into(),
        peer: format!("unknown ({reason})"),
        since: String::new(),
    })
}

/// Write the marker (only `nucleus deploy move retire`).
pub fn set_elsewhere(workspace_root: &Path, e: &Elsewhere) -> Result<()> {
    let path = elsewhere_path(workspace_root);
    let tmp = write_synced(&path, e)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    sync_parent(&path)
}

/// Remove the marker (only the import of a move back to this machine).
pub fn clear_elsewhere(workspace_root: &Path) -> Result<()> {
    let path = elsewhere_path(workspace_root);
    match std::fs::remove_file(&path) {
        Ok(()) => sync_parent(&path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

fn elsewhere_refusal(root: &Path, e: &Elsewhere, what: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "the control plane runs on {} since the move {} (this machine, {}, is a node now); {what} is not done here: run it there",
        e.peer,
        e.move_id,
        root.display()
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Gate {
    /// The rollback transaction that holds the gate.
    pub txn: String,
    pub since: String,
    pub reason: String,
    /// `install` while a generation install holds the gate (ADR-049 C1 fix
    /// round H3); absent for a restore. A build that does not know the
    /// field reads the gate as a restore's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The processes an install lets through while it holds the gate: the
    /// installer and the task workers its journal names, by pid and start
    /// time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exempt: Vec<GateProc>,
}

/// A process by its identity: the pid and the kernel's start time
/// (`sandbox::command::process_start`), so a reused pid is another process.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GateProc {
    pub pid: i32,
    pub start: Option<u64>,
}

impl GateProc {
    /// This process.
    pub fn this() -> GateProc {
        let pid = std::process::id() as i32;
        GateProc { pid, start: crate::sandbox::command::process_start(pid) }
    }
    /// The process `pid` as it runs now.
    pub fn of(pid: i32) -> GateProc {
        GateProc { pid, start: crate::sandbox::command::process_start(pid) }
    }
    /// The process still runs (same pid and start time).
    pub fn alive(&self) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        let exists = unsafe { libc::kill(self.pid, 0) } == 0;
        exists && crate::sandbox::command::process_start(self.pid) == self.start
    }
}

/// The value of [`Gate::kind`] while an install holds the gate.
pub const INSTALL_KIND: &str = "install";

impl Gate {
    /// The gate of an install (ADR-049 C1 fix round H3).
    pub fn install(txn: &str, reason: &str, exempt: Vec<GateProc>) -> Gate {
        Gate {
            txn: txn.to_string(),
            since: chrono::Utc::now().to_rfc3339(),
            reason: reason.to_string(),
            kind: Some(INSTALL_KIND.to_string()),
            exempt,
        }
    }
    pub fn is_install(&self) -> bool {
        self.kind.as_deref() == Some(INSTALL_KIND)
    }
    /// This process is one the install lets through.
    pub fn exempts_this_process(&self) -> bool {
        let me = GateProc::this();
        self.exempt.iter().any(|p| *p == me)
    }
}

/// An install of a new generation holds the gate (ADR-049 C1 fix round
/// H3): this process is not one it lets through, so it opens no database
/// and starts no command that could.
#[derive(Debug, Clone)]
pub struct InstallInProgress {
    pub root: PathBuf,
    pub txn: String,
    pub since: String,
}

impl std::fmt::Display for InstallInProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "an install of a new Nucleus build is in progress in {} ({}, since {}); no database of it is opened by another process until the install ends (seconds to a few minutes)",
            self.root.display(),
            self.txn,
            self.since
        )
    }
}

impl std::error::Error for InstallInProgress {}

fn install_refusal(root: &Path, g: &Gate) -> anyhow::Error {
    anyhow::Error::new(InstallInProgress { root: root.to_path_buf(), txn: g.txn.clone(), since: g.since.clone() })
}

pub fn path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(GATE_PATH)
}

fn write_synced<T: Serialize>(path: &Path, v: &T) -> Result<PathBuf> {
    let dir = path.parent().context("path has no parent")?;
    let name = path.file_name().context("path has no name")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(serde_json::to_string_pretty(v)?.as_bytes())?;
        f.sync_all()?;
    }
    Ok(tmp)
}

fn sync_parent(path: &Path) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    std::fs::File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("syncing {}", dir.display()))
}

/// Close the gate for `gate.txn`. Refused while another transaction holds
/// it (review H1); closing it again for the same transaction rewrites it.
/// A gate that did not exist is created atomically (link of a synced
/// temporary file), so two callers cannot both believe they closed it.
pub fn close(workspace_root: &Path, gate: &Gate) -> Result<()> {
    let path = path(workspace_root);
    let tmp = write_synced(&path, gate)?;
    let result = (|| {
        for _ in 0..2 {
            match gate_file(workspace_root) {
                Some(g) if g.txn == gate.txn => {
                    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
                    return sync_parent(&path);
                }
                Some(g) => bail!("the restore gate is held by {} (since {}: {}); {} does not take it over", g.txn, g.since, g.reason, gate.txn),
                None => match std::fs::hard_link(&tmp, &path) {
                    Ok(()) => return sync_parent(&path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e).with_context(|| format!("writing {}", path.display())),
                },
            }
        }
        bail!("the restore gate changed while {} closed it", gate.txn)
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

/// Open the gate that `txn` closed. A missing file is already open; a gate
/// held by another transaction (or one that cannot be read) is left in
/// place and refused, and the move fence is never touched here.
pub fn open(workspace_root: &Path, txn: &str) -> Result<()> {
    let path = path(workspace_root);
    match gate_file(workspace_root) {
        None => return Ok(()),
        Some(g) if g.txn == txn => {}
        Some(g) => bail!("the restore gate is held by {} ({}), not by {txn}; it stays closed", g.txn, g.reason),
    }
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    sync_parent(&path)
}

/// [`open`] for an undo path: opens the gate only when `txn` holds it, and
/// returns whether it did; a gate of another transaction (or an unreadable
/// one) is left alone without an error.
pub fn open_if_own(workspace_root: &Path, txn: &str) -> Result<bool> {
    match gate_file(workspace_root) {
        Some(g) if g.txn == txn => open(workspace_root, txn).map(|()| true),
        _ => Ok(false),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, broken: impl Fn(String) -> T) -> Option<T> {
    read_json_checked(path, &broken).unwrap_or_else(|e| Some(broken(format!("{} cannot be read: {e}", path.display()))))
}

/// [`read_json`], except that a read error which says nothing about the
/// file ([`transient`]: this process is out of descriptors or memory, or was
/// interrupted) is returned as the error instead of counting as broken.
fn read_json_checked<T: serde::de::DeserializeOwned>(path: &Path, broken: &impl Fn(String) -> T) -> std::io::Result<Option<T>> {
    #[cfg(test)]
    if let Some(errno) = INJECTED_READ_ERROR.with(|c| c.get()) {
        return Err(std::io::Error::from_raw_os_error(errno));
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).unwrap_or_else(|e| broken(format!("{} cannot be parsed: {e}", path.display()))))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if transient(&e) => Err(e),
        Err(e) => Ok(Some(broken(format!("{} cannot be read: {e}", path.display())))),
    }
}

/// A read error caused by this process's own state, not by the file: too
/// many open files (the process's or the system's), no memory, interrupted.
fn transient(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::EINTR | libc::EAGAIN))
}

#[cfg(test)]
thread_local! {
    /// Tests: make every gate and fence read on this thread fail with this errno.
    static INJECTED_READ_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

fn broken_gate(reason: String) -> Gate {
    Gate { txn: "unknown".into(), since: String::new(), reason, kind: None, exempt: Vec::new() }
}

/// The gate file alone (not the move fence). A file that cannot be read or
/// parsed counts as closed by the transaction `unknown`.
pub fn gate_file(workspace_root: &Path) -> Option<Gate> {
    read_json(&path(workspace_root), broken_gate)
}

/// The closed gate, if any: the gate file, else the move fence. A file that
/// cannot be read or parsed counts as closed (fail closed), with its error
/// as the reason.
pub fn closed(workspace_root: &Path) -> Option<Gate> {
    gate_file(workspace_root).or_else(|| fence(workspace_root).map(|f| f.as_gate()))
}

/// [`closed`] for a process that is already admitted: a transient read
/// error ([`transient`]) is an error, not a closed gate, so the caller can
/// refuse one transaction instead of stopping the process for a restore
/// that is not happening.
fn closed_checked(workspace_root: &Path) -> std::io::Result<Option<Gate>> {
    if let Some(g) = read_json_checked(&path(workspace_root), &broken_gate)? {
        return Ok(Some(g));
    }
    Ok(read_json_checked(&fence_path(workspace_root), &broken_fence)?.map(|f| f.as_gate()))
}

// ── the move fence (ADR-047) ───────────────────────────────────────────────

/// A machine the control plane moved out of (`out`), or that an import is
/// moving into (`in`, until the import finishes).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fence {
    pub move_id: String,
    /// `out` or `in`.
    pub direction: String,
    /// The move's sequence number (each move of the control plane is one
    /// more than the move that brought it to the exporting machine).
    #[serde(default)]
    pub seq: u64,
    /// The other machine of the move, as the operator named it.
    #[serde(default)]
    pub peer: String,
    pub since: String,
    pub reason: String,
}

impl Fence {
    /// The fence as a transaction name: `move-out-<id>` or `move-in-<id>`.
    pub fn txn(&self) -> String {
        format!("move-{}-{}", self.direction, self.move_id)
    }
    pub fn as_gate(&self) -> Gate {
        Gate { txn: self.txn(), since: self.since.clone(), reason: self.reason.clone(), kind: None, exempt: Vec::new() }
    }
}

pub fn fence_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(FENCE_PATH)
}

/// The move fence, if any. Unreadable counts as fenced (move id `unknown`).
pub fn fence(workspace_root: &Path) -> Option<Fence> {
    read_json(&fence_path(workspace_root), broken_fence)
}

fn broken_fence(reason: String) -> Fence {
    Fence {
        move_id: "unknown".into(),
        direction: "unknown".into(),
        seq: u64::MAX,
        peer: String::new(),
        since: String::new(),
        reason,
    }
}

/// Set (or replace) the move fence. Only `nucleus deploy move` calls this,
/// while it holds the writers lock exclusively.
pub fn set_fence(workspace_root: &Path, f: &Fence) -> Result<()> {
    let path = fence_path(workspace_root);
    let tmp = write_synced(&path, f)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    sync_parent(&path)
}

/// Remove the fence of `move_id`; a fence of another move stays and is
/// refused. A missing fence is already clear.
pub fn clear_fence(workspace_root: &Path, move_id: &str) -> Result<()> {
    let path = fence_path(workspace_root);
    match fence(workspace_root) {
        None => return Ok(()),
        Some(f) if f.move_id == move_id && f.move_id != "unknown" => {}
        Some(f) => bail!("the machine is fenced by move {} ({}), not by {move_id}", f.move_id, f.reason),
    }
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    sync_parent(&path)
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
        if !runs_on_a_node(command) {
            if let Some(e) = elsewhere(root) {
                return Err(elsewhere_refusal(root, &e, &format!("`nucleus {command}`")));
            }
        }
        if let Some(g) = closed(root) {
            if g.is_install() {
                if g.exempts_this_process() {
                    continue;
                }
                return Err(install_refusal(root, &g).context(format!("`nucleus {command}` does not run until the install ends")));
            }
            bail!(
                "a database restore is in progress in {}, or a control-plane move fenced it ({}, since {}: {}); `nucleus {command}` does not run until it ends",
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
///
/// Only a gate or fence that was read, or a damaged one, stops the process.
/// When reading them fails for a reason of this process's own (out of file
/// descriptors, [`transient`]), the call is refused with an error and the
/// process keeps running: nothing is written, and a long-running process
/// near its descriptor limit is not stopped by a restore that does not
/// exist.
pub fn admit(root: &Path) -> Result<()> {
    let k = key(root);
    let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    let held = match holds.get(&k) {
        Some(Hold::Restorer(_)) => return Ok(()),
        Some(Hold::Shared(..)) => true,
        None => false,
    };
    if held {
        // Not under the mutex: a test's panic must not poison it, and the
        // read needs no other thread to wait.
        drop(holds);
        return match closed_checked(&k) {
            // An install lets its installer and the task workers its
            // journal names through (ADR-049 C1 fix round H3).
            Ok(Some(g)) if g.is_install() && g.exempts_this_process() => Ok(()),
            Ok(Some(g)) => stop_for_restore(&k, &g),
            Ok(None) => Ok(()),
            Err(e) => Err(anyhow::anyhow!(
                "the restore gate of {} cannot be read now ({e}); this transaction is refused and nothing is written",
                k.display()
            )),
        };
    }
    prune_orphaned(&mut holds);
    // The registry entry first: every holder of the shared lock has one.
    let reg = register(&k)?;
    let f = lock_file(&k)?;
    if !try_flock(&f, libc::LOCK_SH)? {
        return Err(refused(&k, "the restore holds the writers lock"));
    }
    if let Some(g) = closed(&k) {
        if g.is_install() {
            if !g.exempts_this_process() {
                return Err(install_refusal(&k, &g));
            }
        } else {
            return Err(refused(&k, &format!("rollback {}, since {}", g.txn, g.since)));
        }
    }
    holds.insert(k, Hold::Shared(f, reg));
    Ok(())
}

/// Drop the shared holds whose writers lock is no longer the file at its
/// path (the root was removed, or its `memory/` replaced). A restore locks
/// the file at the path, so such a hold keeps nothing waiting and protects
/// nothing; it only keeps two descriptors open until the process exits. A
/// later admission of that root takes the lock of the current file. Run
/// before each new admission, so a process that admits many short-lived
/// roots (the test suites) does not run out of descriptors.
fn prune_orphaned(holds: &mut BTreeMap<PathBuf, Hold>) {
    use std::os::unix::fs::MetadataExt;
    holds.retain(|root, hold| {
        let Hold::Shared(f, _) = hold else { return true };
        let Ok(held) = f.metadata() else { return true };
        match std::fs::metadata(root.join(WRITERS_LOCK)) {
            Ok(now) => (now.dev(), now.ino()) == (held.dev(), held.ino()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        }
    });
}

/// An admitted writer found the gate closed: it stops at once so the restore
/// can run. In this crate's unit tests it panics instead, so a test can fail
/// but never end the test process (which runs every other test too).
fn stop_for_restore(root: &Path, g: &Gate) -> Result<()> {
    let msg = if g.is_install() {
        format!("{:#}; this process stops now (exit {STOPPED_BY_RESTORE})", install_refusal(root, g))
    } else {
        format!(
            "{:#}; this process stops now (exit {STOPPED_BY_RESTORE}) so the restore can run",
            refused(root, &format!("rollback {}, since {}: {}", g.txn, g.since, g.reason))
        )
    };
    #[cfg(test)]
    panic!("{msg}");
    #[cfg(not(test))]
    {
        eprintln!("{msg}");
        std::process::exit(STOPPED_BY_RESTORE);
    }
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
///
/// On a retired machine ([`elsewhere`]) every database but [`NODE_DBS`] is
/// refused before anything opens it (review M-D).
pub fn admit_db(db: &Path) -> Result<()> {
    match root_of_db(db) {
        Some(root) => {
            let name = db.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !opens_on_a_node(&name) {
                if let Some(e) = elsewhere(&root) {
                    return Err(elsewhere_refusal(&root, &e, &format!("writing memory/{name}")));
                }
            }
            admit(&root)
        }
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
/// the caller opens the gate (with its own txn) and calls
/// [`release_exclusive`].
///
/// Refused, with nothing changed, while the machine is fenced by a move or
/// another transaction holds the gate (review H1).
pub fn acquire_exclusive(root: &Path, gate: &Gate, timeout: Duration) -> Result<Acquired> {
    if let Some(f) = fence(root) {
        bail!(
            "this machine is fenced by the control-plane move {} ({}, since {}); no restore runs here until `nucleus deploy move` lifts the fence",
            f.move_id,
            f.reason,
            f.since
        );
    }
    acquire(root, gate, timeout)
}

/// [`acquire_exclusive`] for `nucleus deploy move`: the fence does not
/// refuse it (the move sets and lifts the fence itself, and checks it
/// before calling this). Another transaction's gate still does.
pub fn acquire_exclusive_for_move(root: &Path, gate: &Gate, timeout: Duration) -> Result<Acquired> {
    acquire(root, gate, timeout)
}

fn acquire(root: &Path, gate: &Gate, timeout: Duration) -> Result<Acquired> {
    let k = key(root);
    if let Some(g) = gate_file(&k) {
        if g.txn != gate.txn {
            bail!("the restore gate is held by {} (since {}: {}); {} waits for it to end", g.txn, g.since, g.reason, gate.txn);
        }
    }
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
    if let Err(e) = close(&k, gate) {
        HOLDS.lock().unwrap_or_else(|e| e.into_inner()).remove(&k);
        return Err(e);
    }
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
        close(t.path(), &Gate { kind: None, exempt: Vec::new(), txn: "r-1".into(), since: "now".into(), reason: "restore".into() }).unwrap();
        let e = check("reminders", &roots).unwrap_err();
        assert!(format!("{e}").contains("restore is in progress"), "{e}");
        assert!(check("tasks", &roots).is_err());
        assert!(check("generations", &roots).is_ok());
        assert!(check("rollback", &roots).is_ok());
        std::fs::write(path(t.path()), "{broken").unwrap();
        assert!(check("work", &roots).is_err(), "an unreadable gate counts as closed");
        assert!(open(t.path(), "r-1").is_err(), "an unreadable gate is not removed by a guess");
        std::fs::remove_file(path(t.path())).unwrap();
        assert!(check("reminders", &roots).is_ok());
        open(t.path(), "r-1").unwrap();
    }

    /// Review H1: the gate has an owner, and the move fence is a state of
    /// its own that a rollback can neither take over nor remove.
    #[test]
    fn the_gate_has_an_owner_and_the_move_fence_survives_a_rollback() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let roots = vec![root.clone()];
        let g = |txn: &str| Gate { kind: None, exempt: Vec::new(), txn: txn.into(), since: "now".into(), reason: "test".into() };

        // Another transaction's gate is neither taken over nor removed.
        close(&root, &g("r-1")).unwrap();
        assert!(close(&root, &g("r-2")).is_err());
        assert!(acquire_exclusive(&root, &g("r-2"), Duration::from_millis(200)).is_err());
        assert!(open(&root, "r-2").is_err());
        assert_eq!(gate_file(&root).unwrap().txn, "r-1");
        open(&root, "r-1").unwrap();
        assert!(closed(&root).is_none());

        // A fenced machine: every writer is refused, a rollback cannot
        // close the gate, and opening the gate leaves the fence.
        let f = Fence {
            move_id: "m1".into(),
            direction: "out".into(),
            seq: 1,
            peer: "homelab".into(),
            since: "now".into(),
            reason: "moved".into(),
        };
        set_fence(&root, &f).unwrap();
        assert_eq!(closed(&root).unwrap().txn, "move-out-m1");
        assert!(check("reminders", &roots).is_err());
        assert!(check("deploy move", &roots).is_ok());
        assert!(check("deploy", &roots).is_err(), "only `deploy move` is exempt");
        assert!(admit_db(&root.join("memory/x.db")).is_err());
        let e = acquire_exclusive(&root, &g("r-3"), Duration::from_millis(200)).unwrap_err();
        assert!(format!("{e:#}").contains("fenced"), "{e:#}");
        assert!(gate_file(&root).is_none(), "the refused rollback closed nothing");
        // A gate held by a transaction AND the fence: opening the gate
        // removes the gate file only (review r2: the earlier assertion ran
        // with no gate file, where open() returns before any remove).
        close(&root, &g("r-3")).unwrap();
        assert!(gate_file(&root).is_some());
        open(&root, "r-3").unwrap();
        assert!(gate_file(&root).is_none(), "its own gate is removed");
        assert_eq!(fence(&root), Some(f.clone()), "open() never removes the fence");
        assert!(clear_fence(&root, "m2").is_err());
        assert!(fence(&root).is_some());

        // The move itself takes the lock while fenced, and lifts its own fence.
        acquire_exclusive_for_move(&root, &g("move-in-m2"), Duration::from_secs(1)).unwrap();
        release_exclusive(&root);
        open(&root, "move-in-m2").unwrap();
        clear_fence(&root, "m1").unwrap();
        assert!(closed(&root).is_none());
        std::fs::write(fence_path(&root), "{broken").unwrap();
        assert!(closed(&root).is_some(), "an unreadable fence counts as fenced");
        assert!(clear_fence(&root, "unknown").is_err());
    }

    /// Review N-M4: on a retired machine the control-plane commands and
    /// databases are refused; the node's own databases and commands are not.
    #[test]
    fn a_retired_machine_refuses_the_control_plane_and_runs_its_node_jobs() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let roots = vec![root.clone()];
        assert!(check("reminders", &roots).is_ok());
        assert!(admit_db(&root.join("memory/reminders.db")).is_ok());
        release_shared(&root);
        set_elsewhere(&root, &Elsewhere { move_id: "m1".into(), peer: "homelab".into(), since: "now".into() }).unwrap();
        // Review M-D: every command not on the node list, the ones the
        // review found admitted included.
        for c in ["reminders", "tasks", "work", "discord", "dashboard", "session-send", "skills", "usage", "agents", "engineers", "broker", "actions", "events", "a-command-added-later"] {
            let e = check(c, &roots).unwrap_err();
            assert!(format!("{e:#}").contains("runs on homelab"), "{c}: {e:#}");
        }
        for c in ["node", "vault-sync", "backup", "generations", "vault-search", "approvals", "deploy move", "delete-guard", "session-search"] {
            assert!(check(c, &roots).is_ok(), "{c} runs on a node");
        }
        for c in NODE_JOB_COMMANDS.iter().chain(NODE_TOOL_COMMANDS) {
            assert!(check(c, &roots).is_ok(), "{c} runs on a node");
        }
        for db in ["reminders.db", "tasks.db", "whatsapp.db", "work.db", "skill_learner.db", "agent_messages.db", "usage.db", "a_later.db"] {
            assert!(admit_db(&root.join("memory").join(db)).is_err(), "{db}");
        }
        for db in NODE_DBS {
            assert!(admit_db(&root.join("memory").join(db)).is_ok(), "{db}");
        }
        assert!(admit_db(&root.join("memory/vault_sync.db")).is_ok());
        assert!(admit_db(&root.join("memory/approvals.db")).is_ok());
        release_shared(&root);
        std::fs::write(elsewhere_path(&root), "{broken").unwrap();
        assert!(check("tasks", &roots).is_err(), "an unreadable marker still refuses");
        clear_elsewhere(&root).unwrap();
        assert!(check("tasks", &roots).is_ok());
        assert!(admit_db(&root.join("memory/tasks.db")).is_ok());
        release_shared(&root);
    }

    /// Review r4 M3: a node job's WhatsApp alert is routed to ntfy on a
    /// retired machine (its outbound queue is refused there).
    #[test]
    fn r4_node_alerts_leave_whatsapp_on_a_retired_machine() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let wa = vec!["whatsapp-dm".to_string()];
        let both = vec!["whatsapp-dm".to_string(), "ntfy".to_string()];
        assert_eq!(alert_channels_here(&root, &wa), wa);
        assert_eq!(alert_channels_here(&root, &both), both);
        set_elsewhere(&root, &Elsewhere { move_id: "m1".into(), peer: "homelab".into(), since: "now".into() }).unwrap();
        assert_eq!(alert_channels_here(&root, &wa), vec!["ntfy".to_string()]);
        assert_eq!(alert_channels_here(&root, &both), vec!["ntfy".to_string()]);
        for c in alert_channels_here(&root, &both) {
            assert_ne!(c, "whatsapp-dm", "the outbound queue is refused on a retired machine");
        }
        assert!(admit_db(&root.join("memory/whatsapp.db")).is_err());
        release_shared(&root);
    }

    /// The core suite once ran out of file descriptors (a 1024 soft limit):
    /// an admitted writer's next pool check could not read the gate file,
    /// counted it as closed by `unknown` and ended the test process with
    /// exit 75. A transient read error now refuses one transaction; a gate
    /// that was read still stops the writer (a panic in unit tests).
    #[test]
    fn an_admitted_writer_out_of_descriptors_is_refused_and_keeps_running() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        admit(&root).unwrap();
        for errno in [libc::EMFILE, libc::ENFILE] {
            INJECTED_READ_ERROR.with(|c| c.set(Some(errno)));
            let r = admit(&root);
            INJECTED_READ_ERROR.with(|c| c.set(None));
            let e = r.unwrap_err();
            assert!(format!("{e:#}").contains("cannot be read now"), "{e:#}");
        }
        admit(&root).unwrap();
        // A damaged gate is not transient: it still counts as closed.
        assert!(!transient(&std::io::Error::from_raw_os_error(libc::EACCES)));
        assert!(!transient(&std::io::Error::from_raw_os_error(libc::EISDIR)));
        // A real gate on an admitted root stops the writer; in a unit test
        // that is a panic of this test, never the end of the process.
        close(&root, &Gate { kind: None, exempt: Vec::new(), txn: "r-9".into(), since: "now".into(), reason: "restore".into() }).unwrap();
        let stopped = std::panic::catch_unwind(|| admit(&root));
        let msg = stopped.unwrap_err();
        let msg = msg.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("rollback r-9") && msg.contains("stops now"), "{msg}");
        open(&root, "r-9").unwrap();
        admit(&root).unwrap();
        release_shared(&root);
    }

    /// Each admitted root keeps two descriptors until the process exits;
    /// the holds of removed roots are dropped at the next admission, so a
    /// process that admits many short-lived roots does not run out of them.
    #[test]
    fn the_holds_of_removed_roots_are_dropped_at_the_next_admission() {
        let held = |root: &Path| matches!(HOLDS.lock().unwrap_or_else(|e| e.into_inner()).get(&key(root)), Some(Hold::Shared(..)));
        let gone = tempfile::tempdir().unwrap();
        let gone_root = gone.path().join("ws");
        std::fs::create_dir_all(gone_root.join("memory")).unwrap();
        admit(&gone_root).unwrap();
        let k = key(&gone_root);
        let replaced = tempfile::tempdir().unwrap();
        let replaced_root = replaced.path().join("ws");
        std::fs::create_dir_all(replaced_root.join("memory")).unwrap();
        admit(&replaced_root).unwrap();
        let kept = tempfile::tempdir().unwrap();
        let kept_root = kept.path().join("ws");
        std::fs::create_dir_all(kept_root.join("memory")).unwrap();
        admit(&kept_root).unwrap();
        assert!(held(&gone_root) && held(&replaced_root) && held(&kept_root));

        drop(gone);
        // Its memory/ replaced: the held lock file is not the one at the path.
        std::fs::rename(replaced_root.join("memory"), replaced_root.join("memory.old")).unwrap();
        std::fs::create_dir_all(replaced_root.join("memory")).unwrap();
        let next = tempfile::tempdir().unwrap();
        admit(next.path()).unwrap();
        let holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!holds.contains_key(&k), "the removed root's hold is dropped");
        assert!(!holds.contains_key(&key(&replaced_root)), "the replaced root's hold is dropped");
        drop(holds);
        assert!(held(&kept_root), "a live root keeps its hold");
        // The replaced root is admitted again on the current file.
        admit(&replaced_root).unwrap();
        assert!(held(&replaced_root));
        assert_eq!(live_writers(&replaced_root).len(), 1);
        for r in [&replaced_root, &kept_root, &next.path().to_path_buf()] {
            release_shared(r);
        }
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
        let gate = Gate { kind: None, exempt: Vec::new(), txn: "r-1".into(), since: "now".into(), reason: "restore".into() };
        close(&root, &gate).unwrap();
        assert!(admit_db(&db).is_err(), "a new writer is refused and holds nothing");
        open(&root, "r-1").unwrap();
        admit_db(&db).unwrap();
        assert_eq!(live_writers(&root).len(), 1, "this process is registered");
        acquire_exclusive(&root, &gate, Duration::from_secs(1)).unwrap();
        assert!(live_writers(&root).is_empty(), "the restorer is not a writer");
        assert!(closed(&root).is_some());
        assert!(admit_db(&db).is_ok(), "the restorer writes");
        release_exclusive(&root);
        open(&root, "r-1").unwrap();
        admit_db(&db).unwrap();
    }

    /// ADR-049 C1 fix round H3: while an install holds the gate, a process
    /// it does not let through is refused at the early check (`tasks start`
    /// included) and at its first open, with the named error; a process it
    /// lets through (pid and start time) is admitted, also when it was
    /// admitted before; a gate naming another start time of the same pid
    /// lets nothing through. A build that does not know the fields reads
    /// the file as a restore's gate.
    #[test]
    fn c1_fix_the_install_gate_lets_only_its_processes_through() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let other = GateProc { pid: 1, start: Some(1) };
        close(&root, &Gate::install("i-7", "install of generation 7", vec![other.clone()])).unwrap();
        let e = check("tasks", std::slice::from_ref(&root)).unwrap_err();
        assert!(e.chain().any(|c| c.is::<InstallInProgress>()), "{e:#}");
        assert!(format!("{e:#}").contains("install of a new Nucleus build is in progress"), "{e:#}");
        check("generations", std::slice::from_ref(&root)).unwrap();
        let e = admit(&root).unwrap_err();
        assert!(e.is::<InstallInProgress>(), "{e:#}");
        // The same pid with another start time is another process.
        let me = GateProc::this();
        assert!(me.alive());
        let reused = GateProc { pid: me.pid, start: me.start.map(|s| s + 1) };
        open(&root, "i-7").unwrap();
        close(&root, &Gate::install("i-7", "install", vec![reused])).unwrap();
        assert!(admit(&root).is_err(), "a reused pid is not let through");
        open(&root, "i-7").unwrap();
        close(&root, &Gate::install("i-7", "install", vec![me.clone()])).unwrap();
        check("tasks", std::slice::from_ref(&root)).unwrap();
        admit(&root).unwrap();
        admit(&root).unwrap();
        // The file as a build without the fields reads it.
        #[derive(serde::Deserialize)]
        struct OldGate {
            txn: String,
            #[allow(dead_code)]
            since: String,
            #[allow(dead_code)]
            reason: String,
        }
        let old: OldGate = serde_json::from_str(&std::fs::read_to_string(path(&root)).unwrap()).unwrap();
        assert_eq!(old.txn, "i-7");
        open(&root, "i-7").unwrap();
        release_shared(&root);
    }
}
