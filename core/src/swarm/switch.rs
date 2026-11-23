//! Package S7: the role switch for the resident processes, and the
//! promotion and demotion sequences (ADR-049 §2.3, §2.4; rulings D-S7.1 to
//! D-S7.4).
//!
//! **The role of the resident processes** ([`role_now`], [`RoleWatch`]):
//! one reader, from the stored answer through the gate: `Off` with
//! `[swarm]` off; `Primary` while this node holds a permit (the same
//! reading every outward act uses, package S3); `Worker` otherwise, with the
//! primary the answer names. Each resident process reads it again at most
//! `[swarm] role_watch_every` after a change; none asks the decider itself.
//!
//! **The sequences** ([`run`]): the reporter starts one after each stored
//! answer (in its own task: the demotion's wait never holds up a report).
//! The sequence's direction follows S4's write rule (`role::writes_with_stored`):
//! a node the answer lets write is promoted, one it does not is demoted. A
//! journal (`memory/swarm/switch.json`) records each step as it completes;
//! a sequence that stopped at any step (a crash, a stop) is completed at the
//! next start, and no step has its effect twice. The steps that change what
//! the node may do run under the role lock (`state::role_lock`), which also
//! the answer's store, entering "returning" and the receiver's final step
//! take; nothing under it waits on the network or on a process.
//!
//! - **Promotion**: stop the clone receiver (a marker the receiver refuses
//!   on); the base copy of every replica (made by `state::store_answer`
//!   under the lock when the answer first names this node, package S10);
//!   the shared databases to the primary's write-ahead-log mode and S4's
//!   write mark; a new authorization epoch (D-S7.4, exactly once); one
//!   history row with the clone's age. Promotion never checks whether the
//!   clone is complete or recent ("an elected node never gives up the job
//!   because of doubt about its data", §2.4).
//! - **Demotion**: the resident processes stop their outward parts (they
//!   read the answer; the send gate already refuses them); then, outside
//!   the lock, the bounded wait for the control jobs' running ticks and the
//!   local task workers (D-S7.3: they continue to their end; their results
//!   reach the new primary through package S12); the receiver starts again
//!   (a returning node still refuses every clone, package S10); one history
//!   row. A node that wrote as primary is "returning" from the stored
//!   answer on (`state::store_answer`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::gate::{self, Action};
use super::role::{self, Local};

pub const JOURNAL_FILE: &str = "memory/swarm/switch.json";
/// Present while the clone receiver is stopped (from the promotion's first
/// step to the demotion's receiver step).
pub const RECEIVER_STOPPED: &str = "memory/swarm/receiver.stopped";
const JOURNAL_FORMAT: u32 = 1;

pub const PROMOTE_STEPS: &[&str] = &["receiver-stopped", "base-copied", "database-modes", "epoch", "history"];
pub const DEMOTE_STEPS: &[&str] = &["outward-stopped", "waited", "receiver-started", "history"];

// ── the role of the resident processes ─────────────────────────────────────

/// This node's role for the resident processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeRole {
    /// `[swarm]` off: everything runs as before.
    Off,
    /// This node holds a permit in `term`.
    Primary { term: u64 },
    /// No permit; `primary` is the node the stored answer names.
    Worker { primary: Option<String> },
}

impl NodeRole {
    /// The node acts (sends, connects, resolves, signs for the primary).
    pub fn acts(&self) -> bool {
        !matches!(self, NodeRole::Worker { .. })
    }
}

/// The role now, from the stored answer (the one reader).
pub fn role_now(ws: &Path) -> NodeRole {
    let local = match Local::load(ws) {
        Ok(l) if !l.cfg.enabled => return NodeRole::Off,
        Ok(l) => l,
        Err(_) => return NodeRole::Worker { primary: None },
    };
    match gate::permit(ws, &Action::read()) {
        Ok(p) if p.deadline().is_none() => NodeRole::Off,
        Ok(p) => NodeRole::Primary { term: p.term() },
        Err(_) => NodeRole::Worker { primary: named_primary(ws, &local) },
    }
}

/// The primary the stored answer names (validity-independent).
pub fn named_primary(ws: &Path, local: &Local) -> Option<String> {
    let stored = role::load(ws).ok().flatten()?;
    role::verified(local, &stored).ok().and_then(|a| a.primary)
}

/// The role read again at most every `[swarm] role_watch_every`.
pub struct RoleWatch {
    ws: PathBuf,
    every: Duration,
    last: std::sync::Mutex<Option<(std::time::Instant, NodeRole)>>,
}

impl RoleWatch {
    pub fn new(ws: &Path) -> RoleWatch {
        let every = Local::load(ws)
            .ok()
            .and_then(|l| l.cfg.timing().ok())
            .map(|t| t.role_watch_every)
            .unwrap_or(Duration::from_secs(2));
        RoleWatch { ws: ws.to_path_buf(), every, last: std::sync::Mutex::new(None) }
    }

