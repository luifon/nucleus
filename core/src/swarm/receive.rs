//! The receiving side of the data clone (ADR-049 §2.4, package S5), and the
//! transport program's word contract.
//!
//! The byte stream reaches this node over the node daemon's route `POST
//! /v1/swarm/clone` (`crate::node::server`), signed with the node protocol
//! (instance kind included) by the sending node. The route checks the
//! request ([`check`]) and starts `nucleus swarm receive <db> --sender
//! <node> --term <t> --sha256 <hash>` with an argument list (no shell); the
//! receiver ([`receive`]) checks again, runs the pinned `sqlite3_rsync`'s
//! replica side into a staging file of its own, confirms the sender's
//! content hash, checks the file, and installs it in a final step under the
//! role lock that checks everything again. A refused, interrupted or failed
//! clone leaves the previous replica as it was.
//!
//! The safety half ([`check`]): refused when the swarm is off, when the
//! database is not in this node's shared list, when this node holds a
//! permit (it is the primary), while this node is returning
//! (`swarm::state`), when the sender is not the primary named in this
//! node's stored answer (signature checked), and when the sender's term is
//! lower than the highest term this node has seen.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use swarm_proto::clock::Clock;

use super::gate::{self, Action, ActionKind};
use super::role::{self, Local};

/// Why this node refuses a clone (code-owned texts, [`Refusal::text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    SwarmOff,
    NotShared,
    HoldsPermit { term: u64 },
    NoAnswer,
    NotThePrimary { sender: String, primary: Option<String> },
    LowerTerm { term: u64, highest: u64 },
    /// This node wrote shared databases as primary and has not completed
    /// its return (fix round H1), or that state cannot be read.
    Returning,
    /// Package S7: the promotion stopped the receiver; it starts again only
    /// in the demotion.
    Stopped,
}

impl Refusal {
    pub fn text(&self) -> String {
        match self {
            Self::SwarmOff => "clone-refused: the swarm is off on this node".into(),
            Self::NotShared => "clone-refused: the database is not in this node's shared list".into(),
            Self::HoldsPermit { term } => format!("clone-refused: this node holds a permit in term {term}; a primary's copy is never overwritten"),
            Self::NoAnswer => "clone-refused: this node has no usable answer from the decider".into(),
            Self::NotThePrimary { sender, primary } => match primary {
                Some(p) => format!("clone-refused: {sender} is not the primary this node knows ({p})"),
                None => format!("clone-refused: {sender} is not the primary this node knows (the decider names nobody)"),
            },
            Self::LowerTerm { term, highest } => format!("clone-refused: the sender's term {term} is lower than the highest term this node has seen, {highest}"),
            Self::Returning => "clone-refused: this node is returning; its local changes are not yet compared, so no clone may overwrite them".into(),
            Self::Stopped => "clone-refused: this node was promoted; its receiver starts again only when it is demoted".into(),
        }
    }
}

/// The receiver's checks for a clone of `db` from `sender` in `term`; the
/// database's name from this node's own shared list.
pub fn check(ws: &Path, local: &Local, _clock: &dyn Clock, db: &str, sender: &str, term: u64) -> Result<&'static str, Refusal> {
    if !local.cfg.enabled {
        return Err(Refusal::SwarmOff);
    }
    let name = super::shared::shared_name(db).ok_or(Refusal::NotShared)?;
    if super::switch::receiver_stopped(ws) {
        return Err(Refusal::Stopped);
    }
    if let Ok(p) = {
        #[cfg(test)]
        let permit = gate::permit_with(ws, local, _clock, &Action { kind: ActionKind::StatusProbe, max: Duration::ZERO });
        #[cfg(not(test))]
        let permit = gate::permit_for(&Action { kind: ActionKind::StatusProbe, max: Duration::ZERO });
        permit
    } {
        return Err(Refusal::HoldsPermit { term: p.term() });
    }
    // A returning node refuses every clone, except the primary's copy of a
    // database with no certain base (package S10), which goes to
    // `memory/swarm/compare/`, never over the file.
    if !matches!(super::state::returning(ws), Ok(None)) && !super::changes::wants_copy(ws, name) {
        return Err(Refusal::Returning);
    }
    let stored = role::load(ws).ok().flatten().ok_or(Refusal::NoAnswer)?;
    // The one validity-independent reading of the answer (`role::verified`).
    let a = role::verified(local, &stored).map_err(|_| Refusal::NoAnswer)?;
    if a.primary.as_deref() != Some(sender) {
        return Err(Refusal::NotThePrimary { sender: sender.to_string(), primary: a.primary });
    }
    let highest = stored.highest_term.max(a.term);
    if term < highest {
        return Err(Refusal::LowerTerm { term, highest });
    }
    Ok(name)
}

/// The folder of the staging files and the per-database locks: under
/// `memory/swarm` (the sandbox's deny list for every session kind,
/// `crate::sandbox`, `crate::swarm::SWARM_DIR`), on the replicas' file
/// system so the rename is atomic.
pub const STAGING_DIR: &str = "memory/swarm/staging";

/// The staging files of `db` left in the staging folder (a receive that
/// stopped; the next receive of `db` removes them).
pub fn staging_files(ws: &Path, db: &str) -> Vec<PathBuf> {
    let prefix = format!("{db}.recv-");
    std::fs::read_dir(ws.join(STAGING_DIR))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix))).collect())
        .unwrap_or_default()
}

/// The SHA-256 of a database file with the header fields that a copy
/// changes zeroed (the file change counter, bytes 24–27, the
/// version-valid-for number, bytes 92–95, and the version of the library
/// that last wrote the file, bytes 96–99): `sqlite3_rsync` makes the
/// replica equal to the origin in every other byte, so equal hashes confirm
/// a complete transfer. Hex.
pub fn content_sha256(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    content_sha256_of(&mut f)
}

/// [`content_sha256`] of an open file read from its current position (the
/// signer broker reads a passed descriptor, F-B).
pub fn content_sha256_of(f: &mut impl std::io::Read) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut head = vec![0u8; 100];
    let n = f.read(&mut head)?;
    head.truncate(n);
    for i in (24..28).chain(92..100) {
        if let Some(b) = head.get_mut(i) {
            *b = 0;
        }
    }
    h.update(&head);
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

/// A folder opened without following links, one component at a time from
/// the workspace (created when missing); a link or another file type is
/// refused.
pub(crate) fn secure_dir(ws: &Path, components: &[&str]) -> Result<rustix::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut cur = rustix::fs::open(ws, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).with_context(|| format!("opening {}", ws.display()))?;
    for c in components {
        let next = match rustix::fs::openat(&cur, *c, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => {
                rustix::fs::mkdirat(&cur, *c, Mode::from_raw_mode(0o700)).with_context(|| format!("creating {c}"))?;
                rustix::fs::openat(&cur, *c, flags, Mode::empty()).with_context(|| format!("opening {c}"))?
            }
            Err(e) => bail!("{c} under {} is not a folder that can be opened without following links: {e}", ws.display()),
        };
        cur = next;
    }
    Ok(cur)
}

/// Runs the replica side of the tool into `staging` (production: the
/// pinned `sqlite3_rsync --replica <db> <staging>` with this process's
/// standard input and output as the stream). Tests give a fake.
#[async_trait::async_trait]
pub trait ReplicaSide: Send + Sync {
    async fn run(&self, db: &str, staging: &Path, limit: Duration) -> Result<()>;
}

/// The pinned tool, started with an argument list (no shell); its standard
/// input and output are this process's.
pub struct ToolReplica {
    pub pin: crate::work::tools::Pin,
}

#[async_trait::async_trait]
impl ReplicaSide for ToolReplica {
    async fn run(&self, db: &str, staging: &Path, limit: Duration) -> Result<()> {
        let mut cmd = self.pin.command()?;
        cmd.arg("--replica").arg(db).arg(staging);
        cmd.stdin(std::process::Stdio::inherit()).stdout(std::process::Stdio::inherit()).stderr(std::process::Stdio::null()).kill_on_drop(true);
        let mut child = cmd.spawn().context("starting sqlite3_rsync's replica side")?;
        match tokio::time::timeout(limit, child.wait()).await {
            Ok(Ok(s)) if s.success() => Ok(()),
            Ok(Ok(s)) => bail!("sqlite3_rsync's replica side ended with {s}"),
            Ok(Err(e)) => Err(e).context("waiting for sqlite3_rsync"),
            Err(_) => {
                let _ = child.kill().await;
                bail!("the transfer took longer than receive_timeout")
            }
        }
    }
}

