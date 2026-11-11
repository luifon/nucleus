//! Install, window and rollback flows against a temporary workspace root.
//!
//! Every test builds its own root (`memory/`, `nucleus.toml`,
//! `target/release/`) in a temporary directory. The builds are shell scripts
//! that answer `--version`, `schema-versions`, `self-test` and `generations
//! protocol` the way a real build does. No code signing (`NoVerify`), no
//! launchd (`Recording` services), no messages (`Recording` alerter).

use generations::deps::{Alerter, Deps, Launcher, ServiceState, Services, Verifier};
use generations::store::{self, Layout};
use generations::window::{Decision, Status, Window};
use generations::{install, supervisor};
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Fake service manager, alerter, launcher and verifier. Records every
/// call; failures and service states are injected per test.
#[derive(Default)]
struct Recording {
    alerts: Mutex<Vec<(String, String)>>,
    restarts: Mutex<u32>,
    launches: Mutex<Vec<PathBuf>>,
    /// "stop", "start", "restart", "verify(gate=…,stopped=…)" in order.
    events: Mutex<Vec<String>>,
    /// The writers are stopped now.
    stopped: Mutex<bool>,
    /// Refuse to stop the writers.
    refuse_stop: Mutex<bool>,
    /// Service states returned by `health`, one list per call; the last
    /// list repeats.
    health: Mutex<Vec<Vec<ServiceState>>>,
    /// Run once at the next signature check (just before a rename into the
    /// fixed path), to inject a failure.
    on_verify: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Signature checks to let pass before `on_verify` runs.
    verify_skip: Mutex<u32>,
    root: Mutex<Option<PathBuf>>,
}
impl Alerter for Recording {
    fn alert(&self, key: &str, text: &str) {
        self.alerts.lock().unwrap().push((key.to_string(), text.to_string()));
    }
}
impl Services for Recording {
    fn restart(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        *self.restarts.lock().unwrap() += 1;
        self.events.lock().unwrap().push("restart".into());
        Ok(vec![])
    }
    fn stop_writers(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        self.events.lock().unwrap().push("stop".into());
        if *self.refuse_stop.lock().unwrap() {
            anyhow::bail!("p.discord did not stop");
        }
        *self.stopped.lock().unwrap() = true;
        Ok(vec!["p.discord".into(), "p.reminders-tick".into()])
    }
    fn start_writers(&self, labels: &[String]) -> anyhow::Result<Vec<String>> {
        self.events.lock().unwrap().push(format!("start {}", labels.join(",")));
        *self.stopped.lock().unwrap() = false;
        Ok(labels.to_vec())
    }
    fn health(&self, _: &Path) -> anyhow::Result<Vec<ServiceState>> {
        let mut h = self.health.lock().unwrap();
        Ok(if h.len() > 1 { h.remove(0) } else { h.first().cloned().unwrap_or_default() })
    }
}
impl Launcher for Recording {
    fn start_supervisor(&self, bin: &Path, _: &Layout) -> anyhow::Result<()> {
        self.launches.lock().unwrap().push(bin.to_path_buf());
        Ok(())
    }
}
impl Verifier for Recording {
    fn verify(&self, _: &Path) -> anyhow::Result<()> {
        let gate = self.root.lock().unwrap().as_ref().is_some_and(|r| nucleus_core::restore_gate::closed(r).is_some());
        let stopped = *self.stopped.lock().unwrap();
        self.events.lock().unwrap().push(format!("verify gate={gate} stopped={stopped}"));
        let f = {
            let mut skip = self.verify_skip.lock().unwrap();
            if *skip > 0 {
                *skip -= 1;
                None
            } else {
                self.on_verify.lock().unwrap().take()
            }
        };
        if let Some(f) = f {
            f();
        }
        Ok(())
    }
}
impl Recording {
    fn deps(&self) -> Deps<'_> {
        Deps { verifier: self, services: self, alerter: self, launcher: self }
    }
    fn alert_keys(&self) -> Vec<String> {
        self.alerts.lock().unwrap().iter().map(|(k, _)| k.split(':').nth(1).unwrap_or("").to_string()).collect()
    }
    fn alert_text(&self, kind: &str) -> String {
        self.alerts.lock().unwrap().iter().find(|(k, _)| k.contains(&format!(":{kind}"))).map(|(_, t)| t.clone()).unwrap_or_default()
    }
    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
    fn on_verify(&self, f: impl FnOnce() + Send + 'static) {
        *self.on_verify.lock().unwrap() = Some(Box::new(f));
    }
    /// Run `f` at the rename of a rollback (its second signature check; the
    /// first is the preflight check of the target).
    fn on_rollback_rename(&self, f: impl FnOnce() + Send + 'static) {
        *self.verify_skip.lock().unwrap() = 1;
        self.on_verify(f);
    }
}

