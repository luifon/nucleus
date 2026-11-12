//! Moving the control plane's state between machines (ADR-047): the
//! databases, the other files under `memory/` and the WhatsApp login state.
//!
//! The move is a bundle: `export` on the machine the control plane leaves,
//! `import` on the machine it moves to. The operator copies the bundle
//! between them (over the tailnet).
//!
//! **export** (source):
//! 1. refuses while anything is in flight (an outbound WhatsApp message
//!    being sent, a chat turn running, a claimed inbox row, a running
//!    document job, a queued or running task, a task result delivery
//!    claimed and not finished, a reminders tick, a session compaction),
//!    while any process is registered as a writer (ADR-043) or has a file
//!    under `memory/` or the login state open, while an ADR-043 update
//!    window or transaction is open, and while a restore holds the gate or
//!    the machine is fenced (checked first: then no database is opened);
//! 2. closes the ADR-043 restore gate with a `move-out-<id>` transaction
//!    (refused while another transaction holds it) and takes the writers
//!    lock exclusively, so no Nucleus command can start writing (the
//!    WhatsApp bot and scripts check the gate after opening a database);
//! 3. holds a read-only connection to every database, copies each with
//!    SQLite's online backup API (`backup::sqlite::snapshot`: one read
//!    transaction, WAL content included, `quick_check` on the copy) and
//!    checks that every table has the same row count in the copy; copies
//!    every other file under `memory/` and the login state as plain files;
//! 4. checks again that no process opened a file, that no other connection
//!    committed to a database (`PRAGMA data_version`) and that no file
//!    changed or appeared, then writes `manifest.json` (with the move's
//!    sequence number, its parent move and the named target);
//! 5. fences the source: the move records in `memory/moved-out/<id>/`, then
//!    the fence file (`memory/move-fence.json`, which no rollback and no
//!    `open()` of the gate removes), then the login state moves to
//!    `memory/moved-out/<id>/whatsapp-auth`. A failure in this step is
//!    undone in reverse order. The transient gate then opens; the fence
//!    keeps every Nucleus command but `deploy move` refusing.
//!
//! Every message waiting in the outbound queue moves with the database and
//! is sent once, by the target. WhatsApp keeps messages that arrive while
//! no device of the login is connected and delivers them when the target
//! connects with the same login state.
//!
//! **import** (target): verifies every file of the bundle (hash, database
//! `quick_check` and row counts); takes only the bundle of the newest move
//! (a machine fenced by move X takes only a bundle whose parent is X; any
//! other machine only a bundle with a higher sequence number than every
//! move it took part in; a bundle once), confirmed with `--move-id`;
//! refuses a target that has databases or a login state of its own (unless
//! `--set-aside-existing`, which moves them to `memory/moved-aside/<time>/`),
//! any writer or open file, and an open update window; fences itself
//! (`in`), installs the files through renames (mode 0600, the ACL of a
//! replaced database kept), verifies them, starts a new authorization epoch
//! (ADR-043 §4), records the import, lifts its fence and optionally enables
//! and starts the control plane's jobs.
//!
//! **Who holds the control plane.** Only a live control plane exports
//! ([`live_state`]: its latest move record is an import, or an export it
//! reopened), and an import never runs on a live control plane (review
//! M-A). The machine that runs the control plane before any move says so
//! once with `nucleus deploy move init --first-control-plane`, which writes
//! the genesis record (`memory/moved-in/genesis.json`).
//!
//! **The hand-over (reviews N-H1, M-C, L-1).** A bundle alone cannot be
//! imported. The export draws a random hand-over token, keeps it only on the
//! source, outside the workspace (`~/.config/nucleus/moves/<id>.token`, which
//! the ADR-040 hook refuses to sessions), and puts its SHA-256 in the
//! manifest. Two steps, each typed by the operator in a terminal:
//! 1. `hand-over` on the source shows a code on the terminal (`/dev/tty`),
//!    and after the operator typed it back, the token. It records nothing.
//! 2. The import on the target asks for the token, runs every check, and
//!    only when all pass shows a proof (derived from the token). `confirm
//!    --proof` on the source checks the proof, records the decision `handed`
//!    and shows the confirmation the import asks for next. Only then does the
//!    target fence itself and install.
//!
//! The source decides once, atomically (`decision.json`, created with
//! `O_EXCL`): `confirm` records `handed`; `reopen` records `reopened` and
//! deletes the token. So a refused import records nothing (the plain reopen
//! stays possible), a reopened export's bundle can never be imported (even
//! with a copied token: the confirm is refused), and once `handed` is
//! recorded the source never runs the control plane again except through a
//! reverse move. An import that stopped after its fence was set finishes
//! when run again, without a new hand-over (review L-4).
//!
//! **Rollback.** Before `confirm`: `reopen` on the source (naming the target
//! the export recorded) brings the login state back, destroys the hand-over
//! token and lifts the fence. After it: the same move in reverse, `export` on
//! the target and `import` on the source.
//!
//! **retire** (source, once the target runs): the source stays a machine of
//! its own (the Mac becomes a node), so its node jobs must be able to start.
//! Refused unless the hand-over happened, this machine's role is `node`, no
//! control job is installed or loaded here and no update window is open.
//! `retire` moves every file the bundle carried (the stale databases and
//! files, and a login state an interrupted export left in the workspace) to
//! `memory/moved-out/<id>/state/`, deletes the stale copy of the
//! login state and the token, writes the retired marker
//! (`memory/control-plane-elsewhere.json`: the control-plane commands and
//! databases are refused here from now on, review N-M4) and lifts the fence.
//! A rollback after it is the reverse move with `--set-aside-existing`; its
//! import removes the marker.

use crate::holders;
use anyhow::{Context, Result, bail};
use nucleus_core::restore_gate::{self, Fence, Gate};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 2: the manifest carries the move's sequence number, its parent move and
/// the target the operator named (review H2, M2). 3: and the SHA-256 of the
/// hand-over token, which stays on the source (review N-H1).
pub const FORMAT: u32 = 3;
/// Where the source keeps the hand-over token of each export, relative to
/// `$HOME` (review L-1): outside the workspace, under the folder whose
/// secrets the ADR-040 hook refuses to sessions (`<move id>.token`).
pub const TOKEN_DIR: &str = nucleus_core::approvals::seal::MOVE_TOKENS_DIR;
/// The move id of the genesis record (`memory/moved-in/genesis.json`): the
/// machine that ran the control plane before any move (review M-A).
pub const GENESIS: &str = "genesis";
/// `memory/moved-in/<id>.pending`: the SHA-256 of the manifest of an import
/// whose hand-over was confirmed, written before its fence (review L-4: the
/// same import resumes without a new hand-over).
const PENDING_EXT: &str = "pending";
/// The source's one decision about an export: handed over or reopened.
pub const DECISION_FILE: &str = "decision.json";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const DATA_DIR: &str = "data";
/// The WhatsApp login state (Baileys' multi-file auth state).
pub const AUTH_DIR: &str = "messaging/whatsapp/auth";
pub const MOVED_OUT: &str = "memory/moved-out";
pub const MOVED_IN: &str = "memory/moved-in";
pub const MOVED_ASIDE: &str = "memory/moved-aside";
const GATE_OUT: &str = "move-out-";
const GATE_IN: &str = "move-in-";
/// Sessions the control plane's bots and fires run in (tmux); `--stop` ends
/// them so no session keeps writing the source's state (review M1).
pub const VENUE_SESSIONS: &[&str] = &["nucleus-whatsapp", "nucleus-whatsapp-dm", "nucleus-discord", "nucleus-reminders-fire"];
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Directories under `memory/` that belong to this machine, not to the
/// control plane: the writer registry, the node daemon's state, the vault
/// sync gate's state, the session compaction locks, and the move's own
/// records.
pub const LOCAL_DIRS: &[&str] = &["writers.d", "node", "vault_sync", "compaction", "moved-out", "moved-in", "moved-aside"];
/// Files under `memory/` that belong to this machine. The authorization
/// epoch is sealed with this machine's approvals key; the target starts its
/// own epoch. Per-machine databases (review M6): the vault sync ledger
/// (each machine's own conflicts; the primary's resolver writes it), the
/// vault search index (derived from this machine's copy of the vault) and
/// the off-site backup observations (this machine's backup job).
pub const LOCAL_FILES: &[&str] = &[
    "writers.lock",
    "restore-in-progress.json",
    "move-fence.json",
    "authorization-epoch.json",
    "authorization-epoch.lock",
    "generations-location",
    "vault_sync.db",
    "vault_index.db",
    "backup_offsite.db",
    "control-plane-elsewhere.json",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Database,
    File,
    Auth,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative to the workspace root.
    pub path: String,
    pub kind: Kind,
    pub bytes: u64,
    pub sha256: String,
    /// Row count per table (databases only).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tables: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    pub format: u32,
    pub move_id: String,
    /// One more than the highest move sequence the source knew (review H2):
    /// every move of the control plane has a higher number than the move
    /// that brought it to the exporting machine.
    #[serde(default)]
    pub seq: u64,
    /// The move that brought the control plane to the exporting machine
    /// (its latest import), if any. A machine fenced by move X takes only a
    /// bundle whose parent is X.
    #[serde(default)]
    pub parent: Option<String>,
    pub created_at: String,
    pub source_host: String,
    /// The target the operator named at the export (`--target`).
    #[serde(default)]
    pub target: String,
    /// The source's workspace root, for the printed hand-over command.
    #[serde(default)]
    pub source_root: String,
    /// SHA-256 (hex) of the hand-over token; the token itself never leaves
    /// the source except through `hand-over` (review N-H1).
    #[serde(default)]
    pub hand_over_sha256: String,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub databases: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub auth: Vec<PathBuf>,
    pub bytes: u64,
    /// Why the move cannot run now.
    pub refusals: Vec<String>,
}

impl Plan {
    pub fn describe(&self) -> String {
        let mut s = format!(
            "{} database(s), {} other file(s) under memory/, {} login-state file(s), {} bytes\n",
            self.databases.len(),
            self.files.len(),
            self.auth.len(),
            self.bytes
        );
        for d in &self.databases {
            s.push_str(&format!("  database  {}\n", d.display()));
        }
        if self.refusals.is_empty() {
            s.push_str("nothing in flight; the move can run\n");
        } else {
            s.push_str("refused:\n");
            for r in &self.refusals {
                s.push_str(&format!("  - {r}\n"));
            }
        }
        s
    }
}

// ── helpers ────────────────────────────────────────────────────────────────

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into buf.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "unknown".into();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn random_hex(n: usize) -> Result<String> {
    let mut r = vec![0u8; n];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut r)?;
    Ok(r.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

static TOKEN_DIR_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Keep the hand-over tokens in `dir` instead of `$HOME/.config/nucleus/moves`
/// (test processes). The first call wins.
pub fn use_token_dir_for_tests(dir: &Path) {
    let _ = TOKEN_DIR_OVERRIDE.set(dir.to_path_buf());
}

fn token_dir() -> Result<PathBuf> {
    if let Some(d) = TOKEN_DIR_OVERRIDE.get() {
        return Ok(d.clone());
    }
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => Ok(PathBuf::from(h).join(TOKEN_DIR)),
        _ => bail!("HOME is not set; the hand-over token lives under ~/{TOKEN_DIR}"),
    }
}

