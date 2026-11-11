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
//!    document job, a queued or running task, a reminders tick, a session
//!    compaction), while any process is registered as a writer (ADR-043) or
//!    has a file under `memory/` or the login state open, and while a
//!    restore or another move holds the restore gate;
//! 2. closes the ADR-043 restore gate with a `move-out-<id>` transaction and
//!    takes the writers lock exclusively, so no Nucleus command can start
//!    writing (the WhatsApp bot checks the gate at start too);
//! 3. copies every SQLite database with SQLite's online backup API
//!    (`backup::sqlite::snapshot`: one read transaction, WAL content
//!    included, `quick_check` on the copy) and checks that every table has
//!    the same row count in the copy; copies every other file under
//!    `memory/` and the login state as plain files; records a SHA-256 of
//!    each in `manifest.json`, written last;
//! 4. checks again that no process opened a file meanwhile;
//! 5. leaves the gate closed (the source is fenced: every Nucleus command
//!    but the exempt ones refuses to run) and moves the login state aside
//!    to `memory/moved-out/<id>/whatsapp-auth`, so a WhatsApp bot started
//!    here by mistake has no login and cannot send.
//!
//! Every message waiting in the outbound queue moves with the database and
//! is sent once, by the target. WhatsApp keeps messages that arrive while
//! no device of the login is connected and delivers them when the target
//! connects with the same login state.
//!
//! **import** (target): verifies every file of the bundle (hash, database
//! `quick_check` and row counts), refuses a target that has databases or a
//! login state of its own (unless `--set-aside-existing`, which moves them
//! to `memory/moved-aside/<time>/`), or any writer or open file; closes its
//! own gate (`move-in-<id>`), installs the files through renames (mode
//! 0600), verifies them, starts a new authorization epoch (ADR-043 §4: no
//! grant or confirmation of the source is usable again), opens the gate and
//! optionally starts the control plane's jobs.
//!
//! **Rollback.** Before the target ever ran: `reopen` on the source brings
//! the login state back and opens the gate. After the target ran (it has
//! new messages, reminders, tasks): the same move in reverse, `export` on
//! the target and `import` on the source; a source fenced by a move takes
//! the import and sets its own stale copy aside.
//!
//! **retire** (source, once the target runs): the source stays a machine of
//! its own (the Mac becomes a node), so its node jobs must be able to start.
//! `retire` moves every file the bundle carried (the stale databases and
//! files) to `memory/moved-out/<id>/state/` and opens the gate. The stale
//! state can then never be used by mistake, and a rollback after it is the
//! reverse move with `--set-aside-existing`.

