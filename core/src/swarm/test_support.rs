//! Package S3's per-site tests: a workspace whose send gate decides as in
//! production (`gate::permit`, the machine's own sleep-counting clock), with
//! a stored answer written for this machine's clock now.

use std::path::Path;
use std::time::Duration;

use swarm_proto::clock::{Clock, SystemClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind, NodeKey};

use super::role::{self, StoredAnswer};

#[cfg(all(not(test), feature = "test-soft"))]
static FIXTURE_ROOTS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

#[cfg(all(not(test), feature = "test-soft"))]
pub(crate) fn is_fixture(ws: &Path) -> bool {
    ws.canonicalize().is_ok_and(|root| FIXTURE_ROOTS.lock().unwrap().contains(&root))
}

/// How the gate of a test workspace answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// `[swarm] enabled = false`: "not in a swarm: allowed".
    Off,
    /// The stored answer names this node with `remaining` validity.
    Primary { remaining: Duration },
    /// The stored answer names another node.
    NotPrimary,
    /// The stored answer (to this node) names `name` as primary.
    Names(&'static str),
}

pub const PRIMARY: Gate = Gate::Primary { remaining: Duration::from_secs(55) };

/// Write `[swarm]` (and `extra` settings) into `<ws>/nucleus.toml` and the
/// stored answer for `gate`. `extra` is appended as is (other tables of a
/// test's settings).
pub fn set_gate(ws: &Path, gate: Gate, extra: &str) {
    set_named_gate(ws, gate, "node-a", "", extra);
}

/// A control-permit fixture with the caller's node name and swarm settings.
pub fn set_named_gate(ws: &Path, gate: Gate, node: &str, swarm_extra: &str, extra: &str) {
    #[cfg(all(not(test), feature = "test-soft"))]
    FIXTURE_ROOTS.lock().unwrap().insert(ws.canonicalize().unwrap());
    let der = SigningKey::generate().unwrap();
    let k = SigningKey::from_pkcs8(&der).unwrap();
    let enabled = gate != Gate::Off;
    let toml = format!(
        "[swarm]\nenabled = {enabled}\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n{swarm_extra}\n[nodes]\nname = {node:?}\n[instance]\ntest = true\n{extra}",
        k.public_key_b64()
    );
    std::fs::write(ws.join("nucleus.toml"), toml).unwrap();
    store_answer_signed(ws, gate, &k, node);
}

/// Store only the answer for `gate` (node `node-a`, test kind), signed by a
/// new decider key; returns that key's public half for the caller's own
/// `[swarm] decider_key`.
pub fn store_answer(ws: &Path, gate: Gate) -> String {
    let der = SigningKey::generate().unwrap();
    let k = SigningKey::from_pkcs8(&der).unwrap();
    store_answer_signed(ws, gate, &k, "node-a");
    k.public_key_b64()
}

fn store_answer_signed(ws: &Path, gate: Gate, k: &SigningKey, node: &str) {
    let _ = std::fs::remove_file(ws.join(super::ANSWER_FILE));
    let (primary, validity) = match gate {
        Gate::Off => return,
        Gate::Primary { remaining } => (Some(node), remaining),
        Gate::NotPrimary => (Some("node-b"), Duration::from_secs(60)),
        Gate::Names(n) => (Some(n), Duration::from_secs(60)),
    };
    let c = SystemClock;
    let a = Answer {
        observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: node.into(),
        seq: 1,
        instance_kind: InstanceKind::Test,
        primary: primary.map(String::from),
        term: 1,
        validity_ms: validity.as_millis() as u64,
        list_version: "v".into(),
        nodes: vec![NodeKey { name: node.into(), public_key: "a".into() }, NodeKey { name: "node-b".into(), public_key: "b".into() }],
        as_of_wall: 0,
        note: None,
        broker_nonce: None,
    };
    let s = StoredAnswer {
        format: role::ANSWER_FORMAT,
        answer: wire::seal(k, &a),
        sent_at_boot_ms: c.now().as_millis() as u64,
        boot_id: c.boot_id().expect("this machine's boot identity"),
        sent_at_wall: c.wall_ms(),
        received_at_wall: c.wall_ms(),
        highest_term: 1,
        named_since_boot_ms: None,
        named_term: None,
    };
    role::store(ws, &s).unwrap();
}

/// A new workspace with `gate`.
pub fn ws(gate: Gate) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    set_gate(d.path(), gate, "");
    d
}

#[cfg(test)]
#[test]
fn the_helper_gives_the_permits_it_names() {
    use super::gate::{permit, Action, ActionKind};
    let act = |max| Action { kind: ActionKind::NtfyPublish, max: Duration::from_secs(max) };
    assert!(permit(ws(Gate::Off).path(), &act(20)).unwrap().deadline().is_none());
    assert!(permit(ws(PRIMARY).path(), &act(20)).unwrap().deadline().is_some());
    assert_eq!(permit(ws(Gate::NotPrimary).path(), &act(20)).unwrap_err().code(), "names-other");
    assert_eq!(permit(ws(Gate::Primary { remaining: Duration::from_secs(10) }).path(), &act(20)).unwrap_err().code(), "too-short");
}

/// A local HTTP server that answers every request with 200 and `body`,
/// counting the requests: (base URL, count).
pub fn http_counter_with(body: &'static str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = n.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut s = s;
            n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let _ = s.read(&mut buf);
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    (url, n)
}

/// [`http_counter_with`] answering `{"id":"x"}` (an ntfy publish's answer).
pub fn http_counter() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    http_counter_with("{\"id\":\"x\"}")
}

/// The refusal code of a `gate::Waits` error, or None.
pub fn waits_code(e: &anyhow::Error) -> Option<&'static str> {
    super::gate::waits(e).map(|w| w.refusal.code())
}

/// S3 fix round, S3-09: a session whose working folder is a clone without a
/// settings file, on an instance with `[swarm]` on and no permit, is refused
/// (the gate reads the instance, not the folder).
#[cfg(test)]
#[test]
fn a_clone_with_settings_is_gated_by_its_instance() {
    use super::gate::{permit, Action, ActionKind, INSTANCE_FOR_TESTS};
    let instance = ws(Gate::NotPrimary);
    let clone = tempfile::tempdir().unwrap();
    std::fs::write(clone.path().join("nucleus.toml"), "[swarm]\nenabled = false\n").unwrap();
    INSTANCE_FOR_TESTS.with(|c| *c.borrow_mut() = Some(instance.path().to_path_buf()));
    let act = Action { kind: ActionKind::SessionStart, max: Duration::from_secs(10) };
    let refused = permit(clone.path(), &act);
    INSTANCE_FOR_TESTS.with(|c| *c.borrow_mut() = None);
    assert_eq!(refused.unwrap_err().code(), "names-other", "the instance's answer decides");
}

/// Rule A: give a test workspace the record of a confirmed copy (as the
/// operator's genesis would), so its reports say "working". The node is
/// the one of the workspace's `[nodes] name`.
pub fn give_copy(ws: &Path) {
    let node = crate::swarm::role::Local::load(ws).map(|l| l.node).unwrap_or_default();
    let rec = serde_json::json!({"format": 1, "node": node, "kind": "genesis", "from": null, "term": null, "at_wall": 0, "dbs": [], "evidence": null});
    crate::swarm::role::write_private(&ws.join(crate::swarm::copy::COPY_FILE), rec.to_string().as_bytes()).unwrap();
}
