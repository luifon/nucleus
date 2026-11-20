//! ADR-049 S4b, the primary's side end to end with the real binary: the
//! route's `serve` (S4's rule, the permit, the request record) starts
//! `nucleus swarm-forwarded`, which checks the job with the family's own
//! parser and runs `nucleus <family> …` under the stated caller, detected
//! from the real process tree. One command of every forwarded family; the
//! HTTP layer and the worker's side are covered in core
//! (`swarm::tests::s4b`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use nucleus_core::caller::{ForwardedCaller, StatedRole};
use nucleus_core::swarm::forward::{self, Command, Outcome, ProcessRunner, Request, Served};
use swarm_proto::clock::Clock;
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind, NodeKey};

/// The primary `homelab`: the example settings with `[swarm]` on, and a
/// stored answer naming it, sent now.
fn primary() -> tempfile::TempDir {
    let der = SigningKey::generate().unwrap();
    let k = SigningKey::from_pkcs8(&der).unwrap();
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let example = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../nucleus.toml.example")).unwrap();
    let toml = example
        .replacen("[swarm]\nenabled = false", "[swarm]\nenabled = true", 1)
        .replacen("decider_key = \"\"", &format!("decider_key = \"{}\"", k.public_key_b64()), 1)
        .replacen("key_file = \"~/.config/nucleus/swarm/report.key\"", &format!("key_file = \"{}\"", ws.join("report.key").display()), 1)
        .replacen("[nodes]\nenabled = false", "[nodes]\nenabled = false\nname = \"homelab\"", 1);
    assert!(toml.contains("name = \"homelab\"") && toml.contains("[swarm]\nenabled = true"));
    std::fs::write(ws.join("nucleus.toml"), toml).unwrap();
    std::fs::write(ws.join("agents.toml"), "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"launchd-daemon\"\nlaunchd_label = \"x\"\ntmux_session = \"nucleus-whatsapp\"\n").unwrap();
    let clock = swarm_proto::clock::SystemClock;
    let a = Answer {
        to: "homelab".into(),
        seq: 1,
        instance_kind: InstanceKind::Live,
        primary: Some("homelab".into()),
        term: 3,
        validity_ms: 600_000,
        list_version: "v".into(),
        nodes: vec![NodeKey { name: "homelab".into(), public_key: "k".into() }],
        as_of_wall: 0,
        note: None,
    };
    let stored = nucleus_core::swarm::role::StoredAnswer {
        format: nucleus_core::swarm::role::ANSWER_FORMAT,
        answer: wire::seal(&k, &a),
        sent_at_boot_ms: clock.now().as_millis() as u64,
        boot_id: clock.boot_id().unwrap(),
        sent_at_wall: clock.wall_ms(),
        received_at_wall: clock.wall_ms(),
        highest_term: 3,
        named_term: Some(3),
        named_since_boot_ms: None,
    };
    nucleus_core::swarm::role::store(&ws, &stored).unwrap();
    d
}

fn runner() -> ProcessRunner {
    ProcessRunner { exe: PathBuf::from(env!("CARGO_BIN_EXE_nucleus")) }
}

fn caller(role: StatedRole, in_session: bool) -> ForwardedCaller {
    ForwardedCaller { node: "mac".into(), role, in_session, inbound_hop: 0, agent: None }
}

fn terminal() -> ForwardedCaller {
    caller(StatedRole::Operator, false)
}

fn id(n: u8) -> String {
    format!("{n:02x}").repeat(16)
}

async fn run(ws: &Path, n: u8, command: Command, args: &[&str], stdin: Option<&str>, who: ForwardedCaller) -> (Outcome, bool) {
    let r = Request {
        id: id(n),
        command,
        args: args.iter().map(|s| s.to_string()).collect(),
        stdin: stdin.map(String::from),
        caller: who,
        term: 3,
    };
    match forward::serve(ws, "mac", r, &runner()).await {
        Served::Ok(a) => (a.outcome, a.repeated),
        other => panic!("{other:?}"),
    }
}

async fn count(db: &Path, sql: &str) -> i64 {
    let pool = nucleus_core::db::open_read_only(db).await.unwrap();
    let n = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
    pool.close().await;
    n
}

