//! The receiving side of the data clone (ADR-049 §2.4, package S5), and the
//! transport program's word contract.
//!
//! The byte stream reaches this node over the node daemon's route `POST
//! /v1/swarm/clone` (`crate::node::server`), signed with the node protocol
//! (instance kind included) by the sending node. The route checks the
//! request ([`check`]) and starts `nucleus swarm receive <db> --sender
//! <node> --term <t>` with an argument list (no shell); the receiver checks
//! again and runs the pinned `sqlite3_rsync`'s replica side into a staging
//! file in the same folder as the replica, then checkpoints it, runs
//! `quick_check`, and renames it over the replica. A refused, interrupted
//! or failed clone leaves the previous replica byte for byte.
//!
//! The safety half ([`check`]): refused when the swarm is off, when the
//! database is not in this node's shared list, when this node holds a
//! permit (it is the primary), when the sender is not the primary named in
//! this node's stored answer (signature checked), when the sender's term is
//! lower than the highest term this node has seen, and while a return check
//! runs ([`return_check_running`], package S10's hook).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use swarm_proto::clock::Clock;

use super::gate::{self, Action, ActionKind};
use super::role::{self, Local};

/// The staging file's name prefix, in the replica's own folder (`memory/`),
/// so the rename is atomic.
pub const STAGING_PREFIX: &str = ".swarm-staging-";

/// Why this node refuses a clone (code-owned texts, [`Refusal::text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    SwarmOff,
    NotShared,
    HoldsPermit { term: u64 },
    NoAnswer,
    NotThePrimary { sender: String, primary: Option<String> },
    LowerTerm { term: u64, highest: u64 },
    ReturnCheck,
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
            Self::ReturnCheck => "clone-refused: a return check runs on this node".into(),
        }
    }
}

/// Package S10's hook: whether a return check runs on this node (its
/// replicas are compared, so no clone may change them). Until S10 none runs.
pub fn return_check_running(_ws: &Path) -> bool {
    false
}

/// The receiver's checks for a clone of `db` from `sender` in `term`; the
/// database's name from this node's own shared list.
pub fn check(ws: &Path, local: &Local, clock: &dyn Clock, db: &str, sender: &str, term: u64) -> Result<&'static str, Refusal> {
    if !local.cfg.enabled {
        return Err(Refusal::SwarmOff);
    }
    let name = super::shared::shared_name(db).ok_or(Refusal::NotShared)?;
    if let Ok(p) = gate::permit_with(ws, local, clock, &Action { kind: ActionKind::StatusProbe, max: Duration::ZERO }) {
        return Err(Refusal::HoldsPermit { term: p.term });
    }
    let stored = role::load(ws).ok().flatten().ok_or(Refusal::NoAnswer)?;
    if !swarm_proto::keys::valid_public_key(&local.cfg.decider_key) {
        return Err(Refusal::NoAnswer);
    }
    let a = swarm_proto::wire::open::<swarm_proto::wire::Answer>(&local.cfg.decider_key, local.instance, &stored.answer).map_err(|_| Refusal::NoAnswer)?;
    if a.to != local.node {
        return Err(Refusal::NoAnswer);
    }
    if a.primary.as_deref() != Some(sender) {
        return Err(Refusal::NotThePrimary { sender: sender.to_string(), primary: a.primary });
    }
    let highest = stored.highest_term.max(a.term);
    if term < highest {
        return Err(Refusal::LowerTerm { term, highest });
    }
    if return_check_running(ws) {
        return Err(Refusal::ReturnCheck);
    }
    Ok(name)
}

/// The staging file of `db` (a name from the shared list).
pub fn staging_path(ws: &Path, db: &str) -> PathBuf {
    ws.join("memory").join(format!("{STAGING_PREFIX}{db}"))
}

fn remove_with_logs(p: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
    }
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

/// Receive one database: stage, sync, checkpoint, check, rename. Any
/// failure removes the staging file and leaves the replica as it was.
pub async fn receive(ws: &Path, db: &'static str, side: &dyn ReplicaSide, limit: Duration) -> Result<()> {
    let replica = ws.join("memory").join(db);
    // The restore gate (ADR-043): no clone while a restore holds the root.
    crate::restore_gate::admit_db(&replica)?;
    let staging = staging_path(ws, db);
    remove_with_logs(&staging);
    let staged = async {
        // Start from the current replica, so only the changed pages travel.
        // A replica with log content (a database this node wrote before it
        // was a worker) is not copied: the clone sends it whole.
        let wal = PathBuf::from(format!("{}-wal", replica.display()));
        let wal_empty = std::fs::metadata(&wal).map(|m| m.len() == 0).unwrap_or(true);
        if replica.exists() && wal_empty {
            std::fs::copy(&replica, &staging).context("copying the replica to the staging file")?;
        }
        side.run(db, &staging, limit).await?;
        finish_staging(&staging).await
    }
    .await;
    if let Err(e) = staged {
        remove_with_logs(&staging);
        return Err(e);
    }
    std::fs::rename(&staging, &replica).context("renaming the staging file over the replica")?;
    // The replica is in rollback-journal mode now; logs of its earlier form
    // are not read again (a reader that has them open keeps its old file).
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", replica.display()));
    }
    if let Some(dir) = replica.parent() {
        let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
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
}

