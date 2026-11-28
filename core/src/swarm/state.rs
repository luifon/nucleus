//! The node's takeover state guarded by the role lock (ADR-049 packages S4
//! and S5, fix round).
//!
//! **The role lock** (`memory/swarm/role.lock`, an exclusive `flock`) is
//! taken by every step that changes or depends on who may write and who may
//! be overwritten:
//!
//! - storing a decider answer ([`store_answer`]; storing one that names this
//!   node is the promotion), which also enters "returning" and writes the
//!   role file for the WhatsApp package ([`WRITES_FILE`]);
//! - the first write open of a shared database in a term ([`admit_write`]),
//!   which records the durable mark "wrote as primary in term t";
//! - the receiver's final step (`swarm::receive`): check again, then rename;
//! - clearing "returning" (package S10's completed return; until S10, the
//!   test-instance command [`discard_local`]).
//!
//! **Returning.** A node that wrote shared databases as primary (a mark in
//! [`WROTE_FILE`]) and then stores an answer that does not let it write
//! them is returning: its copies hold rows no other node has. The state is
//! written before the answer, under the lock, so no answer is ever stored
//! alone. While a node is returning its receiver refuses every clone. Only
//! the completed return of package S10 clears it.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::role::{self, Local, NotPrimary, StoredAnswer};

pub const ROLE_LOCK: &str = "memory/swarm/role.lock";
pub const WROTE_FILE: &str = "memory/swarm/wrote.json";
pub const RETURNING_FILE: &str = "memory/swarm/returning.json";
/// The role as the WhatsApp package reads it before each write transaction.
pub const WRITES_FILE: &str = "memory/swarm/writes.json";

/// The held role lock; released when the last guard of the owner is
/// dropped.
pub struct RoleLock {
    _file: std::sync::Arc<std::fs::File>,
    key: PathBuf,
    owner: LockOwner,
    // Reacquire the lock for each synchronous step. An async task must
    // never carry the guard across suspension or onto another thread.
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

// A synchronous step can start inside a Tokio task or on an ordinary
// thread. Only reentries by that same owner share its file lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LockOwner { Task(tokio::task::Id), Thread(std::thread::ThreadId) }
fn lock_owner()->LockOwner {tokio::task::try_id().map(LockOwner::Task).unwrap_or_else(||LockOwner::Thread(std::thread::current().id()))}
type HeldLocks=std::collections::HashMap<(PathBuf,LockOwner),(usize,std::sync::Arc<std::fs::File>)>;
fn held_locks()->&'static std::sync::Mutex<HeldLocks> {
    static HELD:std::sync::OnceLock<std::sync::Mutex<HeldLocks>>=std::sync::OnceLock::new();
    HELD.get_or_init(Default::default)
}
impl Drop for RoleLock {
    fn drop(&mut self) {
        let mut held=held_locks().lock().unwrap_or_else(|e|e.into_inner());
        let k=(self.key.clone(),self.owner);
        if let Some((depth,_))=held.get_mut(&k) {*depth-=1;if *depth==0 {held.remove(&k);}}
    }
}

/// Take the role lock of the workspace at `ws` (blocks while another
/// process or another thread holds it; every holder keeps it for one short
/// step and never across a network call or a child process). The one lock
/// of every writer of the swarm's state (the join of S3, S2b's fix round
/// and S4–S10): the answer, the promise, the outage state, the returning
/// state, the write mark and the receiver's final step. A task (or synchronous thread) that holds
/// it gets it again without a second `flock` (the receiver's final step
/// checks the permit, which reads and may rewrite the promise), so a holder
/// never waits on itself.
pub fn role_lock(ws: &Path) -> Result<RoleLock> {
    use std::os::unix::fs::OpenOptionsExt;
    let key = ws.join(ROLE_LOCK);
    let owner=lock_owner();
    {
        let mut held=held_locks().lock().unwrap_or_else(|e|e.into_inner());
        if let Some((depth,file))=held.get_mut(&(key.clone(),owner)) {
            *depth+=1;
            return Ok(RoleLock{_file:file.clone(),key,owner,_not_send:std::marker::PhantomData});
        }
    }
    let dir = ws.join(super::SWARM_DIR);
    std::fs::create_dir_all(&dir)?;
    if std::fs::symlink_metadata(&dir)?.file_type().is_symlink() {
        bail!("{} is a link; the role lock is not taken through it", dir.display());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(ws.join(ROLE_LOCK))
        .context("opening the role lock")?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).context("taking the role lock")?;
    let file=std::sync::Arc::new(file);
    held_locks().lock().unwrap_or_else(|e|e.into_inner()).insert((key.clone(),owner),(1,file.clone()));
    Ok(RoleLock { _file:file, key, owner, _not_send:std::marker::PhantomData })
}

