//! ADR-049 S4b, the primary's side end to end with the real binary: the
//! route's `serve` (S4's rule, the permit, the request record) starts
//! `nucleus swarm-forwarded`, which checks the job with the family's own
//! parser and runs `nucleus <family> …` under the stated caller, detected
//! from the real process tree. One command of every forwarded family; the
//! HTTP layer and the worker's side are covered in core
//! (`swarm::tests::s4b`).

mod common;

use std::path::Path;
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
        .replacen("# clones_dir =", &format!("clones_dir = \"{}\"\n# clones_dir =", ws.join("clones").display()), 1)
        .replacen("[swarm]\nenabled = false", "[swarm]\nenabled = true", 1)
        .replacen("decider_key = \"\"", &format!("decider_key = \"{}\"", k.public_key_b64()), 1)
        .replacen("key_file = \"~/.config/nucleus/swarm/report.key\"", &format!("key_file = \"{}\"", ws.join("report.key").display()), 1)
        .replacen("[nodes]\nenabled = false", "[nodes]\nenabled = false\nname = \"homelab\"", 1);
    assert!(toml.contains("name = \"homelab\"") && toml.contains("[swarm]\nenabled = true"));
    std::fs::write(ws.join("nucleus.toml"), common::test_instance(&ws, &toml)).unwrap();
    std::fs::write(ws.join("agents.toml"), "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"launchd-daemon\"\nlaunchd_label = \"x\"\ntmux_session = \"nucleus-whatsapp\"\n").unwrap();
    let clock = swarm_proto::clock::SystemClock;
    let a = Answer {
        observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: "homelab".into(),
        seq: 1,
        instance_kind: InstanceKind::Test,
        primary: Some("homelab".into()),
        term: 3,
        // The decider's default validity (review F3: every forwarded family
        // runs with the default settings).
        validity_ms: 60_000,
        list_version: "v".into(),
        nodes: vec![NodeKey { name: "homelab".into(), public_key: "k".into() }],
        as_of_wall: 0,
        note: None,
        broker_nonce: None,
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

fn runner(ws: &Path) -> std::sync::Arc<dyn forward::Runner> {
    std::sync::Arc::new(ProcessRunner { exe: common::installed_program(ws) })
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
    // Model a current decider report for each call. The command still needs
    // its real validity budget, even on a host that spans several reports
    // during the full sequence of subprocess checks.
    let clock = swarm_proto::clock::SystemClock;
    let mut answer = nucleus_core::swarm::role::load(ws).unwrap().unwrap();
    answer.sent_at_boot_ms = clock.now().as_millis() as u64;
    answer.sent_at_wall = clock.wall_ms();
    answer.received_at_wall = answer.sent_at_wall;
    nucleus_core::swarm::role::store(ws, &answer).unwrap();

    let r = Request {
        id: id(n),
        command,
        args: args.iter().map(|s| s.to_string()).collect(),
        stdin: stdin.map(String::from),
        caller: who,
        term: 3,
    };
    #[cfg(debug_assertions)]
    let previous = nucleus_core::swarm::gate::INSTANCE_FOR_TESTS.with(|slot| slot.replace(Some(ws.to_path_buf())));
    let served = forward::serve(ws, "mac", r, runner(ws)).await;
    #[cfg(debug_assertions)]
    nucleus_core::swarm::gate::INSTANCE_FOR_TESTS.with(|slot| slot.replace(previous));
    match served {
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
        #[cfg(debug_assertions)]
        nucleus_core::swarm::gate::INSTANCE_FOR_TESTS.with(|slot| slot.replace(Some(ws.clone())));
        // The daemon's environment, which the runner passes on (the only
        // test in this binary, so no other test reads it).
        std::env::set_var("NUCLEUS_USER_NAME", "Test Operator");
        std::env::set_var("NUCLEUS_TIER2_DIR", ws.join("memory/tier2"));
        std::env::set_var("NUCLEUS_LAUNCHD_PREFIX", common::PREFIX);
        std::env::set_var("WHATSAPP_ALLOWED_DM_JIDS", "5511999999999");
        // reminders: added once; the repeated id gets the stored outcome.
        let add = ["--at", "2030-01-01T10:00:00-03:00", "--body", "s4b check", "--channels", "whatsapp-dm"];
        let (o, repeated) = run(&ws, 1, Command::RemindersAdd, &add, None, terminal()).await;
        assert_eq!(o.code, 0, "{o:?}");
        assert!(!repeated);
        let (o2, repeated) = run(&ws, 1, Command::RemindersAdd, &add, None, terminal()).await;
        assert!(repeated && o2 == o, "the stored outcome");
        assert_eq!(count(&ws.join("memory/reminders.db"), "SELECT COUNT(*) FROM reminders WHERE body = 's4b check'").await, 1, "one reminder");
        // The request id is beside the reminder, with the outcome (review F1).
        let q = format!("SELECT COUNT(*) FROM {} WHERE id = '{}' AND command = 'reminders-add' AND outcome IS NOT NULL", forward::REQUEST_TABLE, id(1));
        assert_eq!(count(&ws.join("memory/reminders.db"), &q).await, 1);
        // Another primary that received this file by the clone answers the
        // resend from the row and adds nothing.
        let d2 = primary();
        let ws2 = d2.path().canonicalize().unwrap();
        {
            // A clone carries a consistent state: fold the log first.
            use sqlx::{ConnectOptions, Connection};
            use std::str::FromStr;
            let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", ws.join("memory/reminders.db").display())).unwrap().connect().await.unwrap();
            sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut c).await.unwrap();
            c.close().await.unwrap();
        }
        std::fs::copy(ws.join("memory/reminders.db"), ws2.join("memory/reminders.db")).unwrap();
        let (o3, repeated) = run(&ws2, 1, Command::RemindersAdd, &add, None, terminal()).await;
        assert!(repeated && o3 == o, "the outcome from the cloned row");
        assert_eq!(count(&ws2.join("memory/reminders.db"), "SELECT COUNT(*) FROM reminders WHERE body = 's4b check'").await, 1, "still one reminder");
        // A condition set by a session is refused on the primary too.
        let cond = ["--at", "2030-01-01T10:00:00-03:00", "--body", "x", "--channels", "whatsapp-dm", "--condition", "true"];
        let (o, _) = run(&ws, 2, Command::RemindersAdd, &cond, None, caller(StatedRole::Operator, true)).await;
        assert_eq!(o.code, 2, "{o:?}");
        assert!(o.stderr.contains("refused on the primary: a condition or fallback command set by a session"), "{}", o.stderr);
        // events: the body travels on standard input.
        let (o, _) = run(&ws, 3, Command::EventsEmit, &["--source", "homelab", "--id", "e1", "--title", "disk", "--body", "-"], Some("disk at 91%"), terminal()).await;
        assert_eq!(o.code, 0, "{o:?}");
        assert_eq!(count(&ws.join("memory/work.db"), "SELECT COUNT(*) FROM events WHERE body = 'disk at 91%'").await, 1);
        // Exercise the production forwarded child with keyless attention
        // JSON. A retry of the request must preserve its single result.
        let (o, _) = run(&ws, 14, Command::AttentionCategoryAdd, &["General"], None, terminal()).await;
        assert_eq!(o.code, 0, "{o:?}");
        let filing = r#"{"category":"General","title":"Forwarded action","source":"fixture","description":"Original details","due_at":"2029-01-01"}"#;
        let (o, repeated) = run(&ws, 15, Command::AttentionAdd, &[], Some(filing), caller(StatedRole::Detached, false)).await;
        assert_eq!(o.code, 0, "{o:?}");
        assert!(!repeated);
        let item: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
        assert_eq!(item["title"], "Forwarded action");
        let (retry, repeated) = run(&ws, 15, Command::AttentionAdd, &[], Some(filing), caller(StatedRole::Detached, false)).await;
        assert!(repeated && retry == o);
        let ledger = ws.join("memory/attention.db");
        assert_eq!(count(&ledger, "SELECT COUNT(*) FROM attention_items WHERE title='Forwarded action'").await, 1);
        assert_eq!(count(&ledger, "SELECT COUNT(*) FROM attention_events").await, 1);

        // A detached dashboard uses these same arguments and sends the
        // raw JSON patch so explicit nulls survive the forwarded command.
        let edit = serde_json::json!({
            "expected_updated_at": item["updated_at"],
            "title": "Renamed forwarded action",
            "description": null,
            "source_url": "https://example.invalid/forwarded",
            "planned_at": "2030-1-2",
            "due_at": null,
            "status": "completed",
        })
        .to_string();
        let item_id = item["id"].as_str().unwrap();
        let args = ["--from-dashboard", "--", item_id];
        let (o, _) = run(&ws, 16, Command::AttentionEdit, &args, Some(&edit), caller(StatedRole::Detached, false)).await;
        assert_eq!(o.code, 0, "{o:?}");
        let edited: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
        assert_eq!(edited["planned_at"], "2030-01-02");
        assert_eq!(edited["status"], "completed");
        assert!(edited["due_at"].is_null());
        assert_eq!(edited["title"], "Renamed forwarded action");
        assert!(edited["description"].is_null());
        assert_eq!(edited["source_url"], "https://example.invalid/forwarded");
        let db = nucleus_core::attention::open(&ws).await.unwrap();
        let history = nucleus_core::attention::history(&db, item_id).await.unwrap();
        let event = &history.events[1];
        assert_eq!(event.occurred_at, edited["updated_at"]);
        assert_eq!(event.detail["actor"], "dashboard");
        assert_eq!(event.detail["changes"]["description"], serde_json::json!({
            "old": "Original details", "new": null
        }));
        db.close().await;
        let (o, _) = run(&ws, 17, Command::AttentionEdit, &args, Some(&edit), caller(StatedRole::Detached, false)).await;
        assert_ne!(o.code, 0, "{o:?}");
        assert!(o.stderr.lines().any(|line| line == "Error: task changed; reload it before editing"), "{o:?}");
        assert_eq!(count(&ledger, "SELECT COUNT(*) FROM attention_events").await, 2);

        let worker = primary();
        let worker = worker.path().canonicalize().unwrap();
        std::fs::remove_file(worker.join("memory/swarm/answer.json")).unwrap();
        let mut cli = std::process::Command::new(common::installed_program(&worker));
        cli.current_dir(&worker).env("NUCLEUS_WORKSPACE_ROOT", &worker)
            .env("NUCLEUS_TIER2_DIR", worker.join("memory/tier2"))
            .args(["needs-me", "add"])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cli.spawn().unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(filing.as_bytes()).unwrap();
        let failed = child.wait_with_output().unwrap();
        assert!(!failed.status.success());
        assert!(failed.stdout.is_empty());
        let diagnostic = String::from_utf8(failed.stderr).unwrap();
        assert!(diagnostic.contains("forward-no-primary") && diagnostic.contains("nothing was queued"), "{diagnostic}");
        assert!(!worker.join("memory/attention.db").exists());
        // tasks: a worker task's statement is refused before it runs (Rule
        // 13, review F7); an operator session's cancel of an unknown task
        // runs there and gets the tasks CLI's own answer.
        let r = Request { id: id(4), command: Command::TasksStart, args: ["--title", "t", "--brief", "b", "--origin", "discord-home"].iter().map(|s| s.to_string()).collect(), stdin: None, caller: caller(StatedRole::Worker { task_id: Some("t1".into()) }, true), term: 3 };
        match forward::serve(&ws, "mac", r, runner(&ws)).await {
            Served::Refused(why) => assert!(why.contains("Rule 13"), "{why}"),
            other => panic!("{other:?}"),
        }
        let (o, _) = run(&ws, 10, Command::TasksCancel, &["no-such-task"], None, caller(StatedRole::Operator, true)).await;
        assert_ne!(o.code, 0);
        assert!(!o.stderr.contains("refused on the primary"), "it ran: {}", o.stderr);
        // work: another Nucleus session's statement is refused before it
        // runs (review F7); the operator's terminal reaches the work CLI.
        let r = Request { id: id(5), command: Command::WorkCancel, args: vec!["999".into()], stdin: None, caller: caller(StatedRole::Session { kind: "agent".into() }, true), term: 3 };
        match forward::serve(&ws, "mac", r, runner(&ws)).await {
            Served::Refused(why) => assert!(why.contains("Rule 13"), "{why}"),
            other => panic!("{other:?}"),
        }
        let (o, _) = run(&ws, 11, Command::WorkCancel, &["999"], None, terminal()).await;
        assert_ne!(o.code, 0);
        assert!(!o.stderr.contains("refused on the primary"), "it ran: {}", o.stderr);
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
        // The learner's filing (fix round of S6, N3 b): from a worker's
        // learner job (a detached process) it is replayed on the primary;
        // from the operator's terminal it is refused.
        let filing = r#"{"key":"live:sess-w:0..0","writes":[{"write":"mark-own","session_id":"sess-w"}]}"#;
        let (o, _) = run(&ws, 12, Command::LearnerFile, &["--filing", "-"], Some(filing), caller(StatedRole::Detached, false)).await;
        assert_eq!(o.code, 0, "{o:?}");
        assert!(o.stdout.contains("\"applied\":1"), "{o:?}");
        let ledger = ws.join("memory/skill_learner.db");
        let worker_session = nucleus_core::skill_learner::filing::worker_session_id("mac", "sess-w");
        assert_eq!(count(&ledger, &format!("SELECT COUNT(*) FROM reviewed_sessions WHERE session_id = '{worker_session}' AND outcome = 'own'")).await, 1);
        assert_eq!(count(&ledger, "SELECT COUNT(*) FROM reviewed_sessions WHERE session_id = 'sess-w'").await, 0);
        let r = Request { id: id(13), command: Command::LearnerFile, args: vec!["--filing".into(), "-".into()], stdin: Some(filing.into()), caller: terminal(), term: 3 };
        match forward::serve(&ws, "mac", r, runner(&ws)).await {
            Served::Ok(a) => assert_ne!(a.outcome.code, 0, "{a:?}"),
            Served::Refused(why) => assert!(why.contains("learner job"), "{why}"),
            other => panic!("{other:?}"),
        }
    })
    .await
    .expect("time limit");
}
