//! Install, window and rollback flows against a temporary workspace root.
//!
//! Every test builds its own root (`memory/`, `nucleus.toml`,
//! `target/release/`) in a temporary directory. The builds are shell scripts
//! that answer `--version`, `schema-versions`, `self-test` and `generations
//! protocol` the way a real build does. No code signing (`NoVerify`), no
//! launchd (`Recording` services), no messages (`Recording` alerter).

use generations::deps::{Alerter, Deps, Launcher, Proc, Processes, ServiceState, Services, Verifier};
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
    /// The writer jobs launchd has loaded now; `None` is the two default
    /// jobs. A stop unloads them, a start loads them, so a second stop of
    /// the same jobs finds nothing to unload (as launchd would).
    loaded: Mutex<Option<Vec<String>>>,
    /// Start calls to fail before one succeeds.
    fail_starts: Mutex<u32>,
    /// Run once inside the next stop, after the jobs are unloaded (to
    /// inject a crash).
    on_stop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The boot id `boot_id` returns.
    boot: Mutex<Option<String>>,
    /// Service states returned by `health`, one list per call; the last
    /// list repeats.
    health: Mutex<Vec<Vec<ServiceState>>>,
    /// Run once at the next signature check (just before a rename into the
    /// fixed path), to inject a failure.
    on_verify: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Signature checks to let pass before `on_verify` runs.
    verify_skip: Mutex<u32>,
    root: Mutex<Option<PathBuf>>,
    /// Processes of the installed binary (ADR-049 C1): each is reported by
    /// that many more reads of the process table (`u32::MAX`: always).
    procs: Mutex<Vec<(Proc, u32)>>,
    /// Run once at the next `health` call (the window's baseline, after the
    /// snapshots), to inject a crash there.
    on_health: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// A path whose existence each read of the process table records in
    /// the events (`procs n=<count> watched=<bool>`).
    watch: Mutex<Option<PathBuf>>,
}
impl Processes for Recording {
    fn of_binary(&self, _: &Path) -> anyhow::Result<Vec<Proc>> {
        let mut procs = self.procs.lock().unwrap();
        let now: Vec<Proc> = procs.iter().filter(|(_, n)| *n > 0).map(|(p, _)| p.clone()).collect();
        for (_, n) in procs.iter_mut() {
            if *n != u32::MAX {
                *n = n.saturating_sub(1);
            }
        }
        let watched = self.watch.lock().unwrap().as_ref().is_some_and(|w| w.exists());
        self.events.lock().unwrap().push(format!("procs n={} watched={watched}", now.len()));
        Ok(now)
    }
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
    fn writers(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        Ok(self.loaded())
    }
    fn stop_writers(&self, labels: &[String]) -> anyhow::Result<()> {
        self.events.lock().unwrap().push(format!("stop {}", labels.join(",")));
        if *self.refuse_stop.lock().unwrap() {
            anyhow::bail!("p.discord did not stop");
        }
        let mut loaded = self.loaded();
        loaded.retain(|l| !labels.contains(l));
        *self.loaded.lock().unwrap() = Some(loaded);
        *self.stopped.lock().unwrap() = true;
        let f = self.on_stop.lock().unwrap().take();
        if let Some(f) = f {
            f();
        }
        Ok(())
    }
    fn start_writers(&self, labels: &[String]) -> anyhow::Result<Vec<String>> {
        self.events.lock().unwrap().push(format!("start {}", labels.join(",")));
        {
            let mut fails = self.fail_starts.lock().unwrap();
            if *fails > 0 {
                *fails -= 1;
                anyhow::bail!("bootstrap failed");
            }
        }
        let mut loaded = self.loaded();
        for l in labels {
            if !loaded.contains(l) {
                loaded.push(l.clone());
            }
        }
        *self.loaded.lock().unwrap() = Some(loaded);
        *self.stopped.lock().unwrap() = false;
        Ok(labels.to_vec())
    }
    fn boot_id(&self) -> anyhow::Result<String> {
        Ok(self.boot.lock().unwrap().clone().unwrap_or_else(|| "boot-1".into()))
    }
    fn health(&self, _: &Path) -> anyhow::Result<Vec<ServiceState>> {
        let f = self.on_health.lock().unwrap().take();
        if let Some(f) = f {
            f();
        }
        let mut h = self.health.lock().unwrap();
        Ok(if h.len() > 1 { h.remove(0) } else { h.first().cloned().unwrap_or_default() })
    }
}
impl Launcher for Recording {
    fn start_supervisor(&self, bin: &Path, _: &Layout) -> anyhow::Result<()> {
        self.launches.lock().unwrap().push(bin.to_path_buf());
        Ok(())
    }
    fn start_guard(&self, _: &Layout, txn: &str, _: &nucleus_core::restore_gate::GateProc) -> anyhow::Result<()> {
        self.events.lock().unwrap().push(format!("guard {txn}"));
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
    fn loaded(&self) -> Vec<String> {
        self.loaded.lock().unwrap().clone().unwrap_or_else(|| vec!["p.discord".into(), "p.reminders-tick".into()])
    }
    fn deps(&self) -> Deps<'_> {
        Deps { verifier: self, services: self, alerter: self, launcher: self, processes: self }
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
        // A restore starts a new authorization epoch, whose marker carries a
        // MAC under the approvals key (ADR-040): a fixed key, never the
        // operator's.
        nucleus_core::approvals::seal::use_key_for_tests(b"generations flow test approvals key");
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
                 service_check = []\nalert_channels = []\nverify_signature = false\nrestart_services = false\n\
                 writer_stop_timeout = \"3s\"\n"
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
        self.build_speaking(tag, dbs, self_test, &store::PROTOCOL.to_string(), true)
    }
    /// A build that prints `protocol` and, when `reads` is true, reads a
    /// protocol probe with this test's `generations::protocol::read_probe`
    /// (the current readers, through [`protocol_reader_child`]); when false
    /// it refuses every probe.
    fn build_speaking(&self, tag: &str, dbs: &[(&str, &[i64])], self_test: &str, protocol: &str, reads: bool) -> PathBuf {
        let json = format!(
            "{{\"format\":1,\"databases\":[{}]}}",
            dbs.iter()
                .map(|(d, v)| format!("{{\"db\":\"{d}\",\"versions\":[{}]}}", v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")))
                .collect::<Vec<_>>()
                .join(",")
        );
        let reader = if reads {
            format!(
                "PROBE_DIR=\"$4\" '{}' --exact protocol_reader_child --ignored --nocapture --quiet 2>/dev/null | grep '^ok ' || exit 1",
                std::env::current_exe().unwrap().display()
            )
        } else {
            "echo 'unknown field `added_later`' >&2; exit 1".to_string()
        };
        let script = format!(
            "#!/bin/sh\n# build {tag}\ncase \"$1\" in\n  --version) echo \"nucleus {tag}\" ;;\n  schema-versions) echo '{json}' ;;\n  \
             self-test) {self_test} ;;\n  stores) [ \"$2\" = migrate ] && [ ! -e fail-stores ] ;;\n  generations) case \"$2\" in protocol) echo {protocol} ;; accepts-state) {reader} ;; *) exit 1 ;; esac ;;\n  *) exit 1 ;;\nesac\n"
        );
        let p = self.bins.join(tag);
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
    fn install(&self, rec: &Recording, bin: &Path) -> install::Report {
        self.try_install(rec, bin).unwrap()
    }
    /// An install; its stop and start of the writer jobs (ADR-049 C1) are
    /// not kept in the events, which the tests of the rollback read.
    fn try_install(&self, rec: &Recording, bin: &Path) -> anyhow::Result<install::Report> {
        let r = self.install_recorded(rec, bin);
        rec.events.lock().unwrap().clear();
        r
    }
    /// An install that keeps its events.
    fn install_recorded(&self, rec: &Recording, bin: &Path) -> anyhow::Result<install::Report> {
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
    assert_eq!(*rec.restarts.lock().unwrap(), 0, "an install restarts no job: it stopped and started every writer (ADR-049 C1)");
    assert_eq!(rec.loaded().len(), 2, "the writer jobs run again after every install");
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

/// F-A2 (takeover acceptance preparation): the first install leaves a
/// working window supervisor (`supervisor/nucleus`), whatever build runs:
/// the job `generations-supervisor` exits 0 without it, so the swarm's
/// "own jobs" beat would never be written. Also when the build is identical
/// to an adopted installed binary (nothing installed) or to the installed
/// generation.
#[test]
fn f_a2_the_first_install_leaves_a_working_supervisor() {
    let r = Root::new("1h");
    let rec = Recording::default();
    let b = r.build("first", &[], PASS);
    let rep = r.install(&rec, &b);
    assert!(rep.window.is_none());
    let l = r.layout();
    assert_eq!(store::sha256_file(&l.supervisor_bin()).ok(), Some(store::load_record(&l, 1).unwrap().sha256), "the first generation supervises");
    // Removed by hand, an identical install puts it back.
    std::fs::remove_file(l.supervisor_bin()).unwrap();
    assert!(r.install(&rec, &b).unchanged);
    assert!(l.supervisor_bin().exists(), "an identical install leaves a supervisor");

    // An adopted installed binary identical to the candidate.
    let r = Root::new("1h");
    let b = r.build("same", &[], PASS);
    std::fs::copy(&b, r.root.join("target/release/nucleus")).unwrap();
    let rep = r.install(&rec, &b);
    assert!(rep.unchanged && rep.adopted == Some(1), "{rep:?}");
    let l = r.layout();
    assert_eq!(store::sha256_file(&l.supervisor_bin()).ok(), Some(store::load_record(&l, 1).unwrap().sha256));
}

/// M1 (review after the acceptance): an install whose window supervisor
/// (here the installed generation's binary, the rollback target) refuses
/// the settings file refuses to start, names the cause and records it, so
/// the node's needs-you line becomes a notice. Nothing is installed.
/// The rare cases, rule A: an install that itself would leave no node that
/// may be named is refused before anything changes, naming genesis: this
/// node works on a build before rule A (its own last report says working,
/// without the copy field), has no record and no role history, and no
/// other node is known to have a copy. A joining node (no answer yet) is
/// never refused for its own missing record: it must install and start to
/// receive its first clone.
#[test]
fn an_install_that_would_leave_no_eligible_node_is_refused() {
    use swarm_proto::clock::{Clock, SystemClock};
    use swarm_proto::keys::SigningKey;
    use swarm_proto::wire;
    let r = Root::new("1h");
    std::fs::create_dir_all(r.root.join("memory/swarm")).unwrap();
    let rec = Recording::default();
    r.install(&rec, &r.build("old", &[], PASS));
    let kd = SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
    std::fs::write(
        r.root.join("nucleus.toml"),
        format!("[swarm]\nenabled = true\ndecider_key = \"{}\"\n[nodes]\nname = \"node-a\"\n[instance]\ntest = true\n", kd.public_key_b64()),
    )
    .unwrap();
    // The decider's last answer: node-a works (an older build), node-b is
    // down, nobody is named.
    let own = |node: &str, working: bool| wire::Observation {
        report: wire::Report {
            operator: Default::default(),
            node: node.into(),
            instance_kind: wire::InstanceKind::Test,
            seq: 4,
            sent_at_wall: 1,
            self_check: wire::SelfCheck { internet: wire::Check::Ok, disk: wire::Check::Ok, jobs: wire::Check::Ok, ticks: wire::Check::NotChecked, whatsapp: wire::Check::NotChecked },
            state: wire::NodeState { working, may_be_primary: true, why: vec![], copy: None },
            term_seen: 0,
            list_version: None,
            clone: Default::default(),
            want_validity_ms: None,
            reconciling: None,
            broker_nonce: None,
        },
        received_wall: 0,
        problems: vec![],
        down_since_wall: None,
        return_since_wall: None,
    };
    let a = wire::Answer {
        observations: vec![own("node-a", true), own("node-b", false)],
        history: vec![],
        push_receipts: vec![],
        to: "node-a".into(),
        seq: 4,
        instance_kind: wire::InstanceKind::Test,
        primary: None,
        term: 3,
        validity_ms: 60_000,
        list_version: "v".into(),
        nodes: ["node-a", "node-b"].iter().map(|n| wire::NodeKey { name: n.to_string(), public_key: kd.public_key_b64() }).collect(),
        as_of_wall: 0,
        note: None,
        broker_nonce: None,
    };
    let clock = SystemClock;
    let stored = nucleus_core::swarm::role::StoredAnswer {
        format: nucleus_core::swarm::role::ANSWER_FORMAT,
        answer: wire::seal(&kd, &a),
        sent_at_boot_ms: clock.now().as_millis() as u64,
        boot_id: clock.boot_id().unwrap(),
        sent_at_wall: clock.wall_ms(),
        received_at_wall: clock.wall_ms(),
        highest_term: 3,
        named_since_boot_ms: None,
        named_term: None,
    };
    nucleus_core::swarm::role::store(&r.root, &stored).unwrap();
    let new = r.build("new", &[], PASS);
    let e = r.try_install(&rec, &new).unwrap_err().to_string();
    assert!(e.contains("nucleus swarm genesis") && e.contains("Nothing was installed"), "{e}");
    assert!(r.installed_text().contains("# build old"), "nothing was installed");
    // A joining node: no answer yet, no record: it installs.
    std::fs::remove_file(r.root.join(nucleus_core::swarm::ANSWER_FILE)).unwrap();
    assert!(nucleus_core::swarm::copy::install_guard(&r.root).is_none());
    r.install(&rec, &new);
    assert!(r.installed_text().contains("# build new"));
}

#[test]
fn m1_an_install_whose_supervisor_refuses_the_settings_refuses_and_records_it() {
    let r = Root::new("1h");
    std::fs::create_dir_all(r.root.join("memory/swarm")).unwrap();
    let rec = Recording::default();
    let old = r.build("old", &[], PASS);
    let text = std::fs::read_to_string(&old).unwrap().replace(
        "accepts-state)",
        "status) echo 'Error: loading nucleus.toml: unknown field `added_later`, expected one of `enabled`' >&2; exit 1 ;; accepts-state)",
    );
    std::fs::write(&old, text).unwrap();
    r.install(&rec, &old);
    let new = r.build("new", &[], PASS);
    let e = r.try_install(&rec, &new).unwrap_err().to_string();
    assert!(e.contains("would not be supervised") && e.contains("`added_later`") && e.contains("nothing was installed"), "{e}");
    assert!(r.installed_text().contains("# build old"), "nothing was installed");
    assert_eq!(r.layout().generations().unwrap(), vec![1]);
    let kept = nucleus_core::swarm::supervisor_check::load(&r.root).and_then(|k| k.problem).expect("the refusal is recorded");
    assert!(kept.install_refused_wall.is_some(), "{kept:?}");
    assert!(matches!(kept.cause, nucleus_core::swarm::supervisor_check::SupervisorCause::SettingsRefused { ref key } if key == "added_later"));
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
    // Review r3 H1: refused unless the operator asks for no window.
    let e = r.try_install(&rec, &r.build("new", &[], PASS)).unwrap_err();
    assert!(e.downcast_ref::<install::NoSupervisor>().is_some(), "{e:#}");
    assert!(format!("{e:#}").contains("no window supervisor") && format!("{e:#}").contains("--without-window"), "{e:#}");
    assert!(r.installed_text().contains("nucleus pre"), "nothing was installed");
    let args = install::Args { binary: r.build("new", &[], PASS), without_window: true, ..Default::default() };
    let rep = install::install(&r.layout(), &r.cfg(), &rec.deps(), &args).unwrap();
    assert!(rep.window.is_none());
    assert!(rep.no_window.unwrap().contains("no window supervisor"));
    assert!(r.installed_text().contains("build new"));
    assert_eq!(std::fs::read_to_string(r.layout().supervisor_bin()).unwrap(), r.installed_text());
    assert_eq!(store::load_state(&r.layout()).unwrap().known_good, Some(1));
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

/// F-L (takeover acceptance preparation): while a check window is open,
/// the window supervisor runs for the whole window (the minute job cannot
/// start again while it runs), so the swarm's "own jobs" beat must come
/// from the supervisor itself: it is written during the window, not only
/// when the supervisor ends. A dead supervisor writes nothing.
#[test]
fn f_l_the_window_supervisor_writes_the_jobs_beat_while_it_supervises() {
    let r = Root::new("4s");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("next", &[], PASS));
    let beats = r.root.join("memory/swarm/beats");
    std::fs::create_dir_all(&beats).unwrap();
    let beat = beats.join("generations");
    let ends_at = r.window().ends_at;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let (seen, stop, beat) = (seen.clone(), stop.clone(), beat.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if beat.exists() && chrono::Utc::now().timestamp() < ends_at {
                    seen.lock().unwrap().push(chrono::Utc::now().timestamp());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };
    r.supervise(&rec);
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    watcher.join().unwrap();
    assert!(!seen.lock().unwrap().is_empty(), "the beat was written while the window was open");
}

/// F-L: on the swarm's primary, what the install says and does depends on
/// what the window's supervisor (the rollback target) does, asked of that
/// binary itself: it keeps the role when the target renews the jobs beat
/// (or there is no window); otherwise the role moves, which needs the
/// operator's --move-role, and is refused when no other node could take
/// over.
#[test]
fn f_l_an_install_on_the_primary_says_what_happens_to_the_role() {
    use std::os::unix::fs::PermissionsExt;
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("old", &[], PASS));
    let l = r.layout();
    assert!(!install::target_renews_beat(&l, 1), "a build that does not know the command answers no");
    // A target whose binary states the capability.
    let bin = l.gen_bin(1);
    let text = std::fs::read_to_string(&bin).unwrap();
    let patched = text.replacen("generations) case \"$2\" in", "generations) case \"$2\" in capabilities) echo supervisor-jobs-beat ;;", 1);
    assert_ne!(text, patched, "the fake build's generations case");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&bin, patched).unwrap();
    assert!(install::target_renews_beat(&l, 1));

    use install::SupervisorUnit::{Background, OwnProcess, Unread};
    let keeps = install::primary_decision(11, Some(true), &[], false, Background).unwrap().unwrap();
    assert!(keeps.contains("keeps the role through this install and its check window"), "{keeps}");
    assert!(install::primary_decision(11, None, &[], false, OwnProcess).unwrap().unwrap().contains("keeps the role"));
    let e = install::primary_decision(11, Some(false), &["node-b".into()], false, Unread).unwrap_err();
    assert!(format!("{e:#}").contains("the role will move to another node (node-b)") && format!("{e:#}").contains("--move-role"), "{e:#}");
    let moves = install::primary_decision(11, Some(false), &["node-b".into()], true, Unread).unwrap().unwrap();
    assert!(moves.contains("the role moves to another node (node-b)"), "{moves}");
    let e = install::primary_decision(11, Some(false), &[], true, Unread).unwrap_err();
    assert!(format!("{e:#}").contains("no other node can take over: the service would stop"), "{e:#}");
}

/// Finding 3 after the acceptance on the final build: the refusal on a
/// primary whose own supervisor unit is old said "Upgrade the worker
/// first"; it names this node's unit and the command that reinstalls it.
#[test]
fn f3_the_refusal_names_this_nodes_old_supervisor_unit() {
    use install::SupervisorUnit::{OwnProcess, Unread};
    let e = format!("{:#}", install::primary_decision(17, Some(false), &["node-b".into()], false, OwnProcess).unwrap_err());
    assert!(e.contains("this node's generations-supervisor unit is from an older build"), "{e}");
    assert!(e.contains(install::UNITS_REINSTALL) && e.contains("install.sh generations-supervisor"), "{e}");
    assert!(!e.contains("Upgrade the worker"), "{e}");
    let e = format!("{:#}", install::primary_decision(17, Some(false), &[], false, OwnProcess).unwrap_err());
    assert!(e.contains("the service would stop") && e.contains(install::UNITS_REINSTALL) && !e.contains("--move-role"), "{e}");
    // The operator may still let the role move with an old unit.
    assert!(install::primary_decision(17, Some(false), &["node-b".into()], true, OwnProcess).unwrap().unwrap().contains("the role moves"));
    // Where the unit cannot be read, the earlier text stays.
    let e = format!("{:#}", install::primary_decision(17, Some(false), &["node-b".into()], false, Unread).unwrap_err());
    assert!(e.contains("Upgrade the worker first"), "{e}");
}

#[test]
fn a_failing_build_alerts_at_once_and_is_rolled_back_at_the_end_binary_only() {
    let r = Root::new("3s");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("bad", &[("memory/a.db", &[1])], FAIL));
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('written during the window')", []).unwrap();
    // The window runs from the install of "bad"; under load the install can
    // take most of its 3 s, so the time is checked against the window's own
    // end, not against the start of `supervise`.
    let ends_at = r.window().ends_at;
    r.supervise(&rec);
    assert!(chrono::Utc::now().timestamp() >= ends_at, "no rollback before the end of the window");
    let deciding = r.window().last_round.expect("the round that decided the rollback");
    assert!(deciding.started_at >= ends_at, "the rollback is decided by a round at the end of the window");
    let rolled_back_at = store::load_record(&r.layout(), 2).unwrap().rolled_back_at.expect("generation 2 rolled back");
    let rolled_back_at = chrono::DateTime::parse_from_rfc3339(&rolled_back_at).unwrap().timestamp();
    assert!(rolled_back_at >= ends_at, "rolled back at {rolled_back_at}, the window ends at {ends_at}");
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
    // The ADR-040 epoch token every approval request records.
    let token_before = nucleus_core::approvals::epoch::current(&r.root).unwrap().token;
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
    // One marker: the ADR-040 grants of the epoch before the restore are
    // refused too (their token is no longer the current one).
    assert_ne!(nucleus_core::approvals::epoch::current(&r.root).unwrap().token, token_before);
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

    // A build with a schema change that migrated the database: the restore
    // needs the operator's approval (ADR-043 §5, an ADR-040 request);
    // nothing changes until he gives it.
    r.install(&rec, &r.build("three", &[("memory/a.db", &[1, 2])], PASS));
    r.keep(&rec);
    r.db("a.db").execute_batch("INSERT INTO schema_migrations VALUES (2, 'm', 'now'); INSERT INTO items (v) VALUES ('new');").unwrap();
    let err = generations::run_rollback(args(&r.root)).await.unwrap_err();
    assert!(format!("{err:#}").contains("waiting for approval #1"), "{err:#}");
    assert!(r.installed_text().contains("build three"));
    let n: i64 = r.db("a.db").query_row("SELECT count(*) FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 1);
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0);
    // Asking again before an answer records no second request.
    let err = generations::run_rollback(args(&r.root)).await.unwrap_err();
    assert!(format!("{err:#}").contains("waiting for approval #1"), "{err:#}");
    let approvals = nucleus_core::approvals::store::open(&r.root).await.unwrap();
    let req = nucleus_core::approvals::store::get(&approvals, 1).await.unwrap().unwrap();
    assert_eq!(req.kind, "delete");
    assert!(req.manifest_json.as_deref().unwrap().contains("restore memory/a.db from "), "{:?}", req.manifest_json);
    // The operator allows it; the next `nucleus rollback` restores, once.
    let ep = nucleus_core::approvals::epoch::current(&r.root).unwrap();
    let cfg = nucleus_core::config::load_approvals(&r.root);
    let dec = nucleus_core::approvals::store::Decision {
        allow: true,
        expected_hash: Some(&req.action_hash),
        via: "terminal",
        cause: "test",
        notify: false,
        chat_session: None,
    };
    nucleus_core::approvals::store::decide(&approvals, &ep.token, &cfg, 1, &dec).await.unwrap().unwrap();
    generations::run_rollback(args(&r.root)).await.unwrap();
    assert!(r.installed_text().contains("build one"), "{}", r.installed_text());
    let n: i64 = r.db("a.db").query_row("SELECT count(*) FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 0, "the snapshot taken before generation three is back");
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 1, "the restore started a new epoch");
    let used = nucleus_core::approvals::store::get(&approvals, 1).await.unwrap().unwrap();
    assert_eq!(used.state, "used", "the grant ran once");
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
fn h1_an_install_interrupted_after_the_rename_is_completed_by_recovery() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    // The window file cannot be written after the rename.
    let window = r.layout().window_path();
    let w2 = window.clone();
    rec.on_verify(move || obstruct(&w2));
    let e = r.try_install(&rec, &r.build("candidate", &[], FAIL)).unwrap_err();
    assert!(format!("{e:#}").contains("store migration is pending"), "{e:#}");
    assert!(r.installed_text().contains("build candidate"));
    assert!(r.layout().txn_path().exists(), "the journal stays for the recovery");
    assert!(rec.launches.lock().unwrap().is_empty(), "the older supervisor cannot resume the migration phase");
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
fn failed_store_migration_keeps_jobs_stopped_until_recovery_succeeds() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    let obstruction = r.root.join("fail-stores");
    std::fs::write(&obstruction, "").unwrap();
    let error = r.install_recorded(&rec, &r.build("next", &[], PASS)).unwrap_err();
    assert!(format!("{error:#}").contains("store migration failed"), "{error:#}");
    assert!(r.installed_text().contains("build next"));
    assert_eq!(r.txn_phase().as_deref(), Some("migrating"));
    assert!(rec.loaded().is_empty());
    assert!(!rec.events.lock().unwrap().iter().any(|event| event.starts_with("start")));

    std::fs::remove_file(obstruction).unwrap();
    assert!(matches!(r.recover(&rec), generations::txn::Recovered::InstallCompleted { generation: 2 }));
    assert_eq!(rec.loaded().len(), 2);
    assert!(!r.layout().txn_path().exists());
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
    assert_eq!(ev.iter().filter(|e| e.starts_with("stop")).count(), 2, "the recovery stopped the writers again: {ev:?}");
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
    // The refused stop was undone (the listed jobs started again); the
    // successful attempt stops them and starts them only at the end.
    let refused = ev.iter().position(|e| e.starts_with("stop")).unwrap();
    assert!(ev[refused + 1].starts_with("start p.discord,p.reminders-tick"), "{ev:?}");
    let stop = ev.iter().rposition(|e| e.starts_with("stop")).unwrap();
    let start = ev.iter().rposition(|e| e.starts_with("start")).unwrap();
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

// ── regression tests for the second review (/tmp/review-043-r2.md) ──────────

impl Root {
    fn add_setting(&self, line: &str) {
        let mut toml = std::fs::read_to_string(self.root.join("nucleus.toml")).unwrap();
        toml.push_str(line);
        toml.push('\n');
        std::fs::write(self.root.join("nucleus.toml"), toml).unwrap();
    }
    fn rollback(&self, rec: &Recording) -> anyhow::Result<generations::rollback::Report> {
        *rec.root.lock().unwrap() = Some(self.root.clone());
        let w = self.window();
        let l = self.layout();
        let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
        let req = generations::rollback::Request {
            target: w.target,
            chain: w.chain.clone(),
            reason: "test".into(),
            restore_allowed: true,
            window_id: Some(w.id.clone()),
        };
        generations::rollback::run(&l, &self.cfg(), &rec.deps(), &req)
    }
    fn txn_phase(&self) -> Option<String> {
        let v: Option<serde_json::Value> = store::read_json(&self.layout().txn_path()).unwrap();
        v.map(|v| v["op"]["phase"].as_str().unwrap_or("").to_string())
    }
}

fn not_started(e: &anyhow::Error) -> bool {
    e.downcast_ref::<generations::rollback::NotStarted>().is_some()
}

#[test]
fn r2_h1_a_root_never_recovers_or_supervises_another_workspaces_directory() {
    // Reproduction I: workspace A has an install interrupted after its
    // rename (state.json obstructed); workspace B is configured with A's
    // directory.
    let a = Root::new("1h");
    let rec = Recording::default();
    a.install(&rec, &a.build("a-good", &[], PASS));
    let state = a.layout().state_path();
    let s2 = state.clone();
    rec.on_verify(move || obstruct(&s2));
    assert!(a.try_install(&rec, &a.build("a-candidate", &[], PASS)).is_err());
    clear(&state);
    assert!(a.layout().txn_path().exists(), "A's journal waits for its recovery");

    let b = Root::new("1h");
    std::fs::write(b.root.join("target/release/nucleus"), "#!/bin/sh\n# build b-own\n").unwrap();
    b.add_setting(&format!("dir = \"{}\"", a.layout().dir.display()));
    let before = b.installed_text();
    let e = b.try_install(&rec, &b.build("b-candidate", &[], PASS)).unwrap_err();
    assert!(format!("{e:#}").contains("belongs to the workspace"), "{e:#}");
    assert_eq!(b.installed_text(), before, "B's fixed path is unchanged: A's candidate was not installed into B");
    assert!(a.layout().txn_path().exists(), "A's journal is untouched");

    // An explicit --dir does not bypass the check (supervise, recovery).
    let bl = Layout::new(&b.root, &a.layout().dir);
    let root = b.root.clone();
    let e = supervisor::supervise(&bl, &move || nucleus_core::config::load_generations(&root), &rec.deps()).unwrap_err();
    assert!(format!("{e:#}").contains("belongs to the workspace"), "{e:#}");
    let e = {
        let _lock = store::FileLock::acquire(&bl.lock_path()).unwrap();
        generations::txn::recover(&bl, &rec.deps()).unwrap_err()
    };
    assert!(format!("{e:#}").contains("belongs to the workspace"), "{e:#}");
    assert_eq!(b.installed_text(), before);

    // A journal bound to A, found in a directory B owns, is refused too.
    let c = Root::new("1h");
    c.install(&rec, &c.build("c-good", &[], PASS));
    std::fs::copy(a.layout().txn_path(), c.layout().txn_path()).unwrap();
    let c_before = c.installed_text();
    let e = {
        let l = c.layout();
        let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
        generations::txn::recover(&l, &rec.deps()).unwrap_err()
    };
    assert!(format!("{e:#}").contains("belongs to the workspace"), "{e:#}");
    assert_eq!(c.installed_text(), c_before);

    // A's own recovery still completes it.
    assert!(matches!(a.recover(&rec), generations::txn::Recovered::InstallCompleted { generation: 2 }));
}

#[test]
fn r2_h2_a_crash_after_the_jobs_stopped_is_undone_and_they_run_again() {
    // Review H2 reproduction (1): a crash after the jobs were booted out,
    // before the old code saved their labels.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
    *rec.on_stop.lock().unwrap() = Some(Box::new(|| panic!("crash after bootout")));
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.rollback(&rec))).is_err());
    assert!(rec.loaded().is_empty(), "the jobs are unloaded");
    assert_eq!(r.txn_phase().as_deref(), Some("preparing"), "the journal holds the jobs before the first stop");
    match r.recover(&rec) {
        generations::txn::Recovered::RollbackNotStarted { .. } => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(rec.loaded(), vec!["p.discord".to_string(), "p.reminders-tick".to_string()], "both jobs run again");
    assert!(!r.layout().txn_path().exists() && !r.gate_closed());
    assert!(r.installed_text().contains("build two"), "nothing changed");
    assert_eq!(r.window().status, Status::Open, "the window decides again");
    // The retried rollback completes and starts them again at the end.
    r.rollback(&rec).unwrap();
    assert_eq!(rec.loaded().len(), 2);
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1]);
}

