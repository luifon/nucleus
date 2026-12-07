//! On-disk layout of the generations directory and its records.
//!
//! ```text
//! <dir>/                          [generations] dir, default <root>/generations
//!   state.json                    last number, installed and known-good generation
//!   txn.json                      the install or rollback in progress (journal);
//!                                 its steps are resumed by the next supervisor
//!   window.json                   the current check window (supervisor-owned)
//!   settings.json                 the last valid [generations] settings
//!   owner.json                    the workspace root this directory belongs to
//!   signing.json                  the pinned designated requirement (ADR-030)
//!   rounds.log                    every check round, one JSON line per round
//!   windows.log                   one JSON line per window that ended
//!   alerts.log                    every alert, also when a channel failed
//!   reserve.json                  the space reserved for a rollback (M2)
//!   space-reserve                 the reserve file on this file system
//!   supervisor/nucleus            copy of the rollback target's binary; the
//!                                 supervisor runs this file
//!   supervisor.log                the supervisor's stdout and stderr
//!   gen-000007/
//!     nucleus                     the signed binary
//!     generation.json             GenerationRecord
//!     snapshots/for-000008/       databases copied before generation 8 was
//!       snapshot.json             installed over generation 7 (SnapshotSet)
//!       memory/tasks.db
//!     replaced-dbs/<when>/        live databases saved before a restore
//!                                 replaced them (only in a rolled-back
//!                                 generation)
//! ```
//!
//! Every JSON file is written to a temporary file in the same directory,
//! synced and renamed over the old one. Every change of `state.json`,
//! `txn.json` or `window.json` happens while `generations.lock` is held.
//!
//! The locks belong to the workspace, not to the directory (review M4), so
//! two installs or two supervisors of one workspace are serialized also
//! when `[generations] dir` changed between them:
//!
//! ```text
//! <root>/memory/generations.lock             install, rollback, state and window writes
//! <root>/memory/generations-supervisor.lock  held by the running window supervisor
//! <root>/memory/generations-location         the absolute path of the directory
//! ```
//!
//! The location file lets the launchd job find the supervisor of a
//! configured directory after a reboot without reading `nucleus.toml`.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Format of every record below; a reader refuses another value.
pub const FORMAT: u32 = 1;

/// The protocol a supervisor speaks (`nucleus generations protocol`): the
/// formats of the files a window supervisor reads (`window.json`,
/// `txn.json`, `settings.json`, the records) and the recovery behavior
/// that goes with them (workspace locks, journal phases, the restore gate
/// and writers lock). An install opens a window only when the rollback
/// target prints this number AND reads the exact files the install writes
/// (`generations accepts-state`, [`crate::protocol`], review r3 H1).
/// `window.json` and `txn.json` carry the number; a build never acts on
/// one written under another protocol.
///
/// Changing a persisted format changes the format manifest that
/// `protocol::tests` pins per protocol; the test then requires a new
/// number.
///
/// Protocol 4 (ADR-049 C1): the install journal has a phase (`preparing`,
/// `applying`, `restarting`) and the list of writer jobs the install
/// stopped, and the settings have `install_wait_timeout`. A protocol-4
/// supervisor undoes an install interrupted while it prepared and starts
/// the jobs an install stopped.
/// Protocol 5 uses the same files and never starts rollback for failed checks.
pub const PROTOCOL: u32 = 5;
pub const AUTOMATIC_ROLLBACK_PROTOCOL: u32 = 4;

/// Generations kept (ADR-043 §6).
pub const KEEP: usize = 3;

#[derive(Debug, Clone)]
pub struct Layout {
    /// The workspace root (the checkout the launchd jobs run from).
    pub root: PathBuf,
    /// The generations directory.
    pub dir: PathBuf,
}

