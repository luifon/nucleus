//! The sending side of the data clone (ADR-049 §2.4, package S5).
//!
//! "The primary clones each shared database to every worker every few
//! seconds with SQLite's remote-copy tool (`sqlite3_rsync`), over the
//! private network." Each cycle, for each shared database whose file or log
//! changed since the last cycle, and each worker:
//!
//! 1. copy it locally into the candidate `memory/swarm/sent/<peer>/candidate/<db>`
//!    with the tool, local to local, and record the candidate's content hash
//!    in `memory/swarm.db` (the signer signs a clone request only for a
//!    recorded candidate; the receiver installs only a file with that hash);
//! 2. take a permit for the transfer's time limit, immediately before it
//!    starts (a transfer that would outlast the permit is not started; a
//!    refused permit ends the cycle);
//! 3. sync the candidate to the peer: the tool starts the transport program
//!    as its "remote shell" (`--ssh nucleus-swarm-transport`), which opens
//!    the node daemon's route to the peer with the signed node protocol and
//!    carries the bytes; no SSH, no new listener;
//! 4. only after the transfer completed: rename the candidate to the kept
//!    file `memory/swarm/sent/<peer>/<db>` (what the peer has) and record
//!    the clone. A refused permit or a failed transfer leaves the kept file
//!    as it was (fix round M1).
//!
//! The tool builds its remote command line through a shell, so every word
//! on it is from a closed set: the transport program's name, the host word
//! [`HOST_WORD`], the remote program word [`EXE_WORD`], the database's name
//! (from the shared list; the tool runs in the kept file's folder, so the
//! origin is that name too) and the tool's own options. The peer and the
//! term reach the transport program in its environment, never on the
//! command line; the transport script's own path is found through `PATH`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use super::gate::{self, Action, ActionKind, Permit, Refusal};

pub const SENT_DIR: &str = "memory/swarm/sent";
pub const BASE_DIR: &str = "memory/swarm/base";
pub const BIN_DIR: &str = "memory/swarm/bin";
/// The transport program's name, as the tool's `--ssh` word (found through
/// `PATH` in [`BIN_DIR`]).
pub const TRANSPORT_NAME: &str = "nucleus-swarm-transport";
/// The host word on the tool's command line (the peer travels in
/// [`ENV_PEER`]).
pub const HOST_WORD: &str = "peer";
/// The remote program word (`--exe`): the transport program does not run
/// it; the receiver runs its own pinned tool.
pub const EXE_WORD: &str = "sqlite3_rsync";
pub const ENV_PEER: &str = "NUCLEUS_CLONE_PEER";
pub const ENV_TERM: &str = "NUCLEUS_CLONE_TERM";
/// The candidate's content hash, for the transport's request.
pub const ENV_SHA: &str = "NUCLEUS_CLONE_SHA256";
/// Fix round of S6 (L2): the transfer's nonce, for the transport program.
pub const ENV_NONCE: &str = "NUCLEUS_CLONE_NONCE";
/// The candidate folder's name under `memory/swarm/sent/<peer>/`.
pub const CANDIDATE_DIR: &str = "candidate";
/// Fix round of S10, H4: a candidate whose receipt did not arrive (the
/// peer may have installed it), kept under `<peer>/unconfirmed/<db>` until a
/// later transfer of that database is confirmed; a returning node's base can
/// be it (`swarm::changes::base_by_hash`).
pub const UNCONFIRMED_DIR: &str = "unconfirmed";
/// The release date of SQLite 3.50.0, the first version whose
/// `sqlite3_rsync` both sides need (the tool's own requirement).
pub const MIN_RELEASE: &str = "2025-05-29";

/// The pinned tool from `[swarm] rsync_bin` and `rsync_sha256`.
pub fn tool(cfg: &crate::config::SwarmConfig) -> Result<crate::work::tools::Pin> {
    if cfg.rsync_bin.trim().is_empty() || cfg.rsync_sha256.trim().is_empty() {
        bail!("rsync-not-pinned: [swarm] rsync_bin and rsync_sha256 are not set");
    }
    crate::work::tools::Pin::pinned(Path::new(cfg.rsync_bin.trim()), &cfg.rsync_sha256)
}

/// The tool's release date from `--version` (`YYYY-MM-DD HH:MM:SS <id>`).
pub fn release_date(version_output: &str) -> Option<&str> {
    let d = version_output.split_whitespace().next()?;
    let ok = d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-' && d.chars().filter(|c| c.is_ascii_digit()).count() == 8;
    ok.then_some(d)
}

/// The tool must be 3.50.0 or later (`rsync-too-old` otherwise).
pub async fn check_version(pin: &crate::work::tools::Pin) -> Result<String> {
    let mut cmd = pin.command()?;
    cmd.arg("--version").stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await.context("sqlite3_rsync --version timed out")??;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match release_date(&text) {
        Some(d) if d >= MIN_RELEASE => Ok(d.to_string()),
        Some(d) => bail!("rsync-too-old: sqlite3_rsync of {d} is older than 3.50.0 ({MIN_RELEASE})"),
        None => bail!("rsync-version-unknown: sqlite3_rsync --version printed no release date"),
    }
}

/// What tells a cycle that a database changed: the sizes and modification
/// times of the file and its log, the file's header (its change counter)
/// and the log's header (its salts and checkpoint number, which change when
/// the log restarts at the same size; review L3).
pub fn fingerprint(db: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let head = |p: &Path, n: usize| -> String {
        let mut buf = vec![0u8; n];
        let got = std::fs::File::open(p).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
        buf[..got].iter().map(|b| format!("{b:02x}")).collect()
    };
    let m = std::fs::metadata(db).ok()?;
    let wal_path = PathBuf::from(format!("{}-wal", db.display()));
    let wal = std::fs::metadata(&wal_path).ok();
    Some(format!(
        "{}:{}:{}:{}:{}:{}",
        m.len(),
        m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
        wal.as_ref().map(|w| w.len()).unwrap_or(0),
        wal.as_ref().map(|w| w.mtime() as i128 * 1_000_000_000 + w.mtime_nsec() as i128).unwrap_or(0),
        head(db, 100),
        if wal.is_some() { head(&wal_path, 32) } else { String::new() }
    ))
}