use crate::holders;
use anyhow::{Context, Result, bail};
use nucleus_core::restore_gate::{self, Gate};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const FORMAT: u32 = 1;
pub const MANIFEST_FILE: &str = "manifest.json";
pub const DATA_DIR: &str = "data";
/// The WhatsApp login state (Baileys' multi-file auth state).
pub const AUTH_DIR: &str = "messaging/whatsapp/auth";
pub const MOVED_OUT: &str = "memory/moved-out";
pub const MOVED_IN: &str = "memory/moved-in";
pub const MOVED_ASIDE: &str = "memory/moved-aside";
const GATE_OUT: &str = "move-out-";
const GATE_IN: &str = "move-in-";
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Directories under `memory/` that belong to this machine, not to the
/// control plane: the writer registry, the node daemon's state, the vault
/// sync gate's state, the session compaction locks, and the move's own
/// records.
const LOCAL_DIRS: &[&str] = &["writers.d", "node", "vault_sync", "compaction", "moved-out", "moved-in", "moved-aside"];
/// Files under `memory/` that belong to this machine. The authorization
/// epoch is sealed with this machine's approvals key; the target starts its
/// own epoch.
const LOCAL_FILES: &[&str] = &[
    "writers.lock",
    "restore-in-progress.json",
    "authorization-epoch.json",
    "authorization-epoch.lock",
    "generations-location",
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
    pub created_at: String,
    pub source_host: String,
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
        if is_sqlite(&root.join(&f)) {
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

fn open_ro(db: &Path) -> Result<Connection> {
    // Read-write without CREATE (a WAL database needs its -shm); nothing is
    // written through this connection.
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", db.display()))?;
    c.busy_timeout(Duration::from_secs(5))?;
    Ok(c)
}

/// `SELECT COUNT(*) …`; None when the table does not exist.
fn count(c: &Connection, sql: &str) -> Result<Option<i64>> {
    match c.query_row(sql, [], |r| r.get::<_, i64>(0)) {
        Ok(n) => Ok(Some(n)),
        Err(rusqlite::Error::SqliteFailure(_, Some(m))) if m.contains("no such table") || m.contains("no such column") => Ok(None),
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

// ── export ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub dry_run: bool,
    /// How long to wait for the writers lock once the gate is closed.
    pub writer_timeout: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveRecord {
    pub move_id: String,
    pub direction: String,
    pub at: String,
    pub other: String,
    pub entries: usize,
    #[serde(default)]
    pub reopened_at: Option<String>,
    #[serde(default)]
    pub set_aside: Option<String>,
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

/// The refusals that hold for an export of `root` now.
pub fn export_refusals(root: &Path, plan: &Plan) -> Result<Vec<String>> {
    let mut r = Vec::new();
    if let Some(g) = restore_gate::closed(root) {
        if g.txn.starts_with(GATE_OUT) {
            r.push(format!("the control plane already moved out of this machine ({}, since {}); nothing to export", g.txn, g.since));
        } else {
            r.push(format!("the restore gate is closed ({}: {}); wait for the restore or move to end", g.txn, g.reason));
        }
    }
    r.extend(plan.refusals.iter().cloned());
    r.extend(in_flight(root)?);
    r.extend(busy(root)?.into_iter().map(|b| format!("{b}; stop the control plane's jobs first (`nucleus deploy move export --stop`)")));
    Ok(r)
}

pub fn export(root: &Path, bundle: &Path, opts: &ExportOptions) -> Result<ExportOutcome> {
    let root = canonical_root(root)?;
    let mut plan = scan(&root)?;
    plan.refusals = export_refusals(&root, &plan)?;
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

    let id = new_id()?;
    let gate = Gate {
        txn: format!("{GATE_OUT}{id}"),
        since: now(),
        reason: format!(
            "the control plane moved out of this machine (ADR-047 move {id}); `nucleus deploy move reopen --move-id {id}` or an import undoes it"
        ),
    };
    if let Err(e) = restore_gate::acquire_exclusive(&root, &gate, opts.writer_timeout) {
        let _ = restore_gate::open(&root);
        restore_gate::release_exclusive(&root);
        return Err(e.context("taking the writers lock"));
    }
    let bundle = bundle.to_path_buf();
    let result = copy_out(&root, &bundle, &id);
    match result {
        Ok(manifest) => {
            restore_gate::release_exclusive(&root);
            Ok(ExportOutcome::Done { manifest, bundle })
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&bundle);
            let _ = restore_gate::open(&root);
            restore_gate::release_exclusive(&root);
            Err(e.context("the export failed; nothing changed on this machine"))
        }
    }
}

fn copy_out(root: &Path, bundle: &Path, id: &str) -> Result<BundleManifest> {
    // Whatever started between the check and the gate.
    let late: Vec<String> = in_flight(root)?.into_iter().chain(busy(root)?).collect();
    if !late.is_empty() {
        bail!("work started while the gate closed: {}", late.join("; "));
    }
    let plan = scan(root)?;
    if !plan.refusals.is_empty() {
        bail!("{}", plan.refusals.join("; "));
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
    let late: Vec<String> = busy(root)?;
    if !late.is_empty() {
        bail!("a process opened the state while it was copied: {}", late.join("; "));
    }
    let manifest = BundleManifest { format: FORMAT, move_id: id.to_string(), created_at: now(), source_host: hostname(), entries };
    verify_bundle(bundle, &manifest)?;
    write_json(&bundle.join(MANIFEST_FILE), &manifest)?;

    // Fence: the login state leaves the workspace.
    let aside = root.join(MOVED_OUT).join(id);
    std::fs::create_dir_all(&aside)?;
    std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o700))?;
    if root.join(AUTH_DIR).exists() {
        std::fs::rename(root.join(AUTH_DIR), aside.join("whatsapp-auth")).context("moving the WhatsApp login state aside")?;
    }
    write_json(&aside.join(MANIFEST_FILE), &manifest)?;
    write_json(
        &aside.join("move.json"),
        &MoveRecord {
            move_id: id.to_string(),
            direction: "out".into(),
            at: now(),
            other: bundle.display().to_string(),
            entries: manifest.entries.len(),
            reopened_at: None,
            set_aside: None,
        },
    )?;
    Ok(manifest)
}

/// Check every file of a bundle against its manifest.
pub fn verify_bundle(bundle: &Path, m: &BundleManifest) -> Result<()> {
    if m.format != FORMAT {
        bail!("bundle format {} is not {FORMAT}", m.format);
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

#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub dry_run: bool,
    /// Move the target's own databases and login state aside instead of
    /// refusing (a homelab that ran tests before the move).
    pub set_aside_existing: bool,
    pub writer_timeout: Duration,
}

#[derive(Debug)]
pub enum ImportOutcome {
    DryRun { manifest: BundleManifest, existing: Vec<String>, refusals: Vec<String> },
    Done { manifest: BundleManifest, set_aside: Option<PathBuf>, epoch: u64 },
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

pub fn import(root: &Path, bundle: &Path, opts: &ImportOptions) -> Result<ImportOutcome> {
    let root = canonical_root(root)?;
    let manifest = read_manifest(bundle)?;
    verify_bundle(bundle, &manifest)?;
    let id = &manifest.move_id;
    let mut refusals = Vec::new();
    // A target fenced by an earlier move takes the import (the rollback);
    // its own copy is stale and is set aside. An import of the same move
    // that failed half-way is run again the same way.
    let returning = match restore_gate::closed(&root) {
        None => false,
        Some(g) if g.txn.starts_with(GATE_OUT) => true,
        Some(g) if g.txn == format!("{GATE_IN}{id}") => true,
        Some(g) => {
            refusals.push(format!("the restore gate is closed ({}: {}); wait for it to end", g.txn, g.reason));
            false
        }
    };
    if let Some(g) = restore_gate::closed(&root) {
        if g.txn == format!("{GATE_OUT}{id}") {
            refusals.push("this machine exported this bundle; import it on the target (or `reopen` here)".into());
        }
    }
    let existing = existing_state(&root, &manifest)?;
    if !existing.is_empty() && !returning && !opts.set_aside_existing {
        refusals.push(format!(
            "this machine already has state the import would replace ({}); pass --set-aside-existing to move it to {MOVED_ASIDE}/",
            existing.join(", ")
        ));
    }
    refusals.extend(busy(&root)?.into_iter().map(|b| format!("{b}; stop the jobs here first")));
    if opts.dry_run {
        return Ok(ImportOutcome::DryRun { manifest, existing, refusals });
    }
    if !refusals.is_empty() {
        bail!("the import cannot run now:\n{}", refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"));
    }

    let gate = Gate {
        txn: format!("{GATE_IN}{id}"),
        since: now(),
        reason: format!("the control plane is moving in (ADR-047 move {id}); run the same import again if it was interrupted"),
    };
    restore_gate::acquire_exclusive(&root, &gate, opts.writer_timeout).context("taking the writers lock")?;
    // From here on a failure leaves the gate closed: the target is half
    // installed, and the same import run again finishes it.
    let result = install(&root, bundle, &manifest, &existing);
    restore_gate::release_exclusive(&root);
    let (set_aside, epoch) = result.context("the import did not finish; the gate stays closed, run the same import again")?;
    Ok(ImportOutcome::Done { manifest, set_aside, epoch })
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

fn install(root: &Path, bundle: &Path, m: &BundleManifest, existing: &[String]) -> Result<(Option<PathBuf>, u64)> {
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
            reopened_at: None,
            set_aside: aside.as_ref().map(|p| p.display().to_string()),
        },
    )?;
    restore_gate::open(root)?;
    Ok((aside, epoch))
}

// ── reopen (rollback before the target ran) ────────────────────────────────

/// Undo an export on the source: the login state comes back and the gate
/// opens. Only when the target never ran with the bundle: otherwise the
/// target has newer state, and the rollback is the reverse move.
pub fn reopen(root: &Path, move_id: &str) -> Result<()> {
    let root = canonical_root(root)?;
    match restore_gate::closed(&root) {
        Some(g) if g.txn == format!("{GATE_OUT}{move_id}") => {}
        Some(g) => bail!("the gate is held by {}, not by move {move_id}", g.txn),
        None => bail!("this machine is not fenced by a move"),
    }
    let busy = busy(&root)?;
    if !busy.is_empty() {
        bail!("{}", busy.join("; "));
    }
    let dir = root.join(MOVED_OUT).join(move_id);
    let aside = dir.join("whatsapp-auth");
    let auth = root.join(AUTH_DIR);
    if aside.exists() {
        if std::fs::read_dir(&auth).is_ok_and(|mut d| d.next().is_some()) {
            bail!("{AUTH_DIR} is not empty; the login state set aside by the move stays in {}", aside.display());
        }
        let _ = std::fs::remove_dir(&auth);
        if let Some(p) = auth.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::rename(&aside, &auth).context("bringing the WhatsApp login state back")?;
    }
    let rec_path = dir.join("move.json");
    if let Ok(text) = std::fs::read_to_string(&rec_path) {
        if let Ok(mut rec) = serde_json::from_str::<MoveRecord>(&text) {
            rec.reopened_at = Some(now());
            write_json(&rec_path, &rec)?;
        }
    }
    restore_gate::open(&root)
}

/// After the target runs: move the stale state the bundle carried out of
/// the way on the source and open its gate, so the source can run as a node.
/// Returns the folder the state went to.
pub fn retire(root: &Path, move_id: &str) -> Result<PathBuf> {
    let root = canonical_root(root)?;
    match restore_gate::closed(&root) {
        Some(g) if g.txn == format!("{GATE_OUT}{move_id}") => {}
        Some(g) => bail!("the gate is held by {}, not by move {move_id}", g.txn),
        None => bail!("this machine is not fenced by a move"),
    }
    let busy = busy(&root)?;
    if !busy.is_empty() {
        bail!("{}", busy.join("; "));
    }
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
    let rec_path = dir.join("move.json");
    if let Ok(text) = std::fs::read_to_string(&rec_path) {
        if let Ok(mut rec) = serde_json::from_str::<MoveRecord>(&text) {
            rec.set_aside = Some(to.display().to_string());
            write_json(&rec_path, &rec)?;
        }
    }
    restore_gate::open(&root)?;
    Ok(to)
}

/// One line per fact about the moves of `root`.
pub fn status(root: &Path) -> Result<String> {
    let root = canonical_root(root)?;
    let mut s = String::new();
    match restore_gate::closed(&root) {
        Some(g) if g.txn.starts_with(GATE_OUT) => {
            s.push_str(&format!("fenced: the control plane moved out ({}, since {})\n", g.txn, g.since))
        }
        Some(g) if g.txn.starts_with(GATE_IN) => s.push_str(&format!("an import did not finish ({}, since {})\n", g.txn, g.since)),
        Some(g) => s.push_str(&format!("the restore gate is closed by {} ({})\n", g.txn, g.reason)),
        None => s.push_str("not fenced: this machine's state is live\n"),
    }
    for (dir, file) in [(MOVED_OUT, Some("move.json")), (MOVED_IN, None)] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else { continue };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = match file {
                Some(f) => e.path().join(f),
                None => e.path(),
            };
            if let Ok(rec) = std::fs::read_to_string(&p).map_err(anyhow::Error::from).and_then(|t| Ok(serde_json::from_str::<MoveRecord>(&t)?)) {
                s.push_str(&format!(
                    "move {} {} at {} ({} entries, {}){}{}\n",
                    rec.move_id,
                    rec.direction,
                    rec.at,
                    rec.entries,
                    rec.other,
                    rec.reopened_at.map(|r| format!(", reopened at {r}")).unwrap_or_default(),
                    rec.set_aside.filter(|_| rec.direction == "out").map(|p| format!(", retired: stale state in {p}")).unwrap_or_default()
                ));
            }
        }
    }
    Ok(s)
}