impl Layout {
    pub fn new(root: &Path, dir: &Path) -> Self {
        Self { root: root.to_path_buf(), dir: dir.to_path_buf() }
    }
    pub fn installed_bin(&self) -> PathBuf {
        self.root.join("target/release/nucleus")
    }
    pub fn gen_dir(&self, n: u64) -> PathBuf {
        self.dir.join(format!("gen-{n:06}"))
    }
    pub fn gen_bin(&self, n: u64) -> PathBuf {
        self.gen_dir(n).join("nucleus")
    }
    pub fn gen_record(&self, n: u64) -> PathBuf {
        self.gen_dir(n).join("generation.json")
    }
    /// Snapshots taken before `for_gen` was installed over `stored_with`.
    pub fn snapshot_dir(&self, stored_with: u64, for_gen: u64) -> PathBuf {
        self.gen_dir(stored_with).join("snapshots").join(format!("for-{for_gen:06}"))
    }
    pub fn state_path(&self) -> PathBuf {
        self.dir.join("state.json")
    }
    pub fn window_path(&self) -> PathBuf {
        self.dir.join("window.json")
    }
    pub fn windows_log(&self) -> PathBuf {
        self.dir.join("windows.log")
    }
    pub fn alerts_log(&self) -> PathBuf {
        self.dir.join("alerts.log")
    }
    /// Workspace-scoped (review M4).
    pub fn lock_path(&self) -> PathBuf {
        self.root.join("memory/generations.lock")
    }
    /// Workspace-scoped (review M4).
    pub fn supervisor_lock(&self) -> PathBuf {
        self.root.join("memory/generations-supervisor.lock")
    }
    /// Review M2: the running window supervisor's progress mark, written by
    /// its loop each round.
    pub fn supervisor_progress(&self) -> PathBuf {
        self.root.join("memory/generations-supervisor.progress")
    }
    pub fn supervisor_bin(&self) -> PathBuf {
        self.dir.join("supervisor/nucleus")
    }
    pub fn supervisor_log(&self) -> PathBuf {
        self.dir.join("supervisor.log")
    }
    pub fn txn_path(&self) -> PathBuf {
        self.dir.join("txn.json")
    }
    pub fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }
    pub fn owner_path(&self) -> PathBuf {
        self.dir.join("owner.json")
    }
    pub fn signing_pin(&self) -> PathBuf {
        self.dir.join("signing.json")
    }
    pub fn reserve_record(&self) -> PathBuf {
        self.dir.join("reserve.json")
    }
    pub fn rounds_log(&self) -> PathBuf {
        self.dir.join("rounds.log")
    }
    /// `<root>/memory/generations-location`.
    pub fn location_file(&self) -> PathBuf {
        location_file(&self.root)
    }

    /// Generation numbers present on disk, ascending.
    pub fn generations(&self) -> Result<Vec<u64>> {
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e).with_context(|| format!("listing {}", self.dir.display())),
        };
        for e in entries {
            let name = e?.file_name().to_string_lossy().into_owned();
            if let Some(n) = name.strip_prefix("gen-").and_then(|n| n.parse::<u64>().ok()) {
                out.push(n);
            }
        }
        out.sort_unstable();
        Ok(out)
    }
}

/// One kept build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GenerationRecord {
    pub format: u32,
    pub number: u64,
    /// `nucleus --version` of this binary.
    pub version: String,
    /// When the binary was built (from `tools/build.sh`), if known.
    #[serde(default)]
    pub built_at: Option<String>,
    /// The source revision it was built from (from `tools/build.sh`), if known.
    #[serde(default)]
    pub source_rev: Option<String>,
    pub created_at: String,
    /// SHA-256 of the binary file. A generation whose file no longer
    /// matches is never installed.
    pub sha256: String,
    /// Migration versions per database (`nucleus schema-versions`). `None`
    /// for an adopted binary that predates the command.
    #[serde(default)]
    pub migrations: Option<BTreeMap<String, Vec<i64>>>,
    /// True when this generation was made from an already installed binary
    /// (the first install that keeps generations, or a binary installed
    /// outside `tools/build.sh`).
    #[serde(default)]
    pub adopted: bool,
    /// The generation that was installed when this one was installed.
    #[serde(default)]
    pub installed_over: Option<u64>,
    /// The snapshots taken before this generation was installed, if its
    /// build changed a schema.
    #[serde(default)]
    pub snapshots: Option<SnapshotRef>,
    /// Set when this generation was rolled back.
    #[serde(default)]
    pub rolled_back_at: Option<String>,
    /// Databases of this build's registry that did not exist when it was
    /// installed. A rollback of a chain that starts here removes them
    /// (moves them aside), because the target never had them (review H6).
    #[serde(default)]
    pub absent_before: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRef {
    /// The generation directory that holds them (the one installed before).
    pub stored_with: u64,
    /// The databases copied, relative to the workspace root.
    pub databases: Vec<String>,
}