/// A peer name usable as a folder name.
pub fn valid_peer(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) && !name.starts_with('.')
}

/// The permit, taken immediately before each transfer.
pub trait PermitSource: Send + Sync {
    fn permit(&self, max: Duration) -> std::result::Result<Permit, Refusal>;
}

/// The permit of this machine (`swarm::gate::permit`).
pub struct LivePermit(pub PathBuf);

impl PermitSource for LivePermit {
    fn permit(&self, max: Duration) -> std::result::Result<Permit, Refusal> {
        gate::permit(&self.0, &Action { kind: ActionKind::CloneTransfer, max })
    }
}

/// The two tool runs of one transfer. Production: [`ToolTransfer`].
#[async_trait::async_trait]
pub trait Transfer: Send + Sync {
    /// Copy `origin` into `kept` (local to local).
    async fn copy_local(&self, origin: &Path, kept: &Path, limit: Duration) -> Result<()>;
    /// Sync `<dir>/<db>` (the candidate) with content hash `sha256` to
    /// `peer` within `limit`.
    async fn send(&self, peer: &str, db: &str, dir: &Path, term: u64, sha256: &str, nonce: &str, limit: Duration) -> Result<()>;
    /// The peer's signed receipt that it installed `db` with `sha256`
    /// (fix round of S4b, F2); `Err` names why not (a refusal, no receipt).
    async fn confirm(&self, peer: &str, db: &str, sha256: &str, nonce: &str) -> Result<()>;
}

/// The pinned tool and the transport program.
pub struct ToolTransfer {
    pub pin: crate::work::tools::Pin,
    pub ws: PathBuf,
    /// The peers' node clients, for the receipts.
    pub clients: Vec<crate::node::client::NodeClient>,
}

/// Write the transport script `memory/swarm/bin/nucleus-swarm-transport`
/// (mode 0700): it runs this binary's `swarm transport` with the tool's
/// words. Rewritten at each sender start.
pub fn write_transport_script(ws: &Path, nucleus: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let dir = ws.join(BIN_DIR);
    std::fs::create_dir_all(&dir)?;
    let quoted = format!("'{}'", nucleus.display().to_string().replace('\'', "'\\''"));
    let path = dir.join(TRANSPORT_NAME);
    let tmp = dir.join(format!(".{TRANSPORT_NAME}.tmp"));
    std::fs::write(&tmp, format!("#!/bin/sh\nexec {quoted} swarm transport \"$@\"\n"))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700))?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Run the tool in its own process group and, at the limit, kill the whole
/// group: the transport the tool started through a shell ends with it
/// (review L1).
async fn run_limited(mut cmd: tokio::process::Command, limit: Duration, what: &str) -> Result<()> {
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).kill_on_drop(true).process_group(0);
    let child = cmd.spawn().with_context(|| format!("starting {what}"))?;
    let group = child.id().map(|p| p as i32);
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(Ok(o)) if o.status.success() => Ok(()),
        Ok(Ok(o)) => bail!("{what} ended with {}: {}", o.status, String::from_utf8_lossy(&o.stderr).trim().chars().take(300).collect::<String>()),
        Ok(Err(e)) => Err(e).with_context(|| format!("waiting for {what}")),
        Err(_) => {
            if let Some(g) = group {
                // SAFETY: killpg with the group id of the child we started.
                unsafe {
                    libc::killpg(g, libc::SIGKILL);
                }
            }
            bail!("{what} took longer than its limit of {} s", limit.as_secs())
        }
    }
}

#[async_trait::async_trait]
impl Transfer for ToolTransfer {
    async fn copy_local(&self, origin: &Path, kept: &Path, limit: Duration) -> Result<()> {
        if let Some(d) = kept.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut cmd = self.pin.command()?;
        cmd.arg(origin).arg(kept);
        run_limited(cmd, limit, "the local copy").await
    }

    async fn send(&self, peer: &str, db: &str, dir: &Path, term: u64, sha256: &str, nonce: &str, limit: Duration) -> Result<()> {
        let db = super::shared::shared_name(db).context("not a shared database")?;
        let mut cmd = self.pin.command()?;
        cmd.current_dir(dir)
            .arg(db)
            .arg(format!("{HOST_WORD}:{db}"))
            .arg("--ssh")
            .arg(TRANSPORT_NAME)
            .arg("--exe")
            .arg(EXE_WORD)
            .env("PATH", format!("{}:/usr/bin:/bin", self.ws.join(BIN_DIR).display()))
            .env(ENV_PEER, peer)
            .env(ENV_TERM, term.to_string())
            .env(ENV_SHA, sha256)
            .env(ENV_NONCE, nonce)
            .env("NUCLEUS_WORKSPACE_ROOT", &self.ws);
        run_limited(cmd, limit, "the clone transfer").await
    }

    async fn confirm(&self, peer: &str, db: &str, sha256: &str, nonce: &str) -> Result<()> {
        let client = self.clients.iter().find(|c| c.node() == peer).with_context(|| format!("{peer} is not in [nodes] peers"))?;
        let signed = client.clone_receipt(db, sha256, nonce).await?.with_context(|| format!("{peer} recorded no receipt for this transfer"))?;
        let local = super::role::Local::load(&self.ws)?;
        let stored = super::role::load(&self.ws).map_err(anyhow::Error::msg)?.context("no stored answer")?;
        super::receive::confirmed(&local, &stored, peer, db, sha256, nonce, &signed).map_err(anyhow::Error::msg)
    }
}