fn svc(label: &str, resident: bool, pid: Option<i64>, runs: u64, last_exit: Option<i64>) -> ServiceState {
    ServiceState { label: label.into(), resident, loaded: true, pid, runs, last_exit }
}

struct Root {
    _t: tempfile::TempDir,
    root: PathBuf,
    bins: PathBuf,
}

impl Root {
    fn new(window: &str) -> Self {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::create_dir_all(root.join("target/release")).unwrap();
        let bins = t.path().join("builds");
        std::fs::create_dir_all(&bins).unwrap();
        let r = Self { _t: t, root, bins };
        r.set_window(window);
        r
    }
    fn set_window(&self, window: &str) {
        std::fs::write(
            self.root.join("nucleus.toml"),
            format!(
                "[generations]\ncheck_window = \"{window}\"\ncheck_interval = \"1s\"\ncheck_timeout = \"2s\"\n\
                 service_check = []\nalert_channels = []\nverify_signature = false\nrestart_services = false\n"
            ),
        )
        .unwrap();
    }
    fn cfg(&self) -> nucleus_core::config::GenerationsConfig {
        nucleus_core::config::load_generations(&self.root).unwrap()
    }
    fn layout(&self) -> Layout {
        Layout::new(&self.root, &self.cfg().dir_path(&self.root))
    }
    /// A build. `self_test` is the shell body run for `self-test`.
    fn build(&self, tag: &str, dbs: &[(&str, &[i64])], self_test: &str) -> PathBuf {
        let json = format!(
            "{{\"format\":1,\"databases\":[{}]}}",
            dbs.iter()
                .map(|(d, v)| format!("{{\"db\":\"{d}\",\"versions\":[{}]}}", v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")))
                .collect::<Vec<_>>()
                .join(",")
        );
        let script = format!(
            "#!/bin/sh\n# build {tag}\ncase \"$1\" in\n  --version) echo \"nucleus {tag}\" ;;\n  schema-versions) echo '{json}' ;;\n  \
             self-test) {self_test} ;;\n  generations) [ \"$2\" = protocol ] && echo {protocol} ;;\n  *) exit 1 ;;\nesac\n",
            protocol = store::PROTOCOL
        );
        let p = self.bins.join(tag);
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
    fn install(&self, rec: &Recording, bin: &Path) -> install::Report {
        self.try_install(rec, bin).unwrap()
    }
    fn try_install(&self, rec: &Recording, bin: &Path) -> anyhow::Result<install::Report> {
        *rec.root.lock().unwrap() = Some(self.root.clone());
        install::install(&self.layout(), &self.cfg(), &rec.deps(), &install::Args { binary: bin.to_path_buf(), ..Default::default() })
    }
    fn supervise(&self, rec: &Recording) {
        *rec.root.lock().unwrap() = Some(self.root.clone());
        let root = self.root.clone();
        let loader = move || nucleus_core::config::load_generations(&root);
        supervisor::supervise(&self.layout(), &loader, &rec.deps()).unwrap();
    }
    fn installed_text(&self) -> String {
        std::fs::read_to_string(self.root.join("target/release/nucleus")).unwrap()
    }
    fn window(&self) -> Window {
        store::read_json(&self.layout().window_path()).unwrap().unwrap()
    }
    fn db(&self, name: &str) -> Connection {
        Connection::open(self.root.join("memory").join(name)).unwrap()
    }
    fn make_db(&self, name: &str, versions: &[i64]) {
        let c = self.db(name);
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, v TEXT);
             CREATE TABLE IF NOT EXISTS grants (id INTEGER PRIMARY KEY, epoch INTEGER NOT NULL, consumed INTEGER NOT NULL);",
        )
        .unwrap();
        for v in versions {
            c.execute("INSERT OR IGNORE INTO schema_migrations VALUES (?1, 'm', 'now')", [v]).unwrap();
        }
    }
    fn keep(&self, rec: &Recording) {
        supervisor::answer(&self.layout(), Decision::Keep).unwrap();
        self.supervise(rec);
    }
}

const PASS: &str = "exit 0";
const FAIL: &str = "echo 'config broken' >&2; exit 1";

#[test]
fn generations_rotate_and_target_release_holds_only_the_binary() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    let first = r.install(&rec, &r.build("b1", &[("memory/a.db", &[1])], PASS));
    assert_eq!(first.generation, 1);
    assert!(first.window.is_none(), "the first generation has nothing to roll back to");
    // Build 2 changes a.db: its snapshot is stored with generation 1.
    let second = r.install(&rec, &r.build("b2", &[("memory/a.db", &[1, 2])], PASS));
    assert_eq!(second.snapshots, vec!["memory/a.db".to_string()]);
    assert!(r.layout().snapshot_dir(1, 2).join("memory/a.db").exists());
    assert_eq!(rec.launches.lock().unwrap().last().unwrap(), &r.layout().supervisor_bin());
    r.keep(&rec);
    r.make_db("a.db", &[2]);
    r.install(&rec, &r.build("b3", &[("memory/a.db", &[1, 2])], PASS));
    r.keep(&rec);
    assert_eq!(r.layout().generations().unwrap(), vec![1, 2, 3]);
    let fourth = r.install(&rec, &r.build("b4", &[("memory/a.db", &[1, 2])], PASS));
    assert_eq!(fourth.removed, vec![1], "a fourth generation removes the oldest");
    assert_eq!(r.layout().generations().unwrap(), vec![2, 3, 4]);
    assert!(!r.layout().snapshot_dir(1, 2).exists(), "with its snapshots");
    let entries: Vec<String> = std::fs::read_dir(r.root.join("target/release"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["nucleus".to_string()]);
    assert!(r.installed_text().contains("build b4"));
    assert_eq!(*rec.restarts.lock().unwrap(), 4, "services restart after every install");
}

#[test]
fn an_identical_build_installs_nothing() {
    let r = Root::new("1h");
    let rec = Recording::default();
    let b = r.build("same", &[], PASS);
    r.install(&rec, &b);
    let again = r.install(&rec, &b);
    assert!(again.unchanged);
    assert_eq!(r.layout().generations().unwrap(), vec![1]);
}

#[test]
fn an_existing_installed_binary_is_adopted_and_supervises_when_it_can() {
    let r = Root::new("1h");
    let rec = Recording::default();
    let old = r.build("old", &[], PASS);
    std::fs::copy(&old, r.root.join("target/release/nucleus")).unwrap();
    let rep = r.install(&rec, &r.build("new", &[], PASS));
    assert_eq!(rep.adopted, Some(1));
    assert_eq!(rep.generation, 2);
    assert!(rep.window.is_some());
    assert!(store::load_record(&r.layout(), 1).unwrap().adopted);

    // A pre-ADR-043 binary has no supervisor: no window, never the candidate.
    let r = Root::new("1h");
    let pre = r.bins.join("pre");
    std::fs::write(&pre, "#!/bin/sh\n[ \"$1\" = --version ] && echo 'nucleus pre' && exit 0\nexit 1\n").unwrap();
    std::fs::set_permissions(&pre, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::copy(&pre, r.root.join("target/release/nucleus")).unwrap();
    let rep = r.install(&rec, &r.build("new", &[], PASS));
    assert!(rep.window.is_none());
    assert!(rep.no_window.unwrap().contains("no window supervisor"));
}

#[test]
fn a_snapshot_is_taken_only_for_changed_schemas_and_a_failed_one_stops_the_install() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.make_db("b.db", &[1]);
    r.install(&rec, &r.build("b1", &[("memory/a.db", &[1]), ("memory/b.db", &[1])], PASS));
    let same = r.install(&rec, &r.build("b2", &[("memory/a.db", &[1]), ("memory/b.db", &[1])], PASS));
    assert!(same.snapshots.is_empty(), "no added migration: no snapshot");
    assert!(!r.layout().gen_dir(1).join("snapshots").exists());
    r.keep(&rec);

    // A snapshot that cannot be written stops the install.
    std::fs::create_dir_all(r.layout().snapshot_dir(2, 3)).unwrap();
    let before = r.installed_text();
    let err = install::install(
        &r.layout(),
        &r.cfg(),
        &rec.deps(),
        &install::Args { binary: r.build("b3", &[("memory/a.db", &[1]), ("memory/b.db", &[1, 2])], PASS), ..Default::default() },
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("installed binary is unchanged"), "{err:#}");
    assert_eq!(r.installed_text(), before);
    assert!(!r.layout().gen_dir(3).exists());
    std::fs::remove_dir_all(r.layout().snapshot_dir(2, 3)).unwrap();

    let changed = r.install(&rec, &r.build("b3", &[("memory/a.db", &[1]), ("memory/b.db", &[1, 2])], PASS));
    assert_eq!(changed.snapshots, vec!["memory/b.db".to_string()], "only the changed database");
}

#[test]
fn a_failing_build_alerts_at_once_and_is_rolled_back_at_the_end_binary_only() {
    let r = Root::new("3s");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/a.db", &[1])], FAIL));
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('written during the window')", []).unwrap();
    let started = Instant::now();
    r.supervise(&rec);
    assert!(started.elapsed() >= Duration::from_secs(2), "no rollback before the end of the window");
    assert_eq!(rec.alert_keys(), vec!["failed", "rolled-back"], "one alert at once, one at the rollback");
    assert!(rec.alert_text("failed").contains("self-test: config broken"));
    assert!(rec.alert_text("rolled-back").contains("no data was lost"));
    assert!(r.installed_text().contains("build good"));
    let n: i64 = r.db("a.db").query_row("SELECT count(*) FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 1, "binary only: the database keeps its writes");
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0, "no restore, no new epoch");
    assert_eq!(r.window().status, Status::RolledBack);
    let state = store::load_state(&r.layout()).unwrap();
    assert_eq!((state.installed, state.known_good), (Some(1), Some(1)));
    assert!(store::load_record(&r.layout(), 2).unwrap().rolled_back_at.is_some());
}

#[test]
fn a_failing_build_with_a_migration_restores_the_snapshot_lists_lost_writes_and_starts_a_new_epoch() {
    let r = Root::new("2s");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.make_db("b.db", &[1]);
    r.install(&rec, &r.build("good", &[("memory/a.db", &[1]), ("memory/b.db", &[1])], PASS));
    // An approval grant from epoch 0, not consumed when the snapshot is taken.
    r.db("a.db").execute("INSERT INTO grants VALUES (1, 0, 0)", []).unwrap();
    r.install(&rec, &r.build("bad", &[("memory/a.db", &[1, 2]), ("memory/b.db", &[1])], FAIL));
    // The candidate migrates a.db, consumes the grant and writes; b.db is not changed by it.
    {
        let a = r.db("a.db");
        a.execute_batch(
            "INSERT INTO schema_migrations VALUES (2, 'm', 'now');
             UPDATE grants SET consumed = 1 WHERE id = 1;
             INSERT INTO items (v) VALUES ('lost one'), ('lost two');",
        )
        .unwrap();
        r.db("b.db").execute("INSERT INTO items (v) VALUES ('kept')", []).unwrap();
    }
    r.supervise(&rec);
    let text = rec.alert_text("rolled-back");
    assert!(text.contains("Restored: memory/a.db"), "{text}");
    assert!(text.contains("memory/a.db items: 2 added, 0 changed, 0 removed"), "{text}");
    assert!(text.contains("memory/a.db grants: 0 added, 1 changed, 0 removed"), "{text}");
    let a = r.db("a.db");
    let ledger: Vec<i64> = generations::schema::ledger(&a).unwrap();
    assert_eq!(ledger, vec![1]);
    let (epoch, consumed): (i64, i64) = a.query_row("SELECT epoch, consumed FROM grants WHERE id = 1", [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
    assert_eq!(consumed, 0, "the restored row shows the grant unconsumed");
    assert!(
        !nucleus_core::authz_epoch::is_current(&r.root, epoch as u64).unwrap(),
        "but it is from an earlier epoch and is refused"
    );
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 1);
    let b: i64 = r.db("b.db").query_row("SELECT count(*) FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(b, 1, "a database the build did not change keeps its writes");
    let replaced = r.layout().gen_dir(2).join("replaced-dbs");
    assert_eq!(std::fs::read_dir(&replaced).unwrap().count(), 1, "the live database before the restore is kept");
}

#[test]
fn a_fix_installed_inside_the_window_cancels_the_rollback() {
    let r = Root::new("4s");
    let rec = std::sync::Arc::new(Recording::default());
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/a.db", &[1, 2])], FAIL));
    let root = r.root.clone();
    let layout = r.layout();
    let rec2 = rec.clone();
    let sup = std::thread::spawn(move || {
        let loader = move || nucleus_core::config::load_generations(&root);
        supervisor::supervise(&layout, &loader, &rec2.deps()).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rec.alert_keys().contains(&"failed".to_string()) {
        assert!(Instant::now() < deadline, "no failure alert");
        std::thread::sleep(Duration::from_millis(100));
    }
    let fix = r.install(&rec, &r.build("fix", &[("memory/a.db", &[1, 2])], PASS));
    let w = fix.window.unwrap();
    assert_eq!((w.target, w.chain.clone()), (1, vec![2, 3]), "the rollback target stays the known-good generation");
    sup.join().unwrap();
    assert!(r.installed_text().contains("build fix"));
    assert_eq!(r.window().status, Status::Accepted);
    assert!(!rec.alert_keys().contains(&"rolled-back".to_string()));
    assert_eq!(store::load_state(&r.layout()).unwrap().known_good, Some(3));
}

#[test]
fn keep_it_and_roll_back_now() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("bad", &[], FAIL));
    supervisor::answer(&r.layout(), Decision::Keep).unwrap();
    r.supervise(&rec);
    assert!(r.installed_text().contains("build bad"), "keep it: the build stays");
    assert_eq!(r.window().status, Status::Accepted);
    assert!(rec.alert_text("accepted").contains("kept by the operator"));

    r.install(&rec, &r.build("worse", &[], FAIL));
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    let started = Instant::now();
    r.supervise(&rec);
    assert!(started.elapsed() < Duration::from_secs(30), "roll back now does not wait for the window");
    assert!(r.installed_text().contains("build bad"), "back to the kept generation");
    assert_eq!(r.window().status, Status::RolledBack);
    assert!(supervisor::answer(&r.layout(), Decision::Keep).is_err(), "no open window to answer");
}

#[test]
fn a_changed_window_length_changes_when_the_rollback_runs() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("bad", &[], FAIL));
    r.set_window("2s");
    let started = Instant::now();
    r.supervise(&rec);
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(r.window().status, Status::RolledBack);
}

#[tokio::test]
async fn nucleus_rollback_after_the_window() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1])], PASS));
    r.keep(&rec);
    let args = |root: &Path| vec!["nucleus rollback".into(), "--root".into(), root.as_os_str().to_owned()];
    generations::run_rollback(args(&r.root)).await.unwrap();
    assert!(r.installed_text().contains("build one"), "no schema change: the binary only");

    // A build with a schema change: refused, nothing changed.
    r.install(&rec, &r.build("three", &[("memory/a.db", &[1, 2])], PASS));
    r.keep(&rec);
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('new')", []).unwrap();
    let err = generations::run_rollback(args(&r.root)).await.unwrap_err();
    assert!(format!("{err:#}").contains("approvals (ADR-040) are not built yet"), "{err:#}");
    assert!(r.installed_text().contains("build three"));
    let n: i64 = r.db("a.db").query_row("SELECT count(*) FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 1);
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0);
}