    /// How often the role is read.
    pub fn every(&self) -> Duration {
        self.every
    }

    pub fn role(&self) -> NodeRole {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, r)) = last.as_ref() {
            if at.elapsed() < self.every {
                return r.clone();
            }
        }
        let r = role_now(&self.ws);
        *last = Some((std::time::Instant::now(), r.clone()));
        r
    }
}

// ── the journal ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Promote,
    Demote,
}

impl Kind {
    fn steps(self) -> &'static [&'static str] {
        match self {
            Kind::Promote => PROMOTE_STEPS,
            Kind::Demote => DEMOTE_STEPS,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Kind::Promote => "promote",
            Kind::Demote => "demote",
        }
    }
}

/// The journal of the current or last sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub format: u32,
    pub kind: Kind,
    pub term: u64,
    /// The steps completed, in order.
    pub done: Vec<String>,
    /// The epoch before the promotion's bump (set before the bump).
    pub epoch_before: Option<u64>,
    /// The age of the newest completed clone at the promotion.
    pub clone_age_ms: Option<u64>,
    /// The demotion's wait: what was still running at its end, if anything.
    pub wait: Option<String>,
    /// The exact versions of active work items inherited at promotion.
    #[serde(default)]
    pub(crate) active_work: std::collections::BTreeMap<i64, String>,
    pub started_wall: i64,
    pub finished: bool,
}

impl Journal {
    fn has(&self, step: &str) -> bool {
        self.done.iter().any(|d| d == step)
    }
}

pub fn journal(ws: &Path) -> Result<Option<Journal>> {
    match std::fs::read(ws.join(JOURNAL_FILE)) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).context("reading the switch journal")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn save(ws: &Path, j: &Journal) -> Result<()> {
    role::write_private(&ws.join(JOURNAL_FILE), &serde_json::to_vec(j)?)
}

/// What the sequence needs from outside (tests replace it): a stop between
/// steps, and the processes the demotion waits for.
pub trait Hooks: Send + Sync {
    /// Called after `step` is recorded; an error stops the sequence there
    /// (as a crash would).
    fn after(&self, _step: &str) -> Result<()> {
        Ok(())
    }
    /// The running control ticks and local task workers of this workspace.
    fn running(&self, ws: &Path) -> Vec<String> {
        running_work(ws)
    }
    /// The wait's pause between two looks.
    fn pause(&self) -> Duration {
        Duration::from_millis(500)
    }
    /// The wait's limit (`[swarm] demote_wait`).
    fn wait_limit(&self, configured: Duration) -> Duration {
        configured
    }
}

/// Production hooks.
pub struct Live;
impl Hooks for Live {}

/// The direction the stored answer asks for, and its term; `None` with
/// `[swarm]` off or no usable answer.
pub fn wanted(ws: &Path, local: &Local) -> Option<(Kind, u64)> {
    if !local.cfg.enabled {
        return None;
    }
    let stored = role::load(ws).ok().flatten()?;
    let a = role::verified(local, &stored).ok()?;
    let kind = if role::writes_with_stored(local, &stored).is_ok() { Kind::Promote } else { Kind::Demote };
    Some((kind, a.term))
}

/// A cross-process lock for the sequence, distinct from the short role
/// lock that protects individual effects. A second reporter can try again
/// on its next report without blocking this reporter's answer.
fn try_sequence(ws: &Path) -> Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = ws.join(super::SWARM_DIR);
    std::fs::create_dir_all(&dir)?;
    anyhow::ensure!(!std::fs::symlink_metadata(&dir)?.file_type().is_symlink(), "the switch directory is a link");
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true)
        .mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("switch.lock"))?;
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Complete an unfinished sequence, then start the one the stored answer
/// asks for when it differs from the last completed one. Returns the
/// journal at the end (None: nothing ran).
pub async fn run(ws: &Path, local: &Local, hooks: &dyn Hooks) -> Result<Option<Journal>> {
    if !local.cfg.enabled { return Ok(None); }
    let Some(_sequence) = try_sequence(ws)? else { return Ok(None) };
    let mut j = {let _lock=super::state::role_lock(ws)?;match journal(ws)? {
        Some(j) if !j.finished && wanted(ws,local)==Some((j.kind,j.term)) => j,
        last => {
            let Some((kind, term)) = wanted(ws, local) else { return Ok(None) };
            match last {
                Some(l) if l.kind == kind && l.term == term => return Ok(None),
                // A node that never switched is a worker: only a promotion
                // starts a first sequence.
                None if kind == Kind::Demote => return Ok(None),
                _ => {}
            }
            let j = Journal {
                format: JOURNAL_FORMAT,
                kind,
                term,
                done: Vec::new(),
                epoch_before: None,
                clone_age_ms: None,
                wait: None,
                active_work: if kind == Kind::Promote {
                    match active_work_at_promotion(ws) {
                        Ok(items) => items,
                        Err(error) => {
                            tracing::warn!(%error, "swarm: could not snapshot active work items at promotion");
                            Default::default()
                        }
                    }
                } else {
                    Default::default()
                },
                started_wall: chrono::Utc::now().timestamp_millis(),
                finished: false,
            };
            save(ws, &j)?;
            j
        }
    }};
    for step in j.kind.steps() {
        { let _lock=require_sequence(ws,local,&j)?; }
        if j.has(step) {
            continue;
        }
        do_step(ws, local, &mut j, step, hooks).await?;
        {let _lock=require_sequence(ws,local,&j)?;
            j.done.push(step.to_string());save(ws,&j)?;}
        hooks.after(step)?;
    }
    {let _lock=require_sequence(ws,local,&j)?;j.finished = true;save(ws, &j)?;}
    tracing::info!(kind = j.kind.as_str(), term = j.term, "swarm: the role switch is complete");
    Ok(Some(j))
}

