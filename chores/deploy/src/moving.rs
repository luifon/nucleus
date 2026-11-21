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
//! replaced database kept) and verifies them. It stays fenced: the state is
//! installed in **standby**, and the import prints a receipt.
//!
//! **Who holds the control plane.** Only a live control plane exports
//! ([`live_state`]: its latest move record is an import that went live, or an
//! export it reopened), and an import never runs on a live control plane
//! (review M-A). The machine that runs the control plane before any move
//! says so once with `nucleus deploy move init --first-control-plane`, which
//! writes the genesis record (`memory/moved-in/genesis.json`).
//!
//! **The hand-over (review r4 M1, M2).** Nothing secret travels: the source
//! signs which one target goes live.
//! 1. `export` (the live source) makes a one-move Ed25519 key pair. The
//!    private key stays on the source (`memory/moved-out/<id>/hand-over.key`,
//!    0600, in the move's folder, which the ADR-040 hook refuses to sessions;
//!    the bundle never carries it). The public key and the move id go into
//!    the bundle's manifest.
//! 2. `import` (the target) runs every check, installs the state in standby
//!    and prints a receipt ([`Receipt`]): the move id, this machine's id
//!    (`memory/machine-id`, recorded once, never moved), the SHA-256 of the
//!    bundle's manifest and of the state it installed.
//! 3. `hand-over confirm` (the source) takes the receipt, checks the move id
//!    and the manifest hash against its export and that no target was
//!    confirmed for this move before, records `handed` (with that target),
//!    which fences it for good for this move, signs (move id, target id,
//!    receipt hash), deletes the private key and prints the signature: the
//!    go-live code. It signs at most once per move; the same receipt prints
//!    the same code again.
//! 4. `live --move-id` (the target) verifies the code with the public key of
//!    the manifest it imported, for its own machine id and its own receipt
//!    (the state it holds now), and only then goes live: a new authorization
//!    epoch, the import record, the fence lifted.
//!
//! A second target, a copied bundle or a copied go-live code never goes
//! live: the code names one target and one installed state, and the source
//! signs once. A target in standby that will never go live (the source
//! reopened) is cleared with `discard`.
//!
//! The source decides once, atomically (`decision.json`, published with a
//! hard link so it is never seen half-written, review r4 L2): `hand-over
//! confirm` records `handed`; `reopen` records `reopened` and deletes the
//! private key. So `reopen` is possible only while no confirm was recorded;
//! after it the rollback is the reverse move.
//!
//! **retire** (source, once the target runs): the source stays a machine of
//! its own (the Mac becomes a node), so its node jobs must be able to start.
//! Refused unless the source signed the go-live code, this machine's role is
//! `node`, no control job is installed or loaded here and no update window
//! is open. `retire` moves every file the bundle carried (the stale
//! databases and files, and a login state an interrupted export left in the
//! workspace) to `memory/moved-out/<id>/state/`, deletes the stale copy of
//! the login state, writes the retired marker
//! (`memory/control-plane-elsewhere.json`: the control-plane commands and
//! databases are refused here from now on, review N-M4) and lifts the fence.
//! The go-live code stays printable (`hand-over confirm` with the same
//! receipt), so a retire before the target went live strands nothing (review
//! r4 L1). A rollback after it is the reverse move with
//! `--set-aside-existing`; its go-live removes the marker.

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
/// the target the operator named (review H2, M2). 4: and the public key of
/// the move's one-time Ed25519 key pair, whose private key stays on the
/// source (review r4 M1; 3 carried a token hash and is refused).
pub const FORMAT: u32 = 4;
/// The move id of the genesis record (`memory/moved-in/genesis.json`): the
/// machine that ran the control plane before any move (review M-A).
pub const GENESIS: &str = "genesis";
/// The move's private key, in `memory/moved-out/<id>/` on the source until
/// it signed the go-live code (PKCS#8, 0600).
pub const KEY_FILE: &str = "hand-over.key";
/// The go-live code the source signed, in `memory/moved-out/<id>/`.
pub const SIG_FILE: &str = "go-live.sig";
/// The seed of this workspace's machine id (review r4 M2): random,
/// recorded the first time it takes part in a move, never moved.
pub const MACHINE_ID_PATH: &str = "memory/machine-id";
/// `memory/moved-in/<id>.manifest`: the manifest of an import in standby,
/// byte for byte (its public key verifies the go-live code).
const MANIFEST_EXT: &str = "manifest";
/// `memory/moved-in/<id>.receipt`: the receipt of an import in standby.
const RECEIPT_EXT: &str = "receipt";
/// `memory/moved-in/<id>.prev-fence`: see [`prev_fence_path`].
const PREV_FENCE_EXT: &str = "prev-fence";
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
pub const LOCAL_DIRS: &[&str] = &["writers.d", "node", "vault_sync", "compaction", "moved-out", "moved-in", "moved-aside", "swarm"];
/// Files under `memory/` that belong to this machine. The authorization
/// epoch is sealed with this machine's approvals key; the target starts its
/// own epoch. Per-machine databases (review M6): the vault sync ledger
/// (each machine's own conflicts; the primary's resolver writes it), the
/// vault search index (derived from this machine's copy of the vault), the
/// off-site backup observations (this machine's backup job), the backup's
/// and vault sync's watermarks (`machine_state.db`) and the index of this
/// machine's own session transcripts (review r4 L3).
pub const LOCAL_FILES: &[&str] = &[
    "machine-id",
    "writers.lock",
    "restore-in-progress.json",
    "move-fence.json",
    "authorization-epoch.json",
    "authorization-epoch.lock",
    "generations-location",
    "vault_sync.db",
    "vault_index.db",
    "backup_offsite.db",
    // Review r4 L3: this machine's job watermarks and the index of its own
    // transcripts.
    "machine_state.db",
    "session_index.db",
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
    /// The move's Ed25519 public key (base64): it verifies the go-live code
    /// the source signs for one target (review r4 M1).
    #[serde(default)]
    pub hand_over_public_key: String,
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

/// A move id as the export makes it (`<time>-<hex>`): letters, digits, `-`.
fn valid_move_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

thread_local! {
    static FAULT_AT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Tests only: make this thread's next pass through the named point fail
/// (`decision_before_publish`, `sig_before_publish`), as a kill there would.
pub fn fail_at_for_tests(point: Option<&str>) {
    FAULT_AT.with(|f| *f.borrow_mut() = point.map(str::to_string));
}

fn fault(point: &str) -> Result<()> {
    if FAULT_AT.with(|f| f.borrow().as_deref() == Some(point)) {
        bail!("stopped at {point} (test)");
    }
    Ok(())
}

/// Publish `bytes` at `path` unless a file is there (review r4 L2): write a
/// private temporary file, sync it, then hard-link it into place, which
/// fails when `path` exists. Of two concurrent callers exactly one wins, and
/// `path` is never seen empty or half-written. True when this call created
/// it.
fn publish_once(path: &Path, bytes: &[u8], point: &str) -> Result<bool> {
    let dir = path.parent().context("no parent")?;
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        random_hex(4)?
    ));
    let r = (|| -> Result<bool> {
        {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode_0600().open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        fault(point)?;
        match std::fs::hard_link(&tmp, path) {
            Ok(()) => {
                sync_dir(dir)?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e).with_context(|| format!("creating {}", path.display())),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    r
}

/// This workspace's machine id (review r4 M2): 32 hex characters derived
/// from a random seed recorded once in `memory/machine-id` (machine-local,
/// never moved), the host's own id (`/etc/machine-id` on Linux, the host
/// UUID on macOS) and the workspace's path. A copy of the seed into another
/// workspace or onto another host gives another id, so it cannot stand in
/// for the target a go-live code was signed for. (A clone of the whole host
/// and path is the same machine to this check.)
pub fn machine_id(root: &Path) -> Result<String> {
    let p = root.join(MACHINE_ID_PATH);
    let valid = |t: &str| t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit());
    let seed = match std::fs::read_to_string(&p) {
        Ok(t) if valid(t.trim()) => t.trim().to_string(),
        Ok(t) => bail!("{} holds `{}`, not a machine id seed; fix or remove it", p.display(), t.trim()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            publish_once(&p, random_hex(16)?.as_bytes(), "machine_id")?;
            let t = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
            if !valid(t.trim()) {
                bail!("{} is not a machine id seed", p.display());
            }
            t.trim().to_string()
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
    };
    let where_ = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    Ok(sha256_hex(&format!("nucleus-machine-id-v1\n{seed}\n{}\n{}", host_id(), where_.display()))[..32].to_string())
}

/// The host's own id, or "" where none can be read.
fn host_id() -> String {
    #[cfg(target_os = "macos")]
    {
        let mut uuid = [0u8; 16];
        let wait = libc::timespec { tv_sec: 1, tv_nsec: 0 };
        // SAFETY: gethostuuid writes 16 bytes into uuid.
        if unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &wait) } == 0 {
            return uuid.iter().map(|b| format!("{b:02x}")).collect();
        }
        String::new()
    }
    #[cfg(not(target_os = "macos"))]
    {
        for f in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
            if let Ok(t) = std::fs::read_to_string(f) {
                if !t.trim().is_empty() {
                    return t.trim().to_string();
                }
            }
        }
        String::new()
    }
}

/// What the target's import prints once the state is installed in standby
/// (review r4 M1, M2): the source signs its hash for this one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub move_id: String,
    /// The target's [`machine_id`].
    pub target_id: String,
    /// SHA-256 of the bundle's `manifest.json` (32 hex characters).
    pub manifest: String,
    /// SHA-256 of the state the import installed (32 hex characters).
    pub state: String,
}