// ── regression tests for the review of ADR-043 (/tmp/review-043.md) ─────────

impl Root {
    fn confirmations_db(&self) {
        Connection::open(self.root.join("memory/work.db"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS confirmations (id INTEGER PRIMARY KEY, state TEXT NOT NULL, closed_at TEXT);
                 INSERT INTO confirmations (state) VALUES ('pending');",
            )
            .unwrap();
    }
    fn confirmation_state(&self) -> String {
        Connection::open(self.root.join("memory/work.db"))
            .unwrap()
            .query_row("SELECT state FROM confirmations ORDER BY id LIMIT 1", [], |r| r.get(0))
            .unwrap()
    }
    fn recover(&self, rec: &Recording) -> generations::txn::Recovered {
        *rec.root.lock().unwrap() = Some(self.root.clone());
        let l = self.layout();
        let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
        generations::txn::recover(&l, &rec.deps()).unwrap()
    }
    fn gate_closed(&self) -> bool {
        nucleus_core::restore_gate::closed(&self.root).is_some()
    }
}

/// Make `path` unusable as a file (a directory in its place), to inject an
/// I/O failure at the next write of it.
fn obstruct(path: &Path) {
    let _ = std::fs::remove_file(path);
    std::fs::create_dir_all(path.join("obstruction")).unwrap();
}
fn clear(path: &Path) {
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn h1_a_failure_preparing_the_supervisor_leaves_the_installed_binary_unchanged() {
    // Reproduction A: `generations/supervisor` is a regular file.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    let _ = std::fs::remove_dir_all(r.layout().dir.join("supervisor"));
    std::fs::write(r.layout().dir.join("supervisor"), "obstruction").unwrap();
    let before = r.installed_text();
    let e = r.try_install(&rec, &r.build("candidate", &[], PASS)).unwrap_err();
    assert!(format!("{e:#}").contains("installed binary is unchanged"), "{e:#}");
    assert_eq!(r.installed_text(), before, "the candidate is not at the fixed path");
    assert!(!r.layout().gen_dir(2).exists(), "the candidate generation is removed");
    assert!(!r.layout().txn_path().exists());
}

#[test]
fn h1_an_install_interrupted_after_the_rename_is_completed_by_the_supervisor() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    // The window file cannot be written after the rename.
    let window = r.layout().window_path();
    let w2 = window.clone();
    rec.on_verify(move || obstruct(&w2));
    let e = r.try_install(&rec, &r.build("candidate", &[], FAIL)).unwrap_err();
    assert!(format!("{e:#}").contains("the window supervisor completes it"), "{e:#}");
    assert!(r.installed_text().contains("build candidate"));
    assert!(r.layout().txn_path().exists(), "the journal stays for the recovery");
    assert_eq!(rec.launches.lock().unwrap().len(), 1, "the supervisor is started to complete it");
    clear(&window);
    assert!(matches!(r.recover(&rec), generations::txn::Recovered::InstallCompleted { generation: 2 }));
    let w = r.window();
    assert!(w.is_open() && w.candidate == 2 && w.target == 1, "the candidate's window is open: {w:?}");
    assert_eq!(store::load_state(&r.layout()).unwrap().installed, Some(2));
    assert!(!r.layout().txn_path().exists());
}

#[test]
fn h1_an_install_interrupted_before_the_rename_is_completed_from_the_journal() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    // A crash right before the rename: the journal is written, the binary
    // is not moved.
    rec.on_verify(|| panic!("crash before the rename"));
    let b = r.build("candidate", &[], PASS);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.try_install(&rec, &b)));
    assert!(crashed.is_err());
    assert!(r.installed_text().contains("build good"));
    assert!(r.layout().txn_path().exists());
    assert!(matches!(r.recover(&rec), generations::txn::Recovered::InstallCompleted { generation: 2 }));
    assert!(r.installed_text().contains("build candidate"), "the install was completed by one rename");
    assert!(r.window().is_open());
}