#[test]
fn r2_h2_the_journal_stays_until_every_stopped_job_runs_again() {
    // Review H2 reproduction (2): bootstrap fails once after the restore.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
    *rec.fail_starts.lock().unwrap() = 1;
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack);
    assert!(rec.alert_text("rolled-back").contains("Restarting the services failed"), "{}", rec.alert_text("rolled-back"));
    assert!(rec.alert_text("services-started").contains("p.discord, p.reminders-tick"), "the next pass started them");
    assert_eq!(rec.loaded().len(), 2);
    assert!(!r.layout().txn_path().exists() && !r.gate_closed());

    // The same, stopped before the second start: the journal is found by the
    // next recovery, which starts them.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
    *rec.fail_starts.lock().unwrap() = 1;
    let report = r.rollback(&rec).unwrap();
    assert!(report.restarted.is_err());
    assert_eq!(r.txn_phase().as_deref(), Some("restarting"), "the journal is not removed before the jobs run");
    assert!(!r.gate_closed(), "the databases are open again; only the jobs are missing");
    assert!(matches!(r.recover(&rec), generations::txn::Recovered::RollbackServicesStarted { .. }));
    assert!(!r.layout().txn_path().exists());
    assert_eq!(rec.loaded().len(), 2);
}

/// A process that writes to `<root>/memory/a.db` through
/// `nucleus_core::db::open`, run as a child by the H3 tests (environment
/// `R2_WRITER_*`). Without that environment it does nothing.
#[tokio::test]
#[ignore]
async fn r2_writer_child() {
    use std::io::Write;
    let Ok(db) = std::env::var("R2_WRITER_DB") else { return };
    let log = std::env::var("R2_WRITER_LOG").unwrap();
    let mode = std::env::var("R2_WRITER_MODE").unwrap();
    let hold = mode == "hold";
    if mode == "stubborn" {
        // SAFETY: ignore SIGTERM in this child process only.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
    let pool = match nucleus_core::db::open(Path::new(&db)).await {
        Ok(p) => p,
        Err(e) => {
            writeln!(out, "refused {e:#}").unwrap();
            return;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    for i in 1.. {
        match sqlx::query("INSERT INTO items (v) VALUES (?1)").bind(format!("w{i}")).execute(&pool).await {
            Ok(_) => writeln!(out, "wrote w{i}").unwrap(),
            Err(e) => {
                writeln!(out, "refused {e}").unwrap();
                return;
            }
        }
        out.sync_all().unwrap();
        if mode == "hang" || mode == "stubborn" {
            // Idle with the pool open: no further transaction, so the gate
            // hook never runs (review r3 M2).
            tokio::time::sleep(Duration::from_secs(600)).await;
            return;
        }
        if hold {
            tokio::time::sleep(Duration::from_secs(6)).await;
            return;
        }
        if Instant::now() > deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `generations accepts-state` of the fixture builds: reads the probe in
/// `PROBE_DIR` with the current readers. Without it, does nothing.
#[test]
#[ignore]
fn protocol_reader_child() {
    let Ok(dir) = std::env::var("PROBE_DIR") else { return };
    match generations::protocol::read_probe(Path::new(&dir)) {
        Ok(()) => println!("ok {}", store::PROTOCOL),
        Err(e) => println!("refused {e:#}"),
    }
}

/// Start [`r2_writer_child`] from a copy of the test executable at
/// `<root>/bin/nucleus`, run by the relative path `./bin/nucleus` (review
/// H3 reproduction: no absolute command line to find), and wait for its
/// first write.
fn writer(r: &Root, mode: &str) -> (std::process::Child, PathBuf) {
    let exe = r.root.join("bin/nucleus");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    if std::fs::hard_link(std::env::current_exe().unwrap(), &exe).is_err() {
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    }
    let log = r.root.join("writer.log");
    let err = std::fs::File::create(r.root.join("writer.err")).unwrap();
    let child = std::process::Command::new("./bin/nucleus")
        .args(["--exact", "r2_writer_child", "--ignored", "--nocapture"])
        .current_dir(&r.root)
        .env("R2_WRITER_DB", "memory/a.db")
        .env("R2_WRITER_LOG", &log)
        .env("R2_WRITER_MODE", mode)
        .stdout(std::process::Stdio::null())
        .stderr(err)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&log).unwrap_or_default().contains("wrote") {
        assert!(Instant::now() < deadline, "the writer never wrote");
        std::thread::sleep(Duration::from_millis(20));
    }
    (child, log)
}

fn writer_root() -> (Root, Recording) {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
    (r, rec)
}

#[test]
fn r2_h3_a_writer_started_by_any_path_keeps_the_restore_from_starting() {
    // A process that holds the writers lock without going through
    // `nucleus_core::db` (so it is not in the writer registry): the restore
    // cannot stop it, gives up after the bounded wait and changes nothing.
    let (r, rec) = writer_root();
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(r.root.join("memory/writers.lock")).unwrap();
    // SAFETY: flock on a descriptor this test owns.
    assert_eq!(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_SH) }, 0);
    let started = Instant::now();
    let e = r.rollback(&rec).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10), "bounded by writer_stop_timeout (3s): {:?}", started.elapsed());
    assert!(not_started(&e), "{e:#}");
    assert!(format!("{e:#}").contains("still has databases") && format!("{e:#}").contains("no registered process"), "{e:#}");
    assert!(r.installed_text().contains("build two") && !r.gate_closed() && !r.layout().txn_path().exists(), "nothing changed");
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1, 2]);
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0);
    assert_eq!(rec.loaded().len(), 2, "the stopped jobs run again");
    drop(f);
    r.rollback(&rec).unwrap();
    assert!(r.installed_text().contains("build one"));
}