/// `snapshot.json`: one set of database copies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotSet {
    pub format: u32,
    pub taken_at: String,
    pub stored_with: u64,
    pub for_generation: u64,
    pub databases: Vec<SnapshotDb>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotDb {
    /// Relative to the workspace root, e.g. `memory/tasks.db`.
    pub db: String,
    /// Relative to the snapshot directory.
    pub file: String,
    /// The database's `schema_migrations` versions when it was copied.
    pub ledger: Vec<i64>,
    /// The versions of the new build that the ledger did not hold.
    pub pending: Vec<i64>,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub format: u32,
    pub last_number: u64,
    /// The generation in `target/release/nucleus`.
    pub installed: Option<u64>,
    /// The newest generation that passed a window, was kept by the
    /// operator, was adopted, or was the target of a rollback.
    pub known_good: Option<u64>,
}

// ── files ──────────────────────────────────────────────────────────────────

pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Read a file that carries the supervisor protocol it was written under
/// (`window.json`, `txn.json`). A file of another protocol is an error
/// that names the protocol and the binary that reads it; the file is left
/// as it is (review r3 H1).
pub fn read_versioned<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    let Some(v) = read_json::<serde_json::Value>(path)? else { return Ok(None) };
    let found = v.get("protocol").and_then(|p| p.as_u64());
    if found != Some(PROTOCOL as u64) && !same_format_under(&v, found) {
        let written = found.map(|p| format!("supervisor protocol {p}")).unwrap_or_else(|| "supervisor protocol 2 or earlier".into());
        bail!(
            "{} was written under {written}; this build speaks protocol {PROTOCOL} and does not act on it. The binary that wrote it completes it: `<generations dir>/supervisor/nucleus generations supervise` ({} runs it)",
            path.display(),
            crate::deps::SUPERVISOR_JOB
        );
    }
    Ok(Some(serde_json::from_value(v).with_context(|| format!("parsing {}", path.display()))?))
}

/// The supervisor protocol whose window and rollback journal have the same
/// format as this build's (the pinned manifests `tests/protocol/3.txt` and
/// `4.txt` differ only in the install journal; test
/// `c1_fix_a_window_and_a_rollback_journal_have_the_protocol_3_format`). A
/// rollback to a build of that protocol writes them under its number, so
/// that build reads them (ADR-049 C1 fix rounds H4, H5).
pub const PREVIOUS_PROTOCOL: u32 = 3;

/// A file written under [`PREVIOUS_PROTOCOL`] whose format this build
/// shares: a window, or a journal of a rollback. An install journal of that
/// protocol has another format and is left to the binary that wrote it.
fn same_format_under(v: &serde_json::Value, found: Option<u64>) -> bool {
    if found == Some(AUTOMATIC_ROLLBACK_PROTOCOL as u64) {
        return true;
    }
    if found != Some(PREVIOUS_PROTOCOL as u64) {
        return false;
    }
    match v.get("op") {
        None => true,
        Some(op) => op.get("kind").and_then(|k| k.as_str()) == Some("rollback"),
    }
}

/// The check window in `<dir>/window.json`, if any ([`read_versioned`]).
pub fn load_window(l: &Layout) -> Result<Option<crate::window::Window>> {
    read_versioned(&l.window_path())
}

/// Write `value` as JSON with a synced rename.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    write_atomic(path, text.as_bytes())
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| anyhow!("{} has no parent", path.display()))?;
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        std::process::id()
    ));
    {
        let mut f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    sync_dir(parent)
}