#[test]
fn h2_a_restore_that_fails_on_the_second_database_is_resumed_and_completed() {
    let r = Root::new("2s");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.make_db("b.db", &[1]);
    r.confirmations_db();
    r.install(&rec, &r.build("good", &[("memory/a.db", &[1]), ("memory/b.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/a.db", &[1, 2]), ("memory/b.db", &[1, 2])], FAIL));
    for db in ["a.db", "b.db"] {
        r.db(db).execute_batch("INSERT INTO schema_migrations VALUES (2, 'm', 'now'); INSERT INTO items (v) VALUES ('lost');").unwrap();
    }
    // b.db cannot be written once the binary has moved.
    let b = r.root.join("memory/b.db");
    let b2 = b.clone();
    rec.on_rollback_rename(move || obstruct(&b2));
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    // One supervisor pass: the rollback stops at b.db and stays in the journal.
    *rec.root.lock().unwrap() = Some(r.root.clone());
    let l = r.layout();
    let cfg = r.cfg();
    let req = generations::rollback::Request {
        target: 1,
        chain: vec![2],
        reason: "test".into(),
        restore_allowed: true,
        window_id: Some(r.window().id),
    };
    {
        let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
        assert!(generations::rollback::run(&l, &cfg, &rec.deps(), &req).is_err());
    }
    assert!(r.installed_text().contains("build good"), "the target binary moved");
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1], "a.db is restored");
    assert!(l.txn_path().exists() && r.gate_closed(), "journal kept, gate still closed");
    assert_eq!(r.window().status, Status::Open, "the window is not abandoned");
    // The obstruction is gone (space freed, the error passed); the next
    // supervisor completes the rollback before it looks at the binary hash.
    std::fs::remove_dir_all(&b).unwrap();
    r.make_db("b.db", &[1, 2]);
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack);
    assert_eq!(generations::schema::ledger(&r.db("b.db")).unwrap(), vec![1], "b.db is restored too");
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 1, "one new epoch");
    assert_eq!(r.confirmation_state(), "invalidated", "the confirmation in an unrestored work.db is closed");
    assert!(!l.txn_path().exists() && !r.gate_closed());
    assert!(rec.alert_text("recovered-rollback").contains("completed after an interruption"));
    let ev = rec.events();
    assert_eq!(ev.iter().filter(|e| e.as_str() == "stop").count(), 2, "the recovery stopped the writers again: {ev:?}");
    assert!(ev.last().unwrap() == "restart" && ev.iter().any(|e| e.starts_with("start p.discord")), "{ev:?}");
}