/// A move id as the export makes it (`<time>-<hex>`): letters, digits, `-`.
fn valid_move_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The hand-over token file of `move_id` on this machine.
pub fn token_path(move_id: &str) -> Result<PathBuf> {
    if !valid_move_id(move_id) {
        bail!("`{move_id}` is not a move id");
    }
    Ok(token_dir()?.join(format!("{move_id}.token")))
}

fn read_token(move_id: &str) -> Result<Option<String>> {
    let p = token_path(move_id)?;
    match std::fs::read_to_string(&p) {
        Ok(t) => Ok(Some(t.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

fn delete_token(move_id: &str) -> Result<bool> {
    let p = token_path(move_id)?;
    match std::fs::remove_file(&p) {
        Ok(()) => {
            if let Some(d) = p.parent() {
                sync_dir(d)?;
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("deleting {}", p.display())),
    }
}

/// A short code derived from the token: what the target shows (`proof`)
/// and what the source answers (`ack`). Only a holder of the token makes
/// either.
fn token_tag(token: &str, what: &str, move_id: &str) -> String {
    sha256_hex(&format!("nucleus-move\n{what}\n{move_id}\n{}", token.trim()))[..20].to_string()
}

/// The proof the import shows once its checks passed (review M-C).
pub fn import_proof(token: &str, move_id: &str) -> String {
    token_tag(token, "import-checked", move_id)
}

/// The source's answer to a valid proof, after it recorded `handed`.
pub fn handed_ack(token: &str, move_id: &str) -> String {
    token_tag(token, "handed", move_id)
}

/// A typed code, compared without case, spaces or dashes.
fn same_code(typed: &str, want: &str) -> bool {
    let norm = |s: &str| s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect::<String>();
    let (a, b) = (norm(typed), norm(want));
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether the WhatsApp login state is in the workspace (a non-empty
/// `messaging/whatsapp/auth`).
fn auth_present(root: &Path) -> bool {
    std::fs::read_dir(root.join(AUTH_DIR)).is_ok_and(|mut d| d.next().is_some())
}

fn new_id() -> Result<String> {
    let mut r = [0u8; 4];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut r)?;
    let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{}-{hex}", chrono::Utc::now().format("%Y%m%dT%H%M%SZ")))
}

pub fn sha256_file(p: &Path) -> Result<(u64, String)> {
    let mut f = std::fs::File::open(p).with_context(|| format!("opening {}", p.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((n, h.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}

fn is_sqlite(p: &Path) -> bool {
    let mut head = [0u8; 16];
    std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == SQLITE_MAGIC
}

fn sync_dir(d: &Path) -> Result<()> {
    std::fs::File::open(d).and_then(|f| f.sync_all()).with_context(|| format!("syncing {}", d.display()))
}

fn rel_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// A bundle path is relative, has no `..`, and lies under `memory/` (not in
/// a machine-local part) or the login state.
fn valid_bundle_path(rel: &str, kind: Kind) -> bool {
    let p = Path::new(rel);
    if p.is_absolute() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return false;
    }
    match kind {
        Kind::Auth => p.starts_with(AUTH_DIR) && p != Path::new(AUTH_DIR),
        Kind::Database | Kind::File => p.strip_prefix("memory").is_ok_and(|inner| !inner.as_os_str().is_empty() && !excluded(inner)),
    }
}

/// A path under `memory/` (relative to it) that stays on this machine.
fn excluded(inner: &Path) -> bool {
    let first = inner.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
    if LOCAL_DIRS.contains(&first.as_str()) {
        return true;
    }
    let name = inner.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if inner.components().count() == 1 && LOCAL_FILES.contains(&name.as_str()) {
        return true;
    }
    [".lock", "-wal", "-shm", "-journal", ".sock", ".log"].iter().any(|s| name.ends_with(s)) || name.contains(".log.")
}

/// Every regular file under `dir`, relative to `base`; links and special
/// files are refusals.
fn walk(base: &Path, dir: &Path, skip: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>, refusals: &mut Vec<String>) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
        if skip(&rel) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            refusals.push(format!("{} is a symbolic link; the move copies regular files only (move or remove it)", rel.display()));
        } else if ft.is_dir() {
            walk(base, &path, skip, out, refusals)?;
        } else if ft.is_file() {
            out.push(rel);
        } else {
            refusals.push(format!("{} is not a regular file", rel.display()));
        }
    }
    Ok(())
}

fn memory_skip(rel: &Path) -> bool {
    rel.strip_prefix("memory").is_ok_and(excluded)
}

/// What a move of `root` copies, and the refusals found by the walk.
pub fn scan(root: &Path) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut files = Vec::new();
    walk(root, &root.join("memory"), &memory_skip, &mut files, &mut plan.refusals)?;
    for f in files {
        plan.bytes += std::fs::metadata(root.join(&f))?.len();
        // A WAL database whose main file has no header yet keeps all its
        // content in `-wal` (review L3): a `-wal` sibling makes it a
        // database, copied through SQLite with that content.
        let mut wal = root.join(&f).into_os_string();
        wal.push("-wal");
        if is_sqlite(&root.join(&f)) || Path::new(&wal).exists() {
            plan.databases.push(f);
        } else {
            plan.files.push(f);
        }
    }
    walk(root, &root.join(AUTH_DIR), &|_| false, &mut plan.auth, &mut plan.refusals)?;
    for f in &plan.auth {
        plan.bytes += std::fs::metadata(root.join(f))?.len();
    }
    Ok(plan)
}

// ── what is in flight ─────────────────────────────────────────────────────

/// A read-only connection (review M4): SQLite's read-only open plus
/// `query_only`, so no write and no checkpoint can come from it. Callers
/// check the gate before they open anything.
fn open_ro(db: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", db.display()))?;
    c.busy_timeout(Duration::from_secs(5))?;
    c.execute_batch("PRAGMA query_only = 1")?;
    Ok(c)
}

/// `SELECT COUNT(*) …`; None when the table does not exist.
fn count(c: &Connection, sql: &str) -> Result<Option<i64>> {
    match c.query_row(sql, [], |r| r.get::<_, i64>(0)) {
        Ok(n) => Ok(Some(n)),
        // The variant depends on rusqlite's features (SqliteFailure, or
        // SqlInputError with modern_sqlite): match the message.
        Err(e) if { let m = e.to_string(); m.contains("no such table") || m.contains("no such column") } => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The work in flight under `root`: each is a reason to refuse the move.
pub fn in_flight(root: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let checks: &[(&str, &str, &str)] = &[
        (
            "memory/whatsapp.db",
            "SELECT COUNT(*) FROM outbound_queue WHERE status = 'in_flight'",
            "WhatsApp message(s) being sent (outbound_queue in_flight): a message sent but not yet marked would be sent again or lost",
        ),
        ("memory/whatsapp.db", "SELECT COUNT(*) FROM chat_turns WHERE status = 'running'", "WhatsApp chat turn(s) running: the reply would be lost"),
        ("memory/whatsapp.db", "SELECT COUNT(*) FROM session_inbox WHERE status = 'claimed'", "session inbox message(s) being typed"),
        ("memory/whatsapp.db", "SELECT COUNT(*) FROM jobs WHERE status = 'running'", "WhatsApp document job(s) running"),
        ("memory/tasks.db", "SELECT COUNT(*) FROM tasks WHERE status IN ('queued','running')", "task(s) queued or running (ADR-033)"),
        // Review L2: a result delivery cut by the stop would be sent again
        // by the target's sweep.
        (
            "memory/tasks.db",
            "SELECT COUNT(*) FROM tasks WHERE delivery_claimed_at IS NOT NULL AND delivered_at IS NULL",
            "task result delivery(ies) claimed and not finished: the target would deliver them again",
        ),
        (
            "memory/tasks.db",
            "SELECT COUNT(*) FROM task_outbox WHERE status = 'pending'",
            "task outbox message(s) being sent (task_outbox pending): a Discord result could arrive twice",
        ),
    ];
    for (db, sql, what) in checks {
        let path = root.join(db);
        if !path.exists() {
            continue;
        }
        let c = open_ro(&path)?;
        if let Some(n) = count(&c, sql)? {
            if n > 0 {
                out.push(format!("{n} {what}"));
            }
        }
    }
    let fresh = |p: &Path, max: Duration| -> bool {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < max)
    };
    if fresh(&root.join("memory/reminders-tick.lock"), Duration::from_secs(600)) {
        out.push("a reminders tick is running (memory/reminders-tick.lock): a reminder could fire twice".into());
    }
    if let Ok(entries) = std::fs::read_dir(root.join("memory/compaction")) {
        for e in entries.flatten() {
            if e.path().extension().is_some_and(|x| x == "lock") && fresh(&e.path(), Duration::from_secs(2700)) {
                out.push(format!("a session compaction is running (memory/compaction/{})", e.file_name().to_string_lossy()));
            }
        }
    }
    Ok(out)
}

/// Processes that write or hold files of `root`'s state.
pub fn busy(root: &Path) -> Result<Vec<String>> {
    let mut out: Vec<String> = restore_gate::live_writers(root)
        .into_iter()
        .filter(|w| w.pid != std::process::id() as i32)
        .map(|w| format!("writer {w}"))
        .collect();
    let mut dirs = vec![root.join("memory")];
    if root.join(AUTH_DIR).exists() {
        dirs.push(root.join(AUTH_DIR));
    }
    for h in holders::under(&dirs)? {
        // The registry and lock files are held by every writer; the writer
        // line above names it.
        let rel = holders::rel(&std::fs::canonicalize(root).unwrap_or(root.to_path_buf()), &h.path);
        if rel.starts_with("memory/writers") {
            continue;
        }
        out.push(format!("pid {} `{}` has {rel} open", h.pid, h.command));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn table_counts(db: &Path) -> Result<BTreeMap<String, i64>> {
    let c = open_ro(db)?;
    let mut names: Vec<String> = Vec::new();
    {
        let mut st = c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            names.push(r?);
        }
    }
    let mut out = BTreeMap::new();
    for n in names {
        let k: i64 = c.query_row(&format!("SELECT COUNT(*) FROM \"{}\"", n.replace('"', "\"\"")), [], |r| r.get(0))?;
        out.insert(n, k);
    }
    Ok(out)
}

fn quick_check(db: &Path) -> Result<()> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", db.display()))?;
    let r: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if r != "ok" {
        bail!("{} failed quick_check: {r}", db.display());
    }
    Ok(())
}

fn copy_private(from: &Path, to: &Path) -> Result<()> {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p).with_context(|| format!("creating {}", p.display()))?;
    }
    let mut src = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode_0600()
        .open(to)
        .with_context(|| format!("creating {}", to.display()))?;
    std::io::copy(&mut src, &mut dst)?;
    dst.sync_all()?;
    Ok(())
}

trait Mode0600 {
    fn mode_0600(&mut self) -> &mut Self;
}
impl Mode0600 for std::fs::OpenOptions {
    fn mode_0600(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.mode(0o600)
    }
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    let dir = path.parent().context("no parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode_0600().open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(v)?.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    sync_dir(dir)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveRecord {
    pub move_id: String,
    pub direction: String,
    pub at: String,
    pub other: String,
    pub entries: usize,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub parent: Option<String>,
    /// `out`: the target the operator named; `in`: the source host.
    #[serde(default)]
    pub peer: String,
    #[serde(default)]
    pub reopened_at: Option<String>,
    #[serde(default)]
    pub set_aside: Option<String>,
}


// ── move records and the move sequence (review H2) ─────────────────────────

/// Every move record of this machine: `moved-out/<id>/move.json` and
/// `moved-in/<id>.json`. An unreadable record is an error (fail closed: the
/// sequence checks need all of them).
pub fn records(root: &Path) -> Result<Vec<MoveRecord>> {
    let mut out = Vec::new();
    for (dir, nested) in [(MOVED_OUT, true), (MOVED_IN, false)] {
        let entries = match std::fs::read_dir(root.join(dir)) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("listing {dir}")),
        };
        for e in entries.flatten() {
            let p = if nested { e.path().join("move.json") } else { e.path() };
            if !nested && p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            if nested && !p.exists() {
                // An export that failed before its record was written left
                // nothing else behind (it removes its folder).
                continue;
            }
            let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
            out.push(serde_json::from_str::<MoveRecord>(&text).with_context(|| format!("parsing {}", p.display()))?);
        }
    }
    out.sort_by(|a, b| a.seq.cmp(&b.seq).then(a.at.cmp(&b.at)));
    Ok(out)
}

/// The sequence number and parent of the next export from `root`: one more
/// than every move this machine took part in, and the move that brought the
/// control plane here (its latest import), if any.
fn next_seq(root: &Path) -> Result<(u64, Option<String>)> {
    let recs = records(root)?;
    let max = recs.iter().map(|r| r.seq).max().unwrap_or(0);
    // The genesis record names no move a bundle could follow.
    let parent = recs.iter().filter(|r| r.direction == "in" && r.move_id != GENESIS).max_by_key(|r| r.seq).map(|r| r.move_id.clone());
    Ok((max + 1, parent))
}

/// Whether this machine holds the control plane, as every script reads it
/// (`nucleus deploy move live`, review N-M1–N-M3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveState {
    /// Its latest move record is an import, or an export that was reopened
    /// (a reopen restores the state before the export), and nothing fences it.
    Live(String),
    /// Fenced by a move, retired, or no move recorded here (a target before
    /// its import; a control plane that never moved says so once with
    /// `nucleus deploy move init --first-control-plane`).
    Standby(String),
    /// Cannot be decided now (a restore or move holds the gate, a marker
    /// cannot be read): the scripts change nothing.
    Unknown(String),
}

pub fn live_state(root: &Path) -> LiveState {
    let root = match canonical_root(root) {
        Ok(r) => r,
        Err(e) => return LiveState::Unknown(format!("{e:#}")),
    };
    if let Some(g) = restore_gate::gate_file(&root) {
        return LiveState::Unknown(format!("the restore gate is closed by {} ({}); ask again when it ends", g.txn, g.reason));
    }
    if let Some(f) = restore_gate::fence(&root) {
        return match f.direction.as_str() {
            "out" => LiveState::Standby(format!("fenced: the control plane moved out to {} (move {})", f.peer, f.move_id)),
            "in" => LiveState::Standby(format!("fenced: the import of move {} did not finish", f.move_id)),
            _ => LiveState::Unknown(f.reason),
        };
    }
    if let Some(e) = restore_gate::elsewhere(&root) {
        if e.move_id == "unknown" {
            return LiveState::Unknown(e.peer);
        }
        return LiveState::Standby(format!("retired: the control plane runs on {} (move {})", e.peer, e.move_id));
    }
    let recs = match records(&root) {
        Ok(r) => r,
        Err(e) => return LiveState::Unknown(format!("the move records cannot be read: {e:#}")),
    };
    match recs.last() {
        None => LiveState::Standby(
            "no move recorded here (a target before its import; on the machine that runs the control plane and never moved it: `nucleus deploy move init --first-control-plane`)".into(),
        ),
        Some(r) if r.direction == "in" && r.move_id == GENESIS => LiveState::Live("the first control plane (genesis record)".into()),
        Some(r) if r.direction == "in" => LiveState::Live(format!("imported move {}", r.move_id)),
        Some(r) if r.direction == "out" && r.reopened_at.is_some() => {
            LiveState::Live(format!("the export of move {} was reopened here", r.move_id))
        }
        Some(r) => LiveState::Standby(format!("the control plane moved out (move {})", r.move_id)),
    }
}

/// [`live_state`] is [`LiveState::Live`].
pub fn live(root: &Path) -> Result<bool> {
    Ok(matches!(live_state(root), LiveState::Live(_)))
}

/// What `init --first-control-plane` would write, or why it is refused
/// (review M-A). Only on a machine with no move record, no fence, no gate and
/// no retired marker, which holds control-plane state (the WhatsApp database
/// or login state): the machine that runs the control plane today.
pub fn init_refusals(root: &Path) -> Result<Vec<String>> {
    let root = canonical_root(root)?;
    let mut r = gate_refusals(&root);
    if restore_gate::elsewhere(&root).is_some() {
        r.push(format!("this machine is retired ({}); the control plane runs elsewhere", restore_gate::ELSEWHERE_PATH));
    }
    match records(&root) {
        Ok(recs) if recs.is_empty() => {}
        Ok(recs) => r.push(format!(
            "this machine already has move records ({}); the genesis record is only for a control plane that never moved",
            recs.iter().map(|m| format!("{} {}", m.move_id, m.direction)).collect::<Vec<_>>().join(", ")
        )),
        Err(e) => r.push(format!("the move records cannot be read: {e:#}")),
    }
    if !root.join("memory/whatsapp.db").exists() && !auth_present(&root) {
        r.push(format!(
            "this machine has neither memory/whatsapp.db nor a login state in {AUTH_DIR}: it does not run the control plane"
        ));
    }
    Ok(r)
}

/// Record that this machine runs the control plane without a move (the
/// first install ever): `memory/moved-in/genesis.json`. The operator runs it
/// once, on the one machine that runs the control plane today.
pub fn init_first_control_plane(root: &Path) -> Result<PathBuf> {
    let root = canonical_root(root)?;
    let refusals = init_refusals(&root)?;
    if !refusals.is_empty() {
        bail!("init refused:\n{}", refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"));
    }
    let dir = root.join(MOVED_IN);
    std::fs::create_dir_all(&dir)?;
    let p = dir.join(format!("{GENESIS}.json"));
    let rec = MoveRecord {
        move_id: GENESIS.into(),
        direction: "in".into(),
        at: now(),
        other: "the first control plane (no move)".into(),
        entries: 0,
        seq: 0,
        parent: None,
        peer: hostname(),
        reopened_at: None,
        set_aside: None,
    };
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode_0600()
        .open(&p)
        .with_context(|| format!("creating {}", p.display()))?;
    f.write_all(serde_json::to_string_pretty(&rec)?.as_bytes())?;
    f.sync_all()?;
    sync_dir(&dir)?;
    Ok(p)
}

// ── what a move must wait for ──────────────────────────────────────────────

/// The gate and the fence, before anything opens a database (review M4).
fn gate_refusals(root: &Path) -> Vec<String> {
    let mut r = Vec::new();
    if let Some(f) = restore_gate::fence(root) {
        r.push(match f.direction.as_str() {
            "out" => format!(
                "the control plane already moved out of this machine (move {}, since {}); nothing to export",
                f.move_id, f.since
            ),
            "in" => format!("an import of move {} did not finish here (since {}); run the same import again", f.move_id, f.since),
            _ => format!("this machine is fenced ({})", f.reason),
        });
    }
    if let Some(g) = restore_gate::gate_file(root) {
        r.push(format!("the restore gate is closed ({}: {}); wait for the restore or move to end", g.txn, g.reason));
    }
    r
}

/// An open ADR-043 check window or an unfinished install or rollback of
/// `root`: its rollback would restore snapshots taken before the move
/// (review H1). An unreadable file counts as open.
pub fn generations_busy(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![root.join("generations")];
    match std::fs::read_to_string(root.join("memory/generations-location")) {
        Ok(t) if !t.trim().is_empty() => dirs.insert(0, PathBuf::from(t.trim())),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => out.push(format!("memory/generations-location cannot be read ({e}); an update window may be open")),
    }
    dirs.dedup();
    for d in dirs {
        let txn = d.join("txn.json");
        if txn.exists() {
            out.push(format!(
                "an update install or rollback is not finished ({}); let `nucleus generations` complete it first",
                txn.display()
            ));
        }
        match std::fs::read_to_string(d.join("window.json")) {
            Ok(text) => {
                let status = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(str::to_string));
                match status.as_deref() {
                    Some("open") | None => out.push(format!(
                        "an update check window is open ({}): its rollback would restore snapshots taken before the move; \
                         accept or end it (`nucleus generations status`) first",
                        d.join("window.json").display()
                    )),
                    Some(_) => {}
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => out.push(format!("{} cannot be read ({e})", d.join("window.json").display())),
        }
    }
    out
}

// ── export ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub dry_run: bool,
    /// How long to wait for the writers lock once the gate is closed.
    pub writer_timeout: Duration,
    /// The machine the bundle is for, as the operator names it (review M2:
    /// `reopen` asks for the same name).
    pub target: String,
    /// Tests only: called at named points (`after_copy`, `after_auth_move`)
    /// with the workspace root; an error fails the export there.
    pub hook: Option<fn(&str, &Path) -> Result<()>>,
}

#[derive(Debug)]
pub enum ExportOutcome {
    DryRun(Plan),
    Done { manifest: BundleManifest, bundle: PathBuf },
}

fn canonical_root(root: &Path) -> Result<PathBuf> {
    let r = std::fs::canonicalize(root).with_context(|| format!("workspace root {}", root.display()))?;
    if !r.join("memory").is_dir() {
        bail!("{} has no memory/ directory; is it a Nucleus workspace?", r.display());
    }
    Ok(r)
}

/// The refusals that hold for an export of `root` now. While the gate or
/// the fence is closed nothing else is checked, so no database is opened
/// during a restore (review M4).
pub fn export_refusals(root: &Path, plan: &Plan) -> Result<Vec<String>> {
    let r = gate_refusals(root);
    if !r.is_empty() {
        return Ok(r);
    }
    let mut r = Vec::new();
    // Review M-A: only the live control plane exports, and never an empty
    // bundle (a retired node's or a standby machine's export would replace
    // the control plane's state on an import with --set-aside-existing).
    match live_state(root) {
        LiveState::Live(_) => {}
        LiveState::Standby(w) | LiveState::Unknown(w) => {
            r.push(format!("this machine does not hold the control plane ({w}); only the live control plane exports"))
        }
    }
    if plan.databases.is_empty() && plan.auth.is_empty() {
        r.push(format!("there is no database under memory/ and no login state in {AUTH_DIR}: nothing of a control plane to move"));
    }
    r.extend(generations_busy(root));
    r.extend(plan.refusals.iter().cloned());
    r.extend(in_flight(root)?);
    r.extend(busy(root)?.into_iter().map(|b| format!("{b}; stop the control plane's jobs first (`nucleus deploy move export --stop`)")));
    Ok(r)
}

/// What an export changes on this machine, for the dry run (ADR-041: every
/// move, delete and overwrite is listed before it is made).
pub fn export_changes(root: &Path, bundle: &Path) -> Vec<String> {
    vec![
        format!("create {} (0700) with a copy of every database, file and the login state", bundle.display()),
        format!("write {} (the fence: every Nucleus command but `deploy move` refuses here)", restore_gate::FENCE_PATH),
        format!("move {AUTH_DIR} to {MOVED_OUT}/<id>/whatsapp-auth (the WhatsApp login leaves this machine's workspace)"),
        format!("write {MOVED_OUT}/<id>/manifest.json and move.json"),
        format!(
            "on a failure: delete {} and {MOVED_OUT}/<id> again, move the login state back, remove the fence",
            bundle.display()
        ),
        format!("nothing under {} is deleted or overwritten", root.join("memory").display()),
    ]
}

pub fn export(root: &Path, bundle: &Path, opts: &ExportOptions) -> Result<ExportOutcome> {
    let root = canonical_root(root)?;
    let mut plan = scan(&root)?;
    plan.refusals = export_refusals(&root, &plan)?;
    if opts.target.trim().is_empty() {
        plan.refusals.push("name the machine the bundle is for (--target <host>)".into());
    }
    if bundle.exists() {
        plan.refusals.push(format!("{} already exists; give a new bundle directory", bundle.display()));
    }
    let parent = bundle.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    match std::fs::canonicalize(parent) {
        Ok(p) if p.starts_with(&root) => plan.refusals.push("the bundle must not be inside the workspace".into()),
        Ok(_) => {}
        Err(_) => plan.refusals.push(format!("{} does not exist", parent.display())),
    }
    if opts.dry_run {
        return Ok(ExportOutcome::DryRun(plan));
    }
    if !plan.refusals.is_empty() {
        bail!("the move cannot run now:\n{}", plan.refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"));
    }

    let (seq, parent_move) = next_seq(&root)?;
    let id = new_id()?;
    let txn = format!("{GATE_OUT}{id}");
    let gate = Gate {
        txn: txn.clone(),
        since: now(),
        reason: format!("the control plane is moving out of this machine (ADR-047 move {id})"),
    };
    // Refused while another transaction holds the gate (review H1: no
    // take-over); an undo opens only this move's own gate.
    if let Err(e) = restore_gate::acquire_exclusive_for_move(&root, &gate, opts.writer_timeout) {
        let _ = restore_gate::open_if_own(&root, &txn);
        restore_gate::release_exclusive(&root);
        return Err(e.context("taking the writers lock"));
    }
    let undo_copy = |root: &Path, e: anyhow::Error| -> anyhow::Error {
        let _ = std::fs::remove_dir_all(bundle);
        let _ = restore_gate::open_if_own(root, &txn);
        restore_gate::release_exclusive(root);
        e.context("the export failed; nothing changed on this machine")
    };
    // Checked again under the lock: a window opened meanwhile.
    let late = generations_busy(&root);
    if !late.is_empty() {
        return Err(undo_copy(&root, anyhow::anyhow!("{}", late.join("; "))));
    }
    let token = match random_hex(32) {
        Ok(t) => t,
        Err(e) => return Err(undo_copy(&root, e)),
    };
    let meta = Meta { id: id.clone(), seq, parent: parent_move, target: opts.target.trim().to_string(), token };
    let manifest = match copy_out(&root, bundle, &meta, opts.hook) {
        Ok(m) => m,
        Err(e) => return Err(undo_copy(&root, e)),
    };
    match fence_out(&root, bundle, &manifest, &meta.token, opts.hook) {
        Ok(()) => {}
        Err(FenceError::Undone(e)) => return Err(undo_copy(&root, e)),
        Err(FenceError::Stuck(e)) => {
            // The login state could not be put back: the gate stays closed
            // (nothing runs here) and the operator decides.
            restore_gate::release_exclusive(&root);
            // Review L-3: `reopen` refuses while the gate is closed; `abort`
            // removes only the gate (the fence stays) and then `reopen` runs.
            return Err(e.context(format!(
                "the export failed half-way and could not be undone; the gate stays closed and this machine is fenced. \
                 See {MOVED_OUT}/{id}; after 2 minutes run `nucleus deploy move abort --txn {txn}` (it puts the login state \
                 aside if it is still here and removes only the gate), then `nucleus deploy move reopen --move-id {id} --target-checked {}`",
                meta.target
            )));
        }
    }
    let opened = restore_gate::open(&root, &txn);
    restore_gate::release_exclusive(&root);
    opened.context("the export finished and this machine is fenced, but its transient gate could not be removed")?;
    Ok(ExportOutcome::Done { manifest, bundle: bundle.to_path_buf() })
}

struct Meta {
    id: String,
    seq: u64,
    parent: Option<String>,
    target: String,
    /// The hand-over token: only its hash goes into the bundle.
    token: String,
}

/// `PRAGMA data_version` of a connection held across the copy: it changes
/// when another connection commits (review M1: a writer outside the
/// writers lock that lands a row after the snapshot fails the export).
fn data_version(c: &Connection) -> Result<i64> {
    Ok(c.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

type Hook = Option<fn(&str, &Path) -> Result<()>>;

fn copy_out(root: &Path, bundle: &Path, meta: &Meta, hook: Hook) -> Result<BundleManifest> {
    // Whatever started between the check and the gate.
    let late: Vec<String> = in_flight(root)?.into_iter().chain(busy(root)?).collect();
    if !late.is_empty() {
        bail!("work started while the gate closed: {}", late.join("; "));
    }
    let plan = scan(root)?;
    if !plan.refusals.is_empty() {
        bail!("{}", plan.refusals.join("; "));
    }
    // One connection per source database, held until the end: a commit by
    // any other connection after this point changes its data_version.
    let mut watch = Vec::new();
    for db in &plan.databases {
        let c = open_ro(&root.join(db))?;
        let v = data_version(&c)?;
        watch.push((db.clone(), c, v));
    }
    std::fs::create_dir(bundle).with_context(|| format!("creating {}", bundle.display()))?;
    std::fs::set_permissions(bundle, std::fs::Permissions::from_mode(0o700))?;
    let data = bundle.join(DATA_DIR);
    let mut entries = Vec::new();
    for db in &plan.databases {
        let src = root.join(db);
        let dst = data.join(db);
        backup::sqlite::snapshot(&src, &dst).with_context(|| format!("copying {}", db.display()))?;
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600))?;
        let before = table_counts(&src)?;
        let tables = table_counts(&dst)?;
        if before != tables {
            bail!("the copy of {} has other row counts than the database", db.display());
        }
        let (bytes, sha256) = sha256_file(&dst)?;
        entries.push(Entry { path: rel_str(db), kind: Kind::Database, bytes, sha256, tables });
    }
    for (kind, list) in [(Kind::File, &plan.files), (Kind::Auth, &plan.auth)] {
        for f in list {
            let dst = data.join(f);
            copy_private(&root.join(f), &dst)?;
            let (bytes, sha256) = sha256_file(&dst)?;
            let (_, src_sha) = sha256_file(&root.join(f))?;
            if src_sha != sha256 {
                bail!("{} changed while it was copied", f.display());
            }
            entries.push(Entry { path: rel_str(f), kind, bytes, sha256, tables: BTreeMap::new() });
        }
    }
    if let Some(h) = hook {
        h("after_copy", root)?;
    }
    let late: Vec<String> = busy(root)?;
    if !late.is_empty() {
        bail!("a process opened the state while it was copied: {}", late.join("; "));
    }
    // After the last look for open files: nothing committed and no file
    // changed since its copy, and nothing new appeared.
    for (db, c, v) in &watch {
        if data_version(c)? != *v {
            bail!("{} was written while it was copied (a writer outside the writers lock)", db.display());
        }
    }
    for e in entries.iter().filter(|e| e.kind != Kind::Database) {
        let p = root.join(&e.path);
        let same = sha256_file(&p).is_ok_and(|(b, h)| b == e.bytes && h == e.sha256);
        if !same {
            bail!("{} changed after it was copied", e.path);
        }
    }
    let again = scan(root)?;
    if again.databases != plan.databases || again.files != plan.files || again.auth != plan.auth {
        bail!("files appeared or disappeared under memory/ or the login state while they were copied");
    }
    drop(watch);
    let manifest = BundleManifest {
        format: FORMAT,
        move_id: meta.id.clone(),
        seq: meta.seq,
        parent: meta.parent.clone(),
        created_at: now(),
        source_host: hostname(),
        target: meta.target.clone(),
        source_root: root.display().to_string(),
        hand_over_sha256: sha256_hex(&meta.token),
        entries,
    };
    verify_bundle(bundle, &manifest)?;
    write_json(&bundle.join(MANIFEST_FILE), &manifest)?;
    Ok(manifest)
}

enum FenceError {
    /// Nothing of the fence is left; the export can be undone.
    Undone(anyhow::Error),
    /// The login state could not be moved back.
    Stuck(anyhow::Error),
}

/// Fence the source (review M3): the records first, then the fence, then
/// the login state leaves the workspace. Any failure is undone in reverse
/// order before the gate opens.
fn fence_out(root: &Path, bundle: &Path, m: &BundleManifest, token: &str, hook: Hook) -> std::result::Result<(), FenceError> {
    let aside = root.join(MOVED_OUT).join(&m.move_id);
    let auth = root.join(AUTH_DIR);
    let auth_aside = aside.join("whatsapp-auth");
    let records = || -> Result<()> {
        std::fs::create_dir_all(root.join(MOVED_OUT))?;
        std::fs::create_dir(&aside).with_context(|| format!("creating {}", aside.display()))?;
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o700))?;
        {
            // Review L-1: outside the workspace, 0600 in a 0700 folder.
            let tp = token_path(&m.move_id)?;
            let td = tp.parent().context("no token folder")?;
            std::fs::create_dir_all(td).with_context(|| format!("creating {}", td.display()))?;
            std::fs::set_permissions(td, std::fs::Permissions::from_mode(0o700))?;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode_0600()
                .open(&tp)
                .with_context(|| format!("creating {}", tp.display()))?;
            f.write_all(token.as_bytes())?;
            f.sync_all()?;
            sync_dir(td)?;
        }
        write_json(&aside.join(MANIFEST_FILE), m)?;
        write_json(
            &aside.join("move.json"),
            &MoveRecord {
                move_id: m.move_id.clone(),
                direction: "out".into(),
                at: now(),
                other: bundle.display().to_string(),
                entries: m.entries.len(),
                seq: m.seq,
                parent: m.parent.clone(),
                peer: m.target.clone(),
                reopened_at: None,
                set_aside: None,
            },
        )?;
        restore_gate::set_fence(
            root,
            &Fence {
                move_id: m.move_id.clone(),
                direction: "out".into(),
                seq: m.seq,
                peer: m.target.clone(),
                since: now(),
                reason: format!(
                    "the control plane moved out of this machine to {} (ADR-047 move {}); `nucleus deploy move reopen` or the reverse import undoes it",
                    m.target, m.move_id
                ),
            },
        )?;
        Ok(())
    };
    let undo_records = || {
        let _ = restore_gate::clear_fence(root, &m.move_id);
        let _ = std::fs::remove_dir_all(&aside);
        let _ = delete_token(&m.move_id);
    };
    if let Err(e) = records() {
        undo_records();
        return Err(FenceError::Undone(e));
    }
    if auth.exists() {
        if let Err(e) = std::fs::rename(&auth, &auth_aside).context("moving the WhatsApp login state aside") {
            undo_records();
            return Err(FenceError::Undone(e));
        }
        let after = || -> Result<()> {
            if let Some(h) = hook {
                h("after_auth_move", root)?;
            }
            sync_dir(&aside)?;
            sync_dir(auth.parent().unwrap_or(root))
        };
        if let Err(e) = after() {
            return match std::fs::rename(&auth_aside, &auth) {
                Ok(()) => {
                    undo_records();
                    Err(FenceError::Undone(e))
                }
                Err(back) => Err(FenceError::Stuck(e.context(format!("moving the login state back failed too: {back}")))),
            };
        }
    }
    Ok(())
}

/// Check every file of a bundle against its manifest.
pub fn verify_bundle(bundle: &Path, m: &BundleManifest) -> Result<()> {
    if m.format != FORMAT {
        bail!("bundle format {} is not {FORMAT}; export it again with this version", m.format);
    }
    if m.hand_over_sha256.len() != 64 {
        bail!("the bundle carries no hand-over hash; export it again with this version");
    }
    let mut seen = std::collections::BTreeSet::new();
    for e in &m.entries {
        if !valid_bundle_path(&e.path, e.kind) {
            bail!("the bundle names a path outside the moved state: {}", e.path);
        }
        if !seen.insert(e.path.clone()) {
            bail!("the bundle names {} twice", e.path);
        }
        let p = bundle.join(DATA_DIR).join(&e.path);
        let meta = std::fs::symlink_metadata(&p).with_context(|| format!("the bundle has no {}", e.path))?;
        if !meta.file_type().is_file() {
            bail!("{} in the bundle is not a regular file", e.path);
        }
        let (bytes, sha) = sha256_file(&p)?;
        if bytes != e.bytes || sha != e.sha256 {
            bail!("{} in the bundle does not match its manifest (changed or damaged)", e.path);
        }
        if e.kind == Kind::Database {
            quick_check(&p)?;
            if table_counts(&p)? != e.tables {
                bail!("{} in the bundle has other row counts than its manifest", e.path);
            }
        }
    }
    Ok(())
}

pub fn read_manifest(bundle: &Path) -> Result<BundleManifest> {
    let p = bundle.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&p).with_context(|| format!("reading {} (an export that did not finish has none)", p.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display()))
}

// ── import ─────────────────────────────────────────────────────────────────

/// The operator's two hand-over steps on the source, as the import asks for
/// them (review M-C): the CLI asks on the terminal, tests call the source's
/// functions directly.
pub trait HandOver {
    /// The token `nucleus deploy move hand-over` showed on the source.
    fn token(&self, m: &BundleManifest) -> Result<String>;
    /// Show `proof` (the import's checks passed); return the confirmation
    /// `nucleus deploy move confirm --proof <proof>` printed on the source.
    fn confirm(&self, m: &BundleManifest, proof: &str) -> Result<String>;
}

pub struct ImportOptions {
    pub dry_run: bool,
    /// Move the target's own databases and login state aside instead of
    /// refusing (a homelab that ran tests before the move).
    pub set_aside_existing: bool,
    pub writer_timeout: Duration,
    /// The move id the operator confirms (printed by the dry run); the
    /// import itself refuses without it (review H2).
    pub move_id: Option<String>,
    /// The source's hand-over (review N-H1, M-C): the token, and the
    /// confirmation once the checks passed. The import refuses without it,
    /// except when it resumes after its fence was set (review L-4).
    pub hand_over: Option<Box<dyn HandOver>>,
    /// Tests only: called at `before_lock` (after the checks and the
    /// hand-over, before the writers lock) and at `after_fence` (the fence
    /// is set, nothing installed yet) with the workspace root.
    pub hook: Option<fn(&str, &Path) -> Result<()>>,
}

#[derive(Debug)]
pub enum ImportOutcome {
    DryRun { manifest: BundleManifest, existing: Vec<String>, refusals: Vec<String>, changes: Vec<String> },
    Done { manifest: BundleManifest, set_aside: Option<PathBuf>, epoch: u64, notes: Vec<String> },
}

/// What on the target an import would replace: its SQLite databases under
/// `memory/`, every bundle path that exists, and a non-empty login state.
fn existing_state(root: &Path, m: &BundleManifest) -> Result<Vec<String>> {
    let plan = scan(root)?;
    let mut out: Vec<String> = plan.databases.iter().map(|d| rel_str(d)).collect();
    for e in &m.entries {
        if e.kind != Kind::Auth && root.join(&e.path).exists() && !out.contains(&e.path) {
            out.push(e.path.clone());
        }
    }
    if !plan.auth.is_empty() {
        out.push(AUTH_DIR.to_string());
    }
    out.sort();
    Ok(out)
}

/// Whether `m` is a bundle this machine may take now (review H2). Returns
/// (returning, resuming): a machine fenced by the move this bundle follows,
/// or an import of this same move that did not finish.
fn sequence_refusals(root: &Path, m: &BundleManifest, refusals: &mut Vec<String>) -> Result<(bool, bool)> {
    let id = &m.move_id;
    if m.seq == 0 {
        refusals.push("the bundle carries no move sequence number; export it again with this version".into());
        return Ok((false, false));
    }
    if let Some(g) = restore_gate::gate_file(root) {
        if g.txn != format!("{GATE_IN}{id}") {
            refusals.push(format!("the restore gate is closed ({}: {}); wait for it to end", g.txn, g.reason));
        }
    }
    let recs = records(root)?;
    let fence = restore_gate::fence(root);
    let resuming = fence.as_ref().is_some_and(|f| f.direction == "in" && &f.move_id == id);
    if resuming {
        return Ok((false, true));
    }
    if recs.iter().any(|r| r.direction == "in" && &r.move_id == id) || root.join(MOVED_IN).join(format!("{id}.json")).exists() {
        refusals.push(format!("move {id} was already imported here; a bundle is imported once"));
    }
    let returning = match &fence {
        None => {
            let max = recs.iter().map(|r| r.seq).max().unwrap_or(0);
            if m.seq <= max {
                refusals.push(format!(
                    "the bundle (move {id}, sequence {}) is older than a move this machine took part in (sequence {max}); \
                     only the newest move's bundle is imported",
                    m.seq
                ));
            }
            if let Some(last) = recs.last().filter(|r| r.direction == "out" && r.reopened_at.is_none()) {
                if m.parent.as_deref() != Some(last.move_id.as_str()) {
                    refusals.push(format!(
                        "this machine's last move was the export of move {}; it takes only the bundle of the move that follows it \
                         (this bundle follows {})",
                        last.move_id,
                        m.parent.as_deref().unwrap_or("no move")
                    ));
                }
            }
            false
        }
        Some(f) if f.direction == "out" => {
            if &f.move_id == id {
                refusals.push("this machine exported this bundle; import it on the target (or `reopen` here)".into());
            } else if m.parent.as_deref() != Some(f.move_id.as_str()) || m.seq <= f.seq {
                refusals.push(format!(
                    "this machine is fenced by move {} (sequence {}); it takes only the bundle of the move that follows it, \
                     and this bundle (move {id}, sequence {}) follows {}",
                    f.move_id,
                    f.seq,
                    m.seq,
                    m.parent.as_deref().unwrap_or("no move")
                ));
            }
            true
        }
        Some(f) => {
            refusals.push(format!("this machine is fenced by {} ({}); finish that first", f.txn(), f.reason));
            false
        }
    };
    Ok((returning, false))
}

/// The source's binary, as the hand-over steps name it.
pub fn source_bin(m: &BundleManifest) -> String {
    let root = if m.source_root.is_empty() { "<workspace>".to_string() } else { m.source_root.clone() };
    format!("{root}/target/release/nucleus deploy move --root {root}")
}

/// The source's step 1: show the token (in a terminal there).
pub fn hand_over_step(m: &BundleManifest) -> String {
    format!("{} hand-over --move-id {}", source_bin(m), m.move_id)
}

/// The source's step 2: record `handed` for a proof, print the confirmation.
pub fn confirm_step(m: &BundleManifest, proof: &str) -> String {
    format!("{} confirm --move-id {} --proof {proof}", source_bin(m), m.move_id)
}

/// The import command, as the target's operator runs it.
pub fn import_command(m: &BundleManifest, bundle: &Path) -> String {
    format!("./target/release/nucleus deploy move import --from {} --move-id {}", bundle.display(), m.move_id)
}

fn pending_path(root: &Path, move_id: &str) -> PathBuf {
    root.join(MOVED_IN).join(format!("{move_id}.{PENDING_EXT}"))
}

fn manifest_file_sha(bundle: &Path) -> Result<String> {
    Ok(sha256_file(&bundle.join(MANIFEST_FILE))?.1)
}

/// The confirmed import of this bundle that set its fence here and stopped
/// (review L-4): its pending record names this manifest.
fn confirmed_before(root: &Path, bundle: &Path, move_id: &str) -> bool {
    match (std::fs::read_to_string(pending_path(root, move_id)), manifest_file_sha(bundle)) {
        (Ok(p), Ok(sha)) => p.trim() == sha,
        _ => false,
    }
}

/// The export this machine is fenced out by, whose stale login copy a
/// returning import deletes (review N-L7).
fn stale_export(root: &Path, m: &BundleManifest) -> Option<String> {
    restore_gate::fence(root).filter(|f| f.direction == "out" && f.move_id != m.move_id && f.move_id != "unknown").map(|f| f.move_id)
}

/// What an import changes, for the dry run (ADR-041).
fn import_changes(m: &BundleManifest, existing: &[String], stale: Option<&str>) -> Vec<String> {
    let mut c = Vec::new();
    if !existing.is_empty() {
        c.push(format!("move this machine's own {} to {MOVED_ASIDE}/<time>/ (nothing is deleted)", existing.join(", ")));
    }
    c.push(format!(
        "install {} file(s) from the bundle (databases, files under memory/, the login state in {AUTH_DIR})",
        m.entries.len()
    ));
    c.push("delete the -wal, -shm and -journal files of each database the bundle replaces (after the set-aside above)".into());
    c.push("start a new authorization epoch; write memory/moved-in/<id>.json; lift the fence".into());
    if let Some(x) = stale {
        c.push(format!(
            "DELETE {MOVED_OUT}/{x}/whatsapp-auth and ~/{TOKEN_DIR}/{x}.token (the stale login copy and token of the export that fenced this machine)"
        ));
    }
    c.push(format!("remove {} if present (this machine holds the control plane again)", restore_gate::ELSEWHERE_PATH));
    c
}

pub fn import(root: &Path, bundle: &Path, opts: &ImportOptions) -> Result<ImportOutcome> {
    let root = canonical_root(root)?;
    let manifest = read_manifest(bundle)?;
    verify_bundle(bundle, &manifest)?;
    let id = manifest.move_id.clone();
    let mut refusals = Vec::new();
    let (returning, resuming) = sequence_refusals(&root, &manifest, &mut refusals)?;
    // Review M-A: an import never replaces a live control plane, with or
    // without --set-aside-existing (the reverse move's target is fenced or
    // retired, so it reads standby).
    if let LiveState::Live(w) = live_state(&root) {
        refusals.push(format!(
            "this machine holds the control plane ({w}); an import never replaces a live control plane. \
             To move it away, export here; a bundle is imported only on a machine that does not run the control plane"
        ));
    }
    refusals.extend(generations_busy(&root));
    let existing = existing_state(&root, &manifest)?;
    if !existing.is_empty() && !returning && !resuming && !opts.set_aside_existing {
        refusals.push(format!(
            "this machine already has state the import would replace ({}); pass --set-aside-existing to move it to {MOVED_ASIDE}/",
            existing.join(", ")
        ));
    }
    refusals.extend(busy(&root)?.into_iter().map(|b| format!("{b}; stop the jobs here first")));
    let stale = stale_export(&root, &manifest);
    if opts.dry_run {
        let changes = import_changes(&manifest, &existing, stale.as_deref());
        return Ok(ImportOutcome::DryRun { manifest, existing, refusals, changes });
    }
    if opts.move_id.as_deref() != Some(id.as_str()) {
        refusals.push(format!(
            "confirm the bundle: pass --move-id {id} (move {id} from {}, created {}, sequence {}), as the dry run shows",
            manifest.source_host, manifest.created_at, manifest.seq
        ));
    }
    // Review M-C: every refusal comes before the hand-over, so a refused
    // import asks the source for nothing and records nothing there.
    if !refusals.is_empty() {
        bail!("the import cannot run now:\n{}", refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"));
    }
    // An import that set its fence after the source confirmed resumes
    // without a new hand-over (review L-4: the source may have retired).
    let confirmed = resuming && confirmed_before(&root, bundle, &id);
    if !confirmed {
        let Some(h) = opts.hand_over.as_ref() else {
            bail!(
                "the import needs the source's hand-over (the bundle alone is not enough): in a terminal on {}, run `{}`",
                manifest.source_host,
                hand_over_step(&manifest)
            );
        };
        let token = h.token(&manifest)?;
        if sha256_hex(token.trim()) != manifest.hand_over_sha256 {
            bail!("the hand-over token does not belong to move {id} (from another move, or garbled); nothing changed");
        }
        let ack = h.confirm(&manifest, &import_proof(&token, &id))?;
        if !same_code(&ack, &handed_ack(&token, &id)) {
            bail!(
                "the confirmation does not match: the source did not record the hand-over of move {id} (it refused, or the code was mistyped); \
                 nothing changed here. Run the import again"
            );
        }
    }

    if let Some(h) = opts.hook {
        h("before_lock", &root)?;
    }
    let txn = format!("{GATE_IN}{id}");
    let gate = Gate {
        txn: txn.clone(),
        since: now(),
        reason: format!("the control plane is moving in (ADR-047 move {id}); run the same import again if it was interrupted"),
    };
    if let Err(e) = restore_gate::acquire_exclusive_for_move(&root, &gate, opts.writer_timeout) {
        if !resuming {
            let _ = restore_gate::open_if_own(&root, &txn);
        }
        restore_gate::release_exclusive(&root);
        return Err(e.context("taking the writers lock"));
    }
    // From here on a failure leaves the machine fenced (`in`): it is half
    // installed, and the same import run again finishes it.
    let result = (|| {
        let late = generations_busy(&root);
        if !late.is_empty() {
            bail!("{}", late.join("; "));
        }
        // Review N-L2: the sequence checks again, under the lock (another
        // import may have finished meanwhile).
        let mut again = Vec::new();
        let state = sequence_refusals(&root, &manifest, &mut again)?;
        if let LiveState::Live(w) = live_state(&root) {
            again.push(format!("this machine holds the control plane now ({w})"));
        }
        if !again.is_empty() || state != (returning, resuming) {
            bail!("the move state of this machine changed while the import waited: {}", again.join("; "));
        }
        // The record that lets this import resume without a hand-over,
        // before the fence that makes it resume.
        let pending = pending_path(&root, &id);
        std::fs::create_dir_all(root.join(MOVED_IN))?;
        let tmp = pending.with_extension(format!("{PENDING_EXT}.tmp"));
        {
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode_0600().open(&tmp)?;
            f.write_all(manifest_file_sha(bundle)?.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &pending).with_context(|| format!("writing {}", pending.display()))?;
        sync_dir(&root.join(MOVED_IN))?;
        restore_gate::set_fence(
            &root,
            &Fence {
                move_id: id.clone(),
                direction: "in".into(),
                seq: manifest.seq,
                peer: manifest.source_host.clone(),
                since: now(),
                reason: format!("the control plane is moving in (ADR-047 move {id}); run the same import again if it was interrupted"),
            },
        )?;
        if let Some(h) = opts.hook {
            h("after_fence", &root)?;
        }
        install(&root, bundle, &manifest, &existing)
    })();
    let (set_aside, epoch, notes) = match result {
        Ok(r) => r,
        Err(e) => {
            restore_gate::release_exclusive(&root);
            if restore_gate::fence(&root).is_none_or(|f| f.move_id != id) {
                // Nothing was installed: the fence was not set.
                let _ = restore_gate::open_if_own(&root, &txn);
                return Err(e.context("the import did not start; nothing changed (run it again: the source's confirmation still holds)"));
            }
            return Err(e.context("the import did not finish; this machine stays fenced, run the same import again"));
        }
    };
    let mut notes = notes;
    if let Some(x) = &stale {
        let dir = root.join(MOVED_OUT).join(x);
        match std::fs::remove_dir_all(dir.join("whatsapp-auth")) {
            Ok(()) => notes.push(format!("deleted {MOVED_OUT}/{x}/whatsapp-auth (stale)")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => notes.push(format!("could not delete {}: {e}", dir.join("whatsapp-auth").display())),
        }
        match delete_token(x) {
            Ok(true) => notes.push(format!("deleted the hand-over token of move {x} (stale)")),
            Ok(false) => {}
            Err(e) => notes.push(format!("could not delete the hand-over token of move {x}: {e:#}")),
        }
    }
    let cleared = restore_gate::clear_elsewhere(&root)
        .and_then(|()| restore_gate::clear_fence(&root, &id))
        .and_then(|()| restore_gate::open(&root, &txn));
    restore_gate::release_exclusive(&root);
    cleared.context("the import installed everything, but lifting its fence failed; `nucleus deploy move abort --txn` names the next step")?;
    let _ = std::fs::remove_file(pending_path(&root, &id));
    Ok(ImportOutcome::Done { manifest, set_aside, epoch, notes })
}

fn set_aside(root: &Path, existing: &[String]) -> Result<Option<PathBuf>> {
    if existing.is_empty() {
        return Ok(None);
    }
    let dir = root.join(MOVED_ASIDE).join(chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string());
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    for rel in existing {
        let from = root.join(rel);
        let to = dir.join(rel);
        if let Some(p) = to.parent() {
            std::fs::create_dir_all(p)?;
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut f = from.as_os_str().to_owned();
            f.push(suffix);
            let mut t = to.as_os_str().to_owned();
            t.push(suffix);
            match std::fs::rename(&f, &t) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("moving {rel} aside")),
            }
        }
    }
    Ok(Some(dir))
}

/// The POSIX ACL of a file (Linux: the `system.posix_acl_access` extended
/// attribute), to carry it over to the file that replaces it (review M7:
/// the signer's read access to `tasks.db`).
#[cfg(target_os = "linux")]
fn read_acl(p: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let name = c"system.posix_acl_access";
    let mut buf = vec![0u8; 4096];
    // SAFETY: c and name are valid C strings; buf is writable for its length.
    let n = unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(buf)
}

#[cfg(target_os = "linux")]
fn write_acl(p: &Path, acl: &[u8]) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes())?;
    let name = c"system.posix_acl_access";
    // SAFETY: valid C strings and a readable buffer of acl.len() bytes.
    if unsafe { libc::setxattr(c.as_ptr(), name.as_ptr(), acl.as_ptr().cast(), acl.len(), 0) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("setting the ACL of {}", p.display()));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn read_acl(_p: &Path) -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_os = "linux"))]
