//! ADR-049 S6 with the real binary: the role gate at the start of every
//! control job's command (ruling D-S6.1). On a worker workspace a control
//! command exits 0 with one log line and writes nothing; on the primary it
//! runs; an install's stop and start of every job (the fake service layer)
//! ends with every job started and nothing written on a worker; after the
//! test decider names the other node, the next run acts on the new primary
//! and not on the old (the fault proxy cuts the old primary off the
//! decider; short timings).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nucleus_core::swarm::report::{Http, Reporter, Round};
use nucleus_core::swarm::role::{self, Local, StoredAnswer};
use swarm_proto::clock::{Clock, SystemClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind};

fn key() -> (SigningKey, Vec<u8>) {
    let der = SigningKey::generate().unwrap();
    (SigningKey::from_pkcs8(&der).unwrap(), der)
}

/// A live workspace of node `name` with `[swarm]` on and short timings.
fn workspace(name: &str, kd: &SigningKey) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory/swarm/beats")).unwrap();
    let example = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../nucleus.toml.example")).unwrap();
    let toml = example
        .replacen("[swarm]\nenabled = false", "[swarm]\nenabled = true", 1)
        .replacen("decider_key = \"\"", &format!("decider_key = \"{}\"", kd.public_key_b64()), 1)
        .replacen("key_file = \"~/.config/nucleus/swarm/report.key\"", &format!("key_file = \"{}\"", ws.join("report.key").display()), 1)
        .replacen("report_every = \"5s\"", "report_every = \"2s\"", 1)
        .replacen("send_margin = \"5s\"", "send_margin = \"1s\"\ncontrol_tick_max = \"1s\"", 1)
        .replacen("request_timeout = \"3s\"", "request_timeout = \"1s\"", 1)
        .replacen("[nodes]\nenabled = false", &format!("[nodes]\nenabled = false\nname = \"{name}\""), 1);
    assert!(toml.contains(&format!("name = \"{name}\"")) && toml.contains("control_tick_max = \"1s\""), "the example's keys moved");
    // The interlock (config::SWARM_TAKEOVER_COMPLETE): [swarm] on only on a
    // test instance.
    // A complete test instance: its own prefix and test decider (.env),
    // and the vault inside the workspace.
    let toml = format!("{toml}\n[instance]\ntest = true\n")
        .replacen("vault_path = \"~/Documents/Obsidian\"", &format!("vault_path = \"{}\"", ws.join("vault").display()), 1);
    std::fs::create_dir_all(ws.join("vault")).unwrap();
    std::fs::write(ws.join(".env"), "NUCLEUS_LAUNCHD_PREFIX=dev.swarmit\nNUCLEUS_DECIDER_URL=http://127.0.0.1:9\n").unwrap();
    std::fs::write(ws.join("nucleus.toml"), toml).unwrap();
    std::fs::write(ws.join("agents.toml"), "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"launchd-daemon\"\nlaunchd_label = \"x\"\ntmux_session = \"nucleus-whatsapp\"\n").unwrap();
    d
}

/// Store an answer to `to` naming `primary`, sent now.
fn answer_now(ws: &Path, kd: &SigningKey, to: &str, primary: Option<&str>, term: u64) {
    let clock = SystemClock;
    let a = Answer {
        to: to.into(),
        seq: term,
        instance_kind: InstanceKind::Test,
        primary: primary.map(String::from),
        term,
        validity_ms: 120_000,
        list_version: "v".into(),
        nodes: vec![],
        as_of_wall: 0,
        note: None,
    };
    role::store(
        ws,
        &StoredAnswer {
            format: role::ANSWER_FORMAT,
            answer: wire::seal(kd, &a),
            sent_at_boot_ms: clock.now().as_millis() as u64,
            boot_id: clock.boot_id().unwrap(),
            sent_at_wall: clock.wall_ms(),
            received_at_wall: clock.wall_ms(),
            highest_term: term,
            named_since_boot_ms: None,
            named_term: (primary == Some(to)).then_some(term),
        },
    )
    .unwrap();
}

/// `nucleus <words>` in `ws`: exit status and standard error.
fn run(ws: &Path, words: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(words)
        .current_dir(ws)
        .env("NUCLEUS_WORKSPACE_ROOT", ws)
        .env("NUCLEUS_USER_NAME", "Test Operator")
        .env("NUCLEUS_TIER2_DIR", ws.join("memory"))
        .env("WHATSAPP_ALLOWED_DM_JIDS", "5511999999999")
        .output()
        .unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Every database file under `memory/` with its bytes (and its log's).
fn databases(ws: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut m = BTreeMap::new();
    for e in std::fs::read_dir(ws.join("memory")).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".db") || n.ends_with(".db-wal") || n.ends_with(".db-journal") {
            m.insert(n, std::fs::read(e.path()).unwrap());
        }
    }
    m
}

fn ran_tick(ws: &Path) -> bool {
    ws.join("memory/swarm/beats/reminders-tick").exists()
}