/// What one transfer did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Sent { peer: String, db: &'static str, term: u64 },
    Unchanged { peer: String, db: &'static str },
    Failed { peer: String, db: &'static str, why: String },
    /// No permit: the cycle ended here.
    NoPermit { why: String },
}

/// The sender: the last fingerprint sent per (peer, database).
pub struct Sender<'a> {
    pub ws: PathBuf,
    pub transfer: &'a dyn Transfer,
    pub permit: &'a dyn PermitSource,
    /// The transfer's time limit (`[swarm] clone_timeout`).
    pub limit: Duration,
    pub last: HashMap<(String, &'static str), String>,
}

impl<'a> Sender<'a> {
    /// One cycle over every shared database and every peer.
    pub async fn cycle(&mut self, peers: &[String]) -> Vec<Outcome> {
        let mut out = Vec::new();
        for db in super::shared::shared_names() {
            let path = self.ws.join("memory").join(db);
            let Some(before) = fingerprint(&path) else { continue };
            if peers.iter().any(|peer| valid_peer(peer) && self.last.get(&(peer.clone(), db)) != Some(&before)) {
                if let Err(error) = super::changes::stamp_serving_origins(&self.ws, db).await {
                    for peer in peers {
                        out.push(Outcome::Failed { peer: peer.clone(), db, why: format!("{error:#}") });
                    }
                    continue;
                }
            }
            let Some(fp) = fingerprint(&path) else { continue };
            for peer in peers {
                if !valid_peer(peer) {
                    out.push(Outcome::Failed { peer: peer.clone(), db, why: "the peer's name is not usable as a folder name".into() });
                    continue;
                }
                if self.last.get(&(peer.clone(), db)) == Some(&fp) {
                    out.push(Outcome::Unchanged { peer: peer.clone(), db });
                    continue;
                }
                let kept_dir = self.ws.join(SENT_DIR).join(peer);
                let cand_dir = kept_dir.join(CANDIDATE_DIR);
                let candidate = cand_dir.join(db);
                let prepared = async {
                    // The folders, opened without following links (fix
                    // round M3).
                    super::receive::secure_dir(&self.ws, &["memory", "swarm", "sent", peer, CANDIDATE_DIR])?;
                    remove_db_files(&candidate);
                    self.transfer.copy_local(&path, &candidate, self.limit).await?;
                    fold_log(&candidate).await?;
                    let sha = super::receive::content_sha256(&candidate)?;
                    super::store::record_candidate(&self.ws, peer, db, &sha).await?;
                    anyhow::Ok(sha)
                };
                let sha = match prepared.await {
                    Ok(s) => s,
                    Err(e) => {
                        out.push(Outcome::Failed { peer: peer.clone(), db, why: format!("{e:#}") });
                        continue;
                    }
                };
                // The permit immediately before the transfer, for its whole
                // time limit.
                let permit = match self.permit.permit(self.limit) {
                    Ok(p) => p,
                    Err(r) => {
                        remove_db_files(&candidate);
                        out.push(Outcome::NoPermit { why: r.text() });
                        return out;
                    }
                };
                // A new nonce per transfer: only this transfer's receipt
                // confirms it (fix round of S6, L2).
                let nonce = crate::operator_auth::random_hex(16).unwrap_or_default();
                let sent = match self.transfer.send(peer, db, &cand_dir, permit.term(), &sha, &nonce, self.limit).await {
                    // Only the receiver's installed receipt makes the
                    // candidate what the peer has (fix round of S4b, F2).
                    Ok(()) => self.transfer.confirm(peer, db, &sha, &nonce).await,
                    Err(e) => Err(e),
                };
                match sent {
                    Ok(()) => {
                        // The peer has it: the candidate becomes the kept file.
                        if let Err(e) = std::fs::rename(&candidate, kept_dir.join(db)) {
                            out.push(Outcome::Failed { peer: peer.clone(), db, why: format!("the sent candidate could not be kept: {e}") });
                            continue;
                        }
                        remove_db_files(&candidate);
                        remove_db_files(&kept_dir.join(UNCONFIRMED_DIR).join(db));
                        self.last.insert((peer.clone(), db), fp.clone());
                        if let Err(e) = super::store::record(&self.ws, peer, db, "sent", permit.term(), Some(&fp)).await {
                            tracing::warn!(err = %format!("{e:#}"), "swarm clone: the sent clone was not recorded");
                        }
                        out.push(Outcome::Sent { peer: peer.clone(), db, term: permit.term() });
                    }
                    Err(e) => {
                        // Kept: the peer may have installed it.
                        let un = kept_dir.join(UNCONFIRMED_DIR);
                        if std::fs::create_dir_all(&un).and_then(|_| std::fs::rename(&candidate, un.join(db))).is_err() {
                            remove_db_files(&candidate);
                        }
                        out.push(Outcome::Failed { peer: peer.clone(), db, why: format!("{e:#}") });
                    }
                }
            }
        }
        out
    }
}

/// Remove a database file and its log files.
fn remove_db_files(p: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
    }
}

/// Fold a candidate's log into it, so its file alone is what the peer
/// receives (its content hash covers everything).
pub(super) async fn fold_log(candidate: &Path) -> Result<()> {
    use sqlx::{ConnectOptions, Connection};
    use std::str::FromStr;
    let mut conn = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", candidate.display()))?
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
        .context("opening the candidate")?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut conn).await?;
    // The installed replica is in DELETE mode. Hash that same single-file
    // representation, including its journal-mode header bytes, rather than
    // keeping a WAL-mode candidate whose hash cannot match a promotion copy.
    let mode:String=sqlx::query_scalar("PRAGMA journal_mode = DELETE").fetch_one(&mut conn).await?;
    if !mode.eq_ignore_ascii_case("delete"){bail!("the candidate cannot enter rollback-journal mode");}
    conn.close().await.ok();
    if std::fs::metadata(format!("{}-wal", candidate.display())).map(|m| m.len()).unwrap_or(0) > 0 {
        bail!("the candidate's log could not be folded into it");
    }
    Ok(())
}

