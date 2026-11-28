//! The first scenarios of package S14 that need only S1, S2 and S5: the
//! real decider and two nodes' reporters, each reporter reaching the
//! decider through its own fault proxy; and a clone transfer through a
//! proxy that cuts it. Each has a time limit and shortened timing: the
//! decider's validity is 4 s (grace 1 s, takeover after 6 s), a node's
//! send margin 1 s, its request time limit 1 s.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_core::swarm::gate::{self, Action, ActionKind, Refusal};
use nucleus_core::swarm::report::{Http, Reporter, Round};
use nucleus_core::swarm::role::{self, Local};
use swarm_fault_proxy::{set_mode, start, Allowed, Mode, Proxy};
use swarm_proto::clock::{Clock, SystemClock};
use swarm_proto::keys::SigningKey;

const VALIDITY: Duration = Duration::from_secs(4);

fn key() -> (SigningKey, Vec<u8>) {
    let der = SigningKey::generate().unwrap();
    (SigningKey::from_pkcs8(&der).unwrap(), der)
}

fn act() -> Action {
    Action { kind: ActionKind::StatusProbe, max: Duration::from_secs(1) }
}

/// The system clocks with the sleep-counting clock moved forward by an
/// offset set after the decider started: the decider holds every answer
/// for its bound after a start (review S1-02), and the scenarios need real
/// time to pass on it after that.
#[derive(Clone, Default)]
struct Shifted(Arc<std::sync::atomic::AtomicU64>);

impl swarm_proto::clock::Clock for Shifted {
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

/// The decider (test kind) on a loopback port, for `node-a` then `node-b`.
async fn decider(dir: &Path, ka: &SigningKey, kb: &SigningKey) -> (SocketAddr, SigningKey) {
    let (kd, kd_der) = key();
    let text = format!(
        "instance = \"test\"\nlisten = \"127.0.0.1:0\"\nstate_file = \"{}\"\nkey_file = \"{}\"\norder = [\"node-a\", \"node-b\"]\n\
         validity = \"4s\"\ngrace = \"1s\"\ntakeover_after = \"6s\"\n\
         [[node]]\nname = \"node-a\"\npublic_key = \"{}\"\n[[node]]\nname = \"node-b\"\npublic_key = \"{}\"\n",
        dir.join("state.json").display(),
        dir.join("k").display(),
        ka.public_key_b64(),
        kb.public_key_b64()
    );
    let cfg = nucleus_decider::config::Config::parse(&text).unwrap();
    nucleus_decider::state::init(&cfg.state_file, &cfg.list, 0, 0).unwrap();
    let clock = Shifted::default();
    let d = Arc::new(nucleus_decider::server::Decider::new(cfg, SigningKey::from_pkcs8(&kd_der).unwrap(), Arc::new(clock.clone())));
    clock.0.store((nucleus_decider::rule::MAX_VALIDITY + Duration::from_secs(3)).as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, nucleus_decider::server::router(d)).await.unwrap() });
    (addr, kd)
}

/// A node's workspace (a test instance) with the decider's key, and its
/// own jobs' evidence for the self-check.
fn node_ws(name: &str, kd: &SigningKey) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("nucleus.toml"),
        format!(
            "[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\nreport_every = \"2s\"\nsend_margin = \"1s\"\nrequest_timeout = \"1s\"\n\
             [nodes]\nname = \"{name}\"\n[instance]\ntest = true\n",
            kd.public_key_b64()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(d.path().join(nucleus_core::swarm::BEATS_DIR)).unwrap();
    nucleus_core::swarm::beat::record(d.path(), nucleus_core::swarm::beat::Beat::Generations);
    // Rule A: the node holds a confirmed copy, so its reports say working.
    nucleus_core::swarm::test_support::give_copy(d.path());
    d
}

struct Node {
    ws: tempfile::TempDir,
    local: Local,
    /// The node's report key (PKCS#8); the reporter takes a key by value.
    der: Vec<u8>,
    http: Http,
    control: tempfile::TempDir,
    _proxy: Proxy,
}

impl Node {
    async fn new(name: &str, der: Vec<u8>, kd: &SigningKey, decider: SocketAddr) -> Node {
        let ws = node_ws(name, kd);
        let control = tempfile::tempdir().unwrap();
        let proxy = start("127.0.0.1:0".parse().unwrap(), decider, control.path(), &Allowed::TestInstance(ws.path().to_path_buf())).await.unwrap();
        let http = Http::new(&format!("http://{}", proxy.addr), Duration::from_secs(1)).unwrap();
        let local = Local::load(ws.path()).unwrap();
        Node { ws, local, der, http, control, _proxy: proxy }
    }