/// A point at which a step can stop (tests inject a stop there, as a crash
/// would: no cleanup runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The promotion generation is synced, before its manifest is committed.
    PromotionStaged,
    /// [`store_answer`]: the returning state is written, the answer not yet.
    ReturningStored,
    /// [`store_answer`]: the answer is written, the role file not yet.
    AnswerStored,
    /// The receiver: the staging file holds the old replica's copy.
    Staged,
    /// The receiver: the tool's replica side ended.
    Transferred,
    /// The receiver: the staging file is checked and in rollback mode.
    Checked,
    /// The receiver, under the role lock: the old replica's log is emptied.
    LogEmptied,
    /// The receiver, under the role lock: the rename is done.
    Renamed,
}

/// Where a step stops. Production: [`NoStop`].
pub trait Stops: Send + Sync {
    fn at(&self, step: Step) -> Result<()>;
}

pub struct NoStop;

impl Stops for NoStop {
    fn at(&self, _step: Step) -> Result<()> {
        Ok(())
    }
}

/// An injected stop: the caller returns without cleanup, as after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crash(pub Step);

impl std::fmt::Display for Crash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stopped at {:?}", self.0)
    }
}

impl std::error::Error for Crash {}

pub fn is_crash(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Crash>().is_some()
}

// ── the durable marks ───────────────────────────────────────────────────

/// The terms in which this node opened a shared database for writing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wrote {
    pub terms: Vec<u64>,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).with_context(|| format!("{} cannot be read", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn wrote(ws: &Path) -> Result<Wrote> {
    Ok(read_json(&ws.join(WROTE_FILE))?.unwrap_or_default())
}

/// The term of the stored answer, when its signature verifies for this node.
fn answer_term(local: &Local, s: &StoredAnswer) -> Option<u64> {
    role::verified(local, s).ok().map(|a| a.term)
}

/// The admission of a write open of a shared database (called by
/// `crate::db::admit_as`): `Ok` when this node may write the shared
/// databases (S4's rule), after the durable mark for the current term is
/// recorded under the role lock. With `[swarm]` off: `Ok` with no mark.
pub fn admit_write(ws: &Path) -> std::result::Result<(), NotPrimary> {
    let np = |why: String| NotPrimary { primary: None, why };
    let local = match role::local_for(ws) {
        Ok(None) => return Ok(()),
        Ok(Some(l)) => l,
        Err(e) => return Err(np(format!("the [swarm] settings cannot be read: {e:#}"))),
    };
    if super::copy::bootstrap_until(ws, &local, &swarm_proto::clock::SystemClock).is_some() {
        return Ok(());
    }
    role::shared_writes_with(ws, &local)?;
    let term = role::load(ws).ok().flatten().and_then(|s| answer_term(&local, &s)).ok_or_else(|| np("the stored answer cannot be read".into()))?;
    // The mark is read from its file at every call (a cleared mark is
    // written again by every process, review F5); the lock only to write.
    if wrote(ws).map(|w| w.terms.contains(&term)).unwrap_or(false) {
        return Ok(());
    }
    let _lock = role_lock(ws).map_err(|e| np(format!("{e:#}")))?;
    // Again under the lock: an answer stored meanwhile decides.
    role::shared_writes_with(ws, &local)?;
    let term = role::load(ws).ok().flatten().and_then(|s| answer_term(&local, &s)).ok_or_else(|| np("the stored answer cannot be read".into()))?;
    let mut w = wrote(ws).map_err(|e| np(format!("{e:#}")))?;
    if !w.terms.contains(&term) {
        w.terms.push(term);
        role::write_private(&ws.join(WROTE_FILE), &serde_json::to_vec(&w).unwrap_or_default()).map_err(|e| np(format!("the write mark cannot be recorded: {e:#}")))?;
    }
    Ok(())
}

// ── returning ───────────────────────────────────────────────────────────

/// A node that wrote shared databases as primary and then stored an answer
/// that does not let it write them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Returning {
    /// The term of the answer that started it.
    pub since_term: u64,
    #[serde(default)]
    pub generation: u32,
    /// The primary that answer names.
    pub primary: Option<String>,
    /// The terms in which this node wrote as primary.
    pub wrote_terms: Vec<u64>,
    pub at_wall: i64,
}

const RETURN_GENERATION_FILE: &str = "memory/swarm/return-generation.json";

fn remember_return_generation(ws: &Path, local: &Local, returning: &Returning) -> Result<()> {
    if local.instance == swarm_proto::wire::InstanceKind::Test {
        let path = ws.join(RETURN_GENERATION_FILE);
        let known: Option<(u64, u32)> = read_json(&path)?;
        let current = (returning.since_term, returning.generation);
        if known.is_none_or(|known| known < current) {
            role::write_private(&path, &serde_json::to_vec(&current)?)?;
        }
    }
    Ok(())
}

/// The returning state; an unreadable file is an error (callers refuse).
pub fn returning(ws: &Path) -> Result<Option<Returning>> {
    read_json(&ws.join(RETURNING_FILE))
}

/// The role file the WhatsApp package reads before each write transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Writes {
    /// Grows at every write of the file.
    pub epoch: u64,
    /// This node may write the shared databases (S4's rule).
    pub writable: bool,
    pub primary: Option<String>,
    pub term: u64,
    pub returning: bool,
    /// The shared databases' file names.
    pub shared: Vec<String>,
}