/// One incoming clone: the database, the authenticated sender, its term,
/// the content hash of the candidate it recorded, and the time limit.
#[derive(Debug, Clone)]
pub struct Incoming<'a> {
    pub db: &'static str,
    pub sender: &'a str,
    pub term: u64,
    pub sha256: &'a str,
    pub limit: Duration,
    /// Package S10: install as the primary's copy in
    /// `memory/swarm/compare/` (a returning node's database with no certain
    /// base), not over the replica.
    pub into_compare: bool,
}

/// Receive one database. One receive per database at a time (a lock per
/// database held for the whole receive; a second one is refused); a staging
/// file unique to this transfer under [`STAGING_DIR`], created relative to
/// that folder's descriptor without following links. After the tool, the
/// staging file must have the sender's content hash (a cut transfer whose
/// replica side ended with status 0 is refused), then it is checkpointed,
/// put in rollback-journal mode and checked. The final step holds the role
/// lock and checks again (the restore gate, every refusal of [`check`], the
/// time limit), empties the old replica's write-ahead log, and renames: at
/// every point the replica is the complete old or the complete new state.
pub async fn receive(ws: &Path, local: &Local, clock: &dyn Clock, inc: &Incoming<'_>, side: &dyn ReplicaSide, stops: &dyn super::state::Stops) -> Result<()> {
    use rustix::fs::{FlockOperation, Mode, OFlags};
    let started = clock.now();
    let db = inc.db;
    let replica = ws.join("memory").join(db);
    // The restore gate (ADR-043): no clone while a restore holds the root.
    crate::restore_gate::admit_db(&replica)?;
    let memory = secure_dir(ws, &["memory"])?;
    let staging_dir = secure_dir(ws, &["memory", "swarm", "staging"])?;
    let lock = rustix::fs::openat(&staging_dir, format!("{db}.lock"), OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o600))
        .context("opening the database's receive lock")?;
    if rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        bail!("receive-busy: another clone of {db} is being received on this node");
    }
    for old in staging_files(ws, db) {
        let _ = std::fs::remove_file(old);
    }
    let name = format!("{db}.recv-{}", crate::operator_auth::random_hex(8)?);
    let staging = ws.join(STAGING_DIR).join(&name);
    let r = async {
        {
            use std::io::Write;
            let fd = rustix::fs::openat(&staging_dir, &name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o600))
                .context("creating the staging file")?;
            let mut out = std::fs::File::from(fd);
            // Start from the current replica, so only the changed pages
            // travel; a replica with log content is not copied (the clone
            // sends it whole). A link in the replica's place is refused.
            let wal_empty = std::fs::metadata(format!("{}-wal", replica.display())).map(|m| m.len() == 0).unwrap_or(true);
            match rustix::fs::openat(&memory, db, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
                Ok(_) if inc.into_compare => {}
                Ok(fd) => {
                    let mut src = std::fs::File::from(fd);
                    if !src.metadata()?.is_file() {
                        bail!("memory/{db} is not a regular file");
                    }
                    if wal_empty {
                        std::io::copy(&mut src, &mut out).context("copying the replica to the staging file")?;
                    }
                }
                Err(rustix::io::Errno::NOENT) => {}
                Err(e) => bail!("memory/{db} cannot be opened without following links: {e}"),
            }
            out.flush()?;
        }
        // rsync preserves the destination's journal mode. The sender
        // hashes a rollback-journal candidate, so use the same mode in
        // the private seed. A live replica or its WAL stays untouched.
        if super::state::in_wal_mode(&staging) {
            if let Err(err) = super::clone::fold_log(&staging).await {
                tracing::warn!(db, %err, "discarding unusable private clone seed");
                remove_with_logs(&staging);
                std::fs::File::create(&staging)?;
            }
        }
        stops.at(super::state::Step::Staged)?;
        side.run(db, &staging, inc.limit).await?;
        stops.at(super::state::Step::Transferred)?;
        let got = content_sha256(&staging)?;
        if got != inc.sha256 {
            bail!("clone-incomplete: the received file differs from the candidate {} recorded (the transfer ended early)", inc.sender);
        }
        finish_staging(&staging).await?;
        stops.at(super::state::Step::Checked)?;
        install(ws, local, clock, inc, started, &memory, &staging_dir, &name, &replica, stops).await
    }
    .await;
    if let Err(e) = &r {
        if !super::state::is_crash(e) {
            remove_with_logs(&staging);
        }
    }
    drop(lock);
    r
}

/// The final step, under the role lock.
#[allow(clippy::too_many_arguments)]
async fn install(
    ws: &Path,
    local: &Local,
    clock: &dyn Clock,
    inc: &Incoming<'_>,
    started: Duration,
    memory: &rustix::fd::OwnedFd,
    staging_dir: &rustix::fd::OwnedFd,
    name: &str,
    replica: &Path,
    stops: &dyn super::state::Stops,
) -> Result<()> {
    let _role = super::state::role_lock(ws)?;
    crate::restore_gate::admit_db(replica)?;
    check(ws, local, clock, inc.db, inc.sender, inc.term).map_err(|r| anyhow::anyhow!(r.text()))?;
    if clock.now().saturating_sub(started) > inc.limit {
        bail!("clone-refused: the receive outlived its time limit of {} s", inc.limit.as_secs());
    }
    if inc.into_compare {
        let compare = secure_dir(ws, &["memory", "swarm", "compare"])?;
        rustix::fs::renameat(staging_dir, name, &compare, inc.db).context("renaming the staging file into the compare folder")?;
        rustix::fs::fsync(&compare).ok();
        return Ok(());
    }
    // Only the staged file needs to be in rollback-journal mode. An idle
    // reader can pin the old file in WAL mode without preventing rename.
    if std::fs::symlink_metadata(replica).is_ok_and(|m| !m.file_type().is_file()) {
        bail!("clone-refused: memory/{} is not a regular file", inc.db);
    }
    let sidecar = |suffix| PathBuf::from(format!("{}{suffix}", replica.display()));
    let wal = sidecar("-wal");
    match std::fs::symlink_metadata(&wal) {
        Ok(m) if !m.is_file() => bail!("clone-refused: memory/{}-wal is not a regular file", inc.db),
        Ok(m) if m.len() > 0 => {
            if !super::state::in_wal_mode(replica) {
                bail!("clone-stale-wal: memory/{}-wal has content beside a rollback-journal replica", inc.db);
            }
            let checkpoint = || -> Result<()> {
                let conn = rusqlite::Connection::open_with_flags(replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
                if busy != 0 {
                    bail!("a connection pins the non-empty WAL");
                }
                Ok(())
            };
            checkpoint().with_context(|| format!("clone-wal-blocked: memory/{} cannot checkpoint its non-empty WAL", inc.db))?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading memory/{}-wal", inc.db)),
    }
    // Old connections keep their file descriptors. Detach the sidecars
    // before exposing the new inode so new connections cannot use them.
    for suffix in ["-wal", "-shm"] {
        let path = sidecar(suffix);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && (suffix == "-shm" || m.len() == 0) => {
                std::fs::remove_file(&path).with_context(|| format!("removing memory/{}{suffix}", inc.db))?;
            }
            Ok(_) => bail!("clone-refused: memory/{}{suffix} has WAL content or is not a regular file", inc.db),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading memory/{}{suffix}", inc.db)),
        }
    }
    stops.at(super::state::Step::LogEmptied)?;
    // Review H1: the replica gets the mode and group of the policy
    // (`memory_files`): tasks.db stays readable by the signer's group.
    crate::memory_files::place_at(staging_dir, name, memory, &ws.join("memory"), inc.db).context("installing the staging file as the replica")?;
    rustix::fs::fsync(memory).ok();
    stops.at(super::state::Step::Renamed)?;
    Ok(())
}

fn remove_with_logs(p: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
    }
}