/// reminders (with a repeated id), events (data on standard input), and
/// the caller checks of tasks, work, intake, skills and agents running on
/// the primary against the stated kind.
#[tokio::test]
async fn every_forwarded_family_runs_on_the_primary_under_the_stated_caller() {
    tokio::time::timeout(Duration::from_secs(240), async {
        let d = primary();
        let ws = d.path().canonicalize().unwrap();
        // The daemon's environment, which the runner passes on (the only
        // test in this binary, so no other test reads it).
        std::env::set_var("NUCLEUS_USER_NAME", "Test Operator");
        std::env::set_var("NUCLEUS_TIER2_DIR", ws.join("memory"));
        std::env::set_var("WHATSAPP_ALLOWED_DM_JIDS", "5511999999999");
        // reminders: added once; the repeated id gets the stored outcome.
        let add = ["--at", "2030-01-01T10:00:00-03:00", "--body", "s4b check", "--channels", "whatsapp-dm"];
        let (o, repeated) = run(&ws, 1, Command::RemindersAdd, &add, None, terminal()).await;
        assert_eq!(o.code, 0, "{o:?}");
        assert!(!repeated);
        let (o2, repeated) = run(&ws, 1, Command::RemindersAdd, &add, None, terminal()).await;
        assert!(repeated && o2 == o, "the stored outcome");
        assert_eq!(count(&ws.join("memory/reminders.db"), "SELECT COUNT(*) FROM reminders WHERE body = 's4b check'").await, 1, "one reminder");
        // A condition set by a session is refused on the primary too.
        let cond = ["--at", "2030-01-01T10:00:00-03:00", "--body", "x", "--channels", "whatsapp-dm", "--condition", "true"];
        let (o, _) = run(&ws, 2, Command::RemindersAdd, &cond, None, caller(StatedRole::Operator, true)).await;
        assert_eq!(o.code, 2, "{o:?}");
        assert!(o.stderr.contains("refused on the primary: a condition or fallback command set by a session"), "{}", o.stderr);
        // events: the body travels on standard input.
        let (o, _) = run(&ws, 3, Command::EventsEmit, &["--source", "homelab", "--id", "e1", "--title", "disk", "--body", "-"], Some("disk at 91%"), terminal()).await;
        assert_eq!(o.code, 0, "{o:?}");
        assert_eq!(count(&ws.join("memory/work.db"), "SELECT COUNT(*) FROM events WHERE body = 'disk at 91%'").await, 1);
        // tasks: a worker task's statement is a worker task on the primary.
        let (o, _) = run(&ws, 4, Command::TasksStart, &["--title", "t", "--brief", "b", "--origin", "discord-home"], None, caller(StatedRole::Worker { task_id: Some("t1".into()) }, true)).await;
        assert_ne!(o.code, 0);
        assert!(o.stderr.contains("background task workers cannot use the tasks CLI"), "{}", o.stderr);
        // work: another Nucleus session may not use it.
        let (o, _) = run(&ws, 5, Command::WorkCancel, &["999"], None, caller(StatedRole::Session { kind: "agent".into() }, true)).await;
        assert_ne!(o.code, 0);
        assert!(o.stderr.contains("this Nucleus session (agent) cannot use the work CLI"), "{}", o.stderr);
        // intake: only the operator at his own terminal, not his session.
        let (o, _) = run(&ws, 6, Command::IntakeWords, &["--words", "x"], None, caller(StatedRole::Operator, true)).await;
        assert_ne!(o.code, 0);
        assert!(o.stderr.contains("only the operator at his own terminal may use nucleus intake"), "{}", o.stderr);
        // skills and agents: they run there and answer with their own errors.
        let (o, _) = run(&ws, 7, Command::SkillsReject, &["999999"], None, terminal()).await;
        assert_ne!(o.code, 0, "{o:?}");
        assert!(!o.stderr.contains("refused on the primary"), "it ran: {}", o.stderr);
        let (o, _) = run(&ws, 8, Command::AgentsKnowledgeReject, &["999999"], None, terminal()).await;
        assert_ne!(o.code, 0, "{o:?}");
        assert!(!o.stderr.contains("refused on the primary"), "it ran: {}", o.stderr);
        // A job whose words are not the command: the parser on the primary.
        let (o, _) = run(&ws, 9, Command::TasksCancel, &["--no-such-flag"], None, terminal()).await;
        assert_eq!(o.code, 2);
        assert!(o.stderr.contains("refused on the primary"), "{}", o.stderr);
    })
    .await
    .expect("time limit");
}