const RECEIPT_TAG: &str = "nucleus-move-receipt";

impl Receipt {
    /// One line, typed or pasted on the source.
    pub fn text(&self) -> String {
        format!("{RECEIPT_TAG}:{}:{}:{}:{}", self.move_id, self.target_id, self.manifest, self.state)
    }

    /// A receipt as the operator typed or pasted it (white space ignored).
    pub fn parse(text: &str) -> Result<Receipt> {
        let t: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let parts: Vec<&str> = t.split(':').collect();
        let hex = |s: &str, n: usize| s.len() == n && s.chars().all(|c| c.is_ascii_hexdigit());
        match parts.as_slice() {
            [tag, id, target, manifest, state]
                if *tag == RECEIPT_TAG && valid_move_id(id) && hex(target, 32) && hex(manifest, 32) && hex(state, 32) =>
            {
                Ok(Receipt {
                    move_id: id.to_string(),
                    target_id: target.to_ascii_lowercase(),
                    manifest: manifest.to_ascii_lowercase(),
                    state: state.to_ascii_lowercase(),
                })
            }
            _ => bail!("this is not a move receipt (`{RECEIPT_TAG}:<move id>:<target>:<manifest>:<state>`, as the import printed it)"),
        }
    }

    /// The hash the source signs.
    pub fn hash(&self) -> String {
        sha256_hex(&self.text())
    }
}

/// What the go-live code signs: one move, one target, one receipt.
pub fn go_live_message(move_id: &str, target_id: &str, receipt_hash: &str) -> String {
    format!("nucleus-move-go-live-v1\n{move_id}\n{target_id}\n{receipt_hash}")
}

/// The first 32 hex characters of the SHA-256 of a file.
fn short_sha_file(p: &Path) -> Result<String> {
    Ok(sha256_file(p)?.1[..32].to_string())
}

