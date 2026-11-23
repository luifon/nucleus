//! ADR-049 S7 acceptance with two workspaces on this machine, the test
//! decider and the fault proxy (short timings): the primary switches A → B,
//! B → A and A → B. After each switch the new primary has completed its
//! promotion (journal, receiver stopped, a new authorization epoch, one
//! history row) and the old primary its demotion; the role the resident
//! processes read (the dashboard's banner and act refusal, the Discord bot's
//! connect decision, the vault-sync resolver) follows; the signer broker of
//! the new worker refuses a session request for a task its replica shows
//! running, from that task's own runner pid.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nucleus_core::node::sign::Signer;
use nucleus_core::node::signer::{self, BrokerPolicy, SignRequest, SqliteLedger};
use nucleus_core::swarm::report::{Http, Reporter, Round};
use nucleus_core::swarm::role::Local;
use nucleus_core::node::signer_role::{BrokerRole, RoleProof};
use nucleus_core::swarm::switch::{self, Kind, NodeRole, RoleWatch};
use swarm_proto::clock::{Clock, SystemClock};
use swarm_proto::keys::SigningKey;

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
        .replacen("[sandbox]\nenabled = false", "[sandbox]\nenabled = true", 1)
        .replacen("decider_key = \"\"", &format!("decider_key = \"{}\"", kd.public_key_b64()), 1)
        .replacen("key_file = \"~/.config/nucleus/swarm/report.key\"", &format!("key_file = \"{}\"", ws.join("report.key").display()), 1)
        .replacen("report_every = \"5s\"", "report_every = \"2s\"", 1)
        .replacen("send_margin = \"5s\"", "send_margin = \"1s\"\ncontrol_tick_max = \"1s\"", 1)
        .replacen("request_timeout = \"3s\"", "request_timeout = \"1s\"", 1)
        .replacen("[nodes]\nenabled = false", &format!("[nodes]\nenabled = false\nname = \"{name}\"\nsigner_socket = \"{}\"", ws.join("signer.sock").display()), 1);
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
    // Rule A: the node holds a confirmed copy, so its reports say working.
    nucleus_core::swarm::test_support::give_copy(&ws);
    d
}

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
    name: &'static str,
    ws: PathBuf,
    _dir: tempfile::TempDir,
    der: Vec<u8>,
    local: Local,
    http: Http,
    control: tempfile::TempDir,
    _proxy: swarm_fault_proxy::Proxy,
    /// F-B: this node's signer broker's own role check (its reporter sends
    /// it each report's notice over the socket `[nodes] signer_socket`).
    broker: Arc<BrokerRole>,
}

impl Node {
    fn round(&self, rt: &tokio::runtime::Runtime) -> Round {
        let clock = SystemClock;
        let key = SigningKey::from_pkcs8(&self.der).unwrap();
        let mut r = Reporter { ws: self.ws.clone(), local: self.local.clone(), key, clock: &clock, transport: &self.http };
        rt.block_on(r.round(true)).unwrap()
    }

    /// Report until the stored answer names `primary`.
    fn until_named(&self, rt: &tokio::runtime::Runtime, primary: &str, limit: Duration) -> u64 {
        let started = std::time::Instant::now();
        while started.elapsed() < limit {
            if let Round::Stored { primary: Some(p), term } = self.round(rt) {
                if p == primary {
                    return term;
                }
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        panic!("{}: the decider did not name {primary} within {limit:?}", self.name);
    }

    fn switch(&self, rt: &tokio::runtime::Runtime) -> switch::Journal {
        rt.block_on(switch::run(&self.ws, &self.local, &switch::Live)).unwrap().expect("a sequence ran")
    }

    fn epoch(&self) -> u64 {
        nucleus_core::authz_epoch::current(&self.ws).unwrap()
    }
}

/// A replica of tasks.db with one running task (runner pid 4242), as the
/// signer broker's ledger reads it.
fn tasks_replica(ws: &Path) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", ws.join("memory/tasks-replica.db").display()))
            .unwrap()
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("CREATE TABLE tasks (id TEXT PRIMARY KEY, status TEXT, runner_pid INTEGER, host TEXT, session_id TEXT, origin TEXT, kind TEXT, finished_at TEXT)")
            .execute(&mut c)
            .await
            .unwrap();
        sqlx::query("INSERT INTO tasks VALUES ('0123456789abcdef0123456789abcdef', 'running', 4242, 'peer', '11111111-2222-3333-4444-555555555555', 'operator', 'worker', NULL)")
            .execute(&mut c)
            .await
            .unwrap();
        c.close().await.unwrap();
    });
}