fn write_writes(ws: &Path, local: &Local, s: Option<&StoredAnswer>) -> Result<()> {
    let prev: Option<Writes> = read_json(&ws.join(WRITES_FILE)).ok().flatten();
    let opened = s.and_then(|s| role::verified(local, s).ok());
    let w = Writes {
        epoch: prev.map(|p| p.epoch + 1).unwrap_or(1),
        writable: s.is_some_and(|s| role::writes_with_stored(local, s).is_ok()),
        primary: opened.as_ref().and_then(|a| a.primary.clone()),
        term: opened.map(|a| a.term).unwrap_or(0),
        returning: returning(ws).map(|r| r.is_some()).unwrap_or(true),
        shared: super::shared::shared_names().map(String::from).collect(),
    };
    role::write_private(&ws.join(WRITES_FILE), &serde_json::to_vec(&w)?)
}

/// Store a decider answer (the reporter's one way to store one). Under the
/// role lock: when the answer does not let this node write the shared
/// databases and it wrote them as primary, the returning state is written
/// first; then the answer; then the role file.
/// The refusal of an answer of a lower term than the one stored.
pub const LOWER_TERM: &str = "answer-lower-term";

pub fn store_answer(ws: &Path, local: &Local, s: &StoredAnswer) -> Result<()> {
    store_answer_with(ws, local, s, &NoStop)
}