/// SHA-256 (32 hex characters) of the state `m` installed under `root`, read
/// back from disk: every entry's path, size and content hash, in order.
pub fn state_hash(root: &Path, m: &BundleManifest) -> Result<String> {
    let mut entries: Vec<&Entry> = m.entries.iter().collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let mut h = Sha256::new();
    for e in entries {
        let (bytes, sha) = sha256_file(&root.join(&e.path))?;
        h.update(format!("{}\n{bytes}\n{sha}\n", e.path).as_bytes());
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_string())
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
fn refuse_swarm_move(root: &Path) -> Result<()> {
    let (config, _, _) = nucleus_core::config::load_swarm(root)?;
    anyhow::ensure!(!config.enabled, "legacy control-plane moves copy WhatsApp credentials; a swarm keeps each device on its own machine and uses swarm clone/return instead");
    Ok(())
}

pub fn scan(root: &Path) -> Result<Plan> {
    refuse_swarm_move(root)?;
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
    /// Its latest move record is an import that went live, or an export that
    /// was reopened (a reopen restores the state before the export), and
    /// nothing fences it.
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
            "in" if root.join(MOVED_IN).join(format!("{}.{RECEIPT_EXT}", f.move_id)).exists() => LiveState::Standby(format!(
                "imported move {} in standby: it goes live with `nucleus deploy move live --move-id {}` and the source's go-live code",
                f.move_id, f.move_id
            )),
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
            "in" => format!(
                "an import of move {} is in standby or did not finish here (since {}); finish it (`deploy move live`) or `deploy move discard` it",
                f.move_id, f.since
            ),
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
        format!("write {MOVED_OUT}/<id>/manifest.json, move.json and {KEY_FILE} (the move's private key, 0600; never in the bundle)"),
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
    let gate = Gate { kind: None, exempt: Vec::new(),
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
    // Review r4 M1: the move's one-time key pair. The private key stays here.
    let key = match nucleus_core::node::sign::Signer::generate()
        .and_then(|k| nucleus_core::node::sign::Signer::from_pkcs8(&k).map(|s| (k, s.public_key_b64())))
    {
        Ok(k) => k,
        Err(e) => return Err(undo_copy(&root, e)),
    };
    let meta = Meta { id: id.clone(), seq, parent: parent_move, target: opts.target.trim().to_string(), key: key.0, public_key: key.1 };
    let manifest = match copy_out(&root, bundle, &meta, opts.hook) {
        Ok(m) => m,
        Err(e) => return Err(undo_copy(&root, e)),
    };
    match fence_out(&root, bundle, &manifest, &meta.key, opts.hook) {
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
    /// The private key (PKCS#8): stays on this machine.
    key: Vec<u8>,
    /// Its public key (base64): goes into the manifest.
    public_key: String,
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
        hand_over_public_key: meta.public_key.clone(),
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
fn fence_out(root: &Path, bundle: &Path, m: &BundleManifest, key: &[u8], hook: Hook) -> std::result::Result<(), FenceError> {
    let aside = root.join(MOVED_OUT).join(&m.move_id);
    let auth = root.join(AUTH_DIR);
    let auth_aside = aside.join("whatsapp-auth");
    let records = || -> Result<()> {
        std::fs::create_dir_all(root.join(MOVED_OUT))?;
        std::fs::create_dir(&aside).with_context(|| format!("creating {}", aside.display()))?;
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o700))?;
        {
            // Review r4 M1: the private key, 0600 in the move's 0700 folder
            // (refused to sessions by the ADR-040 hook, never in a bundle).
            let kp = aside.join(KEY_FILE);
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode_0600()
                .open(&kp)
                .with_context(|| format!("creating {}", kp.display()))?;
            f.write_all(key)?;
            f.sync_all()?;
        }
        // The bundle's manifest byte for byte: `hand-over confirm` compares
        // its hash with the receipt's.
        copy_private(&bundle.join(MANIFEST_FILE), &aside.join(MANIFEST_FILE))?;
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
    if !public_key_ok(&m.hand_over_public_key) {
        bail!("the bundle carries no hand-over public key; export it again with this version");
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

fn public_key_ok(b64: &str) -> bool {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(b64.trim()).is_ok_and(|k| k.len() == 32)
}

pub fn read_manifest(bundle: &Path) -> Result<BundleManifest> {
    let p = bundle.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&p).with_context(|| format!("reading {} (an export that did not finish has none)", p.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display()))
}

// ── import ─────────────────────────────────────────────────────────────────

pub struct ImportOptions {
    pub dry_run: bool,
    /// Move the target's own databases and login state aside instead of
    /// refusing (a homelab that ran tests before the move).
    pub set_aside_existing: bool,
    pub writer_timeout: Duration,
    /// The move id the operator confirms (printed by the dry run); the
    /// import itself refuses without it (review H2).
    pub move_id: Option<String>,
    /// Tests only: called at `before_lock` (after the checks, before the
    /// writers lock) and at `after_fence` (the fence is set, nothing
    /// installed yet) with the workspace root.
    pub hook: Option<fn(&str, &Path) -> Result<()>>,
}

#[derive(Debug)]
pub enum ImportOutcome {
    DryRun { manifest: BundleManifest, existing: Vec<String>, refusals: Vec<String>, changes: Vec<String> },
    /// Installed in standby (review r4 M1): the receipt goes to the source's
    /// `hand-over confirm`, whose go-live code `live --move-id` takes here.
    /// `again`: the import was already in standby, nothing changed.
    Standby { manifest: BundleManifest, receipt: Receipt, set_aside: Option<PathBuf>, notes: Vec<String>, again: bool },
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
/// or an import of this same move that did not finish or is in standby.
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

/// The source's binary, as the printed steps name it.
pub fn source_bin(m: &BundleManifest) -> String {
    let root = if m.source_root.is_empty() { "<workspace>".to_string() } else { m.source_root.clone() };
    format!("{root}/target/release/nucleus deploy move --root {root}")
}

/// The source's step: sign the go-live code for this receipt.
pub fn confirm_step(m: &BundleManifest, r: &Receipt) -> String {
    format!("{} hand-over confirm --move-id {} --receipt {}", source_bin(m), m.move_id, r.text())
}

/// The target's last step, with the code the source printed.
pub fn live_step(move_id: &str) -> String {
    format!("./target/release/nucleus deploy move live --move-id {move_id} --start")
}

/// The import command, as the target's operator runs it.
pub fn import_command(m: &BundleManifest, bundle: &Path) -> String {
    format!("./target/release/nucleus deploy move import --from {} --move-id {}", bundle.display(), m.move_id)
}

fn standby_manifest_path(root: &Path, move_id: &str) -> PathBuf {
    root.join(MOVED_IN).join(format!("{move_id}.{MANIFEST_EXT}"))
}

fn receipt_path(root: &Path, move_id: &str) -> PathBuf {
    root.join(MOVED_IN).join(format!("{move_id}.{RECEIPT_EXT}"))
}

/// The `out` fence a returning import of `move_id` replaced with its `in`
/// fence (review r5 M1): `discard` puts it back, so the machine is fenced by
/// its own export again (and `retire` of that export still works).
fn prev_fence_path(root: &Path, move_id: &str) -> PathBuf {
    root.join(MOVED_IN).join(format!("{move_id}.{PREV_FENCE_EXT}"))
}

/// The receipt of the import of `move_id` that is in standby here, as it
/// holds now: this machine's id, the imported manifest and the state on
/// disk. Errors when the import is not in standby here.
fn standby_receipt(root: &Path, move_id: &str) -> Result<(BundleManifest, Receipt)> {
    let mp = standby_manifest_path(root, move_id);
    let text = std::fs::read_to_string(&mp).with_context(|| format!("move {move_id} is not imported in standby here (no {})", mp.display()))?;
    let m: BundleManifest = serde_json::from_str(&text).with_context(|| format!("parsing {}", mp.display()))?;
    if m.move_id != move_id {
        bail!("{} names move {}", mp.display(), m.move_id);
    }
    let r = Receipt { move_id: move_id.to_string(), target_id: machine_id(root)?, manifest: short_sha_file(&mp)?, state: state_hash(root, &m)? };
    Ok((m, r))
}

/// The stale login copy of the export that fenced this machine out, which a
/// returning move deletes once it goes live (review N-L7).
fn stale_export(root: &Path, move_id: &str) -> Option<String> {
    let recs = records(root).ok()?;
    recs.iter()
        .rev()
        .find(|r| r.direction == "out" && r.reopened_at.is_none() && r.move_id != move_id)
        .map(|r| r.move_id.clone())
        .filter(|x| root.join(MOVED_OUT).join(x).join("whatsapp-auth").exists())
}

/// What an import changes, for the dry run (ADR-041).
fn import_changes(m: &BundleManifest, existing: &[String], stale: Option<&str>) -> Vec<String> {
    let mut c = Vec::new();
    if !existing.is_empty() {
        c.push(format!("move this machine's own {} to {MOVED_ASIDE}/<time>/ (nothing is deleted)", existing.join(", ")));
    }
    c.push(format!(
        "install {} file(s) from the bundle (databases, files under memory/, the login state in {AUTH_DIR}) in standby: this machine stays fenced",
        m.entries.len()
    ));
    c.push("delete the -wal, -shm and -journal files of each database the bundle replaces (after the set-aside above)".into());
    c.push(format!("write {MOVED_IN}/<id>.{MANIFEST_EXT} and <id>.{RECEIPT_EXT}; print the receipt for the source's `hand-over confirm`"));
    c.push(format!(
        "later, `deploy move live --move-id <id>` with the source's go-live code: start a new authorization epoch, write {MOVED_IN}/<id>.json, \
         remove {} if present, lift the fence",
        restore_gate::ELSEWHERE_PATH
    ));
    if let Some(x) = stale {
        c.push(format!("DELETE {MOVED_OUT}/{x}/whatsapp-auth at the go-live (the stale login copy of the export that fenced this machine)"));
    }
    c
}

pub fn import(root: &Path, bundle: &Path, opts: &ImportOptions) -> Result<ImportOutcome> {
    let root = canonical_root(root)?;
    refuse_swarm_move(&root)?;
    let manifest = read_manifest(bundle)?;
    verify_bundle(bundle, &manifest)?;
    let id = manifest.move_id.clone();
    let mut refusals = Vec::new();
    let (returning, resuming) = sequence_refusals(&root, &manifest, &mut refusals)?;
    // Already installed in standby: the receipt again (it was lost), as long
    // as the bundle is the one installed and nothing changed since.
    if resuming && receipt_path(&root, &id).exists() {
        let (m, r) = standby_receipt(&root, &id)?;
        if r.manifest != short_sha_file(&bundle.join(MANIFEST_FILE))? {
            bail!("move {id} is in standby here from another bundle (its manifest differs); `deploy move discard --move-id {id}` first");
        }
        let stored = std::fs::read_to_string(receipt_path(&root, &id))?;
        if stored.trim() != r.text() {
            bail!("the state installed in standby for move {id} changed since the import; `deploy move discard --move-id {id}` and import again");
        }
        if opts.dry_run {
            return Ok(ImportOutcome::DryRun {
                manifest: m,
                existing: Vec::new(),
                refusals: Vec::new(),
                changes: vec!["nothing: the import is in standby here already; it prints its receipt again".into()],
            });
        }
        return Ok(ImportOutcome::Standby { manifest: m, receipt: r, set_aside: None, notes: Vec::new(), again: true });
    }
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
    let stale = stale_export(&root, &id);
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
    if !refusals.is_empty() {
        bail!("the import cannot run now:\n{}", refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"));
    }
    let target_id = machine_id(&root)?;

    if let Some(h) = opts.hook {
        h("before_lock", &root)?;
    }
    let txn = format!("{GATE_IN}{id}");
    let gate = Gate { kind: None, exempt: Vec::new(),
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
        // Review r5 M1: keep the `out` fence this import replaces, so a
        // `discard` puts it back. Written before the `in` fence; a run
        // resumed under its own `in` fence keeps the copy it made first.
        let pf = prev_fence_path(&root, &id);
        match restore_gate::fence(&root) {
            Some(f) if f.direction == "in" && f.move_id == id => {}
            Some(f) if f.direction == "out" => {
                std::fs::create_dir_all(root.join(MOVED_IN))?;
                write_json(&pf, &f)?;
                sync_dir(&root.join(MOVED_IN))?;
            }
            Some(f) => bail!("this machine is fenced by {} ({})", f.txn(), f.reason),
            None => match std::fs::remove_file(&pf) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("removing {}", pf.display())),
            },
        }
        restore_gate::set_fence(
            &root,
            &Fence {
                move_id: id.clone(),
                direction: "in".into(),
                seq: manifest.seq,
                peer: manifest.source_host.clone(),
                since: now(),
                reason: format!(
                    "the control plane is moving in (ADR-047 move {id}): in standby until `nucleus deploy move live --move-id {id}` \
                     with the source's go-live code; run the same import again if it was interrupted"
                ),
            },
        )?;
        if let Some(h) = opts.hook {
            h("after_fence", &root)?;
        }
        let (aside, notes) = install(&root, bundle, &manifest, &existing)?;
        // The imported manifest, byte for byte, then the receipt: the
        // receipt's presence is what marks the standby.
        std::fs::create_dir_all(root.join(MOVED_IN))?;
        let mp = standby_manifest_path(&root, &id);
        let _ = std::fs::remove_file(&mp);
        copy_private(&bundle.join(MANIFEST_FILE), &mp)?;
        let receipt = Receipt { move_id: id.clone(), target_id: target_id.clone(), manifest: short_sha_file(&mp)?, state: state_hash(&root, &manifest)? };
        let rp = receipt_path(&root, &id);
        let tmp = rp.with_extension(format!("{RECEIPT_EXT}.tmp"));
        {
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode_0600().open(&tmp)?;
            f.write_all(receipt.text().as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &rp).with_context(|| format!("writing {}", rp.display()))?;
        sync_dir(&root.join(MOVED_IN))?;
        Ok((aside, notes, receipt))
    })();
    let (set_aside, notes, receipt) = match result {
        Ok(r) => r,
        Err(e) => {
            restore_gate::release_exclusive(&root);
            if restore_gate::fence(&root).is_none_or(|f| f.move_id != id) {
                // Nothing was installed: the fence was not set.
                let _ = restore_gate::open_if_own(&root, &txn);
                return Err(e.context("the import did not start; nothing changed (run it again)"));
            }
            return Err(e.context("the import did not finish; this machine stays fenced, run the same import again"));
        }
    };
    // The transient gate opens; the fence keeps this machine in standby.
    let opened = restore_gate::open(&root, &txn);
    restore_gate::release_exclusive(&root);
    opened.context("the import installed everything in standby, but its transient gate could not be removed; `nucleus deploy move abort --txn` names the next step")?;
    Ok(ImportOutcome::Standby { manifest, receipt, set_aside, notes, again: false })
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

fn install(root: &Path, bundle: &Path, m: &BundleManifest, existing: &[String]) -> Result<(Option<PathBuf>, Vec<String>)> {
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
    Ok((aside, notes))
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
    /// `handed` (`hand-over confirm` for one target's receipt, review r4 M1)
    /// or `reopened`.
    pub decision: String,
    pub at: String,
    /// `handed`: the target's machine id, from its receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// `handed`: the SHA-256 of the receipt the source signs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_sha256: Option<String>,
}

pub fn decision(root: &Path, move_id: &str) -> Result<Option<Decision>> {
    let p = root.join(MOVED_OUT).join(move_id).join(DECISION_FILE);
    match std::fs::read_to_string(&p) {
        Ok(t) => Ok(Some(serde_json::from_str(&t).with_context(|| format!("parsing {}", p.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Record `want` as the decision of `move_id` if there is none yet. Of a
/// concurrent confirm and reopen exactly one wins, and an interrupted write
/// never leaves a partial `decision.json` behind (review r4 L2:
/// [`publish_once`]). Returns the decision that holds afterwards.
fn decide_once(root: &Path, move_id: &str, want: Decision) -> Result<Decision> {
    let p = root.join(MOVED_OUT).join(move_id).join(DECISION_FILE);
    if publish_once(&p, serde_json::to_string_pretty(&want)?.as_bytes(), "decision_before_publish")? {
        return Ok(want);
    }
    decision(root, move_id)?.with_context(|| format!("{} vanished", p.display()))
}

/// What `hand-over confirm` gives the operator.
#[derive(Debug, Clone)]
pub struct GoLive {
    /// The go-live code (the Ed25519 signature, base64).
    pub code: String,
    pub target_id: String,
    /// The code was signed before (the same receipt again).
    pub again: bool,
}

fn key_path(root: &Path, move_id: &str) -> PathBuf {
    root.join(MOVED_OUT).join(move_id).join(KEY_FILE)
}

fn sig_path(root: &Path, move_id: &str) -> PathBuf {
    root.join(MOVED_OUT).join(move_id).join(SIG_FILE)
}

fn delete_key(root: &Path, move_id: &str) -> Result<bool> {
    let p = key_path(root, move_id);
    match std::fs::remove_file(&p) {
        Ok(()) => {
            sync_dir(p.parent().unwrap_or(root))?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("deleting {}", p.display())),
    }
}

/// The source's step (review r4 M1, M2, L1): the target's import installed
/// the state in standby and printed `receipt`. Checks the move id and that
/// the receipt names the bundle this machine exported, records `handed` for
/// that one target (once: from then on `reopen` is refused and no other
/// target is confirmed for this move), signs (move id, target id, receipt
/// hash), deletes the private key and returns the signature: the go-live
/// code. The same receipt again returns the same code (also after a
/// `retire`); any other receipt is refused.
pub fn hand_over_confirm(root: &Path, move_id: &str, receipt: &str) -> Result<GoLive> {
    let root = canonical_root(root)?;
    let r = Receipt::parse(receipt)?;
    if r.move_id != move_id {
        bail!("the receipt is for move {}, not {move_id}; nothing was recorded", r.move_id);
    }
    let dir = root.join(MOVED_OUT).join(move_id);
    // Fenced out by this export, or retired by it (to print the code again).
    let retired_by_it = restore_gate::elsewhere(&root).is_some_and(|e| e.move_id == move_id);
    let fenced = match fenced_out_by(&root, move_id) {
        Ok(_) => true,
        Err(e) if !retired_by_it => return Err(e),
        Err(_) => false,
    };
    let manifest_path = dir.join(MANIFEST_FILE);
    let manifest: BundleManifest = serde_json::from_str(
        &std::fs::read_to_string(&manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?,
    )
    .with_context(|| format!("parsing {}", manifest_path.display()))?;
    if short_sha_file(&manifest_path)? != r.manifest {
        bail!("the receipt names another bundle than the one this machine exported for move {move_id} (a changed or foreign manifest); nothing was recorded");
    }
    let receipt_sha = r.hash();
    let d = match decision(&root, move_id)? {
        Some(d) if d.decision == "handed" => d,
        Some(d) => bail!("move {move_id} was {} here at {}; its bundle never goes live", d.decision, d.at),
        None => {
            if !fenced {
                bail!("move {move_id} was never confirmed here");
            }
            if auth_present(&root) {
                bail!(
                    "{AUTH_DIR} is not empty here although move {move_id} fenced this machine (an export interrupted before the login left); \
                     `nucleus deploy move abort --txn move-out-{move_id}` puts it aside, or `reopen` brings the move back"
                );
            }
            if !key_path(&root, move_id).exists() {
                bail!("move {move_id} has no private key here ({}): exported by an older version, or reopened; it never goes live", key_path(&root, move_id).display());
            }
            decide_once(
                &root,
                move_id,
                Decision { decision: "handed".into(), at: now(), target_id: Some(r.target_id.clone()), receipt_sha256: Some(receipt_sha.clone()) },
            )?
        }
    };
    if d.decision != "handed" {
        bail!("move {move_id} was {} here at {}; its bundle never goes live", d.decision, d.at);
    }
    if d.receipt_sha256.as_deref() != Some(receipt_sha.as_str()) {
        bail!(
            "move {move_id} was confirmed at {} for another target (machine {}); a move goes live on one target only. \
             Discard the import on this target (`nucleus deploy move discard --move-id {move_id}` there)",
            d.at,
            d.target_id.as_deref().unwrap_or("unknown")
        );
    }
    let message = go_live_message(move_id, &r.target_id, &receipt_sha);
    let sp = sig_path(&root, move_id);
    if let Ok(code) = std::fs::read_to_string(&sp) {
        let code = code.trim().to_string();
        if !nucleus_core::node::sign::verify(&manifest.hand_over_public_key, &message, &code) {
            bail!("{} does not verify for this receipt; it was changed by hand", sp.display());
        }
        delete_key(&root, move_id)?;
        return Ok(GoLive { code, target_id: r.target_id, again: true });
    }
    let kp = key_path(&root, move_id);
    let signer = nucleus_core::node::sign::Signer::load(&kp)
        .with_context(|| format!("move {move_id}: the private key is gone ({}), and no go-live code was signed", kp.display()))?;
    if signer.public_key_b64() != manifest.hand_over_public_key {
        bail!("{} is not the key of move {move_id}", kp.display());
    }
    let code = signer.sign(&message);
    if !publish_once(&sp, code.as_bytes(), "sig_before_publish")? {
        // Another confirm of the same receipt signed first: Ed25519 is
        // deterministic, so it is the same code.
        let stored = std::fs::read_to_string(&sp)?;
        if stored.trim() != code {
            bail!("{} holds another code", sp.display());
        }
    }
    delete_key(&root, move_id)?;
    Ok(GoLive { code, target_id: r.target_id, again: false })
}

/// What `reopen` changes, for its dry run.
pub fn reopen_changes(move_id: &str) -> Vec<String> {
    vec![
        format!("record the decision `reopened` in {MOVED_OUT}/{move_id}/{DECISION_FILE} (a later `hand-over confirm` of this move is refused)"),
        format!("DELETE {MOVED_OUT}/{move_id}/{KEY_FILE} (no go-live code can ever be signed for this move: its bundle never goes live)"),
        format!("move {MOVED_OUT}/{move_id}/whatsapp-auth back to {AUTH_DIR}"),
        format!("record the reopen in {MOVED_OUT}/{move_id}/move.json"),
        format!("remove {} (the fence)", restore_gate::FENCE_PATH),
    ]
}

/// Undo an export on the source: the login state comes back and the fence
/// is lifted. Only while no `hand-over confirm` was recorded (review r4 M1):
/// once `handed` is recorded the target may go live, and the only way back is
/// the reverse move. The private key is deleted, so no target of this move
/// ever goes live. The operator names the target, which must be the one the
/// export recorded.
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
            "move {move_id} was handed over to {} at {at} (`hand-over confirm` signed its go-live code): this machine is not reopened. \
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
    let d = decide_once(&root, move_id, Decision { decision: "reopened".into(), at: now(), target_id: None, receipt_sha256: None })?;
    if d.decision == "handed" {
        return Err(handed(&d.at));
    }
    delete_key(&root, move_id).context("deleting the move's private key")?;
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

// ── go live (the target, with the source's code) ──────────────────────────

#[derive(Debug)]
pub struct LiveOutcome {
    pub epoch: u64,
    pub notes: Vec<String>,
}

/// What `live --move-id` changes, for its dry run.
pub fn go_live_changes(root: &Path, move_id: &str) -> Vec<String> {
    let mut c = vec![
        format!("verify the go-live code with the public key of {MOVED_IN}/{move_id}.{MANIFEST_EXT}, for this machine's id and the state installed now"),
        "start a new authorization epoch (ADR-043 §4)".into(),
        format!("write {MOVED_IN}/{move_id}.json (this machine holds the control plane from then on)"),
    ];
    if let Some(x) = stale_export(root, move_id) {
        c.push(format!("DELETE {MOVED_OUT}/{x}/whatsapp-auth (the stale login copy of the export that fenced this machine)"));
    }
    c.push(format!("remove {} if present", restore_gate::ELSEWHERE_PATH));
    c.push(format!("remove {} (the fence)", restore_gate::FENCE_PATH));
    c
}

/// The target's last step (review r4 M1, M2): the import of `move_id` is in
/// standby here; `code` is the go-live code the source's `hand-over confirm`
/// printed for this machine's receipt. Verified with the public key of the
/// manifest this machine imported, over this machine's own id and the
/// receipt of the state it holds now; only then this machine goes live.
pub fn go_live(root: &Path, move_id: &str, code: &str, writer_timeout: Duration) -> Result<LiveOutcome> {
    let root = canonical_root(root)?;
    match restore_gate::fence(&root) {
        Some(f) if f.direction == "in" && f.move_id == move_id => {}
        Some(f) => bail!("this machine is fenced by {}, not by the import of move {move_id}", f.txn()),
        None => bail!("this machine is not fenced by an import of move {move_id} (`nucleus deploy move status`)"),
    }
    let txn = format!("{GATE_IN}{move_id}");
    if let Some(g) = restore_gate::gate_file(&root).filter(|g| g.txn != txn) {
        bail!("the restore gate is closed by {} ({}); wait for it to end", g.txn, g.reason);
    }
    if !receipt_path(&root, move_id).exists() {
        bail!("the import of move {move_id} did not finish here: run the same import again (it prints the receipt)");
    }
    let (manifest, r) = standby_receipt(&root, move_id)?;
    let stored = std::fs::read_to_string(receipt_path(&root, move_id))?;
    if stored.trim() != r.text() {
        bail!(
            "the state of move {move_id} changed since its import printed the receipt (or this is another machine): it does not go live. \
             `nucleus deploy move discard --move-id {move_id}` and import again"
        );
    }
    let message = go_live_message(move_id, &r.target_id, &r.hash());
    if !nucleus_core::node::sign::verify(&manifest.hand_over_public_key, &message, code) {
        bail!(
            "the go-live code does not belong to this machine's import of move {move_id} (another target's, another move's, or mistyped); \
             nothing changed. The source prints it with `hand-over confirm` and this machine's receipt"
        );
    }
    let mut refusals = generations_busy(&root);
    refusals.extend(busy(&root)?);
    if !refusals.is_empty() {
        bail!("this machine cannot go live now:\n{}", refusals.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n"));
    }
    let gate = Gate { kind: None, exempt: Vec::new(), txn: txn.clone(), since: now(), reason: format!("the control plane goes live here (ADR-047 move {move_id})") };
    if let Err(e) = restore_gate::acquire_exclusive_for_move(&root, &gate, writer_timeout) {
        restore_gate::release_exclusive(&root);
        return Err(e.context("taking the writers lock"));
    }
    let stale = stale_export(&root, move_id);
    let r = (|| -> Result<LiveOutcome> {
        let mut notes = Vec::new();
        let epoch = nucleus_core::authz_epoch::bump(&root, &format!("the control plane moved in (ADR-047 move {move_id})"))
            .context("starting a new authorization epoch")?;
        write_json(
            &root.join(MOVED_IN).join(format!("{move_id}.json")),
            &MoveRecord {
                move_id: move_id.to_string(),
                direction: "in".into(),
                at: now(),
                other: manifest.source_host.clone(),
                entries: manifest.entries.len(),
                seq: manifest.seq,
                parent: manifest.parent.clone(),
                peer: manifest.source_host.clone(),
                reopened_at: None,
                set_aside: None,
            },
        )?;
        // The copy of a returning import's replaced fence (review r5 M1) is
        // no longer needed: the machine is live, `discard` is refused.
        match std::fs::remove_file(prev_fence_path(&root, move_id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => notes.push(format!("could not delete {}: {e}", prev_fence_path(&root, move_id).display())),
        }
        if let Some(x) = &stale {
            let dir = root.join(MOVED_OUT).join(x);
            match std::fs::remove_dir_all(dir.join("whatsapp-auth")) {
                Ok(()) => notes.push(format!("deleted {MOVED_OUT}/{x}/whatsapp-auth (stale)")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => notes.push(format!("could not delete {}: {e}", dir.join("whatsapp-auth").display())),
            }
        }
        restore_gate::clear_elsewhere(&root)?;
        restore_gate::clear_fence(&root, move_id)?;
        restore_gate::open(&root, &txn)?;
        Ok(LiveOutcome { epoch, notes })
    })();
    restore_gate::release_exclusive(&root);
    r.context("going live failed half-way; run the same `deploy move live` again")
}

/// The `out` fence the import of `move_id` replaced, if it was a returning
/// import (review r5 M1). A copy that cannot be read, or that is not an
/// `out` fence, refuses the discard: lifting the fence instead would leave
/// a machine that was fenced unfenced.
fn prev_fence(root: &Path, move_id: &str) -> Result<Option<Fence>> {
    let p = prev_fence_path(root, move_id);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
    };
    let f: Fence = serde_json::from_str(&text).with_context(|| format!("parsing {}; the discard puts this fence back", p.display()))?;
    if f.direction != "out" || f.move_id == move_id || !valid_move_id(&f.move_id) {
        bail!("{} holds {}, not the fence of an earlier export; the discard puts that fence back", p.display(), f.txn());
    }
    Ok(Some(f))
}

/// What `discard` changes, for its dry run. `prev` is the export fence a
/// returning import replaced.
pub fn discard_changes(move_id: &str, prev: Option<&Fence>) -> Vec<String> {
    let mut c = vec![
        format!("move every file the import of move {move_id} installed (and the login state) to {MOVED_ASIDE}/<time>-discarded-{move_id}/"),
        format!("move {MOVED_IN}/{move_id}.{MANIFEST_EXT} and .{RECEIPT_EXT} there too (this import never goes live)"),
    ];
    match prev {
        Some(f) => c.push(format!(
            "put back the fence of this machine's own export of move {} (it was fenced by it before the import); `retire --move-id {}` or a later reverse move goes on from there",
            f.move_id, f.move_id
        )),
        None => c.push(format!("remove {} (the fence); this machine reads standby as before the import", restore_gate::FENCE_PATH)),
    }
    c.push(format!("this machine's own state set aside by the import stays in {MOVED_ASIDE}/<earlier time>/"));
    c.push(format!(
        "if the source already confirmed this machine's receipt (`hand-over confirm`), do not discard: run `live --move-id {move_id}` with its code. \
         After a discard, the same bundle imported again gives the same receipt, so that code still fits"
    ));
    c
}

/// Clear an import of `move_id` that never went live here (the source
/// reopened, or confirmed another target): its files go to
/// `memory/moved-aside/<time>-discarded-<id>/` and the fence is lifted. A
/// machine fenced by its own export before the import (a returning move)
/// was not live then either: it reads standby afterwards.
pub fn discard(root: &Path, move_id: &str, dry_run: bool, writer_timeout: Duration) -> Result<Vec<String>> {
    let root = canonical_root(root)?;
    match restore_gate::fence(&root) {
        Some(f) if f.direction == "in" && f.move_id == move_id => {}
        Some(f) => bail!("this machine is fenced by {}, not by an import of move {move_id}", f.txn()),
        None => bail!("this machine has no import of move {move_id} to discard (it is not fenced by one)"),
    }
    if root.join(MOVED_IN).join(format!("{move_id}.json")).exists() {
        bail!("move {move_id} went live here; the way back is a move, not a discard");
    }
    let txn = format!("{GATE_IN}{move_id}");
    if let Some(g) = restore_gate::gate_file(&root).filter(|g| g.txn != txn) {
        bail!("the restore gate is closed by {} ({}); wait for it to end", g.txn, g.reason);
    }
    let prev = prev_fence(&root, move_id)?;
    if dry_run {
        return Ok(discard_changes(move_id, prev.as_ref()));
    }
    let busy = busy(&root)?;
    if !busy.is_empty() {
        bail!("{}", busy.join("; "));
    }
    let gate = Gate { kind: None, exempt: Vec::new(), txn: txn.clone(), since: now(), reason: format!("discarding the import of ADR-047 move {move_id}") };
    if let Err(e) = restore_gate::acquire_exclusive_for_move(&root, &gate, writer_timeout) {
        restore_gate::release_exclusive(&root);
        return Err(e.context("taking the writers lock"));
    }
    let r = (|| -> Result<Vec<String>> {
        let dir = root.join(MOVED_ASIDE).join(format!("{}-discarded-{move_id}", chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ")));
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let mut moved = Vec::new();
        let mp = standby_manifest_path(&root, move_id);
        let entries: Vec<String> = match std::fs::read_to_string(&mp).ok().and_then(|t| serde_json::from_str::<BundleManifest>(&t).ok()) {
            Some(m) => m.entries.iter().filter(|e| e.kind != Kind::Auth).map(|e| e.path.clone()).collect(),
            None => Vec::new(),
        };
        let mut paths = entries;
        if auth_present(&root) {
            paths.push(AUTH_DIR.to_string());
        }
        for rel in paths {
            let from = root.join(&rel);
            let to = dir.join(&rel);
            if let Some(p) = to.parent() {
                std::fs::create_dir_all(p)?;
            }
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let mut f = from.as_os_str().to_owned();
                f.push(suffix);
                let mut t = to.as_os_str().to_owned();
                t.push(suffix);
                match std::fs::rename(&f, &t) {
                    Ok(()) => {
                        if suffix.is_empty() {
                            moved.push(rel.clone());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("moving {rel} aside")),
                }
            }
        }
        for p in [mp, receipt_path(&root, move_id)] {
            if p.exists() {
                std::fs::rename(&p, dir.join(p.file_name().unwrap_or_default()))?;
            }
        }
        sync_dir(&root.join(MOVED_IN)).ok();
        let mut out = vec![format!("moved {} file(s) to {}", moved.len(), dir.display())];
        // Review r5 M1: a returning import replaced this machine's own `out`
        // fence; it comes back (one rename replaces the `in` fence, so the
        // machine is never unfenced in between).
        match prev {
            Some(f) => {
                restore_gate::set_fence(&root, &f)?;
                let pf = prev_fence_path(&root, move_id);
                std::fs::rename(&pf, dir.join(pf.file_name().unwrap_or_default()))?;
                sync_dir(&root.join(MOVED_IN)).ok();
                out.push(format!("fenced by the export of move {} again (`retire` or the reverse move from here)", f.move_id));
            }
            None => restore_gate::clear_fence(&root, move_id)?,
        }
        restore_gate::open_if_own(&root, &txn)?;
        out.push(format!(
            "if the source had already confirmed this machine's receipt (`hand-over confirm`), import the same bundle again: \
             it prints the same receipt, and the go-live code still fits (`live --move-id {move_id} --code …`)"
        ));
        Ok(out)
    })();
    restore_gate::release_exclusive(&root);
    r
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
///   fenced, so its records (and private key) are removed and nothing else
///   changed.
/// - `move-in-<id>` with this move's `in` fence: refused (run the same
///   import or `live` again, or `discard`); without it: nothing was
///   installed, or the go-live finished, and only the gate is left.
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
                changes.push(format!("DELETE {MOVED_OUT}/{id} (the records and private key of an export that never fenced)"));
                if let Some(b) = bundle {
                    changes.push(format!("then delete the bundle at {b} yourself (it never goes live: its key is gone)"));
                }
            } else {
                changes.push(format!("the export of move {id} stopped before it fenced; nothing of it is left here but its gate"));
            }
        }
    } else if fence.as_ref().is_some_and(|f| f.direction == "in" && f.move_id == id) {
        bail!("the import of move {id} is fenced here: run the same import again (or `deploy move live`), or `deploy move discard --move-id {id}`");
    } else {
        changes.push(format!("the import of move {id} left only its gate ({})", if root.join(MOVED_IN).join(format!("{id}.json")).exists() { "it is recorded as imported" } else { "nothing was installed" }));
    }
    changes.push(format!("remove {} ({txn})", restore_gate::GATE_PATH));
    if dry_run {
        return Ok(changes);
    }
    let gate = Gate { kind: None, exempt: Vec::new(), txn: txn.to_string(), since: g.since.clone(), reason: g.reason.clone() };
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
    if key_path(root, move_id).exists() {
        c.push(format!("DELETE {MOVED_OUT}/{move_id}/{KEY_FILE} (the move's private key)"));
    }
    c.push(format!("keep {MOVED_OUT}/{move_id}/{SIG_FILE}: `hand-over confirm` with the target's receipt prints the go-live code again"));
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
        Some(d) if d.decision == "handed" && sig_path(&root, move_id).exists() => {}
        Some(d) if d.decision == "handed" => r.push(format!(
            "move {move_id} was confirmed but no go-live code was signed (interrupted): run `hand-over confirm` with the target's receipt again first"
        )),
        Some(d) => r.push(format!("move {move_id} was {} here; there is nothing to retire", d.decision)),
        None => r.push(format!(
            "move {move_id} was never handed over (no `hand-over confirm` signed a go-live code); the target does not run it"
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
/// L5) and lift the fence, so the source can run as a node. Only once the
/// go-live code was signed; it stays printable afterwards (review r4 L1). Refused while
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
    delete_key(&root, move_id).context("deleting the move's private key")?;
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
        (Some(f), _) if f.direction == "in" => match std::fs::read_to_string(receipt_path(&root, &f.move_id)) {
            Ok(r) => s.push_str(&format!(
                "standby: move {} is imported here and waits for the source's go-live code (since {})\nreceipt: {}\n",
                f.move_id,
                f.since,
                r.trim()
            )),
            Err(_) => s.push_str(&format!("fenced: the import of move {} did not finish (since {}); run it again\n", f.move_id, f.since)),
        },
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
    // Review r5 L2: the id a receipt carries (seed, host id and path), not
    // the seed. Only when the seed exists: `status` never creates it.
    if root.join(MACHINE_ID_PATH).exists() {
        s.push_str(&match machine_id(&root) {
            Ok(id) => format!("machine id: {id} (the id a receipt of this machine names)\n"),
            Err(e) => format!("machine id: unreadable ({e:#})\n"),
        });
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
                ("out", Some(d)) => format!(
                    ", {} at {}{}",
                    d.decision,
                    d.at,
                    d.target_id.map(|t| format!(" for machine {t}")).unwrap_or_default()
                ),
                ("out", None) => ", not handed over".to_string(),
                _ => String::new(),
            } + &rec.reopened_at.map(|r| format!(", reopened at {r}")).unwrap_or_default(),
            rec.set_aside.filter(|_| rec.direction == "out").map(|p| format!(", retired: stale state in {p}")).unwrap_or_default()
        ));
    }
    Ok(s)
}

#[cfg(test)]
mod swarm_device_tests {
    #[test]
    fn legacy_moves_never_export_or_import_a_swarm_device() {
        let root=tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("nucleus.toml"),"[swarm]\nenabled=true\n[nodes]\nname=\"fixture\"\n[instance]\ntest=true\n").unwrap();
        let error=super::scan(root.path()).unwrap_err().to_string();
        assert!(error.contains("keeps each device on its own machine"),"{error}");
        std::fs::write(root.path().join("nucleus.toml"),"[swarm]\nenabled=false\n").unwrap();
        assert!(super::scan(root.path()).is_ok());
    }
}