/// Fold the staging file's log into it, make it a rollback-journal
/// database (a single file to rename), and check it.
async fn finish_staging(staging: &Path) -> Result<()> {
    use sqlx::{ConnectOptions, Connection};
    use std::str::FromStr;
    if !staging.exists() {
        bail!("the replica side wrote no database");
    }
    let mut conn = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", staging.display()))?
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
        .context("opening the staging file")?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut conn).await?;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode = DELETE").fetch_one(&mut conn).await?;
    if !mode.eq_ignore_ascii_case("delete") {
        bail!("the staging file stays in journal mode {mode}");
    }
    let check: String = sqlx::query_scalar("PRAGMA quick_check").fetch_one(&mut conn).await?;
    conn.close().await.ok();
    if check != "ok" {
        bail!("quick_check of the staging file: {check}");
    }
    let f = std::fs::File::open(staging)?;
    f.sync_all()?;
    Ok(())
}

// ── the transport program's words ───────────────────────────────────────────

/// The words `sqlite3_rsync` passes to its "remote shell" when it pushes a
/// local origin (fact F1.d: `PROGRAM [-p N] -e none HOST [PATH=…] EXE
/// --replica ORIGIN REPLICA ['2>/dev/null']`): the database it names, from
/// this node's shared list. Every other form is refused (a pull, encoded
/// file names, a path, an option this contract does not have).
pub fn transport_db(words: &[String]) -> Result<&'static str> {
    let mut w: Vec<&str> = words.iter().map(String::as_str).collect();
    if w.last() == Some(&"2>/dev/null") {
        w.pop();
    }
    let mut i = 0;
    if w.get(i) == Some(&"-p") {
        i += 2;
    }
    if w.get(i) != Some(&"-e") || w.get(i + 1) != Some(&"none") {
        bail!("transport: the words do not start with `-e none`");
    }
    i += 2;
    if w.get(i) != Some(&super::clone::HOST_WORD) {
        bail!("transport: the host word is not `{}`", super::clone::HOST_WORD);
    }
    i += 1;
    if w.get(i).is_some_and(|x| x.starts_with("PATH=")) {
        i += 1;
    }
    if w.get(i) != Some(&super::clone::EXE_WORD) {
        bail!("transport: the remote program word is not `{}`", super::clone::EXE_WORD);
    }
    i += 1;
    if w.get(i) != Some(&"--replica") {
        bail!("transport: only a push (`--replica`) is carried");
    }
    let (Some(origin), Some(replica)) = (w.get(i + 1), w.get(i + 2)) else { bail!("transport: the file names are missing") };
    if w.len() != i + 3 {
        bail!("transport: unexpected words after the file names");
    }
    let db = super::shared::shared_name(replica).with_context(|| format!("transport: {replica:?} is not a shared database"))?;
    if *origin != db {
        bail!("transport: the origin name differs from the database");
    }
    Ok(db)
}

/// Copy bytes both ways between `a` and the pair (`r`, `w`) until both
/// sides close. `w` is dropped as soon as `a` ends: for a child's standard
/// input `shutdown` only flushes, and the pipe closes only when the writer
/// is dropped, so a connection cut mid-transfer ends the child at once
/// instead of at its time limit (found by package S14's fault proxy).
pub async fn pump<A, R, W>(a: A, mut r: R, w: W) -> std::io::Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let (mut ar, mut aw) = tokio::io::split(a);
    let up = async move {
        let mut w = w;
        let copied = tokio::io::copy(&mut ar, &mut w).await;
        let closed = w.shutdown().await;
        drop(w);
        copied.and(closed)
    };
    let down = async {
        tokio::io::copy(&mut r, &mut aw).await?;
        aw.shutdown().await
    };
    let (x, y) = tokio::join!(up, down);
    x.and(y)
}

/// F-M (takeover acceptance preparation): carry the tool's standard input
/// and output (`input`, `output`, owned) over `up`, as `nucleus swarm
/// transport` does. `output` is closed as soon as the remote side ends: the
/// tool's origin side reads until the end of its input after it sent
/// ORIGIN_END, so with an output that stays open (tokio's `Stdout`, whose
/// shutdown only flushes) the origin waited for an end of input while the
/// transport waited for the origin's, until the transfer's time limit.
pub async fn carry_stdio<A>(up: A, input: std::os::fd::OwnedFd, output: std::os::fd::OwnedFd) -> std::io::Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let r = tokio::fs::File::from_std(std::fs::File::from(input));
    let w = tokio::fs::File::from_std(std::fs::File::from(output));
    pump(up, r, w).await
}

#[cfg(test)]
mod f_p_tests {
    /// F-P (takeover acceptance preparation): a daemon whose installed file
    /// was replaced (install writes a new file: the running process's own
    /// path then reads "<path> (deleted)") starts its clone receiver from
    /// the installed path and names the cause, instead of failing every
    /// clone with "No such file or directory".
    #[test]
    fn f_p_a_replaced_binary_is_named_and_the_installed_path_used() {
        let d = tempfile::tempdir().unwrap();
        let installed = d.path().join("nucleus");
        std::fs::write(&installed, "new").unwrap();
        let (exe, why) = super::child_exe_of(std::path::PathBuf::from(format!("{} (deleted)", installed.display()))).unwrap();
        assert_eq!(exe, installed);
        let why = why.expect("the cause is named");
        assert!(why.contains("was replaced since this process started") && why.contains("restart"), "{why}");
        let (exe, why) = super::child_exe_of(installed.clone()).unwrap();
        assert_eq!((exe, why), (installed.clone(), None));
        std::fs::remove_file(&installed).unwrap();
        let e = super::child_exe_of(std::path::PathBuf::from(format!("{} (deleted)", installed.display()))).unwrap_err();
        assert!(format!("{e:#}").contains("was removed"), "{e:#}");
    }

    /// The review of the fixes: the daemon's own receiver
    /// (`ProcessReceiver::start`) starts the installed file when its own
    /// binary reads "<path> (deleted)". Before the fix it started
    /// `current_exe()`, the deleted path, and failed.
    #[tokio::test]
    async fn f_p_the_daemons_receiver_starts_the_installed_file() {
        use super::CloneReceiver;
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let installed = d.path().join("nucleus");
        let marker = d.path().join("started");
        std::fs::write(&installed, format!("#!/bin/sh\necho \"$@\" > '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = super::ProcessReceiver { own_exe: Some(std::path::PathBuf::from(format!("{} (deleted)", installed.display()))) };
        let mut child = r.start(d.path(), "tasks.db", "node-b", 3, &"a".repeat(64), &"0".repeat(32)).expect("started from the installed path");
        drop(child.stdin.take());
        assert!(child.wait().await.unwrap().success());
        let args = std::fs::read_to_string(&marker).unwrap();
        assert!(args.starts_with("swarm receive tasks.db --sender node-b --term 3"), "{args}");
    }
}

#[cfg(test)]
mod pump_tests {
    /// A child that reads its input to the end: when the connection ends,
    /// the child ends at once (its input pipe is closed).
    #[tokio::test]
    async fn the_child_input_closes_when_the_connection_ends() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (mine, theirs) = tokio::io::duplex(1024);
            let mut child = tokio::process::Command::new("/bin/cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
            drop(mine);
            super::pump(theirs, stdout, stdin).await.unwrap();
            assert!(child.wait().await.unwrap().success());
        })
        .await
        .expect("the child did not see the end of its input");
    }
}

// ── the receipt (fix round of S4b, F2) ─────────────────────────────────────

/// Sign and record this node's result for one transfer: installed, or the
/// named refusal. Signed with the reporter key (`[swarm] key_file`), whose
/// public key the decider's list carries.
pub async fn record_receipt(ws: &Path, local: &Local, sender: &str, db: &str, sha256: &str, term: u64, nonce: &str, refusal: Option<String>) -> Result<()> {
    let key = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(anyhow::Error::msg).context("the reporter key signs the receipt")?;
    let r = swarm_proto::wire::CloneReceipt {
        node: local.node.clone(),
        to: sender.to_string(),
        instance_kind: local.instance,
        db: db.to_string(),
        sha256: sha256.to_string(),
        term,
        nonce: nonce.to_string(),
        installed: refusal.is_none(),
        refusal: refusal.map(|t| t.chars().take(500).collect()),
        at_wall: chrono::Utc::now().timestamp_millis(),
    };
    let signed = serde_json::to_string(&swarm_proto::wire::seal(&key, &r))?;
    super::store::record_receipt(ws, sender, db, sha256, nonce, &signed).await
}