/// Review r3 M2 reproduction: a writer outside launchd opens the database
/// through the production pool and then stays idle (`hang`), or also
/// ignores SIGTERM (`stubborn`). The rollback stops it within
/// writer_stop_timeout + TERM_GRACE (+ KILL_GRACE) and names it.
#[test]
fn r3_m2_an_idle_or_hung_writer_outside_launchd_is_stopped_within_a_bounded_time() {
    for (mode, signal) in [("hang", libc::SIGTERM), ("stubborn", libc::SIGKILL)] {
        let (r, rec) = writer_root();
        let (mut child, _) = writer(&r, mode);
        let pid = child.id() as i32;
        let started = Instant::now();
        let report = r.rollback(&rec).unwrap();
        let bound = Duration::from_secs(3) + nucleus_core::restore_gate::TERM_GRACE + nucleus_core::restore_gate::KILL_GRACE + Duration::from_secs(3);
        assert!(started.elapsed() < bound, "{mode}: {:?}", started.elapsed());
        let status = child.wait().unwrap();
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(signal), "{mode}: {status:?}");
        assert_eq!(report.terminated.len(), 1, "{mode}: {:?}", report.terminated);
        assert!(report.terminated[0].contains(&format!("pid {pid}")) && report.terminated[0].contains("r2_writer_child"), "{:?}", report.terminated);
        assert!(r.installed_text().contains("build one"));
        assert_eq!(report.restored, vec!["memory/a.db".to_string()]);
        // Its write before it stopped is in the copy saved before the restore.
        let saved = report.replaced_dir.unwrap().join("memory/a.db");
        let n: i64 = Connection::open(saved).unwrap().query_row("SELECT count(*) FROM items WHERE v = 'w1'", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 1);
        assert!(!r.gate_closed() && !r.layout().txn_path().exists());
        assert!(nucleus_core::restore_gate::live_writers(&r.root).is_empty(), "the registry entry of the stopped writer is gone");
    }
    // The alert names the stopped process.
    let (r, rec) = writer_root();
    let (mut child, _) = writer(&r, "hang");
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    r.supervise(&rec);
    child.wait().unwrap();
    let text = rec.alert_text("rolled-back");
    assert!(text.contains("stopped with a signal") && text.contains(&format!("pid {}", child.id())), "{text}");
}