pub fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("syncing {}", dir.display()))
}

pub fn append_line(path: &Path, line: &str) -> Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")?;
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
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

/// Copy `src` to `dest` (which must not exist), mode 755, synced.
pub fn copy_executable(src: &Path, dest: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    let mut from = File::open(src).with_context(|| format!("opening {}", src.display()))?;
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("creating {}", dest.display()))?;
    std::io::copy(&mut from, &mut to)?;
    to.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    to.sync_all()?;
    Ok(())
}

/// Put a copy of `src` at `dest` by a rename of a temporary file in the
/// same directory: `dest` is never changed in place (ADR-030), and a
/// running process of the old `dest` keeps the file it has open.
pub fn replace_by_rename(src: &Path, dest: &Path, before_rename: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = dest.parent().ok_or_else(|| anyhow!("{} has no parent", dest.display()))?;
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".nucleus.gen.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let result = (|| {
        copy_executable(src, &tmp)?;
        before_rename(&tmp)?;
        std::fs::rename(&tmp, dest).with_context(|| format!("moving {} over {}", tmp.display(), dest.display()))?;
        sync_dir(parent)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

// ── locks ──────────────────────────────────────────────────────────────────

/// An exclusive `flock`; released when dropped (or when the process ends,
/// so a crashed holder never leaves a stale lock).
pub struct FileLock {
    _file: File,
    #[cfg(test)]
    _held: test_locks::Held,
}

/// Unit tests only: which lock files a `FileLock` of this test process
/// holds. Tests run in parallel threads of one process, and a child that one
/// test forks keeps a copy of every descriptor until it execs, also of a lock
/// another test has just released; flock then still answers "held" for a
/// moment. `try_acquire` reports a lock as held at once only when a
/// `FileLock` of this process holds that path; otherwise it is such a copy
/// (or another process) and it waits for it, bounded, so that no test fails
/// by chance when the suite runs in parallel.
#[cfg(test)]
mod test_locks {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    static HELD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    pub struct Held(PathBuf);
    impl Held {
        pub fn new(p: &Path) -> Held {
            HELD.lock().unwrap_or_else(|e| e.into_inner()).push(p.to_path_buf());
            Held(p.to_path_buf())
        }
    }
    impl Drop for Held {
        fn drop(&mut self) {
            let mut v = HELD.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = v.iter().position(|p| *p == self.0) {
                v.remove(i);
            }
        }
    }
    pub fn held_here(p: &Path) -> bool {
        HELD.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|h| h == p)
    }
}

impl FileLock {
    /// Wait for the lock.
    pub fn acquire(path: &Path) -> Result<Self> {
        let file = open_lock(path)?;
        // SAFETY: flock on a descriptor owned by `file`.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("locking {}", path.display()));
        }
        Ok(Self::held(file, path))
    }

    fn held(file: File, _path: &Path) -> Self {
        Self {
            _file: file,
            #[cfg(test)]
            _held: test_locks::Held::new(_path),
        }
    }

    /// `None` when another process holds it.
    pub fn try_acquire(path: &Path) -> Result<Option<Self>> {
        let file = open_lock(path)?;
        #[cfg(test)]
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // SAFETY: as above.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Some(Self::held(file, path)));
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
            #[cfg(test)]
            if !test_locks::held_here(path) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            return Ok(None);
        }
    }
}

fn open_lock(path: &Path) -> Result<File> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

// ── records ────────────────────────────────────────────────────────────────

pub fn load_state(l: &Layout) -> Result<State> {
    let s: State = read_json(&l.state_path())?.unwrap_or(State { format: FORMAT, ..State::default() });
    if s.format != FORMAT {
        bail!("{} has format {}, this build reads {}", l.state_path().display(), s.format, FORMAT);
    }
    Ok(s)
}