/// A shared database with a row, so "unchanged" is about real content.
fn seed(ws: &Path) {
    let path = ws.join("memory/reminders.db");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).unwrap().create_if_missing(true).connect().await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS seed (x INTEGER)").execute(&mut c).await.unwrap();
        sqlx::query("INSERT INTO seed VALUES (1)").execute(&mut c).await.unwrap();
        c.close().await.unwrap();
    });
}

/// On a worker a control command exits 0 at once with the one line and
/// writes nothing; on the primary it runs.
#[test]
fn a_control_command_on_a_worker_writes_nothing_and_runs_on_the_primary() {
    let (kd, _) = key();
    let w = workspace("node-w", &kd);
    let ws = w.path().canonicalize().unwrap();
    seed(&ws);
    answer_now(&ws, &kd, "node-w", Some("node-p"), 3);
    let before = databases(&ws);
    let (code, err) = run(&ws, &["reminders", "due"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("worker: not run (reminders due): the decider names node-p"), "{err}");
    assert_eq!(databases(&ws), before, "nothing written");
    assert!(!ran_tick(&ws));
    // The primary runs it.
    let p = workspace("node-p", &kd);
    let ps = p.path().canonicalize().unwrap();
    answer_now(&ps, &kd, "node-p", Some("node-p"), 3);
    let (code, err) = run(&ps, &["reminders", "due"]);
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("worker: not run"), "{err}");
    assert!(ran_tick(&ps), "the tick ran on the primary");
}

/// The fake service layer of C1's install: it stops every writer job and
/// starts them again; starting a job runs its command once (the control
/// jobs that start, run and end; the resident ones are package S7's).
struct Jobs {
    ws: PathBuf,
    commands: BTreeMap<String, Vec<String>>,
    loaded: Mutex<Vec<String>>,
    lines: Mutex<Vec<(String, i32, String)>>,
}

impl generations::deps::Services for Jobs {
    fn restart(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        Ok(vec![])
    }
    fn writers(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        Ok(self.loaded.lock().unwrap().clone())
    }
    fn stop_writers(&self, labels: &[String]) -> anyhow::Result<()> {
        self.loaded.lock().unwrap().retain(|l| !labels.contains(l));
        Ok(())
    }
    fn start_writers(&self, labels: &[String]) -> anyhow::Result<Vec<String>> {
        for l in labels {
            if let Some(words) = self.commands.get(l) {
                let w: Vec<&str> = words.iter().map(String::as_str).collect();
                let (code, err) = run(&self.ws, &w);
                self.lines.lock().unwrap().push((l.clone(), code, err));
            }
            self.loaded.lock().unwrap().push(l.clone());
        }
        Ok(labels.to_vec())
    }
    fn health(&self, _: &Path) -> anyhow::Result<Vec<generations::deps::ServiceState>> {
        Ok(vec![])
    }
}

/// C1's install order on a worker: every job is stopped and started again;
/// every started control job exits 0 with the line; no shared database is
/// written.
#[test]
fn an_install_on_a_worker_starts_every_job_and_writes_nothing() {
    use generations::deps::Services;
    let (kd, _) = key();
    let w = workspace("node-w", &kd);
    let ws = w.path().canonicalize().unwrap();
    seed(&ws);
    answer_now(&ws, &kd, "node-w", Some("node-p"), 3);
    let manifest = deploy::units::Manifest::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("..")).unwrap();
    let labels: Vec<String> = manifest.job.iter().map(|j| j.name.clone()).collect();
    let commands: BTreeMap<String, Vec<String>> = manifest
        .job
        .iter()
        .filter(|j| j.swarm.as_deref() == Some("control") && !j.keep_alive)
        .map(|j| (j.name.clone(), j.command.clone().unwrap()[1..].to_vec()))
        .collect();
    assert!(commands.len() >= 9, "{commands:?}");
    let jobs = Jobs { ws: ws.clone(), commands, loaded: Mutex::new(labels.clone()), lines: Mutex::new(vec![]) };
    let before = databases(&ws);
    let writers = jobs.writers(Path::new("/unused")).unwrap();
    jobs.stop_writers(&writers).unwrap();
    let started = jobs.start_writers(&writers).unwrap();
    assert_eq!(started, labels, "every job started");
    assert_eq!(*jobs.loaded.lock().unwrap(), labels);
    for (job, code, err) in jobs.lines.lock().unwrap().iter() {
        assert_eq!(*code, 0, "{job}: {err}");
        assert!(err.contains("worker: not run ("), "{job}: {err}");
    }
    assert_eq!(databases(&ws), before, "nothing written to a database");
}

// ── the switch through the test decider ────────────────────────────────────

#[derive(Clone, Default)]
struct Shifted(Arc<std::sync::atomic::AtomicU64>);