fn write_acl(_p: &Path, _acl: &[u8]) -> Result<()> {
    Ok(())
}

/// Approval rules that no longer verify on this machine (review M5): each
/// carries a MAC under the source's approvals key and is never used here.
fn unverified_rules(db: &Path) -> Result<(usize, usize)> {
    use nucleus_core::approvals::store::{Rule, rule_valid};
    let c = open_ro(db)?;
    let mut st = match c.prepare(
        "SELECT id, agent, site, kind, created_at, created_via, from_request, revoked_at, automation, mac FROM rules WHERE revoked_at IS NULL",
    ) {
        Ok(st) => st,
        Err(_) => return Ok((0, 0)),
    };
    let rules: Vec<Rule> = st
        .query_map([], |r| {
            Ok(Rule {
                id: r.get(0)?,
                agent: r.get(1)?,
                site: r.get(2)?,
                kind: r.get(3)?,
                created_at: r.get(4)?,
                created_via: r.get(5)?,
                from_request: r.get(6)?,
                revoked_at: r.get(7)?,
                automation: r.get(8)?,
                mac: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let bad = rules.iter().filter(|r| !rule_valid(r).unwrap_or(false)).count();
    Ok((bad, rules.len()))
}

fn install(root: &Path, bundle: &Path, m: &BundleManifest, existing: &[String]) -> Result<(Option<PathBuf>, u64, Vec<String>)> {
    let mut notes = Vec::new();
    let acls: Vec<(String, Vec<u8>)> = m
        .entries
        .iter()
        .filter(|e| e.kind == Kind::Database)
        .filter_map(|e| read_acl(&root.join(&e.path)).map(|a| (e.path.clone(), a)))
        .collect();
    let aside = set_aside(root, existing)?;
    // Sidecars of a database the bundle replaces must not survive it.
    for e in m.entries.iter().filter(|e| e.kind == Kind::Database) {
        for s in ["-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(root.join(format!("{}{s}", e.path)));
        }
    }
    let auth = root.join(AUTH_DIR);
    if m.entries.iter().any(|e| e.kind == Kind::Auth) {
        std::fs::create_dir_all(&auth)?;
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o700))?;
    }
    for e in &m.entries {
        let from = bundle.join(DATA_DIR).join(&e.path);
        let to = root.join(&e.path);
        let dir = to.parent().context("no parent")?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".{}.move-in", to.file_name().unwrap_or_default().to_string_lossy()));
        let _ = std::fs::remove_file(&tmp);
        copy_private(&from, &tmp)?;
        std::fs::rename(&tmp, &to).with_context(|| format!("installing {}", e.path))?;
    }
    for (path, acl) in &acls {
        write_acl(&root.join(path), acl)?;
        notes.push(format!("{path}: the ACL of the file it replaced is kept (rerun tools/deploy/setup-signer-user.sh --apply for its -wal/-shm)"));
    }
    let mut dirs: Vec<PathBuf> = m.entries.iter().filter_map(|e| root.join(&e.path).parent().map(Path::to_path_buf)).collect();
    dirs.sort();
    dirs.dedup();
    for d in dirs {
        sync_dir(&d)?;
    }
    for e in &m.entries {
        let p = root.join(&e.path);
        let (bytes, sha) = sha256_file(&p)?;
        if bytes != e.bytes || sha != e.sha256 {
            bail!("{} differs from the bundle after the install", e.path);
        }
        if e.kind == Kind::Database {
            quick_check(&p)?;
        }
    }
    let approvals = root.join("memory/approvals.db");
    if approvals.exists() {
        match unverified_rules(&approvals) {
            Ok((0, _)) => {}
            Ok((bad, all)) => notes.push(format!(
                "{bad} of {all} saved approval rule(s) carry the source machine's MAC and are never used here; add them again (`nucleus approvals rules add`)"
            )),
            Err(e) => notes.push(format!("the saved approval rules could not be checked: {e:#}")),
        }
    }
    let epoch = nucleus_core::authz_epoch::bump(root, &format!("the control plane moved in (ADR-047 move {})", m.move_id))
        .context("starting a new authorization epoch")?;
    write_json(
        &root.join(MOVED_IN).join(format!("{}.json", m.move_id)),
        &MoveRecord {
            move_id: m.move_id.clone(),
            direction: "in".into(),
            at: now(),
            other: m.source_host.clone(),
            entries: m.entries.len(),
            seq: m.seq,
            parent: m.parent.clone(),
            peer: m.source_host.clone(),
            reopened_at: None,
            set_aside: aside.as_ref().map(|p| p.display().to_string()),
        },
    )?;
    Ok((aside, epoch, notes))
}

