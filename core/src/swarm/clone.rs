//! The sending side of the data clone (ADR-049 §2.4, package S5).
//!
//! "The primary clones each shared database to every worker every few
//! seconds with SQLite's remote-copy tool (`sqlite3_rsync`), over the
//! private network." Each cycle, for each shared database whose file or log
//! changed since the last cycle, and each worker:
//!
//! 1. copy it locally into `memory/swarm/sent/<peer>/<db>` with the tool,
//!    local to local (the kept file is exactly what the peer receives);
//! 2. take a permit for the transfer's time limit, immediately before it
//!    starts (a transfer that would outlast the permit is not started; a
//!    refused permit ends the cycle);
//! 3. sync the kept file to the peer: the tool starts the transport program
//!    as its "remote shell" (`--ssh nucleus-swarm-transport`), which opens
//!    the node daemon's route to the peer with the signed node protocol and
//!    carries the bytes; no SSH, no new listener;
//! 4. record the completed clone in `memory/swarm.db`.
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
/// times of the file and its log.
pub fn fingerprint(db: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(db).ok()?;
    let wal = std::fs::metadata(format!("{}-wal", db.display())).ok();
    Some(format!(
        "{}:{}:{}:{}",
        m.len(),
        m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
        wal.as_ref().map(|w| w.len()).unwrap_or(0),
        wal.as_ref().map(|w| w.mtime() as i128 * 1_000_000_000 + w.mtime_nsec() as i128).unwrap_or(0)
    ))
}

/// A peer name usable as a folder name.
pub fn valid_peer(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) && !name.starts_with('.')
}

/// The two tool runs of one transfer. Production: [`ToolTransfer`].
#[async_trait::async_trait]
pub trait Transfer: Send + Sync {
    /// Copy `origin` into `kept` (local to local).
    async fn copy_local(&self, origin: &Path, kept: &Path, limit: Duration) -> Result<()>;
    /// Sync `<kept_dir>/<db>` to `peer` within `limit`.
    async fn send(&self, peer: &str, db: &str, kept_dir: &Path, term: u64, limit: Duration) -> Result<()>;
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

/// The pinned tool and the transport program.
pub struct ToolTransfer {
    pub pin: crate::work::tools::Pin,
    pub ws: PathBuf,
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

async fn run_limited(mut cmd: tokio::process::Command, limit: Duration, what: &str) -> Result<()> {
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let child = cmd.spawn().with_context(|| format!("starting {what}"))?;
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(Ok(o)) if o.status.success() => Ok(()),
        Ok(Ok(o)) => bail!("{what} ended with {}: {}", o.status, String::from_utf8_lossy(&o.stderr).trim().chars().take(300).collect::<String>()),
        Ok(Err(e)) => Err(e).with_context(|| format!("waiting for {what}")),
        // The child is killed when it is dropped.
        Err(_) => bail!("{what} took longer than its limit of {} s", limit.as_secs()),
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

    async fn send(&self, peer: &str, db: &str, kept_dir: &Path, term: u64, limit: Duration) -> Result<()> {
        let db = super::shared::shared_name(db).context("not a shared database")?;
        let mut cmd = self.pin.command()?;
        cmd.current_dir(kept_dir)
            .arg(db)
            .arg(format!("{HOST_WORD}:{db}"))
            .arg("--ssh")
            .arg(TRANSPORT_NAME)
            .arg("--exe")
            .arg(EXE_WORD)
            .env("PATH", format!("{}:/usr/bin:/bin", self.ws.join(BIN_DIR).display()))
            .env(ENV_PEER, peer)
            .env(ENV_TERM, term.to_string())
            .env("NUCLEUS_WORKSPACE_ROOT", &self.ws);
        run_limited(cmd, limit, "the clone transfer").await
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
                if let Err(e) = self.transfer.copy_local(&path, &kept_dir.join(db), self.limit).await {
                    out.push(Outcome::Failed { peer: peer.clone(), db, why: format!("{e:#}") });
                    continue;
                }
                // The permit immediately before the transfer, for its whole
                // time limit.
                let permit = match self.permit.permit(self.limit) {
                    Ok(p) => p,
                    Err(r) => {
                        out.push(Outcome::NoPermit { why: r.text() });
                        return out;
                    }
                };
                match self.transfer.send(peer, db, &kept_dir, permit.term, self.limit).await {
                    Ok(()) => {
                        self.last.insert((peer.clone(), db), fp.clone());
                        if let Err(e) = super::store::record(&self.ws, peer, db, "sent", permit.term, Some(&fp)).await {
                            tracing::warn!(err = %format!("{e:#}"), "swarm clone: the sent clone was not recorded");
                        }
                        out.push(Outcome::Sent { peer: peer.clone(), db, term: permit.term });
                    }
                    Err(e) => out.push(Outcome::Failed { peer: peer.clone(), db, why: format!("{e:#}") }),
                }
            }
        }
        out
    }
}