#[test]
fn r2_h3_an_admitted_writer_stops_writing_when_the_gate_closes() {
    let (r, rec) = writer_root();
    let (mut child, log) = writer(&r, "loop");
    let report = r.rollback(&rec).unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(nucleus_core::restore_gate::STOPPED_BY_RESTORE), "the writer stopped at its next transaction");
    let err = std::fs::read_to_string(r.root.join("writer.err")).unwrap();
    assert!(err.contains("restore is in progress"), "{err}");
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(!log.contains("refused"), "no write was attempted past the gate: {log}");
    // Every write the writer made is in the copy saved before the restore:
    // none landed after it.
    let saved = report.replaced_dir.unwrap().join("memory/a.db");
    let c = Connection::open(saved).unwrap();
    for w in log.lines().filter_map(|l| l.strip_prefix("wrote ")) {
        let n: i64 = c.query_row("SELECT count(*) FROM items WHERE v = ?1", [w], |x| x.get(0)).unwrap();
        assert_eq!(n, 1, "{w} is missing from the saved copy: {log}");
    }
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1]);
    assert!(!r.gate_closed());
}

#[test]
fn r2_h4_a_database_created_with_an_unchanged_schema_keeps_its_data() {
    // Reproduction G: both builds register a.db [1]; it does not exist at
    // the install; the window creates it at [1] and writes.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1])], FAIL));
    r.make_db("a.db", &[1]);
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('kept')", []).unwrap();
    supervisor::answer(&r.layout(), Decision::RollBackNow).unwrap();
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack);
    let n: i64 = r.db("a.db").query_row("SELECT count(*) FROM items WHERE v = 'kept'", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 1, "a.db stays with its data");
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0, "no restore, no new epoch");
    assert!(rec.alert_text("rolled-back").contains("Binary only"), "{}", rec.alert_text("rolled-back"));

    // In a chain that changes another database, the new compatible one
    // stays too.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("b.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1]), ("memory/b.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1]), ("memory/b.db", &[1, 2])], FAIL));
    r.db("b.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
    r.make_db("a.db", &[1]);
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('kept')", []).unwrap();
    let report = r.rollback(&rec).unwrap();
    assert_eq!(report.restored, vec!["memory/b.db".to_string()]);
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    let n: i64 = r.db("a.db").query_row("SELECT count(*) FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 1);
}

#[test]
fn r2_h5_reconciliation_works_with_an_older_tasks_layout() {
    // Review H5 reproduction: the target's tasks layout has no
    // delivery_queued_at (tasks migration 3).
    let setup = |candidate_migrated: bool| {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.make_db("tasks.db", &[1]);
        r.db("tasks.db")
            .execute_batch("CREATE TABLE tasks(id TEXT PRIMARY KEY,status TEXT,delivered_at TEXT,error TEXT,finished_at TEXT); INSERT INTO tasks VALUES('t1','queued',NULL,NULL,NULL);")
            .unwrap();
        r.install(&rec, &r.build("one", &[("memory/tasks.db", &[1, 2, 3, 4, 5, 6])], PASS));
        r.install(&rec, &r.build("two", &[("memory/tasks.db", &[1, 2, 3, 4, 5, 6, 7])], FAIL));
        r.db("tasks.db")
            .execute_batch("ALTER TABLE tasks ADD COLUMN delivery_queued_at TEXT; INSERT INTO schema_migrations VALUES(3,'add col','now'); UPDATE tasks SET delivery_queued_at = 'x';")
            .unwrap();
        if candidate_migrated {
            r.db("tasks.db").execute("INSERT INTO schema_migrations VALUES(7,'m','now')", []).unwrap();
        }
        (r, rec)
    };
    // As reproduced: the live ledger [1,3] is one the target knows, so
    // nothing is restored (review H4) and the rollback settles.
    let (r, rec) = setup(false);
    let report = r.rollback(&rec).unwrap();
    assert!(report.restored.is_empty() && !r.gate_closed() && !r.layout().txn_path().exists());
    // With the candidate's own migration the snapshot is restored, and the
    // rules run against its older layout.
    let (r, rec) = setup(true);
    let report = r.rollback(&rec).unwrap();
    assert_eq!(report.restored, vec!["memory/tasks.db".to_string()]);
    assert!(r.installed_text().contains("build one"));
    assert!(!r.gate_closed() && !r.layout().txn_path().exists(), "settled, not gated");
    let tasks = report.reconciled.iter().find(|t| t.table == "tasks").expect("the tasks rule ran");
    assert_eq!(tasks.marked_done, 1, "the delivery queued after the snapshot is not repeated");
}

#[test]
fn r2_h5_a_reconciliation_that_cannot_run_changes_nothing() {
    // The restored layout has no status column to hold an uncertain outbox
    // row: found on the copies before anything changed.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("tasks.db", &[1]);
    r.db("tasks.db").execute_batch("CREATE TABLE task_outbox (key TEXT PRIMARY KEY, attempts INTEGER); INSERT INTO task_outbox VALUES ('k', 0);").unwrap();
    r.install(&rec, &r.build("one", &[("memory/tasks.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/tasks.db", &[1, 2])], FAIL));
    r.db("tasks.db")
        .execute_batch("INSERT INTO schema_migrations VALUES (2, 'm', 'now'); ALTER TABLE task_outbox ADD COLUMN status TEXT; UPDATE task_outbox SET status = 'pending', attempts = 1;")
        .unwrap();
    let e = r.rollback(&rec).unwrap_err();
    assert!(not_started(&e), "{e:#}");
    assert!(format!("{e:#}").contains("on a copy"), "{e:#}");
    assert!(r.installed_text().contains("build two"));
    assert_eq!(generations::schema::ledger(&r.db("tasks.db")).unwrap(), vec![1, 2]);
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0);
    assert!(!r.gate_closed() && !r.layout().txn_path().exists());
    assert_eq!(rec.loaded().len(), 2, "the services run");
    assert_eq!(r.window().status, Status::Open, "the window keeps the candidate and retries");
}

#[test]
fn r2_m1_a_failure_before_the_first_round_counts() {
    // Review M1: the interval job ran and failed between the install's
    // restart and the supervisor's first look. The baseline is read before
    // the restart.
    let r = Root::new("3s");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    *rec.health.lock().unwrap() = vec![vec![svc("p.tick", false, None, 100, Some(0))], vec![svc("p.tick", false, None, 101, Some(101))]];
    r.install(&rec, &r.build("bad-tick", &[], PASS));
    let w = r.window();
    assert_eq!(w.service_baseline.as_ref().unwrap()[0].runs, 100, "read before the restart");
    assert_eq!(w.service_boot.as_deref(), Some("boot-1"));
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack);
    assert!(rec.alert_text("failed").contains("p.tick: exited with 101"), "{}", rec.alert_text("failed"));

    // After a reboot the counters start again: runs=1, exit 101 fails.
    let r = Root::new("3s");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    *rec.health.lock().unwrap() = vec![vec![svc("p.tick", false, None, 100, Some(0))], vec![svc("p.tick", false, None, 1, Some(101))]];
    r.install(&rec, &r.build("bad-tick", &[], PASS));
    *rec.boot.lock().unwrap() = Some("boot-2".into());
    r.supervise(&rec);
    assert_eq!(r.window().status, Status::RolledBack);
}

#[test]
fn r2_m2_space_is_counted_per_file_system_and_reserved_for_the_window() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.db("a.db").execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 2000) INSERT INTO items (v) SELECT hex(randomblob(500)) FROM n;").unwrap();
    r.db("a.db").execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    let l = r.layout();
    let reserve: store::Reserve = store::read_json(&l.reserve_record()).unwrap().unwrap();
    assert!(!reserve.files.is_empty() && reserve.files.iter().all(|(f, _, b)| std::fs::metadata(f).unwrap().len() == *b), "{reserve:?}");
    // The candidate shrinks the database: the restore writes the whole
    // snapshot back, which the budget counts beside the live file.
    r.db("a.db").execute_batch("INSERT INTO schema_migrations VALUES (2, 'm', 'now'); DELETE FROM items; VACUUM;").unwrap();
    let w = r.window();
    let p = generations::rollback::plan(&l, w.target, &w.chain).unwrap();
    let b = generations::rollback::budget(&l, w.target, 2, &p.actions).unwrap();
    let snap = l.snapshot_dir(1, 2).join("memory/a.db");
    let snap_bytes = std::fs::metadata(&snap).unwrap().len();
    let dev = store::device_of(&r.root.join("memory/a.db")).unwrap();
    assert!(b.needs[&dev].1 >= 2 * snap_bytes - store::db_bytes(&r.root.join("memory/a.db")), "{b:?} snapshot {snap_bytes}");
    let credit = store::reserve_credit(&l);
    assert!(credit.values().sum::<u64>() > 0);
    // The rollback releases the reserve before it writes and drops it.
    r.rollback(&rec).unwrap();
    assert!(!l.reserve_record().exists());
    assert!(reserve.files.iter().all(|(f, _, _)| !f.exists()));
}

#[tokio::test]
async fn r2_m3_bare_rollback_works_with_broken_settings_and_follows_the_open_window() {
    // Reproduction H: broken TOML during the window, then `nucleus rollback`.
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("bad", &[], FAIL));
    let good_toml = std::fs::read_to_string(r.root.join("nucleus.toml")).unwrap();
    std::fs::write(r.root.join("nucleus.toml"), "[generations\nbroken = ").unwrap();
    let args = vec!["nucleus rollback".into(), "--root".into(), r.root.as_os_str().to_owned()];
    generations::run_rollback(args).await.unwrap();
    assert_eq!(r_window_at(&r, None).decision, Some(Decision::RollBackNow));

    // A valid but changed `dir` while the window is open: the recovery
    // commands still reach the open window.
    let r = Root::new("1h");
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("bad", &[], FAIL));
    let open_dir = r.layout().dir;
    std::fs::write(r.root.join("nucleus.toml"), format!("{good_toml}dir = \"other\"\n")).unwrap();
    let args = vec!["nucleus generations".into(), "keep".into(), "--root".into(), r.root.as_os_str().to_owned()];
    generations::run(args).await.unwrap();
    assert_eq!(r_window_at(&r, Some(&open_dir)).decision, Some(Decision::Keep));
}

fn r_window_at(r: &Root, dir: Option<&Path>) -> Window {
    let dir = dir.map(Path::to_path_buf).unwrap_or_else(|| store::recorded_location(&r.root).unwrap().unwrap());
    store::read_json(&Layout::new(&r.root, &dir).window_path()).unwrap().unwrap()
}