#[test]
fn h2_a_crash_after_the_binary_rename_is_not_taken_for_an_outside_replacement() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
    let a = r.root.join("memory/a.db");
    let a2 = a.clone();
    rec.on_rollback_rename(move || obstruct(&a2));
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    let l = r.layout();
    {
        *rec.root.lock().unwrap() = Some(r.root.clone());
        let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
        let req = generations::rollback::Request { target: 1, chain: vec![2], reason: "t".into(), restore_allowed: true, window_id: Some(r.window().id) };
        assert!(generations::rollback::run(&l, &r.cfg(), &rec.deps(), &req).is_err());
    }
    assert!(r.installed_text().contains("build good"), "binary A with the candidate's schema: the old code would abandon this");
    std::fs::remove_dir_all(&a).unwrap();
    r.make_db("a.db", &[1, 2]);
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack);
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1]);
    assert!(!rec.alert_keys().contains(&"abandoned".to_string()));
}

#[test]
fn h3_writers_are_stopped_for_the_restore_and_a_refused_stop_changes_nothing() {
    let r = Root::new("2s");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute_batch("INSERT INTO schema_migrations VALUES (2, 'm', 'now'); INSERT INTO items (v) VALUES ('w');").unwrap();
    *rec.refuse_stop.lock().unwrap() = true;
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    // The supervisor tries, is refused, keeps the window and tries again.
    let rec = std::sync::Arc::new(rec);
    let (root, layout, rec2) = (r.root.clone(), r.layout(), rec.clone());
    *rec.root.lock().unwrap() = Some(r.root.clone());
    let sup = std::thread::spawn(move || {
        let loader = move || nucleus_core::config::load_generations(&root);
        supervisor::supervise(&layout, &loader, &rec2.deps()).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rec.alert_keys().contains(&"rollback-blocked".to_string()) {
        assert!(Instant::now() < deadline, "no blocked alert");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r.window().status, Status::Open);
    assert!(r.installed_text().contains("build bad"), "nothing changed");
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1, 2]);
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0);
    assert!(!r.gate_closed());
    *rec.refuse_stop.lock().unwrap() = false;
    sup.join().unwrap();
    assert_eq!(r.window().status, Status::RolledBack);
    let ev = rec.events();
    let verify = ev.iter().rfind(|e| e.starts_with("verify gate")).unwrap();
    assert_eq!(verify, "verify gate=true stopped=true", "the binary and databases change with the gate closed and the writers stopped");
    let stop = ev.iter().rposition(|e| e == "stop").unwrap();
    let start = ev.iter().position(|e| e.starts_with("start")).unwrap();
    assert!(stop < start, "{ev:?}");
    assert!(!r.gate_closed());
}