    async fn round(&self) -> Round {
        let clock = SystemClock;
        let key = SigningKey::from_pkcs8(&self.der).unwrap();
        let mut r = Reporter { ws: self.ws.path().into(), local: self.local.clone(), key, clock: &clock, transport: &self.http };
        r.round(true).await.unwrap()
    }

    fn permit(&self) -> Result<gate::Permit, Refusal> {
        gate::permit(self.ws.path(), &act())
    }

    fn set(&self, m: Mode) {
        set_mode(self.control.path(), m).unwrap();
    }
}

async fn two_nodes() -> (tempfile::TempDir, Node, Node) {
    let dir = tempfile::tempdir().unwrap();
    let (ka, da) = key();
    let (kb, db) = key();
    let (addr, kd) = decider(dir.path(), &ka, &kb).await;
    let a = Node::new("node-a", da, &kd, addr).await;
    let b = Node::new("node-b", db, &kd, addr).await;
    (dir, a, b)
}

/// Let the proxies read a changed control file.
async fn settle() {
    tokio::time::sleep(swarm_fault_proxy::CONTROL_EVERY * 5).await;
}

/// The decider unreachable from one node: that node gets no permit once its
/// answer's validity ends; the other node keeps receiving answers and its
/// permit follows them (here it is named after the takeover time).
#[tokio::test(flavor = "multi_thread")]
async fn the_decider_unreachable_from_one_node() {
    tokio::time::timeout(Duration::from_secs(90), async {
        let (_dir, a, b) = two_nodes().await;
        assert_eq!(a.round().await, Round::Stored { primary: Some("node-a".into()), term: 1 });
        assert_eq!(b.round().await, Round::Stored { primary: Some("node-a".into()), term: 1 });
        assert!(a.permit().is_ok());
        let sent = Instant::now();
        a.set(Mode::Drop);
        settle().await;
        let mut b_named = false;
        while sent.elapsed() < VALIDITY * 3 {
            assert!(matches!(a.round().await, Round::Failed(_)), "node-a cannot reach the decider");
            match b.round().await {
                Round::Stored { primary, .. } => b_named = primary.as_deref() == Some("node-b"),
                Round::Failed(w) => panic!("node-b is not affected: {w}"),
                Round::Sleeping => panic!("node-b must be awake in this scenario"),
            }
            match b.permit() {
                Ok(_) => assert!(b_named, "node-b has a permit only when named"),
                Err(r) => assert!(!b_named, "named node-b must have a permit: {r:?}"),
            }
            if sent.elapsed() > VALIDITY + Duration::from_millis(100) {
                assert!(a.permit().is_err(), "node-a has no permit after its validity, at {:?}", sent.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(b_named, "node-b took over after the takeover time");
        assert!(matches!(a.permit(), Err(Refusal::Expired { .. })), "{:?}", a.permit());
        // The way back: node-a reaches the decider again and is told who
        // the primary is.
        a.set(Mode::Pass);
        settle().await;
        assert_eq!(a.round().await, Round::Stored { primary: Some("node-b".into()), term: 2 });
        assert!(matches!(a.permit(), Err(Refusal::NamesOther { .. })));
    })
    .await
    .expect("time limit");
}

/// The decider unreachable from every node: nobody has a permit once the
/// validity ends (the primary's permit runs out; the worker never had one).
#[tokio::test(flavor = "multi_thread")]
async fn the_decider_unreachable_from_all() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let (_dir, a, b) = two_nodes().await;
        assert!(matches!(a.round().await, Round::Stored { .. }));
        assert!(matches!(b.round().await, Round::Stored { .. }));
        let sent = Instant::now();
        a.set(Mode::Drop);
        b.set(Mode::OneWay(swarm_fault_proxy::Dir::Up));
        settle().await;
        assert!(a.permit().is_ok(), "the primary acts while its validity lasts: {:?}", a.permit());
        while sent.elapsed() < VALIDITY + Duration::from_secs(2) {
            assert!(matches!(a.round().await, Round::Failed(_)));
            assert!(matches!(b.round().await, Round::Failed(_)), "the reports reach the decider, the answers do not come back");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(a.permit().is_err(), "{:?}", a.permit());
        assert!(b.permit().is_err(), "{:?}", b.permit());
        assert_eq!(role::load(b.ws.path()).unwrap().unwrap().highest_term, 1, "no answer reached node-b");
    })
    .await
    .expect("time limit");
}

// ── a clone transfer cut by the proxy ───────────────────────────────────

async fn make_db(path: &Path, rows: i64) {
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT)").execute(&pool).await.unwrap();
    for i in 0..rows {
        sqlx::query("INSERT INTO t (v) VALUES (?1)").bind(format!("row {i} {}", "x".repeat(64))).execute(&pool).await.unwrap();
    }
    pool.close().await;
}