#[test]
fn the_primary_switches_three_times_and_each_node_follows() {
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
    let node = |name: &'static str, der: Vec<u8>| {
        let dir = workspace(name, &kd);
        let ws = dir.path().canonicalize().unwrap();
        nucleus_core::swarm::beat::record(&ws, nucleus_core::swarm::beat::Beat::Generations);
        tasks_replica(&ws);
        let control = tempfile::tempdir().unwrap();
        let proxy = rt.block_on(swarm_fault_proxy::start("127.0.0.1:0".parse().unwrap(), decider, control.path(), &swarm_fault_proxy::Allowed::UnitTest)).unwrap();
        let http = Http::new(&format!("http://{}", proxy.addr), Duration::from_secs(1)).unwrap();
        let local = Local::load(&ws).unwrap();
        // The node's signer broker, with its own copy of the settings (here
        // the same file) and its own state; it reads no workspace file for
        // the role.
        let broker = Arc::new(BrokerRole::with(local.clone(), ws.join("broker-role-state.json"), Arc::new(SystemClock)).unwrap());
        let served = Arc::new(BrokerPolicy {
            client_uid: signer::current_uid(),
            caller: "x".into(),
            peers: vec!["peer".into()],
            ledger: Arc::new(SqliteLedger { path: ws.join("memory/tasks-replica.db") }),
            test_instance: true,
            clone_collect_window: signer::CLONE_COLLECT_WINDOW_MIN,
            role: Some(broker.clone()),
        });
        let sock = ws.join("signer.sock");
        let key = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        rt.block_on(async { tokio::spawn(signer::serve(signer::bind(&sock).unwrap(), key, served)) });
        Node { name, ws, _dir: dir, der, local, http, control, _proxy: proxy, broker }
    };
    let a = node("node-a", da);
    let b = node("node-b", db);
    let term = a.until_named(&rt, "node-a", Duration::from_secs(20));
    b.until_named(&rt, "node-a", Duration::from_secs(20));
    let j = a.switch(&rt);
    assert_eq!((j.kind, j.term), (Kind::Promote, term));
    assert!(rt.block_on(switch::run(&b.ws, &b.local, &switch::Live)).unwrap().is_none(), "a first worker answer starts nothing");

    let key = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
    let submit = |n: &Node, peer: &str| SignRequest {
        target: peer.into(),
        caller: "x".into(),
        method: "POST".into(),
        path: "/v1/sessions/11111111-2222-3333-4444-555555555555/submit".into(),
        body: "{}".into(),
        task_id: Some("0123456789abcdef0123456789abcdef".into()),
        test_instance: true,
        // F-B: the proof the client attaches from its workspace.
        role_proof: RoleProof::of_workspace(&n.ws),
    };
    let policy = |n: &Node| BrokerPolicy {
        client_uid: 501,
        caller: "x".into(),
        peers: vec!["peer".into()],
        ledger: Arc::new(SqliteLedger { path: n.ws.join("memory/tasks-replica.db") }),
        test_instance: true,
        clone_collect_window: signer::CLONE_COLLECT_WINDOW_MIN,
        role: Some(n.broker.clone()),
    };

    let (mut old, mut new) = (&a, &b);
    let mut epochs = std::collections::HashMap::from([("node-a", a.epoch()), ("node-b", b.epoch())]);
    for round in 1..=3 {
        // The primary loses the decider; the other is named after the
        // takeover time.
        swarm_fault_proxy::set_mode(old.control.path(), swarm_fault_proxy::Mode::Drop).unwrap();
        let term = new.until_named(&rt, new.name, Duration::from_secs(40));
        let j = new.switch(&rt);
        assert_eq!((j.kind, j.term, j.finished), (Kind::Promote, term, true), "switch {round}: {}", new.name);
        assert!(switch::receiver_stopped(&new.ws));
        assert_eq!(new.epoch(), epochs[new.name] + 1, "switch {round}: one new epoch at the promotion (D-S7.4)");
        epochs.insert(new.name, new.epoch());
        assert!(matches!(switch::role_now(&new.ws), NodeRole::Primary { .. }), "switch {round}");
        // The old primary reaches the decider again and is told.
        swarm_fault_proxy::set_mode(old.control.path(), swarm_fault_proxy::Mode::Pass).unwrap();
        old.until_named(&rt, new.name, Duration::from_secs(20));
        let j = old.switch(&rt);
        assert_eq!((j.kind, j.finished), (Kind::Demote, true), "switch {round}: {}", old.name);
        assert!(!switch::receiver_stopped(&old.ws));
        assert_eq!(switch::role_now(&old.ws), NodeRole::Worker { primary: Some(new.name.into()) }, "switch {round}");
        // The resident processes of the old primary: the dashboard's banner
        // and act refusal and the Discord bot's connect decision read this
        // role; the signer refuses a session request for a task the replica
        // shows running, from its runner pid; the new primary's signs it.
        assert!(!RoleWatch::new(&old.ws).role().acts());
        let e = rt.block_on(policy(old).handle(&key, 501, Some(4242), &submit(old, "peer"))).unwrap_err();
        assert!(format!("{e:#}").contains("not the primary now"), "switch {round}: {e:#}");
        assert!(rt.block_on(policy(new).handle(&key, 501, Some(4242), &submit(new, "peer"))).is_ok(), "switch {round}");
        std::mem::swap(&mut old, &mut new);
        assert!(started.elapsed() < Duration::from_secs(240), "time limit");
    }
    // One history row per sequence on each node.
    for n in [&a, &b] {
        let rows: i64 = rt.block_on(async {
            let pool = nucleus_core::swarm::store::open(&n.ws).await.unwrap();
            sqlx::query_scalar("SELECT COUNT(*) FROM switch_history").fetch_one(&pool).await.unwrap()
        });
        assert!(rows >= 2, "{}: {rows}", n.name);
    }
}