#[test]
fn h4_confirmations_in_a_restored_work_db_are_invalidated() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("work.db", &[1]);
    r.confirmations_db();
    r.install(&rec, &r.build("good", &[("memory/work.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/work.db", &[1, 2])], FAIL));
    // The candidate answers the question (consumed) after the snapshot.
    r.db("work.db").execute_batch("INSERT INTO schema_migrations VALUES (2, 'm', 'now'); UPDATE confirmations SET state = 'confirmed';").unwrap();
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    r.supervise(&rec);
    assert_eq!(r.confirmation_state(), "invalidated", "the restored pending question is closed, never usable again");
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 1);
}

#[test]
fn h5_an_outbox_message_sent_during_the_window_is_not_sent_again() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("tasks.db", &[1]);
    r.db("tasks.db")
        .execute_batch(
            "CREATE TABLE task_outbox (key TEXT PRIMARY KEY, task_id TEXT NOT NULL, channel TEXT NOT NULL, body TEXT NOT NULL,
               status TEXT NOT NULL, message_id TEXT, attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, created_at TEXT NOT NULL, sent_at TEXT);
             INSERT INTO task_outbox VALUES ('t1:result', 't1', 'c', 'the result', 'pending', NULL, 0, NULL, 'x', NULL);",
        )
        .unwrap();
    r.install(&rec, &r.build("good", &[("memory/tasks.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/tasks.db", &[1, 2])], FAIL));
    r.db("tasks.db")
        .execute_batch("INSERT INTO schema_migrations VALUES (2, 'm', 'now'); UPDATE task_outbox SET status = 'sent', message_id = 'm-1', attempts = 1;")
        .unwrap();
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    r.supervise(&rec);
    let (status, id): (String, Option<String>) =
        r.db("tasks.db").query_row("SELECT status, message_id FROM task_outbox", [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
    assert_eq!((status.as_str(), id.as_deref()), ("sent", Some("m-1")), "the restored row is marked sent, never sent again");
    assert_eq!(generations::schema::ledger(&r.db("tasks.db")).unwrap(), vec![1]);
    let text = rec.alert_text("rolled-back");
    assert!(text.contains("memory/tasks.db task_outbox: 1 already done"), "{text}");
}

#[test]
fn h6_a_database_created_inside_the_chain_is_moved_aside_not_restored_to_a_newer_schema() {
    // Reproduction C: G1 knows a.db v1 but it does not exist; G2 creates it
    // at [1,2]; G3 adds v3 and snapshots the G2 database.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], PASS));
    r.make_db("a.db", &[1, 2]);
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('made by two')", []).unwrap();
    r.install(&rec, &r.build("three", &[("memory/a.db", &[1, 2, 3])], PASS));
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    r.supervise(&rec);
    let w = r.window();
    assert_eq!((w.status, w.target), (Status::RolledBack, 1));
    assert!(!r.root.join("memory/a.db").exists(), "the target never had a.db: it is moved aside, not restored at [1,2]");
    let text = rec.alert_text("rolled-back");
    assert!(text.contains("Moved aside") && text.contains("memory/a.db items: 1 added"), "{text}");
}

#[test]
fn h6_a_snapshot_with_a_schema_the_target_does_not_know_is_refused() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1, 2]);
    // The target registers only v1 of a.db, yet a.db is at [1,2] already.
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2, 3])], PASS));
    let e = generations::rollback::plan(&r.layout(), 1, &[2]).unwrap_err();
    assert!(format!("{e:#}").contains("does not know"), "{e:#}");
}