pub fn store_answer_with(ws: &Path, local: &Local, s: &StoredAnswer, stop: &dyn Stops) -> Result<()> {
    let _lock = role_lock(ws)?;
    // Review S2b-05 (the join): the term is compared again with the answer
    // stored now, under the lock, so the node daemon's probe and the
    // resident reporter never replace a newer answer with an older one.
    let now_highest = role::load(ws).ok().flatten().map(|p| p.highest_term).unwrap_or(0);
    let term = role::verified(local, s).map(|a| a.term).unwrap_or(s.highest_term);
    if term < now_highest {
        bail!(LOWER_TERM);
    }
    let raised;
    let s = if s.highest_term < now_highest {
        raised = StoredAnswer { highest_term: now_highest, ..s.clone() };
        &raised
    } else {
        s
    };
    // Package S10: at the promotion (an answer that names this node when the
    // stored one did not), the copy of every replica this node starts from:
    // the base of a later return (`swarm::changes::base_for`).
    let names_me = |x: &StoredAnswer| role::verified(local, x).ok().and_then(|a| a.primary).as_deref() == Some(local.node.as_str());
    // Not while returning: the base of that return stays as it was (a node
    // named again keeps its records, `swarm::changes`).
    // Fix round of S10, H4: also the content hash of each file it takes
    // over with (`memory/swarm/take-over.json`), which a returning node asks
    // for to choose its base. A return in progress keeps its own frozen base
    // (`swarm::changes`), so the copy is made also while returning.
    let incoming_term = answer_term(local, s).unwrap_or(s.highest_term);
    let already_named = role::load(ws).ok().flatten().is_some_and(|old|
        names_me(&old) && answer_term(local, &old) == Some(incoming_term)
    );
    if names_me(s) && !already_named {
        super::changes::abandon_end_for_promotion_locked(ws)?;
    }
    // A withdrawal replaces the stored answer, but the promotion manifest
    // survives it. A same-term answer cannot establish a new common base.
    let previous = std::fs::read(ws.join(super::changes::TAKE_OVER_FILE)).ok()
        .and_then(|raw| serde_json::from_slice::<super::changes::TakeOverManifest>(&raw).ok());
    let recorded = previous.as_ref().is_some_and(|manifest|
        manifest.term == incoming_term && (manifest.finalized || !manifest.hashes.is_empty()));
    if names_me(s) && !already_named && !recorded {
        let root = ws.join(super::clone::BASE_DIR);
        let generation = uuid::Uuid::new_v4();
        let dir = root.join(generation.to_string());
        let manifest = match super::clone::copy_base_into(ws, &dir) {
            Ok(dbs) => {
                std::fs::File::open(&root)?.sync_all()?;
                stop.at(Step::PromotionStaged)?;
                super::changes::promotion_manifest_at(ws, incoming_term, &dbs, Some(generation))
            }
            Err(error) => {
                tracing::warn!(%error, "swarm: the promotion copy is unknown for this term");
                super::changes::promotion_manifest(ws, incoming_term, &[])
            }
        };
        super::changes::save_promotion(ws, &manifest)?;
        // Readers only select the published generation. Remove abandoned
        // staging directories and older generations after the commit.
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_str().and_then(|name| uuid::Uuid::parse_str(name).ok())
                    .is_some_and(|id| Some(id) != manifest.generation)
                {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
    }
    if let Err(np) = role::writes_with_stored(local, s) {
        let w = wrote(ws)?;
        if !w.terms.is_empty() && returning(ws)?.is_none() {
            let since_term = answer_term(local, s).unwrap_or(s.highest_term);
            let generation = if local.instance == swarm_proto::wire::InstanceKind::Test {
                let path = ws.join(RETURN_GENERATION_FILE);
                let newest: Option<(u64, u32)> = read_json(&path)?;
                let generation = match newest {
                    Some((term, previous)) if term == since_term =>
                        previous.checked_add(1).context("return generation exhausted")?,
                    _ if ws.join(super::changes::DISCARDS).join(format!("{}.json",
                        super::changes::Discard::new(&local.node, since_term)?.return_id)).is_file() => 1,
                    _ => 0,
                };
                super::changes::return_scope(since_term, generation)?;
                role::write_private(&path, &serde_json::to_vec(&(since_term, generation))?)?;
                generation
            } else {
                0
            };
            let r = Returning {
                since_term,
                generation,
                primary: np.primary,
                wrote_terms: w.terms,
                at_wall: chrono::Utc::now().timestamp_millis(),
            };
            role::write_private(&ws.join(RETURNING_FILE), &serde_json::to_vec(&r)?)?;
        }
    }
    stop.at(Step::ReturningStored)?;
    role::store(ws, s)?;
    stop.at(Step::AnswerStored)?;
    write_writes(ws, local, Some(s))?;
    // Fix round of S4b, F4: a node that may not write the shared databases
    // keeps no replica in write-ahead-log mode (each is folded and put in
    // rollback-journal mode once; one still open elsewhere is tried again at
    // the next answer). A returning node keeps every row: the conversion
    // folds the log into the file.
    if role::writes_with_stored(local, s).is_err() {
        for db in leave_wal(ws) {
            tracing::info!(db, "swarm: a replica stays in write-ahead-log mode while another process has it open; tried again at the next answer");
        }
    }
    Ok(())
}

/// Whether the database file at `path` is in write-ahead-log mode (header
/// bytes 18 and 19 are 2).
pub fn in_wal_mode(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 20];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).map(|_| head[18] == 2 && head[19] == 2).unwrap_or(false)
}