pub fn load_record(l: &Layout, n: u64) -> Result<GenerationRecord> {
    let r: GenerationRecord =
        read_json(&l.gen_record(n))?.ok_or_else(|| anyhow!("generation {n} has no record ({})", l.gen_record(n).display()))?;
    if r.format != FORMAT {
        bail!("generation {n} has record format {}, this build reads {}", r.format, FORMAT);
    }
    Ok(r)
}

pub fn load_snapshot_set(dir: &Path) -> Result<SnapshotSet> {
    let s: SnapshotSet =
        read_json(&dir.join("snapshot.json"))?.ok_or_else(|| anyhow!("{} has no snapshot.json", dir.display()))?;
    if s.format != FORMAT {
        bail!("{} has format {}, this build reads {}", dir.display(), s.format, FORMAT);
    }
    Ok(s)
}

/// The generation whose binary is the installed file, if any.
pub fn identify_installed(l: &Layout, state: &State) -> Result<Option<u64>> {
    let bin = l.installed_bin();
    if !bin.exists() {
        return Ok(None);
    }
    let sha = sha256_file(&bin)?;
    let mut candidates = l.generations()?;
    // The recorded one first: identical builds are possible.
    if let Some(n) = state.installed {
        candidates.retain(|&c| c != n);
        candidates.insert(0, n);
    }
    for n in candidates {
        if let Ok(r) = load_record(l, n) {
            if r.sha256 == sha {
                return Ok(Some(n));
            }
        }
    }
    Ok(None)
}

pub fn now() -> String {
    nucleus_core::timestamp::now()
}

/// `<root>/memory/generations-location`.
pub fn location_file(root: &Path) -> PathBuf {
    root.join("memory/generations-location")
}

/// The generations directory recorded for `root`, if any.
pub fn recorded_location(root: &Path) -> Result<Option<PathBuf>> {
    match std::fs::read_to_string(location_file(root)) {
        Ok(t) if !t.trim().is_empty() => Ok(Some(PathBuf::from(t.trim()))),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", location_file(root).display())),
    }
}

/// Bytes free for this user on the file system that holds `path` (or its
/// nearest existing ancestor).
pub fn free_bytes(path: &Path) -> Result<u64> {
    let mut p = path.to_path_buf();
    while !p.exists() {
        if !p.pop() {
            bail!("no existing ancestor of {}", path.display());
        }
    }
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
    // SAFETY: statvfs fills the struct it is given; the path is a valid C string.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("statvfs {}", p.display()));
    }
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
}

// ── ownership (review H1) ──────────────────────────────────────────────────

/// `owner.json`: the workspace root a generations directory belongs to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub format: u32,
    pub root: PathBuf,
}

/// Fail unless `l.dir` belongs to `l.root`. Checked before any journal is
/// recovered and before any command changes the directory, so a root
/// configured (or given `--dir`) with another workspace's directory never
/// installs that workspace's binary or restores its databases (review H1).
/// A directory without `owner.json` belongs to nobody yet only while it
/// holds no journal, state or generation.
pub fn check_owner(l: &Layout) -> Result<()> {
    let root = nucleus_core::config::physical_path(&l.root);
    match read_json::<Owner>(&l.owner_path())? {
        Some(o) if nucleus_core::config::physical_path(&o.root) != root => {
            bail!("{} belongs to the workspace {}, not {}: nothing was changed", l.dir.display(), o.root.display(), root.display())
        }
        Some(_) => Ok(()),
        None => {
            if l.txn_path().exists() || l.state_path().exists() || !l.generations()?.is_empty() {
                bail!(
                    "{} holds generations but no owner.json, so it is not known to belong to {}: nothing was changed",
                    l.dir.display(),
                    root.display()
                );
            }
            Ok(())
        }
    }
}

/// [`check_owner`], then record `l.root` as the owner when none is.
pub fn claim_owner(l: &Layout) -> Result<()> {
    check_owner(l)?;
    if !l.owner_path().exists() {
        write_json(&l.owner_path(), &Owner { format: FORMAT, root: nucleus_core::config::physical_path(&l.root) })?;
    }
    Ok(())
}

/// Size of a database file with its `-wal` file, 0 when missing.
pub fn db_bytes(path: &Path) -> u64 {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    size(path) + size(Path::new(&wal))
}