#[test]
fn h7_a_build_whose_service_crashes_is_rolled_back_although_its_self_test_passes() {
    let r = Root::new("3s");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("crashes", &[], PASS));
    *rec.health.lock().unwrap() = vec![
        vec![svc("p.discord", true, Some(10), 1, None), svc("p.tick", false, None, 4, Some(0))],
        vec![svc("p.discord", true, None, 3, Some(101)), svc("p.tick", false, None, 5, Some(1))],
    ];
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack);
    let text = rec.alert_text("failed");
    assert!(text.contains("service-health") && text.contains("p.discord: not running"), "{text}");
    assert!(r.installed_text().contains("build good"));
}

#[test]
fn m3_the_location_file_names_a_configured_directory_and_a_dir_change_in_a_window_is_refused() {
    let r = Root::new("1h");
    let rec = Recording::default();
    let mut toml = std::fs::read_to_string(r.root.join("nucleus.toml")).unwrap();
    toml.push_str("dir = \"elsewhere/gens\"\n");
    std::fs::write(r.root.join("nucleus.toml"), &toml).unwrap();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("bad", &[], FAIL));
    let recorded = store::recorded_location(&r.root).unwrap().unwrap();
    assert_eq!(recorded, r.layout().dir, "the launchd job finds the configured directory");
    assert!(recorded.ends_with("elsewhere/gens"));
    std::fs::write(r.root.join("nucleus.toml"), toml.replace("elsewhere/gens", "other")).unwrap();
    let e = r.try_install(&rec, &r.build("fix", &[], PASS)).unwrap_err();
    assert!(format!("{e:#}").contains("while a check window or a transaction is open"), "{e:#}");
}