/// The workers to clone to: the nodes of the stored answer's list other
/// than this one, that `[nodes] peers` can reach.
pub fn workers(ws: &Path, local: &super::role::Local, configured: &[String]) -> Vec<String> {
    let Ok(Some(stored)) = super::role::load(ws) else { return Vec::new() };
    let Ok(a) = super::role::verified(local, &stored) else { return Vec::new() };
    a.nodes.iter().map(|n| n.name.clone()).filter(|n| *n != local.node && configured.contains(n)).collect()
}

/// At promotion (package S7 calls it): copy every replica to
/// `memory/swarm/base/<db>`, the file this node took over with.
#[cfg(test)]
pub fn copy_base(ws: &Path) -> Result<Vec<&'static str>> {
    copy_base_into(ws, &ws.join(BASE_DIR))
}

pub(super) fn copy_base_into(ws: &Path, dir: &Path) -> Result<Vec<&'static str>> {
    std::fs::create_dir_all(dir)?;
    let staging = tempfile::tempdir_in(dir)?;
    let mut done = Vec::new();
    for db in super::shared::shared_names() {
        let replica = ws.join("memory").join(db);
        if !replica.try_exists()? {
            continue;
        }
        let snapshot = || -> Result<()> {
            let source = rusqlite::Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            source.execute_batch("BEGIN")?;
            let schema_version: i32 = source.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
            let path = staging.path().join(db);
            super::role::write_private(&path, b"")?;
            let mut destination = rusqlite::Connection::open(path)?;
            // Keep page layout so an unchanged replica can still match the
            // sender's content hash. SQLite includes committed WAL pages.
            let backup = rusqlite::backup::Backup::new(&source, &mut destination)?;
            anyhow::ensure!(
                matches!(backup.step(-1)?, rusqlite::backup::StepResult::Done),
                "the database is busy during promotion"
            );
            drop(backup);
            // The backup API increments the destination schema cookie.
            // This is a new file, so preserve the source cookie for hashing.
            destination.pragma_update(None, "schema_version", schema_version)?;
            let mode: String = destination.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
            anyhow::ensure!(mode.eq_ignore_ascii_case("delete"), "the snapshot cannot enter rollback-journal mode");
            Ok(())
        };
        snapshot().with_context(|| format!("snapshotting {db} at promotion"))?;
        done.push(db);
    }
    for db in &done {
        let file = staging.path().join(db);
        std::fs::File::open(&file)?.sync_all()?;
        std::fs::rename(file, dir.join(db))?;
    }
    std::fs::File::open(dir)?.sync_all()?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A transfer that copies files: the local copy as the tool would, the
    /// send into `remote/<peer>/<db>` (what the peer receives).
    struct Files {
        remote: PathBuf,
        sends: Mutex<Vec<(String, String, u64)>>,
        fail: Mutex<bool>,
        /// The receiver's final step refuses after the tool exited 0.
        refuse: Mutex<Option<String>>,
    }

    #[async_trait::async_trait]
    impl Transfer for Files {
        async fn copy_local(&self, origin: &Path, kept: &Path, _limit: Duration) -> Result<()> {
            std::fs::create_dir_all(kept.parent().unwrap())?;
            std::fs::copy(origin, kept)?;
            Ok(())
        }
        async fn send(&self, peer: &str, db: &str, dir: &Path, term: u64, sha256: &str, _nonce: &str, _limit: Duration) -> Result<()> {
            assert_eq!(super::super::receive::content_sha256(&dir.join(db)).unwrap(), sha256, "the request names the candidate's hash");
            if *self.fail.lock().unwrap() {
                bail!("the transfer failed");
            }
            let to = self.remote.join(peer);
            std::fs::create_dir_all(&to)?;
            std::fs::copy(dir.join(db), to.join(db))?;
            self.sends.lock().unwrap().push((peer.into(), db.into(), term));
            Ok(())
        }
        async fn confirm(&self, _peer: &str, _db: &str, _sha256: &str, _nonce: &str) -> Result<()> {
            match self.refuse.lock().unwrap().clone() {
                Some(why) => bail!("the receiver refused: {why}"),
                None => Ok(()),
            }
        }
    }

    /// A small database with `rows` rows.
    async fn make_db(path: &Path, rows: i64) {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).unwrap().create_if_missing(true).connect().await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS t (x INTEGER)").execute(&mut c).await.unwrap();
        for i in 0..rows {
            sqlx::query("INSERT INTO t VALUES (?1)").bind(i).execute(&mut c).await.unwrap();
        }
        c.close().await.unwrap();
    }

    /// Permits: given while `left` > 0, each one counted down.
    struct Counted {
        left: Mutex<u32>,
        asked: Mutex<Vec<Duration>>,
    }

    impl PermitSource for Counted {
        fn permit(&self, max: Duration) -> std::result::Result<Permit, Refusal> {
            self.asked.lock().unwrap().push(max);
            let mut l = self.left.lock().unwrap();
            if *l == 0 {
                return Err(Refusal::Expired { term: 7 });
            }
            *l -= 1;
            Ok(gate::test_support::test_permit(ActionKind::CloneTransfer, 7, Some(max)))
        }
    }

    fn setup() -> (tempfile::TempDir, Files) {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let remote = d.path().join("remote");
        (d, Files { remote, sends: Mutex::new(vec![]), fail: Mutex::new(false), refuse: Mutex::new(None) })
    }

    #[tokio::test]
    async fn successive_clones_reuse_the_origins_written_to_the_primary() {
        let (d, files) = setup();
        let ws = d.path().join("ws");
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let queue = crate::whatsapp_queue::open(&ws).await.unwrap();
        let permits = Counted { left: Mutex::new(100), asked: Mutex::new(vec![]) };
        let mut sender = Sender {
            ws: ws.clone(), transfer: &files, permit: &permits,
            limit: Duration::from_secs(30), last: HashMap::new(),
        };
        for expected in 1..=2_i64 {
            sqlx::query("INSERT INTO outbound_queue(target, body, source, enqueued_at, status)
                        VALUES('fixture','message','fixture','now','pending')")
                .execute(&queue).await.unwrap();
            let sent = sender.cycle(&["node-b".into()]).await;
            assert!(sent.iter().any(|outcome| matches!(outcome, Outcome::Sent { db: "whatsapp.db", .. })), "{sent:?}");
            let actual: Vec<(String, i64)> = sqlx::query_as(
                "SELECT key,at_wall FROM swarm_row_origins WHERE tbl='outbound_queue' ORDER BY key",
            ).fetch_all(&queue).await.unwrap();
            assert_eq!(actual.len(), expected as usize);
            assert!(actual.iter().all(|(_, at)| *at == 0));
        }
    }

    /// Changed databases are sent with the permit's term and the kept file
    /// equals what the peer received; unchanged ones are skipped; one that
    /// appears later is sent at the next cycle.
    #[tokio::test]
    async fn changed_databases_are_sent_and_unchanged_ones_skipped() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (d, files) = setup();
            let ws = d.path().join("ws");
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            make_db(&ws.join("memory/tasks.db"), 1).await;
            make_db(&ws.join("memory/backup_offsite.db"), 1).await;
            let permits = Counted { left: Mutex::new(100), asked: Mutex::new(vec![]) };
            let mut s = Sender { ws: ws.clone(), transfer: &files, permit: &permits, limit: Duration::from_secs(30), last: HashMap::new() };
            let peers = vec!["node-b".to_string()];
            let out = s.cycle(&peers).await;
            assert_eq!(out, vec![Outcome::Sent { peer: "node-b".into(), db: "tasks.db", term: 7 }]);
            assert_eq!(std::fs::read(files.remote.join("node-b/tasks.db")).unwrap(), std::fs::read(ws.join(SENT_DIR).join("node-b/tasks.db")).unwrap(), "the kept file is what was sent");
            assert!(!files.remote.join("node-b/backup_offsite.db").exists(), "a per-machine database is never cloned");
            assert_eq!(permits.asked.lock().unwrap().as_slice(), &[Duration::from_secs(30)], "the permit covers the transfer's whole limit");
            // Unchanged: skipped.
            assert_eq!(s.cycle(&peers).await, vec![Outcome::Unchanged { peer: "node-b".into(), db: "tasks.db" }]);
            assert_eq!(files.sends.lock().unwrap().len(), 1);
            // A database that appears later, and a change.
            std::thread::sleep(Duration::from_millis(5));
            make_db(&ws.join("memory/work.db"), 1).await;
            make_db(&ws.join("memory/tasks.db"), 300).await;
            let out = s.cycle(&peers).await;
            assert!(out.contains(&Outcome::Sent { peer: "node-b".into(), db: "tasks.db", term: 7 }));
            assert!(out.contains(&Outcome::Sent { peer: "node-b".into(), db: "work.db", term: 7 }));
            assert_eq!(std::fs::read(files.remote.join("node-b/tasks.db")).unwrap(), std::fs::read(ws.join(SENT_DIR).join("node-b/tasks.db")).unwrap());
            let rec = super::super::store::list(&ws).await.unwrap();
            assert_eq!(rec.len(), 2);
            assert!(rec.iter().all(|r| r.direction == "sent" && r.term == 7));
        })
        .await
        .expect("time limit");
    }

    /// A sender that loses its permit mid-cycle stops: nothing is sent
    /// after the refusal.
    #[tokio::test]
    async fn a_sender_that_loses_its_permit_mid_cycle_sends_nothing_more() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (d, files) = setup();
            let ws = d.path().join("ws");
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            for db in ["tasks.db", "work.db", "reminders.db"] {
                make_db(&ws.join("memory").join(db), 1).await;
            }
            let permits = Counted { left: Mutex::new(1), asked: Mutex::new(vec![]) };
            let mut s = Sender { ws: ws.clone(), transfer: &files, permit: &permits, limit: Duration::from_secs(30), last: HashMap::new() };
            let out = s.cycle(&["node-b".to_string(), "node-c".to_string()]).await;
            assert_eq!(files.sends.lock().unwrap().len(), 1, "{out:?}");
            assert!(matches!(out.last(), Some(Outcome::NoPermit { .. })), "{out:?}");
        })
        .await
        .expect("time limit");
    }

    /// M1: the kept file changes only after a completed transfer: after a
    /// refused permit or a failed transfer it is still what the peer has;
    /// the candidate's hash is recorded before the transfer (M2).
    #[tokio::test]
    async fn the_kept_file_changes_only_after_a_completed_transfer() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (d, files) = setup();
            let ws = d.path().join("ws");
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            let db = ws.join("memory/reminders.db");
            make_db(&db, 1).await;
            let kept = ws.join(SENT_DIR).join("node-b/reminders.db");
            let permits = Counted { left: Mutex::new(1), asked: Mutex::new(vec![]) };
            let mut s = Sender { ws: ws.clone(), transfer: &files, permit: &permits, limit: Duration::from_secs(30), last: HashMap::new() };
            let peers = vec!["node-b".to_string()];
            assert!(matches!(s.cycle(&peers).await.as_slice(), [Outcome::Sent { .. }]));
            let sent = std::fs::read(&kept).unwrap();
            // A reminder fires: the permit is refused.
            make_db(&db, 5).await;
            assert!(matches!(s.cycle(&peers).await.last(), Some(Outcome::NoPermit { .. })));
            assert_eq!(std::fs::read(&kept).unwrap(), sent, "a refused permit leaves the kept file");
            // A failed transfer.
            *permits.left.lock().unwrap() = 5;
            *files.fail.lock().unwrap() = true;
            assert!(matches!(s.cycle(&peers).await.as_slice(), [Outcome::Failed { .. }]));
            assert_eq!(std::fs::read(&kept).unwrap(), sent, "a failed transfer leaves the kept file");
            assert!(!ws.join(SENT_DIR).join("node-b").join(CANDIDATE_DIR).join("reminders.db").exists(), "no candidate left");
            // A completed one: the kept file is the new candidate, recorded.
            *files.fail.lock().unwrap() = false;
            assert!(matches!(s.cycle(&peers).await.as_slice(), [Outcome::Sent { .. }]));
            assert_eq!(std::fs::read(&kept).unwrap(), std::fs::read(files.remote.join("node-b/reminders.db")).unwrap());
            assert_ne!(std::fs::read(&kept).unwrap(), sent);
            let pool = super::super::store::open(&ws).await.unwrap();
            let sha: String = sqlx::query_scalar("SELECT sha256 FROM candidates WHERE peer = 'node-b' AND db = 'reminders.db'").fetch_one(&pool).await.unwrap();
            pool.close().await;
            assert_eq!(sha, super::super::receive::content_sha256(&kept).unwrap());
        })
        .await
        .expect("time limit");
    }

    /// Review L3: a write that keeps the sizes and the modification times
    /// still changes the fingerprint (the file's and the log's headers).
    #[test]
    fn the_fingerprint_sees_a_change_of_the_headers() {
        use std::os::unix::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("tasks.db");
        let wal = d.path().join("tasks.db-wal");
        std::fs::write(&db, vec![1u8; 4096]).unwrap();
        std::fs::write(&wal, vec![1u8; 64]).unwrap();
        let fp = fingerprint(&db).unwrap();
        let (m, w) = (std::fs::metadata(&db).unwrap(), std::fs::metadata(&wal).unwrap());
        let mut b = vec![1u8; 64];
        b[16] = 9;
        std::fs::write(&wal, &b).unwrap();
        // The same modification times as before.
        let set = |p: &Path, s: i64, ns: i64| {
            let t = libc::timespec { tv_sec: s, tv_nsec: ns };
            let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
            // SAFETY: a valid path and two timespecs.
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), 0) };
        };
        set(&db, m.mtime(), m.mtime_nsec());
        set(&wal, w.mtime(), w.mtime_nsec());
        assert_ne!(fingerprint(&db).unwrap(), fp);
    }

    /// Fix round of S4b, F2: the tool exited 0 and the receiver's final step
    /// refused: the kept file stays what the peer has.
    #[tokio::test]
    async fn a_refusal_after_the_tool_leaves_the_kept_file() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (d, files) = setup();
            let ws = d.path().join("ws");
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            let db = ws.join("memory/tasks.db");
            make_db(&db, 1).await;
            let kept = ws.join(SENT_DIR).join("node-b/tasks.db");
            let permits = Counted { left: Mutex::new(10), asked: Mutex::new(vec![]) };
            let mut s = Sender { ws: ws.clone(), transfer: &files, permit: &permits, limit: Duration::from_secs(30), last: HashMap::new() };
            let peers = vec!["node-b".to_string()];
            assert!(matches!(s.cycle(&peers).await.as_slice(), [Outcome::Sent { .. }]));
            let sent = std::fs::read(&kept).unwrap();
            make_db(&db, 5).await;
            *files.refuse.lock().unwrap() = Some("clone-refused: this node holds a permit in term 4".into());
            match s.cycle(&peers).await.as_slice() {
                [Outcome::Failed { why, .. }] => assert!(why.contains("holds a permit"), "{why}"),
                o => panic!("{o:?}"),
            }
            assert_eq!(std::fs::read(&kept).unwrap(), sent, "the kept file is what the peer installed");
            assert_eq!(files.sends.lock().unwrap().len(), 2, "the tool ran");
        })
        .await
        .expect("time limit");
    }

    #[test]
    fn the_release_date_and_the_peer_name() {
        assert_eq!(release_date("2026-10-16 14:45:20 555e07ef"), Some("2026-10-16"));
        assert_eq!(release_date("3.54.1"), None);
        assert!(release_date("2025-05-29 00:00:00 x").unwrap() >= MIN_RELEASE);
        assert!(release_date("2025-04-01 00:00:00 x").unwrap() < MIN_RELEASE);
        assert!(valid_peer("node-b") && !valid_peer("../x") && !valid_peer("a b") && !valid_peer(".hidden"));
    }

    /// The pin: an absolute, canonical path whose hash matches; a version
    /// older than 3.50.0 is refused with a named reason.
    #[tokio::test]
    async fn the_tool_is_pinned_and_its_version_checked() {
        use std::os::unix::fs::PermissionsExt;
        tokio::time::timeout(Duration::from_secs(30), async {
            let d = tempfile::tempdir().unwrap();
            let dir = d.path().canonicalize().unwrap();
            let bin = dir.join("sqlite3_rsync");
            std::fs::write(&bin, "#!/bin/sh\necho '2026-10-16 14:45:20 555e07ef'\n").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let sha = crate::agents::trust::hash_file(&bin).unwrap();
            let mut cfg = crate::config::SwarmConfig::default();
            assert!(format!("{:#}", tool(&cfg).unwrap_err()).contains("rsync-not-pinned"));
            cfg.rsync_bin = bin.display().to_string();
            cfg.rsync_sha256 = "0".repeat(64);
            assert!(tool(&cfg).is_err(), "a hash that does not match");
            cfg.rsync_sha256 = sha.clone();
            let pin = tool(&cfg).unwrap();
            assert_eq!(check_version(&pin).await.unwrap(), "2026-10-16");
            // Not canonical (a path through `..`).
            cfg.rsync_bin = format!("{}/../{}/sqlite3_rsync", dir.display(), dir.file_name().unwrap().to_string_lossy());
            assert!(format!("{:#}", tool(&cfg).unwrap_err()).contains("canonical"));
            // Changed after pinning, with a date that is still valid: the
            // hash check before the start refuses it (review section C).
            std::fs::write(&bin, "#!/bin/sh\necho '2026-11-01 00:00:00 changed'\n").unwrap();
            assert!(check_version(&pin).await.is_err(), "a changed binary with a valid date");
            assert!(pin.command().is_err());
            std::fs::write(&bin, "#!/bin/sh\necho '2025-04-01 00:00:00 old'\n").unwrap();
            assert!(check_version(&pin).await.is_err());
            cfg.rsync_bin = bin.display().to_string();
            cfg.rsync_sha256 = crate::agents::trust::hash_file(&bin).unwrap();
            let old = tool(&cfg).unwrap();
            assert!(format!("{:#}", check_version(&old).await.unwrap_err()).contains("rsync-too-old"));
        })
        .await
        .expect("time limit");
    }

    /// The real tool (`NUCLEUS_TEST_SQLITE3_RSYNC`), through
    /// [`ToolTransfer`], with a stand-in transport program in place of
    /// `nucleus swarm transport`: the words the tool passes are the closed
    /// form `receive::transport_db` accepts, and the push completes (the
    /// stand-in runs the tool's replica side in a "remote" folder, as the
    /// facts' fake-ssh did). Skipped without the tool.
    #[tokio::test]
    async fn the_real_tool_passes_only_closed_words_to_the_transport() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real) = std::env::var_os("NUCLEUS_TEST_SQLITE3_RSYNC").map(PathBuf::from).filter(|p| p.exists()) else {
            eprintln!("skipped: NUCLEUS_TEST_SQLITE3_RSYNC does not name a sqlite3_rsync binary (see the S5 notes)");
            return;
        };
        tokio::time::timeout(Duration::from_secs(60), async {
            let d = tempfile::tempdir().unwrap();
            let ws = d.path().canonicalize().unwrap();
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            let remote = ws.join("remote");
            std::fs::create_dir_all(&remote).unwrap();
            let log = ws.join("words.txt");
            let bin = ws.join(BIN_DIR);
            std::fs::create_dir_all(&bin).unwrap();
            std::os::unix::fs::symlink(&real, bin.join("sqlite3_rsync")).unwrap();
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nif [ \"$1\" = -p ]; then shift 2; fi\nshift 3\ncd '{}' && exec /bin/sh -c \"$*\"\n",
                log.display(),
                remote.display()
            );
            std::fs::write(bin.join(TRANSPORT_NAME), script).unwrap();
            std::fs::set_permissions(bin.join(TRANSPORT_NAME), std::fs::Permissions::from_mode(0o755)).unwrap();
            // The origin: a database with rows.
            let origin = ws.join("memory/tasks.db");
            {
                use sqlx::{ConnectOptions, Connection};
                use std::str::FromStr;
                let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", origin.display())).unwrap().create_if_missing(true).connect().await.unwrap();
                sqlx::query("CREATE TABLE t (x)").execute(&mut c).await.unwrap();
                sqlx::query("INSERT INTO t VALUES (1), (2), (3)").execute(&mut c).await.unwrap();
                c.close().await.unwrap();
            }
            let pin = crate::work::tools::Pin::new(&real).unwrap();
            assert!(check_version(&pin).await.unwrap().as_str() >= MIN_RELEASE);
            let t = ToolTransfer { pin, ws: ws.clone(), clients: vec![] };
            let kept_dir = ws.join(SENT_DIR).join("node-b");
            t.copy_local(&origin, &kept_dir.join("tasks.db"), Duration::from_secs(20)).await.unwrap();
            fold_log(&kept_dir.join("tasks.db")).await.unwrap();
            let sha = crate::swarm::receive::content_sha256(&kept_dir.join("tasks.db")).unwrap();
            t.send("node-b", "tasks.db", &kept_dir, 7, &sha, &"0".repeat(32), Duration::from_secs(20)).await.unwrap();
            // The replica the real protocol wrote has the candidate's
            // content hash (what the receiver confirms).
            assert_eq!(crate::swarm::receive::content_sha256(&remote.join("tasks.db")).unwrap(), sha);
            let words: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
            assert_eq!(crate::swarm::receive::transport_db(&words).unwrap(), "tasks.db", "{words:?}");
            assert!(words.iter().all(|w| !w.contains("node-b") && !w.contains(&ws.display().to_string())), "no peer name or path on the command line: {words:?}");
            let n: i64 = {
                use sqlx::{ConnectOptions, Connection};
                use std::str::FromStr;
                let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", remote.join("tasks.db").display())).unwrap().read_only(true).connect().await.unwrap();
                let n = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&mut c).await.unwrap();
                c.close().await.unwrap();
                n
            };
            assert_eq!(n, 3);
        })
        .await
        .expect("time limit");
    }

    /// F-M (takeover acceptance preparation): the real tool on both sides,
    /// the transport's own carrying code (`receive::carry_stdio`, run in a
    /// child process as `nucleus swarm transport` runs it, with its output on
    /// fd 3 because the test harness writes to fd 1) and the daemon's
    /// `receive::pump` with the replica side as its child. The origin side
    /// reads until the end of its input after it sends ORIGIN_END, so the
    /// transfer ends only when the transport closes its output once the
    /// remote side ended: the send must end well inside its limit. Skipped
    /// without the tool (`NUCLEUS_TEST_SQLITE3_RSYNC`).
    #[tokio::test]
    async fn f_m_a_transfer_through_the_transport_ends_when_the_remote_side_ends() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real) = std::env::var_os("NUCLEUS_TEST_SQLITE3_RSYNC").map(PathBuf::from).filter(|p| p.exists()) else {
            eprintln!("skipped: NUCLEUS_TEST_SQLITE3_RSYNC does not name a sqlite3_rsync binary (see the S5 notes)");
            return;
        };
        tokio::time::timeout(Duration::from_secs(60), async {
            let d = tempfile::tempdir().unwrap();
            let ws = d.path().canonicalize().unwrap();
            std::fs::create_dir_all(ws.join("memory")).unwrap();
            let remote = ws.join("remote");
            std::fs::create_dir_all(&remote).unwrap();
            // The "daemon": one connection, the replica side as its child,
            // carried by the daemon's pump.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (real2, remote2) = (real.clone(), remote.clone());
            let daemon = tokio::spawn(async move {
                let (io, _) = listener.accept().await.unwrap();
                let mut child = tokio::process::Command::new(&real2)
                    .arg("--replica")
                    .arg("tasks.db")
                    .arg(remote2.join("tasks.db"))
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
                let _ = crate::swarm::receive::pump(io, stdout, stdin).await;
                let _ = child.wait().await;
            });
            let bin = ws.join(BIN_DIR);
            std::fs::create_dir_all(&bin).unwrap();
            let exe = std::env::current_exe().unwrap();
            let script = format!(
                "#!/bin/sh\nexec 3>&1 1>&2\nNUCLEUS_TEST_TRANSPORT_ADDR={addr} exec '{}' --exact swarm::clone::tests::f_m_transport_child --ignored --nocapture --quiet\n",
                exe.display()
            );
            std::fs::write(bin.join(TRANSPORT_NAME), script).unwrap();
            std::fs::set_permissions(bin.join(TRANSPORT_NAME), std::fs::Permissions::from_mode(0o755)).unwrap();
            let origin = ws.join("memory/tasks.db");
            {
                use sqlx::{ConnectOptions, Connection};
                use std::str::FromStr;
                let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", origin.display())).unwrap().create_if_missing(true).connect().await.unwrap();
                sqlx::query("CREATE TABLE t (x)").execute(&mut c).await.unwrap();
                sqlx::query("INSERT INTO t VALUES (1), (2), (3)").execute(&mut c).await.unwrap();
                c.close().await.unwrap();
            }
            let pin = crate::work::tools::Pin::new(&real).unwrap();
            let t = ToolTransfer { pin, ws: ws.clone(), clients: vec![] };
            let kept_dir = ws.join(SENT_DIR).join("node-b");
            t.copy_local(&origin, &kept_dir.join("tasks.db"), Duration::from_secs(20)).await.unwrap();
            fold_log(&kept_dir.join("tasks.db")).await.unwrap();
            let sha = crate::swarm::receive::content_sha256(&kept_dir.join("tasks.db")).unwrap();
            let started = std::time::Instant::now();
            t.send("node-b", "tasks.db", &kept_dir, 7, &sha, &"0".repeat(32), Duration::from_secs(20)).await.expect("the transfer ends within its limit");
            assert!(started.elapsed() < Duration::from_secs(10), "the transfer took {:?}", started.elapsed());
            daemon.await.unwrap();
            assert_eq!(crate::swarm::receive::content_sha256(&remote.join("tasks.db")).unwrap(), sha);
        })
        .await
        .expect("time limit");
    }

    /// The transport child of the F-M test (not run on its own).
    #[test]
    #[ignore]
    fn f_m_transport_child() {
        use std::os::fd::FromRawFd;
        let Ok(addr) = std::env::var("NUCLEUS_TEST_TRANSPORT_ADDR") else { return };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let up = tokio::net::TcpStream::connect(addr).await.unwrap();
            // SAFETY: fds 0 and 3 are this process's own (the script set 3);
            // nothing else uses them.
            let (input, output) = unsafe { (std::os::fd::OwnedFd::from_raw_fd(0), std::os::fd::OwnedFd::from_raw_fd(3)) };
            crate::swarm::receive::carry_stdio(up, input, output).await.unwrap();
        });
    }

    /// At promotion every replica is copied to `memory/swarm/base/<db>`;
    /// per-machine databases are not.
    #[test]
    fn the_base_copy_at_promotion() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let source = rusqlite::Connection::open(d.path().join("memory/work.db")).unwrap();
        source.execute_batch("CREATE TABLE sample (id INTEGER PRIMARY KEY); CREATE INDEX sample_id ON sample(id); INSERT INTO sample VALUES (1);").unwrap();
        std::fs::write(d.path().join("memory/backup_offsite.db"), b"mine").unwrap();
        assert_eq!(copy_base(d.path()).unwrap(), vec!["work.db"]);
        let snapshot = rusqlite::Connection::open(d.path().join(BASE_DIR).join("work.db")).unwrap();
        assert_eq!(snapshot.query_row("SELECT id FROM sample", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(
            super::super::receive::content_sha256(&d.path().join(BASE_DIR).join("work.db")).unwrap(),
            super::super::receive::content_sha256(&d.path().join("memory/work.db")).unwrap(),
        );
        assert!(!d.path().join(BASE_DIR).join("backup_offsite.db").exists());
    }

    /// The transport script runs this binary's `swarm transport`, quoted.
    #[test]
    fn the_transport_script() {
        let d = tempfile::tempdir().unwrap();
        let p = write_transport_script(d.path(), Path::new("/opt/nu cleus/it's/nucleus")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text, "#!/bin/sh\nexec '/opt/nu cleus/it'\\''s/nucleus' swarm transport \"$@\"\n");
        assert!(p.ends_with(format!("{BIN_DIR}/{TRANSPORT_NAME}")));
    }
}