/// The sender's check of a receipt: signed by `peer`'s key from this node's
/// stored answer (`role::verified`'s node list), for this node, this
/// database and this hash, and installed. `Err` names why not.
pub fn confirmed(local: &Local, stored: &role::StoredAnswer, peer: &str, db: &str, sha256: &str, nonce: &str, signed: &swarm_proto::wire::Signed) -> std::result::Result<(), String> {
    let a = role::verified(local, stored).map_err(|e| e.why)?;
    let key = a.nodes.iter().find(|n| n.name == peer).map(|n| n.public_key.clone()).ok_or_else(|| format!("{peer} is not in the decider's list"))?;
    let r: swarm_proto::wire::CloneReceipt = swarm_proto::wire::open(&key, local.instance, signed).map_err(|e| format!("the receipt: {e}"))?;
    if r.node != peer || r.to != local.node || r.db != db || r.sha256 != sha256 || r.nonce != nonce {
        return Err("the receipt is for another transfer".into());
    }
    match (r.installed, r.refusal) {
        (true, _) => Ok(()),
        (false, Some(why)) => Err(format!("the receiver refused: {why}")),
        (false, None) => Err("the receiver did not install it".into()),
    }
}

/// The receipt request (`POST /v1/swarm/clone/receipt`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptRequest {
    pub db: String,
    pub sha256: String,
    pub nonce: String,
}

// ── the daemon's side (`POST /v1/swarm/clone`) ──────────────────────────────

/// The upgrade protocol name of the clone route.
pub const UPGRADE_PROTOCOL: &str = "nucleus-swarm-clone";

/// The clone route's request (signed by the node protocol).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloneRequest {
    /// A shared database's file name.
    pub db: String,
    /// The sender's term (from its permit).
    pub term: u64,
    /// The content hash of the candidate file the sender's job recorded
    /// ([`content_sha256`]); the signer signs only a recorded one, the
    /// receiver installs only a file with this hash.
    pub sha256: String,
    /// Fix round of S6 (L2): the sender's random value for this transfer,
    /// signed into the receipt.
    pub nonce: String,
}

/// A transfer's nonce: 32 lowercase hex characters.
pub fn valid_nonce(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A content hash: 64 lowercase hex characters.
pub fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What the daemon's clone route does with a request it authenticated.
/// Production: [`ProcessReceiver`]; tests give a fake.
pub trait CloneReceiver: Send + Sync {
    /// The receiver's checks ([`check`]), before the connection is taken
    /// over: the database's name, or the refusal's text.
    fn check(&self, ws: &Path, db: &str, sender: &str, term: u64) -> std::result::Result<&'static str, String>;
    /// Start the receiver whose standard input and output carry the stream.
    fn start(&self, ws: &Path, db: &'static str, sender: &str, term: u64, sha256: &str, nonce: &str) -> Result<tokio::process::Child>;
    /// The receiver's time limit.
    fn limit(&self, ws: &Path) -> Duration;
}

/// `nucleus swarm receive <db> --sender <node> --term <t>`, this binary,
/// with an argument list (no shell); the sender is the authenticated
/// caller, the database a name from this node's own list.
#[derive(Debug, Clone, Default)]
pub struct ProcessReceiver {
    /// The path this process's own binary reads as (`None`: the kernel's,
    /// `std::env::current_exe`); tests give a replaced one.
    pub own_exe: Option<PathBuf>,
}

/// Review L6: why this process should be restarted: its binary was
/// replaced (or removed) since it started. For the daemon's health and
/// `swarm status`.
pub fn replaced_binary() -> Option<String> {
    let own = std::env::current_exe().ok()?;
    match child_exe_of(own) {
        Ok((_, why)) => why,
        Err(e) => Some(format!("{e:#}")),
    }
}

/// Finding 8 after the acceptance on the final build: the node daemon's
/// start record, written by the daemon when it starts: its pid, its
/// installed binary and that file's identity at the start. `swarm status`
/// (its own process, which cannot make the signed, peer-verified call to
/// its own daemon's health route) reads it to say that the daemon's file
/// was replaced since it started.
pub const DAEMON_START_FILE: &str = "memory/node/daemon-start.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DaemonStart {
    pub pid: u32,
    pub exe: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub started_wall: i64,
}

/// Record this process (the node daemon) as started now.
pub fn record_daemon_start(ws: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let exe = std::env::current_exe().context("this binary's path")?;
    let (exe, _) = child_exe_of(exe)?;
    let m = std::fs::metadata(&exe).with_context(|| format!("reading {}", exe.display()))?;
    let rec = DaemonStart { pid: std::process::id(), exe, dev: m.dev(), ino: m.ino(), started_wall: chrono::Utc::now().timestamp_millis() };
    let path = ws.join(DAEMON_START_FILE);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    super::role::write_private(&path, &serde_json::to_vec(&rec)?)
}

/// The line `swarm status` prints when the running node daemon's installed
/// file was replaced (or removed) since it started; None when it was not,
/// or when no daemon of this build runs (no record, or its process is gone).
pub fn daemon_replaced(ws: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let bytes = std::fs::read(ws.join(DAEMON_START_FILE)).ok().filter(|b| b.len() <= 8192)?;
    let rec: DaemonStart = serde_json::from_slice(&bytes).ok()?;
    if !process_alive(rec.pid) {
        return None;
    }
    // Where the kernel says what the process runs, it must be that file
    // (a reused pid is not the daemon).
    if let Ok(link) = std::fs::read_link(format!("/proc/{}/exe", rec.pid)) {
        let text = link.to_string_lossy();
        if text.strip_suffix(" (deleted)").unwrap_or(&text) != rec.exe.to_string_lossy() {
            return None;
        }
    }
    let what = match std::fs::metadata(&rec.exe) {
        Ok(m) if m.dev() == rec.dev && m.ino() == rec.ino => return None,
        Ok(_) => "was replaced",
        Err(_) => "was removed",
    };
    Some(format!(
        "node daemon: its installed binary {} {what} since it started (pid {}); it runs the old build: restart the node job",
        rec.exe.display(),
        rec.pid
    ))
}

fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks that the process exists.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// F-P: the binary a long-lived process starts its children from: its own
/// installed path. After the install replaced that file (a new file, so the
/// running process's own path reads "<path> (deleted)"), the installed path
/// holds the new build: the child starts from it, and the cause is logged
/// once, so the operator knows to restart the job.
pub fn child_exe() -> Result<PathBuf> {
    child_exe_from(None)
}

/// [`child_exe`] from a given own path (`None`: the kernel's).
fn child_exe_from(own: Option<PathBuf>) -> Result<PathBuf> {
    let own = match own {
        Some(p) => p,
        None => std::env::current_exe().context("this binary's path")?,
    };
    let (exe, why) = child_exe_of(own)?;
    if let Some(why) = why {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!("{why}"));
    }
    Ok(exe)
}

/// [`child_exe`] for a given own path: the path to start and the cause, if
/// the file was replaced. Pure but for one look at the path.
pub fn child_exe_of(own: PathBuf) -> Result<(PathBuf, Option<String>)> {
    let text = own.to_string_lossy().into_owned();
    let Some(installed) = text.strip_suffix(" (deleted)") else { return Ok((own, None)) };
    let installed = PathBuf::from(installed);
    if !installed.is_file() {
        bail!("this process's binary {} was removed since it started; restart its job", installed.display());
    }
    let why = format!(
        "this process's binary {} was replaced since this process started; its children start from the new file; restart the job (the node daemon) to run it whole",
        installed.display()
    );
    Ok((installed, Some(why)))
}