#[tokio::test]
async fn m4_broken_settings_keep_the_window_and_the_recovery_commands_working() {
    let r = Root::new("2s");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("bad", &[], FAIL));
    std::fs::write(r.root.join("nucleus.toml"), "[generations\nbroken = ").unwrap();
    // The operator's answer works without nucleus.toml.
    let args = |sub: &str| vec!["nucleus generations".into(), sub.into(), "--root".into(), r.root.as_os_str().to_owned()];
    generations::run(args("status")).await.unwrap();
    // The supervisor uses the settings stored with the window.
    let l = Layout::new(&r.root, &store::recorded_location(&r.root).unwrap().unwrap());
    let root = r.root.clone();
    *rec.root.lock().unwrap() = Some(r.root.clone());
    supervisor::supervise(&l, &move || nucleus_core::config::load_generations(&root), &rec.deps()).unwrap();
    let w: Window = store::read_json(&l.window_path()).unwrap().unwrap();
    assert_eq!(w.status, Status::RolledBack);
    assert!(rec.alert_text("settings").contains("cannot be read"));
}

#[test]
fn m7_a_chain_is_bounded_and_rotated_when_the_window_ends() {
    let r = Root::new("1h");
    let rec = Recording::default();
    let mut toml = std::fs::read_to_string(r.root.join("nucleus.toml")).unwrap();
    toml.push_str("chain_max_generations = 3\n");
    std::fs::write(r.root.join("nucleus.toml"), &toml).unwrap();
    r.install(&rec, &r.build("g1", &[], PASS));
    for tag in ["g2", "g3", "g4"] {
        r.install(&rec, &r.build(tag, &[], FAIL));
    }
    let e = r.try_install(&rec, &r.build("g5", &[], FAIL)).unwrap_err();
    assert!(format!("{e:#}").contains("chain_max_generations"), "{e:#}");
    assert_eq!(r.layout().generations().unwrap(), vec![1, 2, 3, 4], "the open chain keeps every generation");
    r.keep(&rec);
    assert_eq!(r.layout().generations().unwrap().len(), store::KEEP, "rotated when the window ended");
}

#[test]
fn m5_m6_rollback_with_a_rowid_migration_and_added_column_writes() {
    // Reproductions E and F through the full flow.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.db("a.db").execute_batch("CREATE TABLE keyed (id TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID; INSERT INTO keyed VALUES ('1','same'); INSERT INTO items (id, v) VALUES (1, 'same');").unwrap();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], PASS));
    r.db("a.db")
        .execute_batch(
            "ALTER TABLE keyed RENAME TO prev; CREATE TABLE keyed (id TEXT PRIMARY KEY, v TEXT); INSERT INTO keyed SELECT * FROM prev; DROP TABLE prev;
             ALTER TABLE items ADD COLUMN extra TEXT; UPDATE items SET extra = 'only lost write';
             INSERT INTO schema_migrations VALUES (2, 'm', 'now');",
        )
        .unwrap();
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack, "the comparison never blocks the rollback");
    let text = rec.alert_text("rolled-back");
    assert!(!text.contains("no writes since the snapshot"), "{text}");
    assert!(text.contains("1 rows with values in columns added since the snapshot (extra)"), "{text}");
}