#[test]
fn r2_m4_installs_into_two_directories_of_one_workspace_are_serialized() {
    let r = Root::new("1h");
    let rec = std::sync::Arc::new(Recording::default());
    r.install(&rec, &r.build("good", &[], PASS));
    let a = r.layout();
    let b = Layout::new(&r.root, &r.root.join("other-gens"));
    assert_eq!(a.lock_path(), b.lock_path(), "one lock per workspace");
    assert_eq!(a.supervisor_lock(), b.supervisor_lock());
    // An install into A is in progress (holds the lock); one into B waits.
    let held = store::FileLock::acquire(&a.lock_path()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let (rec2, cfg, bin) = (rec.clone(), r.cfg(), r.build("other", &[], PASS));
    let t = std::thread::spawn(move || {
        let res = install::install(&b, &cfg, &rec2.deps(), &install::Args { binary: bin, ..Default::default() });
        tx.send(res.map(|_| ()).map_err(|e| format!("{e:#}"))).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "the second install waits for the first");
    // Meanwhile A's install opens its window, then releases the lock.
    store::write_json(&a.window_path(), &Window::new(2, 1, vec![2], chrono::Utc::now().timestamp(), 3600, 60)).unwrap();
    drop(held);
    t.join().unwrap();
    let e = rx.recv().unwrap().unwrap_err();
    assert!(e.contains("while a check window or a transaction is open"), "the second install sees the first one's window: {e}");
}

// ── regression tests for the third review (/tmp/review-043-r3.md) ───────────

/// Review r3 H2 reproduction: the candidate's migration commits after the
/// first plan found a.db compatible (injected at the preflight signature
/// check). The rollback plans again with the writers stopped and the lock
/// held, so it restores a.db instead of installing build one over [1,2].
#[test]
fn r3_h2_a_migration_after_the_first_plan_is_seen_by_the_plan_under_the_writers_lock() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('before')", []).unwrap();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    let db = r.root.join("memory/a.db");
    rec.on_verify(move || {
        generations::deps::run_async(async move {
            let pool = nucleus_core::db::open(&db).await?;
            nucleus_core::migrate::migrate_steps(
                &pool,
                &[nucleus_core::migrate::Migration {
                    version: 2,
                    name: "candidate SQL migration",
                    step: nucleus_core::migrate::Step::Sql("ALTER TABLE items DROP COLUMN v"),
                }],
            )
            .await?;
            pool.close().await;
            Ok(())
        })
        .unwrap();
    });
    let report = r.rollback(&rec).unwrap();
    assert!(r.installed_text().contains("build one"));
    assert_eq!(report.restored, vec!["memory/a.db".to_string()], "planned again under the lock");
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1]);
    let v: String = r.db("a.db").query_row("SELECT v FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(v, "before");
    assert_eq!(report.epoch, Some(1));
    // The writers were stopped and the gate closed at the binary move.
    assert!(rec.events().iter().any(|e| e == "verify gate=true stopped=true"), "{:?}", rec.events());
}

/// A chain whose records allow a restore stops the writers even when the
/// first plan finds nothing to restore, and keeps them stopped through the
/// binary move; no epoch, no data change.
#[test]
fn r3_h2_a_compatible_database_is_decided_with_the_writers_stopped() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('kept')", []).unwrap();
    let report = r.rollback(&rec).unwrap();
    assert!(report.restored.is_empty() && report.epoch.is_none());
    let n: i64 = r.db("a.db").query_row("SELECT count(*) FROM items WHERE v = 'kept'", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 1);
    let ev = rec.events();
    assert!(ev.iter().any(|e| e.starts_with("stop ")), "{ev:?}");
    assert!(ev.iter().any(|e| e == "verify gate=true stopped=true"), "{ev:?}");
    assert!(!r.gate_closed() && rec.loaded().len() == 2);
}

/// The plan is checked again immediately before the binary moves, also by
/// a recovery: a journal in `applying` whose databases changed meanwhile
/// (a write that did not take the writers lock) is undone, never completed
/// over a schema the target does not know.
#[test]
fn r3_h2_a_recovery_checks_the_plan_again_before_the_binary_moves() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    let l = r.layout();
    let w = r.window();
    // The journal a rollback leaves after its preparation found a.db
    // compatible: applying, nothing done yet.
    let rt = generations::rollback::RollbackTxn {
        target: w.target,
        from: 2,
        chain: w.chain.clone(),
        reason: "test".into(),
        window_id: Some(w.id.clone()),
        phase: generations::rollback::Phase::Applying,
        steps: Vec::new(),
        replaced_dir: None,
        lost: Vec::new(),
        stopped: rec.loaded(),
        quiesced: true,
        terminated: Vec::new(),
        epoch: None,
        binary_done: false,
        confirmations_invalidated: None,
        reconciled: None,
        records_done: false,
    };
    let t = generations::txn::new(&l, "r-test".into(), r.cfg(), generations::txn::Op::Rollback(Box::new(rt)));
    generations::txn::save(&l, &t).unwrap();
    // Meanwhile the candidate's migration landed.
    r.db("a.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
    match r.recover(&rec) {
        generations::txn::Recovered::RollbackNotStarted { reason } => assert!(reason.contains("changed"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(r.installed_text().contains("build two"), "the binary did not move");
    assert!(!l.txn_path().exists() && !r.gate_closed());
    assert_eq!(nucleus_core::authz_epoch::current(&r.root).unwrap(), 0);
    assert_eq!(r.window().status, Status::Open, "the window decides again; the next rollback restores a.db");
    let report = r.rollback(&rec).unwrap();
    assert_eq!(report.restored, vec!["memory/a.db".to_string()]);
}

fn r3_rust_schema_step(pool: &sqlx::SqlitePool) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
    Box::pin(async move {
        sqlx::query("ALTER TABLE items DROP COLUMN v").execute(pool).await?;
        anyhow::bail!("the process failed after its Rust migration committed but before its ledger row")
    })
}

/// Review r3 H3 reproduction with the production runner: a Rust step
/// commits a table change and fails before its ledger row. The attempt row
/// (and the schema that no longer matches the snapshot) make the rollback
/// restore a.db.
#[tokio::test(flavor = "multi_thread")]
async fn r3_h3_a_committed_rust_migration_without_its_ledger_row_is_restored() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.db("a.db").execute("INSERT INTO items (v) VALUES ('before')", []).unwrap();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    let pool = nucleus_core::db::open(&r.root.join("memory/a.db")).await.unwrap();
    let e = nucleus_core::migrate::migrate_steps(
        &pool,
        &[nucleus_core::migrate::Migration { version: 2, name: "rebuild", step: nucleus_core::migrate::Step::Rust(r3_rust_schema_step) }],
    )
    .await
    .unwrap_err();
    assert!(format!("{e:#}").contains("before its ledger row"));
    pool.close().await;
    assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1], "the ledger looks compatible");
    assert_eq!(generations::schema::attempts(&r.db("a.db")).unwrap(), vec![2]);
    let report = tokio::task::block_in_place(|| r.rollback(&rec)).unwrap();
    assert_eq!(report.restored, vec!["memory/a.db".to_string()]);
    assert!(r.installed_text().contains("build one"));
    let v: String = r.db("a.db").query_row("SELECT v FROM items", [], |x| x.get(0)).unwrap();
    assert_eq!(v, "before", "the column the step dropped is back");
}

/// The same without the attempt row (a structure change made by a binary
/// without it, or by hand): the ledger is still the snapshot's, the schema
/// is not, so the database is restored.
#[test]
fn r3_h3_a_structure_change_without_any_ledger_evidence_is_restored() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute_batch("ALTER TABLE items DROP COLUMN v;").unwrap();
    let report = r.rollback(&rec).unwrap();
    assert_eq!(report.restored, vec!["memory/a.db".to_string()]);
    assert!(r.db("a.db").prepare("SELECT v FROM items").is_ok());
}

/// Review r3 M1 reproduction: G2 shrinks a large database, G3 is a fix in
/// the window. The reserve after G3 holds the whole rollback of the chain
/// (the earliest, large snapshot), on every file system.
#[test]
fn r3_m1_a_fix_after_a_shrinking_migration_keeps_the_whole_reserve() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.db("a.db").execute_batch("INSERT INTO items(v) VALUES(zeroblob(2000000)); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    r.db("a.db").execute_batch("INSERT INTO schema_migrations VALUES(2,'m','now'); DELETE FROM items; VACUUM; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let rep = r.install(&rec, &r.build("three", &[("memory/a.db", &[1, 2, 3])], FAIL));
    assert!(rep.reserve.is_ok(), "{:?}", rep.reserve);
    let l = r.layout();
    let w = r.window();
    assert_eq!(w.chain, vec![2, 3]);
    let p = generations::rollback::plan(&l, w.target, &w.chain).unwrap();
    let needed = generations::rollback::budget(&l, w.target, 3, &p.considered).unwrap();
    let reserved = store::reserve_credit(&l);
    for (dev, (_, bytes)) in &needed.needs {
        assert!(reserved.get(dev).copied().unwrap_or(0) >= *bytes, "device {dev}: needs {bytes}, reserved {:?}", reserved);
    }
    assert!(reserved.values().sum::<u64>() > 4_000_000, "the 2 MB snapshot is restored and counted: {reserved:?}");
    // The rollback restores the large snapshot.
    let report = r.rollback(&rec).unwrap();
    assert_eq!(report.restored, vec!["memory/a.db".to_string()]);
    assert!(!l.reserve_record().exists());
}