fn require_sequence(ws:&Path,local:&Local,j:&Journal)->Result<super::state::RoleLock> {
    let lock=super::state::role_lock(ws)?;
    anyhow::ensure!(wanted(ws,local)==Some((j.kind,j.term)),"the role changed; this switch sequence is abandoned before its next step");
    Ok(lock)
}

async fn do_step(ws: &Path, local: &Local, j: &mut Journal, step: &str, hooks: &dyn Hooks) -> Result<()> {
    match (j.kind, step) {
        (Kind::Promote, "receiver-stopped") => {
            let _l = require_sequence(ws,local,j)?;
            role::write_private(&ws.join(RECEIVER_STOPPED), format!("term {}\n", j.term).as_bytes())
        }
        // Made by `state::store_answer` under the role lock when the answer
        // first named this node (a node named again while returning keeps
        // the base of its return); the step records the clone's age.
        (Kind::Promote, "base-copied") => {
            j.clone_age_ms = clone_age_ms(ws).await;
            Ok(())
        }
        (Kind::Promote, "database-modes") => {
            let _l = require_sequence(ws,local,j)?;
            for db in super::shared::shared_names() {
                let path = ws.join("memory").join(db);
                // Review H1: the policy's mode and group first, so the
                // `-wal` and `-shm` the conversion makes carry them.
                if let Err(e) = crate::memory_files::apply_db(&path) {
                    tracing::error!(err = %format!("{e:#}"), "swarm promotion: a database's mode or group");
                }
                to_wal(&path);
            }
            // S4's write mark of this term (a node that wrote as primary
            // becomes "returning" if it is demoted later).
            super::state::admit_write(ws).map_err(|np| anyhow::anyhow!("{np}"))
        }
        // D-S7.4: exactly once. The epoch before the bump is recorded first;
        // a resumed step that finds a later epoch does not bump again.
        (Kind::Promote, "epoch") => {
            let _l = require_sequence(ws,local,j)?;
            let saved = journal(ws)?.context("the promotion journal is missing")?;
            anyhow::ensure!((saved.kind, saved.term) == (j.kind, j.term), "the promotion journal changed");
            j.epoch_before = saved.epoch_before;
            match j.epoch_before {
                Some(before) if crate::authz_epoch::current(ws)? > before => Ok(()),
                _ => {
                    j.epoch_before = Some(crate::authz_epoch::current(ws)?);
                    save(ws, j)?;
                    hooks.after("epoch-recorded")?;
                    let _current=require_sequence(ws,local,j)?;
                    crate::authz_epoch::bump(ws, &format!("swarm promotion in term {}", j.term))?;
                    hooks.after("epoch-bumped")
                }
            }
        }
        (Kind::Demote, "outward-stopped") => {
            let _lock = require_sequence(ws, local, j)?;
            crate::tasks::stamp_demoted_workers(ws, &local.node)
        },
        (Kind::Demote, "waited") => {
            let limit = hooks.wait_limit(local.cfg.timing().map(|t| t.demote_wait).unwrap_or(Duration::from_secs(120)));
            let left = wait_for_work(ws, local, j, limit, hooks).await?;
            {let _lock=require_sequence(ws,local,j)?;}
            j.wait = Some(if left.is_empty() { "nothing left running".into() } else { format!("still running at the limit: {}", left.join(", ")) });
            Ok(())
        }
        (Kind::Demote, "receiver-started") => {
            let _l = require_sequence(ws,local,j)?;
            match std::fs::remove_file(ws.join(RECEIVER_STOPPED)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            }
        }
        (k, "history") => {
            let pool = super::store::open(ws).await?;
            pool.close().await;
            let _lock = require_sequence(ws, local, j)?;
            let connection = synchronous_store(ws)?;
            let detail = match k {
                Kind::Promote => format!("promoted; epoch before {:?}", j.epoch_before),
                Kind::Demote => format!("demoted; {}", j.wait.clone().unwrap_or_default()),
            };
            connection.execute(
                "INSERT OR IGNORE INTO switch_history (term, kind, at_wall, clone_age_ms, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![j.term as i64, k.as_str(), chrono::Utc::now().timestamp_millis(),
                    j.clone_age_ms.map(|a| a as i64), detail],
            )?;
            Ok(())
        }
        (_, other) => anyhow::bail!("unknown switch step {other}"),
    }
}