/// Space kept free after every planned write: room for the journal, the
/// records and the logs (review M7).
pub const SPACE_MARGIN: u64 = 64 * 1024 * 1024;

/// The file system (device number) that holds `path` or its nearest
/// existing ancestor.
pub fn device_of(path: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut p = path.to_path_buf();
    loop {
        match std::fs::metadata(&p) {
            Ok(m) => return Ok(m.dev()),
            Err(_) if p.pop() => {}
            Err(e) => return Err(e).with_context(|| format!("no existing ancestor of {}", path.display())),
        }
    }
}

/// Bytes needed per file system (review M2): each write is counted on the
/// file system it lands on, so a generations directory on another volume
/// than the workspace is checked on both.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpaceBudget {
    /// Device → (a path on it, bytes).
    pub needs: BTreeMap<u64, (PathBuf, u64)>,
}

impl SpaceBudget {
    pub fn add(&mut self, path: &Path, bytes: u64) -> Result<()> {
        let dev = device_of(path)?;
        let e = self.needs.entry(dev).or_insert_with(|| (path.to_path_buf(), 0));
        e.1 = e.1.saturating_add(bytes);
        Ok(())
    }
    pub fn merge(&mut self, other: &SpaceBudget) {
        for (dev, (p, b)) in &other.needs {
            let e = self.needs.entry(*dev).or_insert_with(|| (p.clone(), 0));
            e.1 = e.1.saturating_add(*b);
        }
    }
    /// Fail unless every file system has its bytes plus [`SPACE_MARGIN`]
    /// free; `credit` adds the bytes of a reserve that the caller frees
    /// before it writes.
    pub fn check(&self, what: &str, credit: &BTreeMap<u64, u64>) -> Result<()> {
        for (dev, (path, needed)) in &self.needs {
            let free = free_bytes(path)?.saturating_add(credit.get(dev).copied().unwrap_or(0));
            if free < needed.saturating_add(SPACE_MARGIN) {
                bail!(
                    "not enough free space for {what}: {} MiB needed (with {} MiB kept free), {} MiB free on the file system of {}",
                    needed.div_ceil(1 << 20),
                    SPACE_MARGIN >> 20,
                    free >> 20,
                    path.display()
                );
            }
        }
        Ok(())
    }
}

/// Fail unless `needed` bytes plus [`SPACE_MARGIN`] are free where `path` is.
pub fn require_space(path: &Path, needed: u64, what: &str) -> Result<()> {
    let mut b = SpaceBudget::default();
    b.add(path, needed)?;
    b.check(what, &BTreeMap::new())
}

// ── the space reserve (review M2) ──────────────────────────────────────────

/// `reserve.json`: the files that hold the space a rollback of the open
/// window needs, allocated at the install. A rollback deletes them right
/// before it writes, so the space it needs cannot have been used by the
/// databases growing during the window.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reserve {
    pub format: u32,
    pub budget: SpaceBudget,
    /// The reserve files, with their device and size.
    pub files: Vec<(PathBuf, u64, u64)>,
    /// True while the files are deleted (a rollback in progress).
    pub released: bool,
}

/// Where the reserve file for the file system `dev` goes: the generations
/// directory, `target/`, or the directory of the budget's path, whichever
/// is on that file system first.
fn reserve_file_for(l: &Layout, dev: u64, on: &Path) -> Result<PathBuf> {
    for (dir, name) in [(l.dir.clone(), "space-reserve"), (l.root.join("target"), "generations-space-reserve")] {
        if dir.is_dir() && device_of(&dir)? == dev {
            return Ok(dir.join(name));
        }
    }
    let mut d = on.to_path_buf();
    while !d.is_dir() {
        if !d.pop() {
            bail!("no directory on the file system of {}", on.display());
        }
    }
    Ok(d.join(".generations-space-reserve"))
}