/// What the daemon's clone route does with a request it authenticated.
/// Production: [`ProcessReceiver`]; tests give a fake.
pub trait CloneReceiver: Send + Sync {
    /// The receiver's checks ([`check`]), before the connection is taken
    /// over: the database's name, or the refusal's text.
    fn check(&self, ws: &Path, db: &str, sender: &str, term: u64) -> std::result::Result<&'static str, String>;
    /// Start the receiver whose standard input and output carry the stream.
    fn start(&self, ws: &Path, db: &'static str, sender: &str, term: u64) -> Result<tokio::process::Child>;
    /// The receiver's time limit.
    fn limit(&self, ws: &Path) -> Duration;
}

/// `nucleus swarm receive <db> --sender <node> --term <t>`, this binary,
/// with an argument list (no shell); the sender is the authenticated
/// caller, the database a name from this node's own list.
pub struct ProcessReceiver;

impl CloneReceiver for ProcessReceiver {
    fn check(&self, ws: &Path, db: &str, sender: &str, term: u64) -> std::result::Result<&'static str, String> {
        let local = Local::load(ws).map_err(|e| format!("clone-refused: the swarm settings cannot be read: {e:#}"))?;
        check(ws, &local, &swarm_proto::clock::SystemClock, db, sender, term).map_err(|r| r.text())
    }

    fn start(&self, ws: &Path, db: &'static str, sender: &str, term: u64) -> Result<tokio::process::Child> {
        let exe = std::env::current_exe().context("this binary's path")?;
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args(["swarm", "receive", db, "--sender", sender, "--term", &term.to_string()])
            .env("NUCLEUS_WORKSPACE_ROOT", ws)
            .current_dir(ws)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        cmd.spawn().context("starting the clone receiver")
    }

    fn limit(&self, ws: &Path) -> Duration {
        Local::load(ws).ok().and_then(|l| l.cfg.timing().ok()).map(|t| t.receive_timeout).unwrap_or(Duration::from_secs(60))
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
            "-e none peer sqlite3_rsync --replica approvals.db approvals.db",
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
        for i in 0..rows {
            sqlx::query("INSERT INTO t VALUES (?1, ?2)").bind(i).bind("p".repeat(200)).execute(&mut c).await.unwrap();
        }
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

    /// A completed clone replaces the replica (checked, one file); a failed,
    /// interrupted or damaged one (cut at random points, a full disk, a
    /// file that is not a database) leaves the replica byte for byte and no
    /// staging file.
    #[tokio::test]
    async fn an_interrupted_clone_leaves_the_replica_byte_for_byte() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let d = tempfile::tempdir().unwrap();
            let ws = d.path();
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            let replica = ws.join("memory/tasks.db");
            make_db(&replica, 10).await;
            let source = d.path().join("origin.db");
            make_db(&source, 500).await;
            let before = std::fs::read(&replica).unwrap();
            let len = std::fs::metadata(&source).unwrap().len();
            // Interrupted at points through the file, and a full disk.
            let mut seed = 0x9e3779b97f4a7c15u64;
            for _ in 0..20 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let cut = seed % len;
                let r = receive(ws, "tasks.db", &Fake { source: source.clone(), cut: Some(cut), fail: true }, Duration::from_secs(5)).await;
                assert!(r.is_err());
                assert_eq!(std::fs::read(&replica).unwrap(), before, "cut at {cut}");
                assert!(!staging_path(ws, "tasks.db").exists());
            }
            // A truncated file reported as complete: the check refuses it.
            let r = receive(ws, "tasks.db", &Fake { source: source.clone(), cut: Some(len / 2), fail: false }, Duration::from_secs(5)).await;
            assert!(r.is_err());
            assert_eq!(std::fs::read(&replica).unwrap(), before);
            // A completed clone.
            receive(ws, "tasks.db", &Fake { source: source.clone(), cut: None, fail: false }, Duration::from_secs(5)).await.unwrap();
            assert_eq!(rows(&replica).await, 500);
            assert!(!staging_path(ws, "tasks.db").exists());
            assert!(!PathBuf::from(format!("{}-wal", replica.display())).exists(), "one file");
        })
        .await
        .expect("time limit");
    }

    /// The real tool, when it is pinned for the tests
    /// (`NUCLEUS_TEST_SQLITE3_RSYNC` = its path): its replica side writes
    /// the staging file; a run killed at random points leaves the replica
    /// byte for byte; a full run gives the origin's rows. Skipped otherwise.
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
        tokio::time::timeout(Duration::from_secs(120), async {
            let d = tempfile::tempdir().unwrap();
            let ws = d.path();
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            let replica = ws.join("memory/tasks.db");
            make_db(&replica, 10).await;
            let origin = d.path().join("origin.db");
            make_db(&origin, 20_000).await;
            let before = std::fs::read(&replica).unwrap();
            for ms in [0u64, 1, 2, 5, 10, 20, 40, 80, 120, 160] {
                let side = Real { tool: tool.clone(), origin: origin.clone(), kill_after: Some(Duration::from_millis(ms)) };
                if receive(ws, "tasks.db", &side, Duration::from_secs(30)).await.is_ok() {
                    // The run finished before the kill: a complete clone.
                    assert_eq!(rows(&replica).await, 20_000);
                    return;
                }
                assert_eq!(std::fs::read(&replica).unwrap(), before, "killed after {ms} ms");
            }
            receive(ws, "tasks.db", &Real { tool, origin, kill_after: None }, Duration::from_secs(30)).await.unwrap();
            assert_eq!(rows(&replica).await, 20_000);
        })
        .await
        .expect("time limit");
    }
}