impl Clock for Shifted {
    fn now(&self) -> Duration {
        SystemClock.now() + Duration::from_millis(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
    fn boot_id(&self) -> Option<String> {
        SystemClock.boot_id()
    }
    fn wall_ms(&self) -> i64 {
        SystemClock.wall_ms()
    }
}

struct Node {
    ws: PathBuf,
    _dir: tempfile::TempDir,
    der: Vec<u8>,
    local: Local,
    http: Http,
    control: tempfile::TempDir,
    _proxy: swarm_fault_proxy::Proxy,
}

impl Node {
    fn round(&self, rt: &tokio::runtime::Runtime) -> Round {
        let clock = SystemClock;
        let key = SigningKey::from_pkcs8(&self.der).unwrap();
        let mut r = Reporter { ws: self.ws.clone(), local: self.local.clone(), key, clock: &clock, transport: &self.http };
        rt.block_on(r.round(true)).unwrap()
    }
}

/// After the test decider names the other node, the next run of the
/// control command acts on the new primary and not on the old.
#[test]
fn after_the_switch_the_command_acts_on_the_new_primary_only() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let started = std::time::Instant::now();
    let dir = tempfile::tempdir().unwrap();
    let (ka, da) = key();
    let (kb, db) = key();
    let (kd, kd_der) = key();
    let text = format!(
        "instance = \"test\"\nlisten = \"127.0.0.1:0\"\nstate_file = \"{}\"\nkey_file = \"{}\"\norder = [\"node-a\", \"node-b\"]\n\
         validity = \"8s\"\ngrace = \"1s\"\ntakeover_after = \"10s\"\n\
         [[node]]\nname = \"node-a\"\npublic_key = \"{}\"\n[[node]]\nname = \"node-b\"\npublic_key = \"{}\"\n",
        dir.path().join("state.json").display(),
        dir.path().join("k").display(),
        ka.public_key_b64(),
        kb.public_key_b64()
    );
    let cfg = nucleus_decider::config::Config::parse(&text).unwrap();
    nucleus_decider::state::init(&cfg.state_file, &cfg.list, 0, 0).unwrap();
    let clock = Shifted::default();
    let d = Arc::new(nucleus_decider::server::Decider::new(cfg, SigningKey::from_pkcs8(&kd_der).unwrap(), Arc::new(clock.clone())));
    clock.0.store((nucleus_decider::rule::MAX_VALIDITY + Duration::from_secs(3)).as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
    let decider: SocketAddr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, nucleus_decider::server::router(d)).await.unwrap() });
        addr
    });
    let node = |name: &str, der: Vec<u8>| {
        let dir = workspace(name, &kd);
        let ws = dir.path().canonicalize().unwrap();
        seed(&ws);
        nucleus_core::swarm::beat::record(&ws, nucleus_core::swarm::beat::Beat::Generations);
        let control = tempfile::tempdir().unwrap();
        let proxy = rt.block_on(swarm_fault_proxy::start("127.0.0.1:0".parse().unwrap(), decider, control.path(), &swarm_fault_proxy::Allowed::UnitTest)).unwrap();
        let http = Http::new(&format!("http://{}", proxy.addr), Duration::from_secs(1)).unwrap();
        let local = Local::load(&ws).unwrap();
        Node { ws, _dir: dir, der, local, http, control, _proxy: proxy }
    };
    let a = node("node-a", da);
    let b = node("node-b", db);
    assert_eq!(a.round(&rt), Round::Stored { primary: Some("node-a".into()), term: 1 });
    assert_eq!(b.round(&rt), Round::Stored { primary: Some("node-a".into()), term: 1 });
    let (code, err) = run(&a.ws, &["reminders", "due"]);
    assert_eq!(code, 0, "{err}");
    assert!(ran_tick(&a.ws), "node-a, the primary, runs it: {err}");
    let (code, err) = run(&b.ws, &["reminders", "due"]);
    assert!(code == 0 && err.contains("worker: not run"), "{err}");
    assert!(!ran_tick(&b.ws));
    // node-a loses the decider; node-b keeps reporting until it is named.
    swarm_fault_proxy::set_mode(a.control.path(), swarm_fault_proxy::Mode::Drop).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let a_before = databases(&a.ws);
    let mut named = false;
    while started.elapsed() < Duration::from_secs(60) {
        if let Round::Stored { primary, .. } = b.round(&rt) {
            if primary.as_deref() == Some("node-b") {
                named = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(named, "the decider named node-b");
    let (code, err) = run(&b.ws, &["reminders", "due"]);
    assert_eq!(code, 0, "{err}");
    assert!(ran_tick(&b.ws), "the new primary runs it: {err}");
    std::fs::remove_file(a.ws.join("memory/swarm/beats/reminders-tick")).unwrap();
    let (code, err) = run(&a.ws, &["reminders", "due"]);
    assert!(code == 0 && err.contains("worker: not run"), "the old primary does not: {err}");
    assert!(!ran_tick(&a.ws));
    assert_eq!(databases(&a.ws), a_before, "the old primary wrote nothing");
    assert!(started.elapsed() < Duration::from_secs(90), "time limit");
}