/// Allocate `bytes` for `path` (macOS `F_PREALLOCATE`, Linux
/// `posix_fallocate`, else written zeros),
/// synced.
fn allocate(path: &Path, bytes: u64) -> Result<()> {
    let f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(path).with_context(|| format!("creating {}", path.display()))?;
    let mut done = false;
    #[cfg(target_os = "macos")]
    {
        let mut fst = libc::fstore_t {
            fst_flags: libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: bytes as libc::off_t,
            fst_bytesalloc: 0,
        };
        // SAFETY: fcntl F_PREALLOCATE with a valid fstore_t on our descriptor.
        if bytes == 0 || unsafe { libc::fcntl(f.as_raw_fd(), libc::F_PREALLOCATE, &mut fst) } == 0 {
            f.set_len(bytes)?;
            done = true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: posix_fallocate on our own descriptor; it returns the
        // error number instead of setting errno.
        if bytes == 0 || unsafe { libc::posix_fallocate(f.as_raw_fd(), 0, bytes as libc::off_t) } == 0 {
            f.set_len(bytes)?;
            done = true;
        }
    }
    if !done {
        let mut w = std::io::BufWriter::new(&f);
        let chunk = vec![0u8; 1 << 20];
        let mut left = bytes;
        while left > 0 {
            let n = left.min(chunk.len() as u64) as usize;
            w.write_all(&chunk[..n]).with_context(|| format!("writing {}", path.display()))?;
            left -= n as u64;
        }
        w.flush()?;
    }
    f.sync_all()?;
    Ok(())
}

/// Make the reserve hold `budget`: one allocated file per file system.
/// An existing reserve file is resized in place, so the space it holds is
/// never given up before the new size is allocated (review r3 M1). When an
/// allocation fails, every file keeps the size it had, the files of file
/// systems no longer in `budget` are kept, the record lists what is
/// allocated, and the error says how much is missing.
pub fn set_reserve(l: &Layout, budget: &SpaceBudget) -> Result<()> {
    let old = read_json::<Reserve>(&l.reserve_record())?.filter(|r| !r.released);
    let had = |dev: u64| -> Option<(PathBuf, u64)> {
        old.as_ref()?.files.iter().find(|(f, d, _)| *d == dev && f.exists()).map(|(f, _, b)| (f.clone(), *b))
    };
    let mut r = Reserve { format: FORMAT, budget: budget.clone(), files: Vec::new(), released: false };
    let mut short = Vec::new();
    for (dev, (on, bytes)) in &budget.needs {
        let (file, from) = match had(*dev) {
            Some((f, b)) => (f, b),
            None => (reserve_file_for(l, *dev, on)?, 0),
        };
        match resize(&file, from, *bytes) {
            Ok(()) => r.files.push((file, *dev, *bytes)),
            Err(e) => {
                if from > 0 {
                    r.files.push((file, *dev, from));
                } else {
                    let _ = std::fs::remove_file(&file);
                }
                short.push(format!("{} of {} bytes on the file system of {} ({e:#})", from, bytes, on.display()));
            }
        }
    }
    if let Some(old) = &old {
        for (f, dev, b) in &old.files {
            if r.files.iter().any(|(_, d, _)| d == dev) {
                continue;
            }
            if short.is_empty() {
                let _ = std::fs::remove_file(f);
            } else if f.exists() {
                r.files.push((f.clone(), *dev, *b));
            }
        }
    }
    write_json(&l.reserve_record(), &r)?;
    if !short.is_empty() {
        bail!("the space reserve for a rollback holds only {}", short.join("; "));
    }
    Ok(())
}

/// Resize the reserve file `path` from `from` to `to` allocated bytes. On
/// failure it keeps `from`.
fn resize(path: &Path, from: u64, to: u64) -> Result<()> {
    if from == 0 || !path.exists() {
        return allocate(path, to);
    }
    let f = std::fs::OpenOptions::new().write(true).open(path).with_context(|| format!("opening {}", path.display()))?;
    if to <= from {
        f.set_len(to)?;
        return f.sync_all().map_err(Into::into);
    }
    let grown = (|| -> Result<()> {
        let mut done = false;
        #[cfg(target_os = "macos")]
        {
            let mut fst = libc::fstore_t {
                fst_flags: libc::F_ALLOCATEALL,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: (to - from) as libc::off_t,
                fst_bytesalloc: 0,
            };
            // SAFETY: fcntl F_PREALLOCATE with a valid fstore_t on our descriptor.
            if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_PREALLOCATE, &mut fst) } == 0 {
                f.set_len(to)?;
                done = true;
            }
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: posix_fallocate on our own descriptor; it returns the
            // error number instead of setting errno.
            if unsafe { libc::posix_fallocate(f.as_raw_fd(), from as libc::off_t, (to - from) as libc::off_t) } == 0 {
                f.set_len(to)?;
                done = true;
            }
        }
        if !done {
            use std::io::{Seek, SeekFrom};
            let mut w = std::io::BufWriter::new(&f);
            w.seek(SeekFrom::Start(from))?;
            let chunk = vec![0u8; 1 << 20];
            let mut left = to - from;
            while left > 0 {
                let n = left.min(chunk.len() as u64) as usize;
                w.write_all(&chunk[..n]).with_context(|| format!("writing {}", path.display()))?;
                left -= n as u64;
            }
            w.flush()?;
        }
        f.sync_all()?;
        Ok(())
    })();
    if grown.is_err() {
        let _ = f.set_len(from);
        let _ = f.sync_all();
    }
    grown
}