/// A reserve that cannot grow keeps what it held, and the install says so
/// (and alerts) instead of dropping it.
#[test]
fn r3_m1_a_reserve_that_cannot_grow_keeps_what_it_held() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.make_db("a.db", &[1]);
    r.db("a.db").execute_batch("INSERT INTO items(v) VALUES(zeroblob(500000)); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    r.install(&rec, &r.build("one", &[("memory/a.db", &[1])], PASS));
    r.install(&rec, &r.build("two", &[("memory/a.db", &[1, 2])], FAIL));
    let l = r.layout();
    let before: store::Reserve = store::read_json(&l.reserve_record()).unwrap().unwrap();
    let held: u64 = before.files.iter().map(|f| f.2).sum();
    assert!(held > 0);
    // The candidate grows a.db; the fix needs a larger reserve, and its
    // file cannot be changed.
    r.db("a.db").execute_batch("INSERT INTO schema_migrations VALUES(2,'m','now'); INSERT INTO items(v) VALUES(zeroblob(3000000)); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let modes: Vec<_> = before.files.iter().map(|(f, _, _)| lock_file(f)).collect();
    let rep = r.install(&rec, &r.build("three", &[("memory/a.db", &[1, 2, 3])], FAIL));
    for ((f, _, _), mode) in before.files.iter().zip(modes) {
        unlock_file(f, mode);
    }
    let e = rep.reserve.unwrap_err();
    assert!(e.contains("holds only"), "{e}");
    assert!(rec.alert_keys().contains(&"reserve".to_string()), "{:?}", rec.alert_keys());
    let after: store::Reserve = store::read_json(&l.reserve_record()).unwrap().unwrap();
    for (f, dev, b) in &before.files {
        assert!(after.files.iter().any(|(g, d, c)| g == f && d == dev && c == b), "{f:?} kept at {b}: {after:?}");
        assert_eq!(std::fs::metadata(f).unwrap().len(), *b);
    }
}

/// Make `f` unchangeable for this user. macOS: the user immutable flag
/// (`chflags uchg`). Linux has no such flag without root (`chattr +i` needs
/// CAP_LINUX_IMMUTABLE), so the file is made read-only: the reserve grows
/// by opening the existing file for writing, which a read-only mode
/// refuses to a non-root owner. Returns the mode to restore.
fn lock_file(f: &Path) -> u32 {
    let mode = std::fs::metadata(f).unwrap().permissions().mode();
    if cfg!(target_os = "macos") {
        assert!(std::process::Command::new("chflags").arg("uchg").arg(f).status().unwrap().success());
    } else {
        assert_ne!(unsafe { libc::geteuid() }, 0, "a read-only mode does not stop root");
        std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    mode
}

fn unlock_file(f: &Path, mode: u32) {
    if cfg!(target_os = "macos") {
        std::process::Command::new("chflags").arg("nouchg").arg(f).status().unwrap();
    } else {
        std::fs::set_permissions(f, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Review r3 H1: a rollback target that prints this protocol but cannot
/// read the files this build writes (here: it refuses an unknown field, as
/// the previous build refused `writer_stop_timeout`), or that prints
/// another protocol, gets no window: the install is refused, nothing is
/// installed; with `without_window` it installs without a window.
#[test]
fn r3_h1_a_target_that_cannot_read_the_new_state_refuses_the_install() {
    for (protocol, reads) in [(store::PROTOCOL.to_string(), false), ("2".to_string(), true)] {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.install(&rec, &r.build_speaking("old", &[], PASS, &protocol, reads));
        let before = r.installed_text();
        let e = r.try_install(&rec, &r.build("new", &[], PASS)).unwrap_err();
        assert!(e.downcast_ref::<install::NoSupervisor>().is_some(), "{e:#}");
        let msg = format!("{e:#}");
        assert!(msg.contains(if reads { "speaks supervisor protocol" } else { "added_later" }), "{msg}");
        assert_eq!(r.installed_text(), before, "nothing was installed");
        assert!(store::load_window(&r.layout()).unwrap().is_none(), "no window");
        assert!(!r.layout().gen_dir(2).exists(), "the generation was removed");
        assert!(rec.launches.lock().unwrap().is_empty(), "no supervisor started");
        let args = install::Args { binary: r.build("new", &[], PASS), without_window: true, ..Default::default() };
        let rep = install::install(&r.layout(), &r.cfg(), &rec.deps(), &args).unwrap();
        assert!(rep.window.is_none() && r.installed_text().contains("build new"));
    }
}

/// Review r3 H1, older state: a journal or an open window written under an
/// earlier protocol (no `protocol` field) is never changed by this build;
/// the install is refused and names the binary that completes it.
#[test]
fn r3_h1_an_older_journal_or_window_is_left_to_the_binary_that_wrote_it() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    r.install(&rec, &r.build("bad", &[], FAIL));
    let l = r.layout();
    // An open window of the earlier protocol.
    let mut v: serde_json::Value = store::read_json(&l.window_path()).unwrap().unwrap();
    v.as_object_mut().unwrap().remove("protocol");
    store::write_json(&l.window_path(), &v).unwrap();
    let window_bytes = std::fs::read(l.window_path()).unwrap();
    let e = r.try_install(&rec, &r.build("fix", &[], PASS)).unwrap_err();
    assert!(format!("{e:#}").contains("protocol 2 or earlier") && format!("{e:#}").contains("supervisor/nucleus generations supervise"), "{e:#}");
    assert_eq!(std::fs::read(l.window_path()).unwrap(), window_bytes);
    assert!(r.installed_text().contains("build bad"));

    // An interrupted journal of the earlier protocol.
    let r = Root::new("1h");
    r.install(&rec, &r.build("good", &[], PASS));
    let l = r.layout();
    let sample = generations::protocol::samples(&r.root, &r.cfg()).into_iter().find(|s| s.0 == "txn-rollback-applying.json").unwrap().2;
    let mut old = sample;
    old.as_object_mut().unwrap().remove("protocol");
    store::write_json(&l.txn_path(), &old).unwrap();
    let journal = std::fs::read(l.txn_path()).unwrap();
    let e = r.try_install(&rec, &r.build("next", &[], PASS)).unwrap_err();
    assert!(format!("{e:#}").contains("protocol 2 or earlier"), "{e:#}");
    let e = {
        let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
        generations::txn::recover(&l, &rec.deps()).unwrap_err()
    };
    assert!(format!("{e:#}").contains("protocol 2 or earlier"), "{e:#}");
    assert_eq!(std::fs::read(l.txn_path()).unwrap(), journal, "the journal is unchanged");
    assert!(r.installed_text().contains("build good"));
}

// ── ADR-049 C1: the install stops and waits for writers ─────────────────

/// Run `f` on its own thread and fail when it takes longer than `secs`.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(Ok(v)) => v,
        Ok(Err(p)) => std::panic::resume_unwind(p),
        Err(_) => panic!("the test did not finish within {secs}s"),
    }
}

impl Root {
    /// A tasks.db with the columns the install reads: `(id, status,
    /// runner_pid)` rows.
    fn tasks_db(&self, rows: &[(&str, &str, i64)]) {
        let c = Connection::open(self.root.join("memory/tasks.db")).unwrap();
        c.execute_batch("CREATE TABLE IF NOT EXISTS tasks (id TEXT PRIMARY KEY, status TEXT NOT NULL, runner_pid INTEGER)").unwrap();
        for (id, status, pid) in rows {
            c.execute("INSERT INTO tasks VALUES (?1, ?2, ?3)", rusqlite::params![id, status, pid]).unwrap();
        }
    }
}

fn proc(pid: i64, command: &str) -> Proc {
    Proc { pid, command: command.into(), start: None }
}

fn pos(ev: &[String], prefix: &str) -> usize {
    ev.iter().position(|e| e.starts_with(prefix)).unwrap_or_else(|| panic!("no {prefix:?} in {ev:?}"))
}

/// The order of an install: the journal lists the writer jobs, they are
/// stopped, the install waits while another process of the installed binary
/// runs (an interval job's run), the task worker that tasks.db records is
/// not waited for, then the snapshot, the binary, and the jobs start again
/// once; no restart.
#[test]
fn c1_an_install_stops_the_writers_and_waits_before_the_snapshot_and_the_binary() {
    within(60, || {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.make_db("a.db", &[1]);
        r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
        r.tasks_db(&[("t-old", "running", 4242), ("t-done", "done", 4343)]);
        *rec.watch.lock().unwrap() = Some(r.layout().snapshot_dir(1, 2));
        *rec.procs.lock().unwrap() = vec![
            (proc(777, "/w/target/release/nucleus work tick"), 3),
            (proc(4242, "/w/target/release/nucleus tasks run t-old --workspace-root /w"), u32::MAX),
        ];
        let rep = r.install_recorded(&rec, &r.build("next", &[("memory/a.db", &[1, 2])], PASS)).unwrap();
        let ev = rec.events();
        let stop = pos(&ev, "stop p.discord,p.reminders-tick");
        // One read names the task workers before the stop; after it, the
        // wait reads until only the task worker runs, then the table is read
        // again before the snapshot and before the binary moves (fix round
        // H3).
        assert!(pos(&ev, "procs") < stop && pos(&ev, "guard i-2") < stop, "{ev:?}");
        let reads: Vec<&String> = ev[stop..].iter().filter(|e| e.starts_with("procs")).collect();
        assert_eq!(
            reads,
            ["procs n=2 watched=false", "procs n=2 watched=false", "procs n=1 watched=false", "procs n=1 watched=false", "procs n=1 watched=true"],
            "{ev:?}"
        );
        let verify = pos(&ev, "verify gate=true stopped=true");
        let start = pos(&ev, "start p.discord,p.reminders-tick");
        assert!(ev.iter().rposition(|e| e.starts_with("procs")).unwrap() < verify && verify < start, "{ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
        assert_eq!(*rec.restarts.lock().unwrap(), 0, "no restart after the start");
        assert_eq!(rep.snapshots, vec!["memory/a.db".to_string()]);
        assert!(r.layout().snapshot_dir(1, 2).join("memory/a.db").exists());
        assert_eq!(rep.stopped, vec!["p.discord".to_string(), "p.reminders-tick".to_string()]);
        assert_eq!(rep.started.as_ref().unwrap(), &rep.stopped);
        assert_eq!(rep.task_workers.len(), 1, "{:?}", rep.task_workers);
        assert!(rep.task_workers[0].contains("task t-old") && rep.task_workers[0].contains("pid 4242"), "{:?}", rep.task_workers);
        assert!(r.installed_text().contains("build next"));
        assert!(!r.layout().txn_path().exists() && rec.loaded().len() == 2);
    });
}

/// The wait's time limit: a process of the installed binary that does not
/// end (a pid tasks.db records but with another command, and a worker
/// command whose pid tasks.db does not record) keeps the install from
/// going on. At the limit the install starts the jobs again, changes
/// nothing, ends no process and names both.
#[test]
fn c1_the_wait_ends_at_its_time_limit_starts_the_jobs_and_changes_nothing() {
    within(60, || {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.add_setting("[install]\nwait_timeout = \"1s\"");
        r.make_db("a.db", &[1]);
        r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
        r.tasks_db(&[("t-1", "running", 501)]);
        *rec.procs.lock().unwrap() = vec![
            (proc(501, "/w/target/release/nucleus vault-check"), u32::MAX),
            (proc(502, "/w/target/release/nucleus tasks run t-1 --workspace-root /w"), u32::MAX),
        ];
        let started = Instant::now();
        let e = r.install_recorded(&rec, &r.build("next", &[("memory/a.db", &[1, 2])], PASS)).unwrap_err();
        let took = started.elapsed();
        assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(10), "{took:?}");
        assert!(e.downcast_ref::<install::StillRunning>().is_some(), "{e:#}");
        let msg = format!("{e:#}");
        assert!(msg.contains("pid 501") && msg.contains("pid 502") && msg.contains("[install] wait_timeout"), "{msg}");
        assert!(nucleus_core::restore_gate::gate_file(&r.root).is_none(), "the gate is open again");
        assert!(msg.contains("the stopped jobs run again"), "{msg}");
        assert!(r.installed_text().contains("build good"), "the binary did not move");
        assert_eq!(r.layout().generations().unwrap(), vec![1], "the candidate's generation is removed");
        assert!(!r.layout().snapshot_dir(1, 2).exists(), "no snapshot");
        assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1]);
        assert!(!r.layout().txn_path().exists());
        let ev = rec.events();
        assert!(pos(&ev, "stop ") < pos(&ev, "start p.discord,p.reminders-tick"), "{ev:?}");
        assert!(!ev.iter().any(|e| e.starts_with("verify")), "{ev:?}");
        assert_eq!(rec.loaded().len(), 2, "the jobs run again");
        assert_eq!(rec.procs.lock().unwrap().len(), 2, "no process was ended");
    });
}

/// A crash in each phase of the new journal: while preparing (right after
/// the stop, and after the snapshot), while applying (before the rename),
/// and while restarting (a start that fails). Each is completed or undone
/// by the next recovery, and the stopped jobs run again.
#[test]
fn c1_a_crash_in_each_install_phase_is_completed_and_the_jobs_run_again() {
    within(120, || {
        // Preparing, right after the jobs stopped: recovery undoes it.
        let r = Root::new("1h");
        let rec = Recording::default();
        r.make_db("a.db", &[1]);
        r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
        *rec.on_stop.lock().unwrap() = Some(Box::new(|| panic!("crash after the stop")));
        let b = r.build("next", &[("memory/a.db", &[1, 2])], PASS);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.install_recorded(&rec, &b))).is_err());
        assert_eq!(r.txn_phase().as_deref(), Some("preparing"));
        assert!(rec.loaded().is_empty(), "the crash left the jobs stopped");
        let v: serde_json::Value = store::read_json(&r.layout().txn_path()).unwrap().unwrap();
        assert_eq!(v["op"]["stopped"], serde_json::json!(["p.discord", "p.reminders-tick"]), "the journal lists them");
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::InstallAbandoned { generation: 2, .. }));
        assert_eq!(rec.loaded().len(), 2);
        assert!(r.installed_text().contains("build good") && r.layout().generations().unwrap() == vec![1]);
        assert!(!r.layout().txn_path().exists());

        // Preparing, after the snapshot: the window supervisor undoes it and
        // removes the snapshot.
        let r = Root::new("1h");
        let rec = Recording::default();
        r.make_db("a.db", &[1]);
        r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
        *rec.on_health.lock().unwrap() = Some(Box::new(|| panic!("crash after the snapshot")));
        let b = r.build("next", &[("memory/a.db", &[1, 2])], PASS);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.install_recorded(&rec, &b))).is_err());
        assert_eq!(r.txn_phase().as_deref(), Some("preparing"));
        assert!(r.layout().snapshot_dir(1, 2).exists());
        r.supervise(&rec);
        assert!(!r.layout().snapshot_dir(1, 2).exists() && r.layout().generations().unwrap() == vec![1]);
        assert_eq!(rec.loaded().len(), 2);
        assert!(!r.layout().txn_path().exists());

        // Migrating, before the rename: recovery completes the install and
        // starts the jobs.
        let r = Root::new("1h");
        let rec = Recording::default();
        r.install(&rec, &r.build("good", &[], PASS));
        rec.on_verify(|| panic!("crash before the rename"));
        let b = r.build("candidate", &[], PASS);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.install_recorded(&rec, &b))).is_err());
        assert_eq!(r.txn_phase().as_deref(), Some("migrating"));
        assert!(rec.loaded().is_empty());
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::InstallCompleted { generation: 2 }));
        assert!(r.installed_text().contains("build candidate") && r.window().is_open());
        assert_eq!(rec.loaded().len(), 2);
        assert!(!r.layout().txn_path().exists());

        // Restarting: a start that fails keeps the journal; the next
        // recovery starts the jobs and removes it.
        let r = Root::new("1h");
        let rec = Recording::default();
        r.install(&rec, &r.build("good", &[], PASS));
        *rec.fail_starts.lock().unwrap() = 1;
        let rep = r.install_recorded(&rec, &r.build("candidate", &[], PASS)).unwrap();
        assert!(rep.started.is_err());
        assert_eq!(r.txn_phase().as_deref(), Some("restarting"));
        assert!(r.installed_text().contains("build candidate"));
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::InstallCompleted { generation: 2 }));
        assert_eq!(rec.loaded().len(), 2);
        assert!(!r.layout().txn_path().exists());
    });
}

/// Condition of the protocol change: an install journal of protocol 3 (an
/// interrupted install of the earlier build) is left to the binary that
/// wrote it, as every older journal is (review r3 H1); this build neither
/// completes it nor guesses which jobs it stopped.
#[test]
fn c1_a_protocol_3_install_journal_is_left_to_the_binary_that_wrote_it() {
    within(60, || {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.install(&rec, &r.build("good", &[], PASS));
        let l = r.layout();
        let mut old = generations::protocol::samples(&r.root, &r.cfg()).into_iter().find(|s| s.0 == "txn-install.json").unwrap().2;
        old["protocol"] = serde_json::json!(3);
        let op = old["op"].as_object_mut().unwrap();
        op.remove("phase");
        op.remove("stopped");
        store::write_json(&l.txn_path(), &old).unwrap();
        let journal = std::fs::read(l.txn_path()).unwrap();
        let e = r.try_install(&rec, &r.build("next", &[], PASS)).unwrap_err();
        assert!(format!("{e:#}").contains("supervisor protocol 3") && format!("{e:#}").contains("supervisor/nucleus generations supervise"), "{e:#}");
        let e = {
            let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
            generations::txn::recover(&l, &rec.deps()).unwrap_err()
        };
        assert!(format!("{e:#}").contains("supervisor protocol 3"), "{e:#}");
        assert_eq!(std::fs::read(l.txn_path()).unwrap(), journal, "the journal is unchanged");
        assert!(r.installed_text().contains("build good"));
        assert!(!rec.events().iter().any(|e| e.starts_with("stop") || e.starts_with("start")), "no job was stopped or started");
    });
}