fn active_work_at_promotion(ws: &Path) -> Result<std::collections::BTreeMap<i64, String>> {
    let path = ws.join(crate::work::WORK_DB_PATH);
    if !path.is_file() {
        return Ok(Default::default());
    }
    let conn = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::ZERO)?;
    let mut stmt = conn.prepare("SELECT id, updated_at FROM items WHERE state IN ('building','collected','built')")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The age of the newest clone this node received (None: none yet).
async fn clone_age_ms(ws: &Path) -> Option<u64> {
    let pool = super::store::open(ws).await.ok()?;
    let at: Option<i64> = sqlx::query_scalar("SELECT MAX(at_wall) FROM clones WHERE direction = 'received'").fetch_one(&pool).await.ok()?;
    pool.close().await;
    at.map(|a| (chrono::Utc::now().timestamp_millis() - a).max(0) as u64)
}

/// A shared database in rollback-journal mode to write-ahead-log mode (the
/// mode a primary writes in); one another process holds is left as it is
/// and written in its mode.
fn to_wal(path: &Path) {
    if !path.exists() || super::state::in_wal_mode(path) {
        return;
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE) else { return };
    if conn.busy_timeout(Duration::from_millis(200)).is_ok() {
        let _ = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0));
    }
}

pub(super) fn synchronous_store(ws: &Path) -> Result<rusqlite::Connection> {
    let path = ws.join(super::store::DB_PATH);
    crate::restore_gate::admit_db(&path)?;
    let conn = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Wait until no control tick or task worker of this workspace runs, at
/// most `limit`; returns what still runs at the end.
async fn wait_for_work(ws: &Path, local: &Local, journal: &Journal, limit: Duration, hooks: &dyn Hooks) -> Result<Vec<String>> {
    let end = tokio::time::Instant::now() + limit;
    loop {
        {
            let _current = require_sequence(ws, local, journal)?;
        }
        let left = hooks.running(ws);
        if left.is_empty() || tokio::time::Instant::now() >= end {
            return Ok(left);
        }
        {
            let _current = require_sequence(ws, local, journal)?;
        }
        tokio::time::sleep(hooks.pause().min(end.saturating_duration_since(tokio::time::Instant::now()))).await;
    }
}

/// The running control ticks (`swarm::control_jobs`) and task workers
/// (`nucleus tasks run`) of the workspace `ws`, from the process table.
pub fn running_work(ws: &Path) -> Vec<String> {
    let me = std::process::id() as i32;
    let ws_text = ws.to_string_lossy().to_string();
    let mut out = Vec::new();
    for (pid, argv, env) in crate::proc_tree::processes() {
        if pid == me || argv.len() < 2 {
            continue;
        }
        let prog = Path::new(&argv[0]).file_name().and_then(|n| n.to_str()).unwrap_or("");
        if prog != "nucleus" {
            continue;
        }
        let mine = env.iter().find_map(|e| e.strip_prefix("NUCLEUS_WORKSPACE_ROOT=")).is_none_or(|w| w == ws_text);
        if !mine {
            continue;
        }
        let words: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
        let is_task = words.starts_with(&["tasks", "run"]);
        let is_tick = super::control_jobs::CONTROL_JOB_COMMANDS.iter().any(|c| words.starts_with(c));
        if is_task || is_tick {
            out.push(format!("{} (pid {pid})", words.iter().take(3).copied().collect::<Vec<_>>().join(" ")));
        }
    }
    out
}

/// One sequence at a time per process: the reporter starts [`run`] in a task
/// after each stored answer; a start while one runs is skipped (the running
/// one, or the next answer, completes the change).
pub fn kick(ws: &Path, local: &Local) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let (ws, local) = (ws.to_path_buf(), local.clone());
    tokio::spawn(async move {
        if let Err(e) = run(&ws, &local, &Live).await {
            tracing::warn!(err = %format!("{e:#}"), "swarm: the role switch stopped; it is completed at the next answer");
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Whether the clone receiver is stopped (promotion's first step).
pub fn receiver_stopped(ws: &Path) -> bool {
    ws.join(RECEIVER_STOPPED).exists()
}

#[cfg(test)]
#[path = "switch_tests.rs"]
mod tests;