impl CloneReceiver for ProcessReceiver {
    fn check(&self, ws: &Path, db: &str, sender: &str, term: u64) -> std::result::Result<&'static str, String> {
        let local = Local::load(ws).map_err(|e| format!("clone-refused: the swarm settings cannot be read: {e:#}"))?;
        check(ws, &local, &swarm_proto::clock::SystemClock, db, sender, term).map_err(|r| r.text())
    }

    fn start(&self, ws: &Path, db: &'static str, sender: &str, term: u64, sha256: &str, nonce: &str) -> Result<tokio::process::Child> {
        if !valid_sha256(sha256) || !valid_nonce(nonce) {
            bail!("the content hash or the nonce is not one");
        }
        let exe = child_exe_from(self.own_exe.clone())?;
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args(["swarm", "receive", db, "--sender", sender, "--term", &term.to_string(), "--sha256", sha256, "--nonce", nonce])
            .env("NUCLEUS_WORKSPACE_ROOT", ws)
            .current_dir(ws)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        cmd.spawn().context("starting the clone receiver")
    }

    fn limit(&self, ws: &Path) -> Duration {
        Local::load(ws).ok().and_then(|l| l.cfg.timing().ok()).map(|t| t.receive_timeout).unwrap_or(Duration::from_secs(25))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    /// The tool's push words (fact F1.d) give the database; every other form
    /// is refused.
    #[test]
    fn the_transport_words_are_a_closed_form() {
        assert_eq!(transport_db(&w("-e none peer sqlite3_rsync --replica tasks.db tasks.db 2>/dev/null")).unwrap(), "tasks.db");
        assert_eq!(transport_db(&w("-p 22 -e none peer sqlite3_rsync --replica tasks.db tasks.db")).unwrap(), "tasks.db");
        assert_eq!(
            transport_db(&w("-e none peer PATH=$HOME/bin:/usr/local/bin:/opt/homebrew/bin:$PATH sqlite3_rsync --replica work.db work.db")).unwrap(),
            "work.db"
        );
        for bad in [
            "-e none peer sqlite3_rsync --origin tasks.db tasks.db",
            "-e none peer sqlite3_rsync --replica tasks.db tasks.db --encoded-filenames 1",
            "-e none peer sqlite3_rsync --replica backup_offsite.db backup_offsite.db",
            "-e none peer sqlite3_rsync --replica tasks.db /etc/passwd",
            "-e none peer sqlite3_rsync --replica tasks.db ../tasks.db",
            "-e none peer sqlite3_rsync --replica work.db tasks.db",
            "-e none other sqlite3_rsync --replica tasks.db tasks.db",
            "-e none peer /bin/sh --replica tasks.db tasks.db",
            "peer sqlite3_rsync --replica tasks.db tasks.db",
            "-e none peer sqlite3_rsync --replica tasks.db",
        ] {
            assert!(transport_db(&w(bad)).is_err(), "{bad}");
        }
    }

    /// A replica side that writes `content` into the staging file, or fails
    /// after writing part of it (an interrupted transfer, a full disk).
    struct Fake {
        source: PathBuf,
        cut: Option<u64>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl ReplicaSide for Fake {
        async fn run(&self, _db: &str, staging: &Path, _limit: Duration) -> Result<()> {
            let bytes = std::fs::read(&self.source)?;
            let n = self.cut.map(|c| c.min(bytes.len() as u64) as usize).unwrap_or(bytes.len());
            std::fs::write(staging, &bytes[..n])?;
            if self.fail {
                bail!("the stream ended");
            }
            Ok(())
        }
    }

    async fn make_db(path: &Path, rows: i64) {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).unwrap().create_if_missing(true).connect().await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS t (x INTEGER, pad TEXT)").execute(&mut c).await.unwrap();
        let mut txn = c.begin().await.unwrap();
        for i in 0..rows {
            sqlx::query("INSERT INTO t VALUES (?1, ?2)").bind(i).bind("p".repeat(200)).execute(&mut *txn).await.unwrap();
        }
        txn.commit().await.unwrap();
        c.close().await.unwrap();
    }

    async fn rows(path: &Path) -> i64 {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).unwrap().read_only(true).connect().await.unwrap();
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&mut c).await.unwrap();
        c.close().await.unwrap();
        n
    }

    /// A worker `node-w` whose stored answer names `node-p` in term 3, on a
    /// fake clock; its database `tasks.db` with 10 rows.
    struct Worker {
        dir: tempfile::TempDir,
        k: swarm_proto::keys::SigningKey,
        local: Local,
        clock: swarm_proto::clock::FakeClock,
    }

    impl Worker {
        async fn new() -> Worker {
            let der = swarm_proto::keys::SigningKey::generate().unwrap();
            let k = swarm_proto::keys::SigningKey::from_pkcs8(&der).unwrap();
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("memory")).unwrap();
            std::fs::write(
                dir.path().join("nucleus.toml"),
                format!("[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n[nodes]\nname = \"node-w\"\n[instance]\ntest = true\n", k.public_key_b64()),
            )
            .unwrap();
            let local = Local::load(dir.path()).unwrap();
            let w = Worker { dir, k, local, clock: swarm_proto::clock::FakeClock::new(Duration::from_secs(1000), 1_800_000_000_000) };
            w.answer(Some("node-p"), 3);
            make_db(&w.replica(), 10).await;
            // A worker's replicas are in rollback-journal mode (F4).
            assert!(super::super::state::leave_wal(w.ws()).is_empty());
            w
        }
        fn ws(&self) -> &Path {
            self.dir.path()
        }
        fn replica(&self) -> PathBuf {
            self.ws().join("memory/tasks.db")
        }
        fn answer(&self, primary: Option<&str>, term: u64) {
            use swarm_proto::clock::Clock;
            let a = swarm_proto::wire::Answer {
                observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: "node-w".into(),
                seq: term,
                instance_kind: swarm_proto::wire::InstanceKind::Test,
                primary: primary.map(String::from),
                term,
                validity_ms: 60_000,
                list_version: "v".into(),
                nodes: vec![],
                as_of_wall: 0,
                note: None,
                broker_nonce: None,
            };
            let s = role::StoredAnswer {
                format: role::ANSWER_FORMAT,
                answer: swarm_proto::wire::seal(&self.k, &a),
                sent_at_boot_ms: self.clock.now().as_millis() as u64,
                boot_id: self.clock.boot_id().unwrap(),
                sent_at_wall: self.clock.wall_ms(),
                received_at_wall: self.clock.wall_ms(),
                highest_term: term,
                named_term: (primary == Some("node-w")).then_some(term),
                named_since_boot_ms: None,
            };
            role::store(self.ws(), &s).unwrap();
        }
        async fn receive_with(&self, side: &dyn ReplicaSide, sha: &str, stops: &dyn super::super::state::Stops) -> Result<()> {
            let inc = Incoming { db: "tasks.db", sender: "node-p", term: 3, sha256: sha, limit: Duration::from_secs(20), into_compare: false };
            receive(self.ws(), &self.local, &self.clock, &inc, side, stops).await
        }
        async fn receive(&self, side: &dyn ReplicaSide, sha: &str) -> Result<()> {
            self.receive_with(side, sha, &super::super::state::NoStop).await
        }
    }

    /// A stop injected at one step, as a crash would.
    struct StopAt(super::super::state::Step);
    impl super::super::state::Stops for StopAt {
        fn at(&self, step: super::super::state::Step) -> Result<()> {
            if step == self.0 {
                return Err(anyhow::Error::new(super::super::state::Crash(step)));
            }
            Ok(())
        }
    }

    /// Runs `f` at one step.
    struct At<F: Fn() + Send + Sync>(super::super::state::Step, F);
    impl<F: Fn() + Send + Sync> super::super::state::Stops for At<F> {
        fn at(&self, step: super::super::state::Step) -> Result<()> {
            if step == self.0 {
                (self.1)();
            }
            Ok(())
        }
    }

    /// A completed clone replaces the replica (checked, one file); a failed,
    /// interrupted or damaged one (cut at random points, a full disk, a
    /// file that is not a database, a cut transfer reported as complete)
    /// leaves the replica byte for byte and no staging file.
    #[tokio::test]
    async fn an_interrupted_clone_leaves_the_replica_byte_for_byte() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let w = Worker::new().await;
            let replica = w.replica();
            let source = w.ws().join("origin.db");
            make_db(&source, 500).await;
            let sha = content_sha256(&source).unwrap();
            let before = std::fs::read(&replica).unwrap();
            let len = std::fs::metadata(&source).unwrap().len();
            let mut seed = 0x9e3779b97f4a7c15u64;
            for _ in 0..20 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let cut = seed % len;
                let r = w.receive(&Fake { source: source.clone(), cut: Some(cut), fail: true }, &sha).await;
                assert!(r.is_err());
                assert_eq!(std::fs::read(&replica).unwrap(), before, "cut at {cut}");
                assert!(staging_files(w.ws(), "tasks.db").is_empty());
            }
            // A cut file whose replica side ended with status 0: the
            // content hash refuses it.
            let e = w.receive(&Fake { source: source.clone(), cut: Some(len / 2), fail: false }, &sha).await.unwrap_err();
            assert!(format!("{e:#}").contains("clone-incomplete"), "{e:#}");
            assert_eq!(std::fs::read(&replica).unwrap(), before);
            // A completed clone.
            w.receive(&Fake { source: source.clone(), cut: None, fail: false }, &sha).await.unwrap();
            assert_eq!(rows(&replica).await, 500);
            assert!(staging_files(w.ws(), "tasks.db").is_empty());
            assert!(!PathBuf::from(format!("{}-wal", replica.display())).exists(), "one file");
        })
        .await
        .expect("time limit");
    }

    #[tokio::test]
    async fn a_persistent_wal_reader_does_not_block_clone_install() {
        let w = Worker::new().await;
        let replica = w.replica();
        let source = w.ws().join("origin.db");
        make_db(&source, 42).await;
        let sha = content_sha256(&source).unwrap();
        let writer = rusqlite::Connection::open(&replica).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        let reader = rusqlite::Connection::open(&replica).unwrap();
        reader.execute_batch("BEGIN; SELECT * FROM t").unwrap();
        w.receive(&Fake { source, cut: None, fail: false }, &sha).await.unwrap();
        assert_eq!(rows(&replica).await, 42);
        reader.execute_batch("SELECT * FROM t; COMMIT").unwrap();
        drop(writer);
    }

    /// Plant an old replica of 310 rows: 10 in the file and 300 only in a
    /// non-empty write-ahead log beside it.
    async fn plant_logged_replica(replica: &Path) {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", replica.display()));
        }
        make_db(replica, 10).await;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", replica.display()))
            .unwrap()
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .pragma("wal_autocheckpoint", "0")
            .connect()
            .await
            .unwrap();
        for i in 0..300 {
            sqlx::query("INSERT INTO t VALUES (?1, 'log')").bind(i).execute(&mut c).await.unwrap();
        }
        // Keep the file and its log as a crash would leave them.
        let keep = |s: &str| std::fs::copy(format!("{}{s}", replica.display()), format!("{}{s}.keep", replica.display())).unwrap();
        keep("");
        keep("-wal");
        c.close().await.unwrap();
        for s in ["", "-wal"] {
            std::fs::rename(format!("{}{s}.keep", replica.display()), format!("{}{s}", replica.display())).unwrap();
        }
        let _ = std::fs::remove_file(format!("{}-shm", replica.display()));
        assert!(std::fs::metadata(format!("{}-wal", replica.display())).unwrap().len() > 0, "a log with content");
    }

    /// H2: a stop at every step of the receiver, with a stale non-empty log
    /// beside the old replica: the replica is the complete old state (310
    /// rows) or the complete new state (500 rows), never a mix; after the
    /// rename it is the new state, with no log of the old file beside it.
    /// Without the log handling of the final step this test fails.
    #[tokio::test]
    async fn a_stop_at_every_step_leaves_the_old_or_the_new_state() {
        use super::super::state::Step;
        tokio::time::timeout(Duration::from_secs(90), async {
            let w = Worker::new().await;
            let replica = w.replica();
            let source = w.ws().join("origin.db");
            make_db(&source, 500).await;
            let sha = content_sha256(&source).unwrap();
            for step in [Step::Staged, Step::Transferred, Step::Checked, Step::LogEmptied, Step::Renamed] {
                plant_logged_replica(&replica).await;
                // A worker's replica is converted once (fix round of S4b, F4).
                assert!(super::super::state::leave_wal(w.ws()).is_empty());
                assert!(!super::super::state::in_wal_mode(&replica));
                let e = w.receive_with(&Fake { source: source.clone(), cut: None, fail: false }, &sha, &StopAt(step)).await.unwrap_err();
                assert!(super::super::state::is_crash(&e), "{e:#}");
                let n = rows_rw(&replica).await;
                let want = if step == Step::Renamed { 500 } else { 310 };
                assert_eq!(n, want, "stopped at {step:?}");
                // The next receive completes.
                w.receive(&Fake { source: source.clone(), cut: None, fail: false }, &sha).await.unwrap();
                assert_eq!(rows_rw(&replica).await, 500, "after {step:?}");
                assert!(staging_files(w.ws(), "tasks.db").is_empty());
            }
        })
        .await
        .expect("time limit");
    }

    /// H2 with F4: a stale non-empty log beside a converted replica refuses
    /// the clone (never applied to the new file); the replica is unchanged.
    /// Without the log check of the final step this test fails.
    #[tokio::test]
    async fn a_stale_log_beside_the_replica_refuses_the_clone() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let w = Worker::new().await;
            let replica = w.replica();
            plant_logged_replica(&replica).await;
            let log = std::fs::read(format!("{}-wal", replica.display())).unwrap();
            assert!(super::super::state::leave_wal(w.ws()).is_empty());
            std::fs::write(format!("{}-wal", replica.display()), &log).unwrap();
            let before = std::fs::read(&replica).unwrap();
            let source = w.ws().join("origin.db");
            make_db(&source, 500).await;
            let sha = content_sha256(&source).unwrap();
            let e = w.receive(&Fake { source: source.clone(), cut: None, fail: false }, &sha).await.unwrap_err();
            assert!(format!("{e:#}").contains("has content"), "{e:#}");
            assert_eq!(std::fs::read(&replica).unwrap(), before);
        })
        .await
        .expect("time limit");
    }

    /// F4: a clone installs while a reader holds the old replica open in a
    /// read transaction; the reader finishes on the old state, a new open
    /// sees the new one. A replica in write-ahead-log mode is converted once
    /// no other process has it open (tried again until then).
    #[tokio::test]
    async fn a_clone_installs_while_a_reader_reads() {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        tokio::time::timeout(Duration::from_secs(60), async {
            let w = Worker::new().await;
            let replica = w.replica();
            plant_logged_replica(&replica).await;
            // A reader in write-ahead-log mode keeps the conversion waiting.
            let mut wal_reader = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", replica.display())).unwrap().connect().await.unwrap();
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&mut wal_reader).await.unwrap();
            assert_eq!(n, 310);
            assert_eq!(super::super::state::leave_wal(w.ws()), vec!["tasks.db"], "not converted while it is open");
            wal_reader.close().await.unwrap();
            assert!(super::super::state::leave_wal(w.ws()).is_empty());
            assert_eq!(rows(&replica).await, 310, "every row kept");
            // A reader of the converted replica, inside a read transaction.
            let mut reader = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", replica.display())).unwrap().read_only(true).connect().await.unwrap();
            sqlx::query("BEGIN").execute(&mut reader).await.unwrap();
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&mut reader).await.unwrap();
            assert_eq!(n, 310);
            let source = w.ws().join("origin.db");
            make_db(&source, 500).await;
            let sha = content_sha256(&source).unwrap();
            w.receive(&Fake { source: source.clone(), cut: None, fail: false }, &sha).await.unwrap();
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&mut reader).await.unwrap();
            assert_eq!(n, 310, "the reader finishes on the old state");
            sqlx::query("COMMIT").execute(&mut reader).await.unwrap();
            reader.close().await.unwrap();
            assert_eq!(rows(&replica).await, 500, "a new open sees the new state");
        })
        .await
        .expect("time limit");
    }

    /// F2: the sender accepts only an installed receipt signed by the peer's
    /// key from its stored answer, for this transfer.
    #[test]
    fn the_sender_accepts_only_an_installed_signed_receipt() {
        use swarm_proto::clock::Clock;
        let gen = || swarm_proto::keys::SigningKey::from_pkcs8(&swarm_proto::keys::SigningKey::generate().unwrap()).unwrap();
        let (kd, kpeer, kother) = (gen(), gen(), gen());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("nucleus.toml"),
            format!("[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n[nodes]\nname = \"node-p\"\n[instance]\ntest = true\n", kd.public_key_b64()),
        )
        .unwrap();
        let local = Local::load(dir.path()).unwrap();
        let clock = swarm_proto::clock::SystemClock;
        let a = swarm_proto::wire::Answer {
            observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: "node-p".into(),
            seq: 1,
            instance_kind: swarm_proto::wire::InstanceKind::Test,
            primary: Some("node-p".into()),
            term: 3,
            validity_ms: 60_000,
            list_version: "v".into(),
            nodes: vec![swarm_proto::wire::NodeKey { name: "node-w".into(), public_key: kpeer.public_key_b64() }],
            as_of_wall: 0,
            note: None,
            broker_nonce: None,
        };
        let stored = role::StoredAnswer {
            format: role::ANSWER_FORMAT,
            answer: swarm_proto::wire::seal(&kd, &a),
            sent_at_boot_ms: clock.now().as_millis() as u64,
            boot_id: clock.boot_id().unwrap(),
            sent_at_wall: clock.wall_ms(),
            received_at_wall: clock.wall_ms(),
            highest_term: 3,
            named_since_boot_ms: None,
            named_term: Some(3),
        };
        let sha = "a".repeat(64);
        let receipt = |installed: bool, refusal: Option<&str>| swarm_proto::wire::CloneReceipt {
            node: "node-w".into(),
            to: "node-p".into(),
            instance_kind: swarm_proto::wire::InstanceKind::Test,
            db: "tasks.db".into(),
            sha256: sha.clone(),
            term: 3,
            nonce: N.into(),
            installed,
            refusal: refusal.map(String::from),
            at_wall: 0,
        };
        const N: &str = "0123456789abcdef0123456789abcdef";
        let ok = swarm_proto::wire::seal(&kpeer, &receipt(true, None));
        assert_eq!(confirmed(&local, &stored, "node-w", "tasks.db", &sha, N, &ok), Ok(()));
        assert!(confirmed(&local, &stored, "node-w", "work.db", &sha, N, &ok).is_err(), "another database");
        // Review L6: the hash comparison; review L2: an old installed
        // receipt for identical content does not confirm a new transfer.
        assert!(confirmed(&local, &stored, "node-w", "tasks.db", &"b".repeat(64), N, &ok).is_err(), "another hash");
        assert!(confirmed(&local, &stored, "node-w", "tasks.db", &sha, "ffffffffffffffffffffffffffffffff", &ok).is_err(), "another transfer");
        let refused = swarm_proto::wire::seal(&kpeer, &receipt(false, Some("clone-refused: holds a permit")));
        assert!(confirmed(&local, &stored, "node-w", "tasks.db", &sha, N, &refused).unwrap_err().contains("holds a permit"));
        let forged = swarm_proto::wire::seal(&kother, &receipt(true, None));
        assert!(confirmed(&local, &stored, "node-w", "tasks.db", &sha, N, &forged).is_err(), "another key");
    }

    /// H3: an answer stored between the end of the transfer and the rename
    /// (this node promoted) refuses the rename; so does a receive that
    /// outlived its limit on the sleep-counting clock. M4: the restore gate
    /// closed meanwhile refuses it too. The replica is unchanged each time.
    #[tokio::test]
    async fn the_final_step_checks_again_under_the_role_lock() {
        use super::super::state::Step;
        tokio::time::timeout(Duration::from_secs(60), async {
            let w = Worker::new().await;
            let replica = w.replica();
            let source = w.ws().join("origin.db");
            make_db(&source, 500).await;
            let sha = content_sha256(&source).unwrap();
            let before = std::fs::read(&replica).unwrap();
            let side = || Fake { source: source.clone(), cut: None, fail: false };
            // Promoted between the transfer and the rename.
            let promote = At(Step::Checked, || w.answer(Some("node-w"), 4));
            let e = w.receive_with(&side(), &sha, &promote).await.unwrap_err();
            assert!(format!("{e:#}").contains("holds a permit"), "{e:#}");
            assert_eq!(std::fs::read(&replica).unwrap(), before);
            // Another node named meanwhile.
            w.answer(Some("node-p"), 4);
            let other = At(Step::Checked, || w.answer(Some("node-q"), 5));
            let e = w.receive_with(&side(), &sha, &other).await.unwrap_err();
            assert!(format!("{e:#}").contains("not the primary this node knows"), "{e:#}");
            w.answer(Some("node-p"), 5);
            // The limit passed on the sleep-counting clock.
            let late = At(Step::Checked, || w.clock.advance(Duration::from_secs(21)));
            let inc = Incoming { db: "tasks.db", sender: "node-p", term: 5, sha256: &sha, limit: Duration::from_secs(20), into_compare: false };
            let e = receive(w.ws(), &w.local, &w.clock, &inc, &side(), &late).await.unwrap_err();
            assert!(format!("{e:#}").contains("outlived its time limit"), "{e:#}");
            // The restore gate closes meanwhile (and at the start): the
            // receiver stops (in this crate's tests the stop is a panic).
            use futures::FutureExt;
            let gate = w.ws().join(crate::restore_gate::GATE_PATH);
            let close = At(Step::Checked, || std::fs::write(&gate, "{\"txn\":\"t\",\"since\":\"now\",\"reason\":\"test\"}").unwrap());
            let inc = Incoming { term: 5, ..inc.clone() };
            let stopped = std::panic::AssertUnwindSafe(receive(w.ws(), &w.local, &w.clock, &inc, &side(), &close)).catch_unwind().await;
            assert!(stopped.is_err(), "the closed gate stops the final step");
            assert_eq!(std::fs::read(&replica).unwrap(), before, "the gate closed before the rename");
            let stopped = std::panic::AssertUnwindSafe(receive(w.ws(), &w.local, &w.clock, &inc, &side(), &super::super::state::NoStop)).catch_unwind().await;
            assert!(stopped.is_err(), "the closed gate stops the start");
            std::fs::remove_file(&gate).unwrap();
            for f in staging_files(w.ws(), "tasks.db") {
                std::fs::remove_file(f).unwrap();
            }
            assert_eq!(std::fs::read(&replica).unwrap(), before);
            receive(w.ws(), &w.local, &w.clock, &inc, &side(), &super::super::state::NoStop).await.unwrap();
            assert_eq!(rows(&replica).await, 500);
        })
        .await
        .expect("time limit");
    }

    /// H5: one receive per database at a time (a second is refused while the
    /// first runs), each with its own staging file.
    #[tokio::test]
    async fn a_second_receive_of_one_database_is_refused() {
        tokio::time::timeout(Duration::from_secs(60), async {
            struct Slow {
                source: PathBuf,
                go: Arc<tokio::sync::Notify>,
                started: Arc<tokio::sync::Notify>,
            }
            #[async_trait::async_trait]
            impl ReplicaSide for Slow {
                async fn run(&self, _db: &str, staging: &Path, _limit: Duration) -> Result<()> {
                    self.started.notify_one();
                    self.go.notified().await;
                    std::fs::copy(&self.source, staging)?;
                    Ok(())
                }
            }
            use std::sync::Arc;
            let w = Worker::new().await;
            let source = w.ws().join("origin.db");
            make_db(&source, 500).await;
            let sha = content_sha256(&source).unwrap();
            let (go, started) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
            let slow = Slow { source: source.clone(), go: go.clone(), started: started.clone() };
            let first = w.receive(&slow, &sha);
            let second = async {
                started.notified().await;
                assert_eq!(staging_files(w.ws(), "tasks.db").len(), 1, "the first receive's own staging file");
                let e = w.receive(&Fake { source: source.clone(), cut: None, fail: false }, &sha).await.unwrap_err();
                go.notify_one();
                e
            };
            let (r1, e2) = tokio::join!(first, second);
            assert!(format!("{e2:#}").contains("receive-busy"), "{e2:#}");
            r1.unwrap();
            assert_eq!(rows(&w.replica()).await, 500);
        })
        .await
        .expect("time limit");
    }

    /// M3: a link in place of the staging folder or of the replica is
    /// refused; nothing is written through it.
    #[tokio::test]
    async fn links_in_the_staging_folder_or_the_replica_are_refused() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let w = Worker::new().await;
            let source = w.ws().join("origin.db");
            make_db(&source, 50).await;
            let sha = content_sha256(&source).unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(w.ws().join("memory/swarm")).unwrap();
            let _ = std::fs::remove_dir_all(w.ws().join(STAGING_DIR));
            std::os::unix::fs::symlink(elsewhere.path(), w.ws().join(STAGING_DIR)).unwrap();
            let e = w.receive(&Fake { source: source.clone(), cut: None, fail: false }, &sha).await.unwrap_err();
            assert!(format!("{e:#}").contains("without following links"), "{e:#}");
            assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0, "nothing written through the link");
            std::fs::remove_file(w.ws().join(STAGING_DIR)).unwrap();
            // The replica itself a link to a protected file.
            let protected = elsewhere.path().join("settings.json");
            std::fs::write(&protected, "{}").unwrap();
            std::fs::remove_file(w.replica()).unwrap();
            std::os::unix::fs::symlink(&protected, w.replica()).unwrap();
            let e = w.receive(&Fake { source: source.clone(), cut: None, fail: false }, &sha).await.unwrap_err();
            assert!(format!("{e:#}").contains("without following links"), "{e:#}");
            assert_eq!(std::fs::read_to_string(&protected).unwrap(), "{}");
        })
        .await
        .expect("time limit");
    }

    /// H1: a returning node refuses every clone (and a state that cannot be
    /// read refuses too).
    #[tokio::test]
    async fn a_returning_node_refuses_every_clone() {
        let w = Worker::new().await;
        std::fs::create_dir_all(w.ws().join("memory/swarm")).unwrap();
        std::fs::write(w.ws().join(super::super::state::RETURNING_FILE), r#"{"since_term":3,"primary":"node-p","wrote_terms":[2],"at_wall":0}"#).unwrap();
        for db in super::super::shared::shared_names() {
            assert_eq!(check(w.ws(), &w.local, &w.clock, db, "node-p", 3), Err(Refusal::Returning), "{db}");
        }
        std::fs::write(w.ws().join(super::super::state::RETURNING_FILE), "{").unwrap();
        assert_eq!(check(w.ws(), &w.local, &w.clock, "tasks.db", "node-p", 3), Err(Refusal::Returning));
        std::fs::remove_file(w.ws().join(super::super::state::RETURNING_FILE)).unwrap();
        assert_eq!(check(w.ws(), &w.local, &w.clock, "tasks.db", "node-p", 3), Ok("tasks.db"));
    }

    async fn rows_rw(path: &Path) -> i64 {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).unwrap().create_if_missing(false).connect().await.unwrap();
        let check: String = sqlx::query_scalar("PRAGMA quick_check").fetch_one(&mut c).await.unwrap();
        assert_eq!(check, "ok");
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&mut c).await.unwrap();
        c.close().await.unwrap();
        n
    }

    /// The real tool, when it is pinned for the tests
    /// (`NUCLEUS_TEST_SQLITE3_RSYNC` = its path): its replica side writes
    /// the staging file; a run killed at random points leaves the replica
    /// byte for byte; a full run gives the origin's rows, with the
    /// origin's content hash. Skipped otherwise.
    #[tokio::test]
    async fn the_real_tool_with_kills_at_random_points() {
        let Some(tool) = std::env::var_os("NUCLEUS_TEST_SQLITE3_RSYNC").map(PathBuf::from).filter(|p| p.exists()) else {
            eprintln!("skipped: NUCLEUS_TEST_SQLITE3_RSYNC does not name a sqlite3_rsync binary (see the S5 notes)");
            return;
        };
        struct Real {
            tool: PathBuf,
            origin: PathBuf,
            kill_after: Option<Duration>,
        }
        #[async_trait::async_trait]
        impl ReplicaSide for Real {
            async fn run(&self, _db: &str, staging: &Path, _limit: Duration) -> Result<()> {
                let mut child = tokio::process::Command::new(&self.tool).arg(&self.origin).arg(staging).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true).spawn()?;
                if let Some(k) = self.kill_after {
                    match tokio::time::timeout(k, child.wait()).await {
                        Ok(Ok(s)) if s.success() => return Ok(()),
                        _ => {
                            let _ = child.kill().await;
                            bail!("killed");
                        }
                    }
                }
                let s = child.wait().await?;
                if !s.success() {
                    bail!("tool failed");
                }
                Ok(())
            }
        }
        for wal_state in ["absent", "empty", "nonempty", "pinned"] {
            let w = Worker::new().await;
            let replica = w.replica();
            let origin = w.ws().join("origin.db");
            make_db(&origin, 42).await;
            let sha = content_sha256(&origin).unwrap();
            let conn = rusqlite::Connection::open(&replica).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT INTO t VALUES (999999, NULL);").unwrap();
            if matches!(wal_state, "absent" | "empty" | "pinned") {
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            }
            let hold = match wal_state {
                "absent" => { drop(conn); None }
                "nonempty" => {
                    // Preserve exactly what an abrupt exit leaves behind:
                    // the pre-checkpoint database and its committed WAL.
                    let wal = replica.with_extension("db-wal");
                    let database = std::fs::read(&replica).unwrap();
                    let log = std::fs::read(&wal).unwrap();
                    assert!(!log.is_empty());
                    drop(conn);
                    std::fs::write(&replica, database).unwrap();
                    std::fs::write(wal, log).unwrap();
                    None
                }
                "pinned" => {
                    conn.execute_batch("BEGIN; SELECT * FROM t").unwrap();
                    Some(conn)
                }
                _ => Some(conn),
            };
            let side = Real { tool: tool.clone(), origin, kill_after: None };
            w.receive(&side, &sha).await.unwrap_or_else(|e| panic!("{wal_state}: {e:#}"));
            assert_eq!(rows(&replica).await, 42);
            drop(hold);
        }
        tokio::time::timeout(Duration::from_secs(120), async {
            let w = Worker::new().await;
            let replica = w.replica();
            let origin = w.ws().join("origin.db");
            make_db(&origin, 20_000).await;
            let sha = content_sha256(&origin).unwrap();
            let before = std::fs::read(&replica).unwrap();
            for ms in [0u64, 1, 2, 5, 10, 20, 40, 80, 120, 160] {
                let side = Real { tool: tool.clone(), origin: origin.clone(), kill_after: Some(Duration::from_millis(ms)) };
                if w.receive(&side, &sha).await.is_ok() {
                    // The run finished before the kill: a complete clone.
                    assert_eq!(rows(&replica).await, 20_000);
                    return;
                }
                assert_eq!(std::fs::read(&replica).unwrap(), before, "killed after {ms} ms");
            }
            w.receive(&Real { tool, origin, kill_after: None }, &sha).await.unwrap();
            assert_eq!(rows(&replica).await, 20_000);
        })
        .await
        .expect("time limit");
    }
}

