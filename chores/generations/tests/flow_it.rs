//! Install, window and rollback flows against a temporary workspace root.
//!
//! Every test builds its own root (`memory/`, `nucleus.toml`,
//! `target/release/`) in a temporary directory. The builds are shell scripts
//! that answer `--version`, `schema-versions`, `self-test` and `generations
//! protocol` the way a real build does. No code signing (`NoVerify`), no
//! launchd (`Recording` services), no messages (`Recording` alerter).

use generations::deps::{Alerter, Deps, Launcher, NoVerify, Services};
use generations::store::{self, Layout};
use generations::window::{Decision, Status, Window};
use generations::{install, supervisor};
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Recording {
    alerts: Mutex<Vec<(String, String)>>,
    restarts: Mutex<u32>,
    launches: Mutex<Vec<PathBuf>>,
}
impl Alerter for Recording {
    fn alert(&self, key: &str, text: &str) {
        self.alerts.lock().unwrap().push((key.to_string(), text.to_string()));
    }
}
impl Services for Recording {
    fn restart(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        *self.restarts.lock().unwrap() += 1;
        Ok(vec![])
    }
}
impl Launcher for Recording {
    fn start_supervisor(&self, bin: &Path, _: &Layout) -> anyhow::Result<()> {
        self.launches.lock().unwrap().push(bin.to_path_buf());
        Ok(())
    }
}
impl Recording {
    fn deps(&self) -> Deps<'_> {
        Deps { verifier: &NoVerify, services: self, alerter: self, launcher: self }
    }
    fn alert_keys(&self) -> Vec<String> {
        self.alerts.lock().unwrap().iter().map(|(k, _)| k.split(':').nth(1).unwrap_or("").to_string()).collect()
    }
    fn alert_text(&self, kind: &str) -> String {
        self.alerts.lock().unwrap().iter().find(|(k, _)| k.contains(&format!(":{kind}"))).map(|(_, t)| t.clone()).unwrap_or_default()
    }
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
             self-test) {self_test} ;;\n  generations) [ \"$2\" = protocol ] && echo 1 ;;\n  *) exit 1 ;;\nesac\n"
        );
        let p = self.bins.join(tag);
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
    fn install(&self, rec: &Recording, bin: &Path) -> install::Report {
        install::install(&self.layout(), &self.cfg(), &rec.deps(), &install::Args { binary: bin.to_path_buf(), ..Default::default() })
            .unwrap()
    }
    fn supervise(&self, rec: &Recording) {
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