/// The pinned format history is not edited: the protocol 3 manifest stays
/// as it was written, next to the current one.
#[test]
fn c1_the_protocol_3_manifest_is_unchanged() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/protocol");
    let three = std::fs::read(dir.join("3.txt")).unwrap();
    use sha2::Digest;
    let hex: String = sha2::Sha256::digest(&three).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, "5f0355d732f0f16cedc5b086c6f5276d488bc0e07abc77f13894c84744c8c12b");
    assert!(dir.join(format!("{}.txt", store::PROTOCOL)).exists());
    assert_eq!(store::PROTOCOL, 4);
}

// ── ADR-049 C1 fix round ─────────────────────────────────────────────────

/// A service layer, process table and launcher kept in files, so an install
/// in a child process and its guard in another share them with the test:
/// `loaded.json` (the loaded writer jobs), `procs.json` (processes of the
/// installed binary that never end), `alerts.log`.
struct FileFake {
    dir: PathBuf,
}

impl FileFake {
    fn loaded(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("loaded.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    fn set_loaded(&self, v: &[String]) {
        let tmp = self.dir.join(format!("loaded.json.{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_string(v).unwrap()).unwrap();
        std::fs::rename(tmp, self.dir.join("loaded.json")).unwrap();
    }
    fn deps(&self) -> Deps<'_> {
        Deps { verifier: self, services: self, alerter: self, launcher: self, processes: self }
    }
}
impl Services for FileFake {
    fn restart(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        Ok(vec![])
    }
    fn writers(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        Ok(self.loaded())
    }
    fn stop_writers(&self, labels: &[String]) -> anyhow::Result<()> {
        let left: Vec<String> = self.loaded().into_iter().filter(|l| !labels.contains(l)).collect();
        self.set_loaded(&left);
        Ok(())
    }
    fn start_writers(&self, labels: &[String]) -> anyhow::Result<Vec<String>> {
        let mut now = self.loaded();
        for l in labels {
            if !now.contains(l) {
                now.push(l.clone());
            }
        }
        self.set_loaded(&now);
        Ok(labels.to_vec())
    }
    fn health(&self, _: &Path) -> anyhow::Result<Vec<ServiceState>> {
        Ok(vec![])
    }
    fn boot_id(&self) -> anyhow::Result<String> {
        Ok("boot-1".into())
    }
}
impl Processes for FileFake {
    fn of_binary(&self, _: &Path) -> anyhow::Result<Vec<Proc>> {
        let list: Vec<(i64, String)> =
            std::fs::read_to_string(self.dir.join("procs.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        Ok(list.into_iter().map(|(pid, command)| Proc { pid, command, start: None }).collect())
    }
}
impl Alerter for FileFake {
    fn alert(&self, key: &str, text: &str) {
        let _ = store::append_line(&self.dir.join("alerts.log"), &format!("{key} {text}"));
    }
}
impl Verifier for FileFake {
    fn verify(&self, _: &Path) -> anyhow::Result<()> {
        Ok(())
    }
}
impl Launcher for FileFake {
    fn start_supervisor(&self, _: &Path, _: &Layout) -> anyhow::Result<()> {
        Ok(())
    }
    /// The guard runs this test binary's `c1_guard_child` in its own
    /// session, as `DetachedLauncher` runs `generations guard`.
    fn start_guard(&self, l: &Layout, txn: &str, installer: &nucleus_core::restore_gate::GateProc) -> anyhow::Result<()> {
        use std::os::unix::process::CommandExt;
        let log = std::fs::File::create(self.dir.join("guard.out"))?;
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args(["--exact", "c1_guard_child", "--ignored", "--nocapture"])
            .env("C1_ROOT", &l.root)
            .env("C1_DIR", &l.dir)
            .env("C1_STATE", &self.dir)
            .env("C1_TXN", txn)
            .env("C1_PID", installer.pid.to_string())
            .env("C1_START", installer.start.map(|s| s.to_string()).unwrap_or_default())
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // SAFETY: setsid only.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn()?;
        Ok(())
    }
}

/// The install of a child process (`C1_ROOT`, `C1_STATE`, `C1_BIN`): run
/// only by the tests below, with signal handling as the command has it.
#[test]
#[ignore]
fn c1_install_child() {
    let Ok(root) = std::env::var("C1_ROOT") else { return };
    let root = PathBuf::from(root);
    let fake = FileFake { dir: PathBuf::from(std::env::var("C1_STATE").unwrap()) };
    let cfg = nucleus_core::config::load_generations(&root).unwrap();
    let l = Layout::new(&root, &cfg.dir_path(&root));
    let args = install::Args {
        binary: PathBuf::from(std::env::var("C1_BIN").unwrap()),
        wait: Some(Duration::from_secs(120)),
        handle_signals: true,
        ..Default::default()
    };
    match install::install(&l, &cfg, &fake.deps(), &args) {
        Ok(_) => std::process::exit(0),
        Err(e) => {
            eprintln!("install failed: {e:#}");
            std::process::exit(3);
        }
    }
}

/// The guard of a child install (started by `FileFake::start_guard`).
#[test]
#[ignore]
fn c1_guard_child() {
    let Ok(root) = std::env::var("C1_ROOT") else { return };
    let l = Layout::new(Path::new(&root), Path::new(&std::env::var("C1_DIR").unwrap()));
    let fake = FileFake { dir: PathBuf::from(std::env::var("C1_STATE").unwrap()) };
    let installer =
        nucleus_core::restore_gate::GateProc { pid: std::env::var("C1_PID").unwrap().parse().unwrap(), start: std::env::var("C1_START").unwrap().parse().ok() };
    let out = generations::guard::run(&l, &fake.deps(), &std::env::var("C1_TXN").unwrap(), &installer, Duration::from_millis(100)).unwrap();
    println!("guard: {out:?}");
}

/// A child install over generation 1, waiting for a process of the
/// installed binary that never ends; returns the child, the state folder
/// and the fake, once the jobs are stopped and the journal is preparing.
fn child_install_waiting(r: &Root) -> (std::process::Child, PathBuf, FileFake) {
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    let state = r.bins.parent().unwrap().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let fake = FileFake { dir: state.clone() };
    fake.set_loaded(&["p.discord".to_string(), "p.reminders-tick".to_string()]);
    std::fs::write(state.join("procs.json"), r#"[[999999, "/w/target/release/nucleus vault-check"]]"#).unwrap();
    let cand = r.build("candidate", &[], PASS);
    let err = std::fs::File::create(state.join("install.err")).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "c1_install_child", "--ignored", "--nocapture"])
        .env("C1_ROOT", &r.root)
        .env("C1_STATE", &state)
        .env("C1_BIN", &cand)
        .stdout(std::process::Stdio::null())
        .stderr(err)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(fake.loaded().is_empty() && r.txn_phase().as_deref() == Some("preparing")) {
        assert!(Instant::now() < deadline, "the child install did not stop the jobs");
        std::thread::sleep(Duration::from_millis(50));
    }
    (child, state, fake)
}

fn until(secs: u64, what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < deadline, "{what} within {secs}s");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Fix round H1 (b), the acceptance: kill -9 of the install during the
/// wait; its guard undoes the install and the jobs run again within 30
/// seconds with no command; the install gate is open again.
#[test]
fn c1_fix_after_kill_9_of_the_install_its_guard_starts_the_jobs_again() {
    within(120, || {
        let r = Root::new("1h");
        let (mut child, _state, fake) = child_install_waiting(&r);
        assert!(nucleus_core::restore_gate::gate_file(&r.root).is_some_and(|g| g.is_install()), "the install gate is closed");
        child.kill().unwrap();
        let _ = child.wait();
        until(30, "the jobs run again", || fake.loaded().len() == 2 && !r.layout().txn_path().exists());
        assert!(nucleus_core::restore_gate::gate_file(&r.root).is_none(), "the gate is open");
        assert_eq!(r.layout().generations().unwrap(), vec![1], "the candidate's generation is removed");
        assert!(r.installed_text().contains("build good"));
    });
}

/// Fix round H1 (a) and (c): Ctrl-C during the wait undoes the install in
/// the installer itself: the jobs start again, the gate opens, the journal
/// is removed, the error is named; the wait said what it waited for and how
/// to stop it.
#[test]
fn c1_fix_ctrl_c_during_the_wait_undoes_the_install() {
    within(120, || {
        let r = Root::new("1h");
        let (mut child, state, fake) = child_install_waiting(&r);
        let err = || std::fs::read_to_string(state.join("install.err")).unwrap_or_default();
        until(20, "the wait says what it waits for", || err().contains("Ctrl-C stops the install safely"));
        // SAFETY: a signal to the child this test started.
        unsafe {
            libc::kill(child.id() as i32, libc::SIGINT);
        }
        let status = child.wait().unwrap();
        let err = err();
        assert_eq!(status.code(), Some(3), "{err}");
        assert!(err.contains("interrupted by SIGINT"), "{err}");
        assert!(err.contains("Ctrl-C stops the install safely") && err.contains("pid 999999"), "the wait said what it waits for: {err}");
        assert_eq!(fake.loaded().len(), 2, "the jobs run again");
        assert!(!r.layout().txn_path().exists());
        assert!(nucleus_core::restore_gate::gate_file(&r.root).is_none());
        assert_eq!(r.layout().generations().unwrap(), vec![1]);
    });
}

/// Fix round H3: a process of the installed binary that starts after the
/// wait (here: found when the table is read again before the binary moves)
/// undoes the install; the gate was closed from before the stop until the
/// undo, and named the installer.
#[test]
fn c1_fix_a_process_that_starts_after_the_wait_undoes_the_install() {
    within(60, || {
        let r = Root::new("1h");
        let rec = std::sync::Arc::new(Recording::default());
        r.make_db("a.db", &[1]);
        r.install(&rec, &r.build("good", &[("memory/a.db", &[1])], PASS));
        let (root, rec2) = (r.root.clone(), rec.clone());
        *rec.on_health.lock().unwrap() = Some(Box::new(move || {
            let g = nucleus_core::restore_gate::gate_file(&root).expect("the gate is closed after the snapshot");
            assert!(g.is_install() && g.exempts_this_process(), "{g:?}");
            rec2.procs.lock().unwrap().push((proc(4711, "/w/target/release/nucleus reminders add"), u32::MAX));
        }));
        let e = r.install_recorded(&rec, &r.build("next", &[("memory/a.db", &[1, 2])], PASS)).unwrap_err();
        assert!(e.downcast_ref::<install::NewProcess>().is_some(), "{e:#}");
        assert!(format!("{e:#}").contains("pid 4711") && format!("{e:#}").contains("before the binary moves"), "{e:#}");
        assert!(r.installed_text().contains("build good"));
        assert_eq!(r.layout().generations().unwrap(), vec![1]);
        assert!(!r.layout().snapshot_dir(1, 2).exists(), "the snapshot is removed");
        assert!(nucleus_core::restore_gate::gate_file(&r.root).is_none());
        assert_eq!(rec.loaded().len(), 2);
    });
}

/// Fix round L7: the installer's own process never keeps the install
/// waiting (a mutation that drops the exclusion of its own pid fails here).
#[test]
fn c1_fix_the_installer_does_not_wait_for_itself() {
    within(60, || {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.add_setting("[install]\nwait_timeout = \"2s\"");
        r.install(&rec, &r.build("good", &[], PASS));
        let me = Proc { pid: std::process::id() as i64, command: "the installer".into(), start: None };
        *rec.procs.lock().unwrap() = vec![(me, u32::MAX)];
        r.install(&rec, &r.build("next", &[], PASS));
        assert!(r.installed_text().contains("build next"));
    });
}

/// Fix round L7: a recovery whose start of the stopped jobs fails reports
/// it, and the journal stays for the next one.
#[test]
fn c1_fix_a_recovery_that_cannot_start_the_jobs_says_so() {
    within(60, || {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.install(&rec, &r.build("good", &[], PASS));
        *rec.fail_starts.lock().unwrap() = 2;
        let rep = r.install_recorded(&rec, &r.build("candidate", &[], PASS)).unwrap();
        assert!(rep.started.is_err());
        let e = {
            let l = r.layout();
            let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
            generations::txn::recover(&l, &rec.deps()).unwrap_err()
        };
        assert!(format!("{e:#}").contains("could not all be started"), "{e:#}");
        assert_eq!(r.txn_phase().as_deref(), Some("restarting"));
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::InstallCompleted { generation: 2 }));
        assert_eq!(rec.loaded().len(), 2);
    });
}

/// The manifest lines of protocol 3 (`tests/protocol/3.txt`).
fn pinned_3() -> std::collections::BTreeSet<String> {
    let t = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/protocol/3.txt")).unwrap();
    t.lines().skip(1).map(str::to_string).collect()
}

/// Every manifest line of `file` read as the protocol-3 file `name` is in
/// the protocol-3 manifest.
fn assert_protocol_3(name: &str, file: &Path) {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let pinned = pinned_3();
    // The values of tag fields (`status=abandoned`) are lines of the
    // manifest only for the samples' values; their key is what is checked
    // here, and the variants are the same (the protocol test checks them).
    let extra: Vec<String> =
        generations::protocol::paths_of(name, &v).into_iter().filter(|p| !p.contains('=') && !pinned.contains(p)).collect();
    assert!(extra.is_empty(), "{} has keys protocol 3 does not read: {extra:?}", file.display());
}

/// A generation of supervisor protocol 3 (the build before this one), then
/// this build installed over it without a window (the target cannot read
/// protocol 4), with one migration of a.db, and `[install] wait_timeout`
/// set.
fn over_a_protocol_3_build(r: &Root, rec: &Recording) {
    r.add_setting("[install]\nwait_timeout = \"10m\"");
    r.make_db("a.db", &[1]);
    r.install(rec, &r.build_speaking("old", &[("memory/a.db", &[1])], PASS, "3", false));
    let args =
        install::Args { binary: r.build("new", &[("memory/a.db", &[1, 2])], PASS), without_window: true, ..Default::default() };
    *rec.root.lock().unwrap() = Some(r.root.clone());
    install::install(&r.layout(), &r.cfg(), &rec.deps(), &args).unwrap();
    r.db("a.db").execute("INSERT INTO schema_migrations VALUES (2, 'm', 'now')", []).unwrap();
}

fn rollback_to_1(r: &Root, rec: &Recording) -> anyhow::Result<generations::rollback::Report> {
    *rec.root.lock().unwrap() = Some(r.root.clone());
    let l = r.layout();
    let _lock = store::FileLock::acquire(&l.lock_path()).unwrap();
    let req = generations::rollback::Request { target: 1, chain: vec![2], reason: "test".into(), restore_allowed: true, window_id: None };
    generations::rollback::run(&l, &r.cfg(), &rec.deps(), &req)
}

/// Fix round H4: with `[install] wait_timeout` set, an install of this
/// build and a rollback to a protocol-3 build leave every file that build
/// reads in a form it accepts: `[generations]` and `settings.json` hold only
/// protocol-3 keys, and the window, state and records have the protocol-3
/// format and number.
#[test]
fn c1_fix_a_rollback_to_a_protocol_3_build_leaves_files_it_reads() {
    within(60, || {
        let r = Root::new("1h");
        let rec = Recording::default();
        over_a_protocol_3_build(&r, &rec);
        rollback_to_1(&r, &rec).unwrap();
        assert!(r.installed_text().contains("build old"));
        let l = r.layout();
        assert!(!l.txn_path().exists());
        // The keys of `[generations]` in nucleus.toml.
        let text = std::fs::read_to_string(r.root.join("nucleus.toml")).unwrap();
        let mut table = None;
        let mut keys = serde_json::Map::new();
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                table = Some(line.to_string());
            } else if table.as_deref() == Some("[generations]") {
                if let Some((k, _)) = line.split_once('=') {
                    keys.insert(k.trim().to_string(), serde_json::json!(1));
                }
            }
        }
        assert!(text.contains("[install]") && keys.contains_key("check_window"));
        assert_protocol_3_value("settings.json", &serde_json::Value::Object(keys));
        assert_protocol_3("settings.json", &l.settings_path());
        assert_protocol_3("window.json", &l.window_path());
        assert_protocol_3("state.json", &l.state_path());
        assert_protocol_3("generation.json", &l.gen_record(1));
        assert_protocol_3("generation.json", &l.gen_record(2));
        let w: serde_json::Value = store::read_json(&l.window_path()).unwrap().unwrap();
        assert_eq!(w["protocol"], 3, "the window carries the target's protocol");
    });
}