/// Finding 8 after the acceptance on the final build: `swarm status` says
/// when the running node daemon's installed file was replaced.
#[cfg(test)]
mod f8_tests {
    use super::*;
    #[test]
    fn f8_the_status_names_a_daemon_whose_installed_file_was_replaced() {
        use std::os::unix::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // This process as the daemon: its own file is unchanged.
        record_daemon_start(&ws).unwrap();
        assert_eq!(daemon_replaced(&ws), None);
        // A daemon started from its installed file (a copy of sleep).
        let bin = d.path().join("nucleus");
        std::fs::copy("/bin/sleep", &bin).unwrap();
        let mut child = std::process::Command::new(&bin).arg("30").spawn().unwrap();
        let m = std::fs::metadata(&bin).unwrap();
        let rec = DaemonStart { pid: child.id(), exe: bin.clone(), dev: m.dev(), ino: m.ino(), started_wall: 0 };
        std::fs::write(ws.join(DAEMON_START_FILE), serde_json::to_vec(&rec).unwrap()).unwrap();
        assert_eq!(daemon_replaced(&ws), None, "not replaced");
        // install-node-binary.sh: a new file renamed over the path.
        let new = d.path().join(".nucleus.new");
        std::fs::copy("/bin/sleep", &new).unwrap();
        std::fs::rename(&new, &bin).unwrap();
        let line = daemon_replaced(&ws).expect("one line");
        assert!(line.contains("was replaced since it started") && line.contains(&format!("pid {}", child.id())) && line.contains("restart the node job"), "{line}");
        std::fs::remove_file(&bin).unwrap();
        assert!(daemon_replaced(&ws).unwrap().contains("was removed"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(daemon_replaced(&ws), None, "no daemon runs: nothing to restart");
        std::fs::remove_file(ws.join(DAEMON_START_FILE)).unwrap();
        assert_eq!(daemon_replaced(&ws), None, "a daemon of an older build writes no record");
    }
}