// ── reopen (rollback before the target ran) ────────────────────────────────

fn fenced_out_by(root: &Path, move_id: &str) -> Result<Fence> {
    if let Some(g) = restore_gate::gate_file(root) {
        bail!("the restore gate is closed by {} ({}); wait for it to end", g.txn, g.reason);
    }
    match restore_gate::fence(root) {
        Some(f) if f.direction == "out" && f.move_id == move_id => Ok(f),
        Some(f) => bail!("this machine is fenced by {}, not by the export of move {move_id}", f.txn()),
        None => bail!("this machine is not fenced by a move"),
    }
}

/// The source's one decision about an export (review N-H1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Decision {
    /// `handed` (the target's import confirmed it, review M-C) or
    /// `reopened`. (`reopened-after-hand-over` in records of an earlier
    /// version.)
    pub decision: String,
    pub at: String,
}

pub fn decision(root: &Path, move_id: &str) -> Result<Option<Decision>> {
    let p = root.join(MOVED_OUT).join(move_id).join(DECISION_FILE);
    match std::fs::read_to_string(&p) {
        Ok(t) => Ok(Some(serde_json::from_str(&t).with_context(|| format!("parsing {}", p.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Record `d` as the decision of `move_id` if there is none yet (`O_EXCL`:
/// of a concurrent hand-over and reopen, exactly one wins). Returns the
/// decision that holds afterwards.
fn decide_once(root: &Path, move_id: &str, d: &str) -> Result<Decision> {
    let dir = root.join(MOVED_OUT).join(move_id);
    let p = dir.join(DECISION_FILE);
    let want = Decision { decision: d.into(), at: now() };
    match std::fs::OpenOptions::new().write(true).create_new(true).mode_0600().open(&p) {
        Ok(mut f) => {
            f.write_all(serde_json::to_string_pretty(&want)?.as_bytes())?;
            f.sync_all()?;
            sync_dir(&dir)?;
            Ok(want)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            decision(root, move_id)?.with_context(|| format!("{} is empty", p.display()))
        }
        Err(e) => Err(e).with_context(|| format!("creating {}", p.display())),
    }
}

/// The checks both hand-over steps share: this machine is fenced out by the
/// export of `move_id`, its decision is not a reopen, the login state left
/// the workspace (review L-2), and the token is here.
fn hand_over_checks(root: &Path, move_id: &str) -> Result<String> {
    fenced_out_by(root, move_id)?;
    if let Some(d) = decision(root, move_id)? {
        if d.decision != "handed" {
            bail!("move {move_id} was {} here at {}; its bundle is never imported. Delete it", d.decision, d.at);
        }
    }
    if auth_present(root) {
        bail!(
            "{AUTH_DIR} is not empty here although move {move_id} fenced this machine (an export interrupted before the login left); \
             `nucleus deploy move abort --txn move-out-{move_id}` puts it aside, or `reopen` brings the move back"
        );
    }
    read_token(move_id)?.filter(|t| !t.is_empty()).with_context(|| {
        format!("move {move_id} has no hand-over token here (reopened, retired, or exported by an older version); it cannot be imported")
    })
}

/// Step 1 on the source (review N-H1, M-C): the token of `move_id`, for the
/// operator to give the target's import. Records nothing: the import asks
/// for it before its checks, and a refused import changes nothing here.
/// Refused unless this machine is still fenced out by that export and it was
/// not reopened. The CLI shows it only on the terminal, after the operator
/// typed a code shown there (review L-1).
pub fn hand_over_token(root: &Path, move_id: &str) -> Result<String> {
    let root = canonical_root(root)?;
    hand_over_checks(&root, move_id)
}

/// Step 2 on the source (review M-C): the target's import passed every
/// check and shows `proof`. Records the decision `handed` (once; from then
/// on `reopen` is refused and the rollback is the reverse move) and returns
/// the confirmation the import asks for. Again for the same move (an import
/// that stopped before its fence) it answers again; after a reopen it is
/// refused, whatever token the target holds.
pub fn confirm_hand_over(root: &Path, move_id: &str, proof: &str) -> Result<String> {
    let root = canonical_root(root)?;
    let token = hand_over_checks(&root, move_id)?;
    if !same_code(proof, &import_proof(&token, move_id)) {
        bail!("the proof does not belong to move {move_id} (mistyped, or from another move); nothing was recorded");
    }
    let d = decide_once(&root, move_id, "handed")?;
    if d.decision != "handed" {
        bail!("move {move_id} was {} here at {}; its bundle is never imported", d.decision, d.at);
    }
    Ok(handed_ack(&token, move_id))
}

/// What `reopen` changes, for its dry run.
pub fn reopen_changes(move_id: &str) -> Vec<String> {
    vec![
        format!("record the decision `reopened` in {MOVED_OUT}/{move_id}/{DECISION_FILE} (a later hand-over or confirm of this move is refused)"),
        format!("DELETE ~/{TOKEN_DIR}/{move_id}.token (the bundle of this move can never be imported)"),
        format!("move {MOVED_OUT}/{move_id}/whatsapp-auth back to {AUTH_DIR}"),
        format!("record the reopen in {MOVED_OUT}/{move_id}/move.json"),
        format!("remove {} (the fence)", restore_gate::FENCE_PATH),
    ]
}

/// Undo an export on the source: the login state comes back and the fence
/// is lifted. Only before the target's import confirmed the hand-over
/// (review N-H1, L-1): once `handed` is recorded the target may run the
/// control plane, and the only way back is the reverse move. The operator
/// names the target, which must be the one the export recorded.
pub fn reopen(root: &Path, move_id: &str, target_checked: &str, dry_run: bool) -> Result<Vec<String>> {
    let root = canonical_root(root)?;
    let f = fenced_out_by(&root, move_id)?;
    if target_checked.trim().is_empty() || target_checked.trim() != f.peer {
        bail!(
            "move {move_id} went to `{}`: run `nucleus deploy move status` there, and pass --target-checked {} only if it shows no import of move {move_id}",
            f.peer,
            f.peer
        );
    }
    let gens = generations_busy(&root);
    if !gens.is_empty() {
        bail!("{}", gens.join("; "));
    }
    let busy = busy(&root)?;
    if !busy.is_empty() {
        bail!("{}", busy.join("; "));
    }
    let handed = |at: &str| -> anyhow::Error {
        anyhow::anyhow!(
            "move {move_id} was handed over to {} at {at} (its import there confirmed it): this machine is not reopened. \
             The rollback is the reverse move (export there, import here)",
            f.peer
        )
    };
    if let Some(d) = decision(&root, move_id)?.filter(|d| d.decision == "handed") {
        return Err(handed(&d.at));
    }
    if dry_run {
        return Ok(reopen_changes(move_id));
    }
    let dir = root.join(MOVED_OUT).join(move_id);
    let d = decide_once(&root, move_id, "reopened")?;
    if d.decision == "handed" {
        return Err(handed(&d.at));
    }
    delete_token(move_id).context("deleting the hand-over token")?;
    let aside = dir.join("whatsapp-auth");
    let auth = root.join(AUTH_DIR);
    if aside.exists() {
        if auth_present(&root) {
            bail!("{AUTH_DIR} is not empty; the login state set aside by the move stays in {}", aside.display());
        }
        let _ = std::fs::remove_dir(&auth);
        if let Some(p) = auth.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::rename(&aside, &auth).context("bringing the WhatsApp login state back")?;
    }
    let rec_path = dir.join("move.json");
    let text = std::fs::read_to_string(&rec_path).with_context(|| format!("reading {}", rec_path.display()))?;
    let mut rec = serde_json::from_str::<MoveRecord>(&text).with_context(|| format!("parsing {}", rec_path.display()))?;
    rec.reopened_at = Some(now());
    write_json(&rec_path, &rec)?;
    restore_gate::clear_fence(&root, move_id)?;
    Ok(Vec::new())
}

// ── an interrupted move (review N-L1) ──────────────────────────────────────

/// How old a move's gate must be before `abort` takes it: past the export's
/// and import's wait for the writers lock (which they hold from then on).
pub const ABORT_MIN_AGE: Duration = Duration::from_secs(120);

/// Open the gate of a move whose process is gone (killed half-way). The
/// export or import that closed it holds the writers lock exclusively until
/// it ends, so `abort` takes that lock first: refused while the move runs.
/// - `move-out-<id>` with this move's fence: the export fenced the machine;
///   only its transient gate is left. Without the fence: the export never
///   fenced, so its records (and token) are removed and nothing else changed.
/// - `move-in-<id>` with this move's `in` fence: refused (run the same
///   import again); without it: nothing or everything was installed, and
///   only the gate is left.
pub fn abort(root: &Path, txn: &str, dry_run: bool, lock_timeout: Duration) -> Result<Vec<String>> {
    let root = canonical_root(root)?;
    let g = restore_gate::gate_file(&root).context("the restore gate is open; nothing to abort")?;
    if g.txn != txn {
        bail!("the restore gate is held by {}, not by {txn}", g.txn);
    }
    let (out, id) = if let Some(id) = txn.strip_prefix(GATE_OUT) {
        (true, id.to_string())
    } else if let Some(id) = txn.strip_prefix(GATE_IN) {
        (false, id.to_string())
    } else {
        bail!("{txn} is not a move's gate; a restore's gate is handled by `nucleus generations`");
    };
    let age = chrono::DateTime::parse_from_rfc3339(&g.since)
        .map(|t| chrono::Utc::now().signed_duration_since(t).to_std().unwrap_or_default())
        .map_err(|e| anyhow::anyhow!("the gate's time `{}` cannot be read ({e})", g.since))?;
    if age < ABORT_MIN_AGE {
        bail!("the gate of {txn} closed {}s ago; a move may still be waiting for the writers lock. Try again in {}s", age.as_secs(), ABORT_MIN_AGE.as_secs());
    }
    let fence = restore_gate::fence(&root);
    let dir = root.join(MOVED_OUT).join(&id);
    let mut changes = Vec::new();
    let auth_aside = dir.join("whatsapp-auth");
    // Review L-2: an export interrupted after its fence and before the login
    // left the workspace: abort finishes that step.
    let finish_auth = out && fence.as_ref().is_some_and(|f| f.direction == "out" && f.move_id == id) && auth_present(&root);
    if out {
        if fence.as_ref().is_some_and(|f| f.direction == "out" && f.move_id == id) {
            if finish_auth {
                if auth_aside.exists() {
                    bail!(
                        "both {AUTH_DIR} and {} exist; decide which login state is current by hand, then run this again",
                        auth_aside.display()
                    );
                }
                changes.push(format!(
                    "move {AUTH_DIR} to {MOVED_OUT}/{id}/whatsapp-auth (the export stopped before the login left the workspace)"
                ));
            }
            changes.push(format!("the export of move {id} fenced this machine; only its gate is left"));
        } else {
            if fence.is_some() {
                bail!("this machine is fenced by another move; {txn} is not aborted here");
            }
            if dir.join("whatsapp-auth").exists() {
                bail!("{} exists without the fence; move it back to {AUTH_DIR} by hand, then run this again", dir.join("whatsapp-auth").display());
            }
            if dir.exists() {
                let bundle = std::fs::read_to_string(dir.join("move.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<MoveRecord>(&t).ok())
                    .map(|r| r.other);
                changes.push(format!("DELETE {MOVED_OUT}/{id} and ~/{TOKEN_DIR}/{id}.token (the records and token of an export that never fenced)"));
                if let Some(b) = bundle {
                    changes.push(format!("then delete the bundle at {b} yourself (it can never be imported: its token is gone)"));
                }
            } else {
                changes.push(format!("the export of move {id} stopped before it fenced; nothing of it is left here but its gate"));
            }
        }
    } else if fence.as_ref().is_some_and(|f| f.direction == "in" && f.move_id == id) {
        bail!("the import of move {id} did not finish: run the same import again");
    } else {
        changes.push(format!("the import of move {id} left only its gate ({})", if root.join(MOVED_IN).join(format!("{id}.json")).exists() { "it is recorded as imported" } else { "nothing was installed" }));
    }
    changes.push(format!("remove {} ({txn})", restore_gate::GATE_PATH));
    if dry_run {
        return Ok(changes);
    }
    let gate = Gate { txn: txn.to_string(), since: g.since.clone(), reason: g.reason.clone() };
    if let Err(e) = restore_gate::acquire_exclusive_for_move(&root, &gate, lock_timeout) {
        restore_gate::release_exclusive(&root);
        return Err(e.context("the writers lock is held: a move or a writer still runs; nothing changed"));
    }
    let r = (|| -> Result<()> {
        if finish_auth {
            std::fs::rename(root.join(AUTH_DIR), &auth_aside).context("moving the WhatsApp login state aside")?;
            sync_dir(&dir)?;
            sync_dir(root.join(AUTH_DIR).parent().unwrap_or(&root))?;
        }
        if out && !fence.as_ref().is_some_and(|f| f.move_id == id) {
            if dir.exists() {
                std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
            }
            delete_token(&id)?;
        }
        restore_gate::open(&root, txn)
    })();
    restore_gate::release_exclusive(&root);
    r?;
    Ok(changes)
}

// ── retire (the source becomes a node) ─────────────────────────────────────

/// What `retire` must know about this machine (review H3).
#[derive(Debug, Clone, Default)]
pub struct RetireChecks {
    /// `NUCLEUS_MACHINE_ROLE` of this machine.
    pub role: Option<String>,
    /// Control jobs whose plist or unit is installed, or which are loaded.
    pub installed_control_jobs: Vec<String>,
}

/// What `retire` changes, for its dry run.
pub fn retire_changes(root: &Path, move_id: &str) -> Result<Vec<String>> {
    let dir = root.join(MOVED_OUT).join(move_id);
    let manifest: BundleManifest = serde_json::from_str(
        &std::fs::read_to_string(dir.join(MANIFEST_FILE)).with_context(|| format!("reading {}", dir.join(MANIFEST_FILE).display()))?,
    )?;
    let mut c: Vec<String> = manifest
        .entries
        .iter()
        .filter(|e| e.kind != Kind::Auth && root.join(&e.path).exists())
        .map(|e| format!("move {} (and its -wal/-shm) to {MOVED_OUT}/{move_id}/state/", e.path))
        .collect();
    if dir.join("whatsapp-auth").exists() {
        c.push(format!(
            "DELETE {MOVED_OUT}/{move_id}/whatsapp-auth (the stale copy of the WhatsApp login; the target holds the live one)"
        ));
    }
    if auth_present(root) {
        c.push(format!(
            "move {AUTH_DIR} (a login state an interrupted export left in the workspace) to {MOVED_OUT}/{move_id}/state/{AUTH_DIR}"
        ));
    }
    c.push(format!("DELETE ~/{TOKEN_DIR}/{move_id}.token if present"));
    c.push(format!(
        "write {} (the control-plane commands and databases are refused here from now on)",
        restore_gate::ELSEWHERE_PATH
    ));
    c.push(format!("remove {} (the fence)", restore_gate::FENCE_PATH));
    Ok(c)
}

/// Why `retire` cannot run now (also shown by its dry run, review N-L8).
pub fn retire_refusals(root: &Path, move_id: &str, checks: &RetireChecks) -> Result<Vec<String>> {
    let root = canonical_root(root)?;
    let mut r = Vec::new();
    if let Err(e) = fenced_out_by(&root, move_id) {
        r.push(format!("{e:#}"));
        return Ok(r);
    }
    match decision(&root, move_id)? {
        Some(d) if d.decision == "handed" => {}
        Some(d) => r.push(format!("move {move_id} was {} here; there is nothing to retire", d.decision)),
        None => r.push(format!(
            "move {move_id} was never handed over (no import on the target asked for it); the target does not run it"
        )),
    }
    if checks.role.as_deref() != Some("node") {
        r.push(format!(
            "NUCLEUS_MACHINE_ROLE is `{}` here; set it to `node` in .env and install the node jobs (tools/launchd/install.sh or tools/systemd/install.sh) before retiring",
            checks.role.as_deref().unwrap_or("")
        ));
    }
    if !checks.installed_control_jobs.is_empty() {
        r.push(format!(
            "control job(s) still installed or loaded here: {}; they would start against an empty state once the fence is lifted. \
             Run the install script with NUCLEUS_MACHINE_ROLE=node first (it removes them)",
            checks.installed_control_jobs.join(", ")
        ));
    }
    // Review N-L3: a window's rollback would restore the stale databases.
    r.extend(generations_busy(&root));
    r.extend(busy(&root)?);
    Ok(r)
}

/// After the target runs: move the stale state the bundle carried out of
/// the way on the source, delete the stale copy of the login state (review
/// L5) and lift the fence, so the source can run as a node. Refused while
/// this machine's role is not `node` or any control job is installed or
/// loaded here (review H3). Returns the folder the state went to.
pub fn retire(root: &Path, move_id: &str, checks: &RetireChecks) -> Result<PathBuf> {
    let root = canonical_root(root)?;
    let refusals = retire_refusals(&root, move_id, checks)?;
    if !refusals.is_empty() {
        bail!("retire cannot run now:\n{}", refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"));
    }
    let peer = restore_gate::fence(&root).map(|f| f.peer).unwrap_or_default();
    let dir = root.join(MOVED_OUT).join(move_id);
    let manifest: BundleManifest = serde_json::from_str(
        &std::fs::read_to_string(dir.join(MANIFEST_FILE)).with_context(|| format!("reading {}", dir.join(MANIFEST_FILE).display()))?,
    )?;
    let to = dir.join("state");
    for e in manifest.entries.iter().filter(|e| e.kind != Kind::Auth) {
        if !valid_bundle_path(&e.path, e.kind) {
            bail!("the recorded manifest names {}", e.path);
        }
        let from = root.join(&e.path);
        let dest = to.join(&e.path);
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut f = from.as_os_str().to_owned();
            f.push(suffix);
            let mut t = dest.as_os_str().to_owned();
            t.push(suffix);
            match std::fs::rename(&f, &t) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err).with_context(|| format!("moving {} aside", e.path)),
            }
        }
    }
    // Review L-2: a login state left in the workspace is never live here
    // again; it goes with the stale state.
    if auth_present(&root) {
        let dest = to.join(AUTH_DIR);
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::rename(root.join(AUTH_DIR), &dest).context("moving the login state left in the workspace aside")?;
    }
    let auth_copy = dir.join("whatsapp-auth");
    match std::fs::remove_dir_all(&auth_copy) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("deleting {}", auth_copy.display())),
    }
    delete_token(move_id).context("deleting the hand-over token")?;
    let rec_path = dir.join("move.json");
    let text = std::fs::read_to_string(&rec_path).with_context(|| format!("reading {}", rec_path.display()))?;
    let mut rec = serde_json::from_str::<MoveRecord>(&text).with_context(|| format!("parsing {}", rec_path.display()))?;
    rec.set_aside = Some(to.display().to_string());
    write_json(&rec_path, &rec)?;
    // The marker before the fence goes: the machine is never open for the
    // control-plane commands in between.
    restore_gate::set_elsewhere(&root, &restore_gate::Elsewhere { move_id: move_id.to_string(), peer, since: now() })?;
    restore_gate::clear_fence(&root, move_id)?;
    Ok(to)
}

/// One line per fact about the moves of `root`.
pub fn status(root: &Path) -> Result<String> {
    let root = canonical_root(root)?;
    let mut s = String::new();
    match (restore_gate::fence(&root), restore_gate::gate_file(&root)) {
        (Some(f), _) if f.direction == "out" => s.push_str(&format!(
            "fenced: the control plane moved out to {} (move {}, sequence {}, since {})\n",
            f.peer, f.move_id, f.seq, f.since
        )),
        (Some(f), _) if f.direction == "in" => {
            s.push_str(&format!("fenced: the import of move {} did not finish (since {}); run it again\n", f.move_id, f.since))
        }
        (Some(f), _) => s.push_str(&format!("fenced: {} ({})\n", f.txn(), f.reason)),
        (None, Some(g)) => s.push_str(&format!("the restore gate is closed by {} ({})\n", g.txn, g.reason)),
        (None, None) => {}
    }
    if let Some(g) = restore_gate::gate_file(&root).filter(|g| g.txn.starts_with(GATE_OUT) || g.txn.starts_with(GATE_IN)) {
        s.push_str(&format!(
            "the gate of {} is closed since {}: if no `nucleus deploy move` runs now, it was interrupted; `nucleus deploy move abort --txn {} --dry-run` shows what clearing it does\n",
            g.txn, g.since, g.txn
        ));
    }
    if let Some(e) = restore_gate::elsewhere(&root) {
        s.push_str(&format!("retired: the control plane runs on {} (move {}); the control-plane commands are refused here\n", e.peer, e.move_id));
    }
    s.push_str(&match live_state(&root) {
        LiveState::Live(w) => format!("live: this machine holds the control plane ({w})\n"),
        LiveState::Standby(w) => format!("standby: {w}\n"),
        LiveState::Unknown(w) => format!("unknown: {w}\n"),
    });
    for rec in records(&root)? {
        s.push_str(&format!(
            "move {} {} at {} (sequence {}, {} entries, {}){}{}\n",
            rec.move_id,
            rec.direction,
            rec.at,
            rec.seq,
            rec.entries,
            if rec.peer.is_empty() { rec.other.clone() } else { rec.peer.clone() },
            match (rec.direction.as_str(), decision(&root, &rec.move_id).ok().flatten()) {
                ("out", Some(d)) => format!(", {} at {}", d.decision, d.at),
                ("out", None) => ", not handed over".to_string(),
                _ => String::new(),
            } + &rec.reopened_at.map(|r| format!(", reopened at {r}")).unwrap_or_default(),
            rec.set_aside.filter(|_| rec.direction == "out").map(|p| format!(", retired: stale state in {p}")).unwrap_or_default()
        ));
    }
    Ok(s)
}