/// Fold the log of every shared database in write-ahead-log mode into its
/// file and put it in rollback-journal mode (fix round of S4b, F4). Returns
/// the ones that could not be converted (another process has them open).
pub fn leave_wal(ws: &Path) -> Vec<&'static str> {
    let mut left = Vec::new();
    for db in super::shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !in_wal_mode(&path) {
            continue;
        }
        let ok = (|| {
            let conn = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).ok()?;
            conn.busy_timeout(std::time::Duration::from_millis(200)).ok()?;
            let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0)).ok()?;
            if busy != 0 { return None; }
            let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0)).ok()?;
            mode.eq_ignore_ascii_case("delete").then_some(())
        })();
        if ok.is_none() {
            left.push(db);
        }
    }
    left
}

/// The end of a return (package S10), called by `swarm::changes` while it
/// holds the role lock: the returning state and the write marks cleared
/// (the receiver accepts clones again), the role file rewritten.
pub fn end_return_locked(ws: &Path, local: &Local) -> Result<()> {
    if let Some(returning) = returning(ws)? {
        remember_return_generation(ws, local, &returning)?;
    }
    let still_primary=role::load(ws).ok().flatten().and_then(|s|role::verified(local,&s).ok()).is_some_and(|a|a.primary.as_deref()==Some(local.node.as_str()));
    let files=if still_primary {vec![RETURNING_FILE]} else {vec![RETURNING_FILE,WROTE_FILE]};
    for f in files {
        match std::fs::remove_file(ws.join(f)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {f}")),
        }
    }
    let stored = role::load(ws).ok().flatten();
    write_writes(ws, local, stored.as_ref())
}

/// The status line of the returning state (`nucleus swarm status`).
pub fn returning_line(ws: &Path) -> Option<String> {
    match returning(ws) {
        Ok(Some(r)) => Some(format!(
            "returning: local changes not yet compared (since term {}, wrote as primary in term(s) {})",
            r.since_term,
            r.wrote_terms.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", ")
        )),
        Ok(None) => None,
        Err(e) => Some(format!("returning: the state cannot be read ({e:#}); clones are refused")),
    }
}

/// Test instances only: discard the local differences of a returning node
/// (its copies are overwritten by the next clone) and clear the state and
/// the marks. Refused on a live instance: there only package S10's
/// completed return clears it.
pub fn discard_local(ws: &Path, local: &Local) -> Result<()> {
    if local.instance != swarm_proto::wire::InstanceKind::Test {
        bail!(
            "discard-refused: this is a live instance; the local changes of a returning node are compared and kept by package S10's return, never discarded by hand"
        );
    }
    let _lock = role_lock(ws)?;
    if let Some(returning) = returning(ws)? {
        remember_return_generation(ws, local, &returning)?;
        let discard = super::changes::Discard::for_generation(&local.node, returning.since_term, returning.generation)?;
        let dir = ws.join(super::changes::DISCARDS);
        std::fs::create_dir_all(&dir)?;
        role::write_private(&dir.join(format!("{}.json", discard.return_id)), &serde_json::to_vec(&discard)?)?;
    }
    clear_discard_locked(ws, local)
}

pub(super) fn resume_discard_locked(ws: &Path, local: &Local, discard: &super::changes::Discard) -> Result<()> {
    let _lock = role_lock(ws)?;
    if returning(ws)?.is_some_and(|state| state.since_term == discard.return_term && state.generation == discard.generation) {
        clear_discard_locked(ws, local)?;
    }
    Ok(())
}

fn clear_discard_locked(ws: &Path, local: &Local) -> Result<()> {
    if let Some(returning) = returning(ws)? {
        remember_return_generation(ws, local, &returning)?;
        super::changes::abandon_end_for_promotion_locked(ws)?;
        super::changes::clear_discarded_comparison(ws)?;
    }
    // The uncertain mark (a comparison without a certain base) belongs to
    // the return discarded here: left behind, it made the next return
    // uncertain.
    for f in [
        WROTE_FILE, super::changes::UNCERTAIN_FILE, super::changes::RETURN_SENT_FILE,
        super::changes::COMPLETION_RETRY_FILE, "memory/swarm/return-context.json",
        "memory/swarm/return-context-v2.json", RETURNING_FILE,
    ] {
        match std::fs::remove_file(ws.join(f)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {f}")),
        }
    }
    let stored = role::load(ws).ok().flatten();
    write_writes(ws, local, stored.as_ref())
}