fn assert_protocol_3_value(name: &str, v: &serde_json::Value) {
    let pinned = pinned_3();
    let extra: Vec<String> = generations::protocol::paths_of(name, v).into_iter().filter(|p| !pinned.contains(p)).collect();
    assert!(extra.is_empty(), "keys protocol 3 does not read: {extra:?}");
}

/// Fix round H5: a rollback to a protocol-3 build writes its journal in
/// that protocol's number and format (its target completes it), and a crash
/// at each point is completed by the next recovery with no other step:
/// while preparing (after the stop), while applying (at the binary's
/// move), while restarting (a start that fails).
#[test]
fn c1_fix_a_crash_of_a_rollback_to_a_protocol_3_build_is_completed() {
    within(120, || {
        let journal_is_3 = |r: &Root, phase: &str| {
            let l = r.layout();
            let v: serde_json::Value = store::read_json(&l.txn_path()).unwrap().unwrap();
            assert_eq!(v["protocol"], 3, "{v}");
            assert_protocol_3(&format!("txn-rollback-{phase}.json"), &l.txn_path());
            assert_eq!(r.txn_phase().as_deref(), Some(phase));
        };
        // Preparing.
        let r = Root::new("1h");
        let rec = Recording::default();
        over_a_protocol_3_build(&r, &rec);
        *rec.on_stop.lock().unwrap() = Some(Box::new(|| panic!("crash after the stop")));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rollback_to_1(&r, &rec))).is_err());
        journal_is_3(&r, "preparing");
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::RollbackNotStarted { .. }));
        assert!(r.installed_text().contains("build new") && !r.gate_closed() && rec.loaded().len() == 2);

        // Applying, at the binary's move.
        let r = Root::new("1h");
        let rec = Recording::default();
        over_a_protocol_3_build(&r, &rec);
        rec.on_rollback_rename(|| panic!("crash at the binary's move"));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rollback_to_1(&r, &rec))).is_err());
        journal_is_3(&r, "applying");
        assert_eq!(store::sha256_file(&r.layout().supervisor_bin()).unwrap(), store::load_record(&r.layout(), 1).unwrap().sha256, "the target completes it");
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::RollbackCompleted(..)));
        assert!(r.installed_text().contains("build old") && !r.gate_closed() && rec.loaded().len() == 2);
        assert_eq!(generations::schema::ledger(&r.db("a.db")).unwrap(), vec![1]);

        // Restarting.
        let r = Root::new("1h");
        let rec = Recording::default();
        over_a_protocol_3_build(&r, &rec);
        *rec.fail_starts.lock().unwrap() = 1;
        let rep = rollback_to_1(&r, &rec).unwrap();
        assert!(rep.restarted.is_err());
        journal_is_3(&r, "restarting");
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::RollbackServicesStarted { .. }));
        assert!(!r.layout().txn_path().exists() && rec.loaded().len() == 2);
    });
}

/// Fix round H5: a rollback to a build that reads no journal at all (from
/// before ADR-043) keeps the completion with this build's binary
/// (`supervisor/nucleus` is generation 2's) until the journal is removed.
#[test]
fn c1_fix_a_rollback_to_a_build_without_a_supervisor_is_completed_by_this_build() {
    within(60, || {
        let r = Root::new("1h");
        let rec = Recording::default();
        r.make_db("a.db", &[1]);
        r.install(&rec, &r.build_speaking("ancient", &[("memory/a.db", &[1])], PASS, "", false));
        let args =
            install::Args { binary: r.build("new", &[("memory/a.db", &[1, 2])], PASS), without_window: true, ..Default::default() };
        *rec.root.lock().unwrap() = Some(r.root.clone());
        install::install(&r.layout(), &r.cfg(), &rec.deps(), &args).unwrap();
        rec.on_rollback_rename(|| panic!("crash at the binary's move"));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rollback_to_1(&r, &rec))).is_err());
        let l = r.layout();
        assert_eq!(store::sha256_file(&l.supervisor_bin()).unwrap(), store::load_record(&l, 2).unwrap().sha256);
        let v: serde_json::Value = store::read_json(&l.txn_path()).unwrap().unwrap();
        assert_eq!(v["protocol"], store::PROTOCOL);
        assert!(matches!(r.recover(&rec), generations::txn::Recovered::RollbackCompleted(..)));
        assert!(r.installed_text().contains("build ancient") && !r.gate_closed());
    });
}

/// Review M2: an instance that finds another window supervisor writes the
/// jobs beat only while that supervisor's own progress mark (written by its
/// loop, on the sleep-counting clock) is fresh. Healthy: the beat. Hung (it
/// holds the lock, its mark is old) or a holder that never wrote a mark: no
/// beat. Dead (the lock is free): this instance supervises itself and
/// writes its own mark. Before the fix every instance that found the lock
/// held returned Ok and the beat was written, whatever the holder did.
#[test]
fn m2_the_beat_during_a_window_needs_the_supervisors_progress() {
    let r = Root::new("1h");
    let rec = Recording::default();
    r.install(&rec, &r.build("good", &[], PASS));
    let l = r.layout();
    let root = r.root.clone();
    let loader = move || nucleus_core::config::load_generations(&root);
    let run = || {
        *rec.root.lock().unwrap() = Some(r.root.clone());
        supervisor::supervise(&l, &loader, &rec.deps()).unwrap()
    };
    let mark_at = |ago: Duration| {
        let boot_ms = swarm_proto::clock::boot_now().saturating_sub(ago).as_millis() as u64;
        let text = serde_json::json!({"boot_id": swarm_proto::clock::boot_id().unwrap(), "boot_ms": boot_ms, "pid": 1}).to_string();
        std::fs::write(l.supervisor_progress(), text).unwrap();
    };
    // A supervisor holds the lock (this test, through its own descriptor).
    let held = store::FileLock::try_acquire(&l.supervisor_lock()).unwrap().expect("the lock is free");
    // It never wrote a mark.
    let _ = std::fs::remove_file(l.supervisor_progress());
    let s = run();
    assert!(matches!(&s, supervisor::Supervised::OtherRuns(Err(why)) if why.contains("no progress mark")), "{s:?}");
    assert!(!s.beat());
    // Healthy: its loop wrote a mark a few seconds ago.
    mark_at(Duration::from_secs(3));
    let s = run();
    assert!(matches!(s, supervisor::Supervised::OtherRuns(Ok(_))), "{s:?}");
    assert!(s.beat(), "a progressing supervisor keeps the beat");
    // Hung: it holds the lock, its last mark is older than the bound.
    mark_at(supervisor::PROGRESS_FRESH + Duration::from_secs(5));
    let s = run();
    assert!(matches!(&s, supervisor::Supervised::OtherRuns(Err(why)) if why.contains("s old")), "{s:?}");
    assert!(!s.beat(), "a hung supervisor lets the beat go stale");
    // A mark of another boot counts as none.
    std::fs::write(l.supervisor_progress(), r#"{"boot_id":"another-boot","boot_ms":1,"pid":1}"#).unwrap();
    assert!(!run().beat());
    // Dead: the holder is gone (its lock released); its old mark stays.
    drop(held);
    mark_at(supervisor::PROGRESS_FRESH * 3);
    let s = run();
    assert_eq!(s, supervisor::Supervised::Ran, "this instance supervises itself");
    assert!(s.beat());
    assert!(supervisor::progress_age(&l).is_ok(), "its own loop wrote a fresh mark");
}

/// Review L8: the install reads the installed generations-supervisor job
/// (the committed unit and plist templates here) by the exact command
/// token; the job's comment block names the marker too and alone is not
/// the background form.
#[test]
fn l8_the_detached_job_is_read_from_its_command_not_its_comment() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for f in ["tools/systemd/nucleus-generations-supervisor.service.example", "tools/launchd/generations-supervisor.plist.example"] {
        let text = std::fs::read_to_string(repo.join(f)).unwrap();
        assert!(install::job_is_detached(&text), "{f}");
        let comment_only: String = text.lines().filter(|l| !l.contains(": supervisor-detached;")).collect::<Vec<_>>().join("\n");
        assert!(comment_only.contains("supervisor-detached"), "{f}: the comment names the marker");
        assert!(!install::job_is_detached(&comment_only), "{f}: a comment alone is not the background form");
    }
}