/// The workers to clone to: the nodes of the stored answer's list other
/// than this one, that `[nodes] peers` can reach.
pub fn workers(ws: &Path, local: &super::role::Local, configured: &[String]) -> Vec<String> {
    let Ok(Some(stored)) = super::role::load(ws) else { return Vec::new() };
    let Ok(a) = swarm_proto::wire::open::<swarm_proto::wire::Answer>(&local.cfg.decider_key, local.instance, &stored.answer) else { return Vec::new() };
    a.nodes.iter().map(|n| n.name.clone()).filter(|n| *n != local.node && configured.contains(n)).collect()
}

/// At promotion (package S7 calls it): copy every replica to
/// `memory/swarm/base/<db>`, the file this node took over with.
pub fn copy_base(ws: &Path) -> Result<Vec<&'static str>> {
    let dir = ws.join(BASE_DIR);
    std::fs::create_dir_all(&dir)?;
    let mut done = Vec::new();
    for db in super::shared::shared_names() {
        let replica = ws.join("memory").join(db);
        if replica.exists() {
            let tmp = dir.join(format!(".{db}.tmp"));
            std::fs::copy(&replica, &tmp)?;
            std::fs::rename(&tmp, dir.join(db))?;
            done.push(db);
        }
    }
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
    }

    #[async_trait::async_trait]
    impl Transfer for Files {
        async fn copy_local(&self, origin: &Path, kept: &Path, _limit: Duration) -> Result<()> {
            std::fs::create_dir_all(kept.parent().unwrap())?;
            std::fs::copy(origin, kept)?;
            Ok(())
        }
        async fn send(&self, peer: &str, db: &str, kept_dir: &Path, term: u64, _limit: Duration) -> Result<()> {
            let to = self.remote.join(peer);
            std::fs::create_dir_all(&to)?;
            std::fs::copy(kept_dir.join(db), to.join(db))?;
            self.sends.lock().unwrap().push((peer.into(), db.into(), term));
            Ok(())
        }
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
            Ok(Permit { kind: ActionKind::CloneTransfer, term: 7, deadline: Some(max) })
        }
    }

    fn setup() -> (tempfile::TempDir, Files) {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let remote = d.path().join("remote");
        (d, Files { remote, sends: Mutex::new(vec![]) })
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
            std::fs::write(ws.join("memory/tasks.db"), b"tasks v1").unwrap();
            std::fs::write(ws.join("memory/approvals.db"), b"per machine").unwrap();
            let permits = Counted { left: Mutex::new(100), asked: Mutex::new(vec![]) };
            let mut s = Sender { ws: ws.clone(), transfer: &files, permit: &permits, limit: Duration::from_secs(30), last: HashMap::new() };
            let peers = vec!["node-b".to_string()];
            let out = s.cycle(&peers).await;
            assert_eq!(out, vec![Outcome::Sent { peer: "node-b".into(), db: "tasks.db", term: 7 }]);
            assert_eq!(std::fs::read(files.remote.join("node-b/tasks.db")).unwrap(), std::fs::read(ws.join(SENT_DIR).join("node-b/tasks.db")).unwrap(), "the kept file is what was sent");
            assert!(!files.remote.join("node-b/approvals.db").exists(), "a per-machine database is never cloned");
            assert_eq!(permits.asked.lock().unwrap().as_slice(), &[Duration::from_secs(30)], "the permit covers the transfer's whole limit");
            // Unchanged: skipped.
            assert_eq!(s.cycle(&peers).await, vec![Outcome::Unchanged { peer: "node-b".into(), db: "tasks.db" }]);
            assert_eq!(files.sends.lock().unwrap().len(), 1);
            // A database that appears later, and a change.
            std::thread::sleep(Duration::from_millis(5));
            std::fs::write(ws.join("memory/work.db"), b"work v1").unwrap();
            std::fs::write(ws.join("memory/tasks.db"), b"tasks v2 longer").unwrap();
            let out = s.cycle(&peers).await;
            assert!(out.contains(&Outcome::Sent { peer: "node-b".into(), db: "tasks.db", term: 7 }));
            assert!(out.contains(&Outcome::Sent { peer: "node-b".into(), db: "work.db", term: 7 }));
            assert_eq!(std::fs::read(files.remote.join("node-b/tasks.db")).unwrap(), b"tasks v2 longer");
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
                std::fs::write(ws.join("memory").join(db), db.as_bytes()).unwrap();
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
            // Changed after pinning: refused before the start.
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
            let t = ToolTransfer { pin, ws: ws.clone() };
            let kept_dir = ws.join(SENT_DIR).join("node-b");
            t.copy_local(&origin, &kept_dir.join("tasks.db"), Duration::from_secs(20)).await.unwrap();
            t.send("node-b", "tasks.db", &kept_dir, 7, Duration::from_secs(20)).await.unwrap();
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

    /// At promotion every replica is copied to `memory/swarm/base/<db>`;
    /// per-machine databases are not.
    #[test]
    fn the_base_copy_at_promotion() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        std::fs::write(d.path().join("memory/work.db"), b"work").unwrap();
        std::fs::write(d.path().join("memory/approvals.db"), b"mine").unwrap();
        assert_eq!(copy_base(d.path()).unwrap(), vec!["work.db"]);
        assert_eq!(std::fs::read(d.path().join(BASE_DIR).join("work.db")).unwrap(), b"work");
        assert!(!d.path().join(BASE_DIR).join("approvals.db").exists());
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