async fn rows(path: &Path) -> i64 {
    let pool = nucleus_core::db::open_read_only(path).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&pool).await.unwrap();
    pool.close().await;
    n
}

/// A replica side that receives the database over TCP through a fault
/// proxy. With the real tool (`NUCLEUS_TEST_SQLITE3_RSYNC`): the origin
/// side runs `sqlite3_rsync <origin> peer:<staging> --ssh <script>`, whose
/// transport script relays stdio to the proxy, and the replica side
/// `sqlite3_rsync --replica` serves the connection. Without it: the origin
/// file's bytes are streamed through the proxy into the staging file.
struct OverProxy {
    listener: Arc<tokio::net::TcpListener>,
    proxy: SocketAddr,
    origin: PathBuf,
    tool: Option<PathBuf>,
    script_dir: PathBuf,
}

#[async_trait::async_trait]
impl nucleus_core::swarm::receive::ReplicaSide for OverProxy {
    async fn run(&self, _db: &str, staging: &Path, limit: Duration) -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let staging = staging.to_path_buf();
        let work = async {
            match &self.tool {
                Some(tool) => {
                    let script = self.script_dir.join("transport.sh");
                    // Exit at replica EOF so the origin sees EOF on its
                    // input. Netcat can keep stdout open waiting for the
                    // origin's stdin, which the origin closes only on EOF.
                    std::fs::write(&script, format!(r#"#!/usr/bin/env python3
import os
import socket
import sys
import threading

with socket.create_connection(("127.0.0.1", {})) as stream:
    def send():
        try:
            while chunk := os.read(0, 65536):
                stream.sendall(chunk)
            stream.shutdown(socket.SHUT_WR)
        except OSError:
            pass

    threading.Thread(target=send, daemon=True).start()
    while chunk := stream.recv(65536):
        sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
"#, self.proxy.port()))?;
                    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
                    let mut origin = tokio::process::Command::new(tool)
                        .arg(&self.origin)
                        .arg(format!("peer:{}", staging.display()))
                        .arg("--ssh")
                        .arg(&script)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()?;
                    let (sock, _) = self.listener.accept().await?;
                    let mut replica = tokio::process::Command::new(tool)
                        .arg("--replica")
                        .arg("x")
                        .arg(&staging)
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()?;
                    let (stdin, stdout) = (replica.stdin.take().unwrap(), replica.stdout.take().unwrap());
                    let _ = nucleus_core::swarm::receive::pump(sock, stdout, stdin).await;
                    let ok = replica.wait().await?.success();
                    let _ = origin.kill().await;
                    anyhow::ensure!(ok, "the replica side failed");
                    Ok(())
                }
                None => {
                    // Origin: write the file into the proxy; replica: read
                    // the connection into the staging file, with the length
                    // first so a cut transfer is seen as incomplete.
                    let bytes = std::fs::read(&self.origin)?;
                    let proxy = self.proxy;
                    let send = tokio::spawn(async move {
                        let mut s = tokio::net::TcpStream::connect(proxy).await?;
                        s.write_all(&(bytes.len() as u64).to_be_bytes()).await?;
                        s.write_all(&bytes).await?;
                        s.shutdown().await
                    });
                    let (mut sock, _) = self.listener.accept().await?;
                    // As the real tool's replica side: whatever arrived is
                    // written and the side reports success, so only the
                    // receiver's content hash refuses a cut transfer
                    // (review L5).
                    let mut len = [0u8; 8];
                    let _ = sock.read_exact(&mut len).await;
                    let mut body = Vec::new();
                    let _ = sock.read_to_end(&mut body).await;
                    let _ = send.await;
                    std::fs::write(&staging, body)?;
                    Ok(())
                }
            }
        };
        tokio::time::timeout(limit, work).await.map_err(|_| anyhow::anyhow!("time limit"))?
    }
}

/// A clone transfer cut by the proxy at random byte offsets: each cut run
/// fails and leaves the replica byte for byte as it was (the older state);
/// a run in pass mode gives the origin's rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_clone_transfer_cut_at_random_points() {
    let tool = std::env::var_os("NUCLEUS_TEST_SQLITE3_RSYNC").map(PathBuf::from).filter(|p| p.exists());
    if tool.is_none() {
        eprintln!("NUCLEUS_TEST_SQLITE3_RSYNC is not set: the transfer is a byte stream, not sqlite3_rsync (see the S5 notes)");
    }
    tokio::time::timeout(Duration::from_secs(180), async {
        // A worker `node-w` whose stored answer names `node-p`.
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let (kd, _) = key();
        std::fs::write(
            ws.join("nucleus.toml"),
            format!("[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n[nodes]\nname = \"node-w\"\n[instance]\ntest = true\n", kd.public_key_b64()),
        )
        .unwrap();
        {
            let clock = SystemClock;
            let a = swarm_proto::wire::Answer {
                observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: "node-w".into(),
                seq: 1,
                instance_kind: swarm_proto::wire::InstanceKind::Test,
                primary: Some("node-p".into()),
                term: 3,
                validity_ms: 60_000,
                list_version: "v".into(),
                nodes: vec![],
                as_of_wall: 0,
                note: None,
                broker_nonce: None,
            };
            let s = role::StoredAnswer {
                format: role::ANSWER_FORMAT,
                answer: swarm_proto::wire::seal(&kd, &a),
                sent_at_boot_ms: clock.now().as_millis() as u64,
                boot_id: clock.boot_id().unwrap(),
                sent_at_wall: clock.wall_ms(),
                received_at_wall: clock.wall_ms(),
                highest_term: 3,
                named_term: None,
                named_since_boot_ms: None,
            };
            role::store(ws, &s).unwrap();
        }
        let local = Local::load(ws).unwrap();
        let replica = ws.join("memory/tasks.db");
        make_db(&replica, 10).await;
        // A worker's replicas are in rollback-journal mode (fix round of S4b, F4).
        assert!(nucleus_core::swarm::state::leave_wal(ws).is_empty());
        let origin = ws.join("origin.db");
        make_db(&origin, 5_000).await;
        let size = std::fs::metadata(&origin).unwrap().len();
        let before = std::fs::read(&replica).unwrap();
        let sha = nucleus_core::swarm::receive::content_sha256(&origin).unwrap();
        let inc = nucleus_core::swarm::receive::Incoming { db: "tasks.db", sender: "node-p", term: 3, sha256: &sha, limit: Duration::from_secs(20), into_compare: false };
        let none = nucleus_core::swarm::state::NoStop;
        // A fresh listener and proxy per attempt: nothing of a cut
        // attempt reaches the next.
        let tool2 = tool.clone();
        let (origin2, scripts) = (origin.clone(), ws.to_path_buf());
        let side_for = move |mode: Mode| {
            let (tool, origin, scripts) = (tool2.clone(), origin2.clone(), scripts.clone());
            async move {
                let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
                let control = tempfile::tempdir().unwrap();
                set_mode(control.path(), mode).unwrap();
                let proxy = start("127.0.0.1:0".parse().unwrap(), listener.local_addr().unwrap(), control.path(), &Allowed::UnitTest).await.unwrap();
                let side = OverProxy { listener, proxy: proxy.addr, origin, tool, script_dir: scripts };
                (side, proxy, control)
            }
        };
        // Random offsets within the transfer (the seed is printed).
        let mut x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1;
        eprintln!("cut seed {x}");
        let mut cuts = vec![0u64, 1, 64];
        for _ in 0..7 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            cuts.push(x % size);
        }
        for cut in cuts {
            let (side, _proxy, _control) = side_for(Mode::CutAfter(cut)).await;
            let t = Instant::now();
            let r = nucleus_core::swarm::receive::receive(ws, &local, &SystemClock, &inc, &side, &none).await;
            eprintln!("cut after {cut} bytes: {:?} in {:?}", r.as_ref().err().map(|e| format!("{e:#}")), t.elapsed());
            assert!(t.elapsed() < Duration::from_secs(10), "a cut transfer ends at once, not at the time limit");
            // A cut transfer is refused, also when the real tool's replica
            // side ends with status 0 (the content hash differs): the
            // replica stays the older state.
            assert!(r.is_err(), "a transfer cut after {cut} bytes was installed");
            assert_eq!(std::fs::read(&replica).unwrap(), before, "cut after {cut} bytes: the replica is the older state");
            assert!(nucleus_core::swarm::receive::staging_files(ws, "tasks.db").is_empty(), "no staging file left");
        }
        let (side, _proxy, _control) = side_for(Mode::Pass).await;
        nucleus_core::swarm::receive::receive(ws, &local, &SystemClock, &inc, &side, &none).await.unwrap();
        assert_eq!(rows(&replica).await, 5_000);
    })
    .await
    .expect("time limit");
}