/// The reserved bytes per file system that a release would free.
pub fn reserve_credit(l: &Layout) -> BTreeMap<u64, u64> {
    let mut out = BTreeMap::new();
    if let Ok(Some(r)) = read_json::<Reserve>(&l.reserve_record()) {
        for (f, dev, bytes) in &r.files {
            if !r.released && f.exists() {
                *out.entry(*dev).or_insert(0) += *bytes;
            }
        }
    }
    out
}

/// Delete the reserve files and keep their record, so an aborted rollback
/// can allocate them again ([`reinstate_reserve`]).
pub fn release_reserve(l: &Layout) -> Result<()> {
    let Some(mut r) = read_json::<Reserve>(&l.reserve_record())? else { return Ok(()) };
    for (f, _, _) in &r.files {
        match std::fs::remove_file(f) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", f.display())),
        }
    }
    r.released = true;
    write_json(&l.reserve_record(), &r)
}

/// Allocate a released reserve again (a rollback that did not start).
pub fn reinstate_reserve(l: &Layout) -> Result<()> {
    match read_json::<Reserve>(&l.reserve_record())? {
        Some(r) if r.released => set_reserve(l, &r.budget),
        _ => Ok(()),
    }
}

/// Delete the reserve and its record (the window ended).
pub fn drop_reserve(l: &Layout) -> Result<()> {
    release_reserve(l)?;
    match std::fs::remove_file(l.reserve_record()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", l.reserve_record().display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_by_rename_gives_a_new_inode_and_cleans_up_on_failure() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::write(&src, b"new").unwrap();
        let dest = t.path().join("release/nucleus");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"old").unwrap();
        let before = std::fs::metadata(&dest).unwrap().ino();
        replace_by_rename(&src, &dest, |_| Ok(())).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert_ne!(std::fs::metadata(&dest).unwrap().ino(), before);

        std::fs::write(&src, b"newer").unwrap();
        assert!(replace_by_rename(&src, &dest, |_| bail!("bad signature")).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"new", "a failed check leaves the file unchanged");
        let names: Vec<_> = std::fs::read_dir(dest.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "no temporary file left: {names:?}");
    }

    #[test]
    fn try_acquire_sees_a_held_lock() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("x.lock");
        let held = FileLock::try_acquire(&p).unwrap();
        assert!(held.is_some());
        assert!(FileLock::try_acquire(&p).unwrap().is_none());
        drop(held);
        // A child forked by a concurrent test holds a copy of the descriptor
        // until it execs (the descriptor is close-on-exec), so the release
        // can be seen a moment later.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while FileLock::try_acquire(&p).unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "the lock was not released");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
