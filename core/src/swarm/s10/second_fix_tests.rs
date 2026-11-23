//! Reproductions of the independent second S10 review (F1–F9).
use super::*;
use crate::swarm::rules;

macro_rules! regression {
    ($name:ident, $body:block) => {
        #[tokio::test]
        async fn $name() {
            tokio::time::timeout(Duration::from_secs(90), async $body).await.expect("time limit");
        }
    };
}

async fn records(ws: &Path) -> Vec<ChangeRecord> {
    let pool = super::super::store::open(ws).await.unwrap();
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT record FROM change_records ORDER BY ord, at_wall, id")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    rows.into_iter()
        .map(|s| serde_json::from_str(&s).unwrap())
        .collect()
}

async fn shared_schema(pair: &Pair, db: &str) {
    match db {
        "whatsapp.db" => schema_into(pair.p.path(), db).await,
        "intake.db" | "work.db" => {
            let plain = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(plain.path().join("memory")).unwrap();
            if db == "intake.db" {
                crate::intake::store::open(plain.path())
                    .await
                    .unwrap()
                    .close()
                    .await;
            } else {
                crate::work::store::open(plain.path())
                    .await
                    .unwrap()
                    .close()
                    .await;
            }
            fold(&plain.path().join("memory").join(db)).await;
            std::fs::copy(
                plain.path().join("memory").join(db),
                pair.p.path().join("memory").join(db),
            )
            .unwrap();
        }
        _ => unreachable!(),
    }
    fold(&pair.p.path().join("memory").join(db)).await;
    for to in [
        pair.q.path().join("memory").join(db),
        pair.p
            .path()
            .join(super::super::clone::SENT_DIR)
            .join("node-q")
            .join(db),
    ] {
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(pair.p.path().join("memory").join(db), to).unwrap();
    }
    record_take_over(pair.q.path());
}

fn rec(db: &str, table: &str, key: Value, after: Value) -> ChangeRecord {
    serde_json::from_value(json!({"id": uuid::Uuid::new_v4().simple().to_string(), "db": db, "table": table,
        "op": "insert", "key": key, "before": null, "after": after, "origin": {"node":"node-p@0", "key":key}})).unwrap()
}

regression!(f1_intake_text_reference_is_annotated_by_compute, {
    let pair = Pair::new(1000).await;
    shared_schema(&pair, "intake.db").await;
    sql(&pair.p.path().join("memory/intake.db"), &["INSERT INTO arrivals (id,source,external_id,origin,received_at,state) VALUES (7,'test','p-seven','words','now','new')"]).await;
    sql(&pair.q.path().join("memory/intake.db"), &["INSERT INTO arrivals (id,source,external_id,origin,received_at,state) VALUES (7,'test','q-seven','words','now','new')"]).await;
    sql(&pair.p.path().join("memory/tasks.db"), &["INSERT INTO task_links VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','intake','arrival-7','now')"]).await;
    changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 0)
        .await
        .unwrap();
    let link = records(pair.p.path())
        .await
        .into_iter()
        .find(|r| r.table == "task_links")
        .unwrap();
    assert!(
        link.refs.iter().any(|r| r.column == "target"
            && r.target_db == "intake.db"
            && r.target_table == "arrivals"),
        "the real computed link must carry its arrival identity: {:?}",
        link.refs
    );
    changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 100)
        .await
        .unwrap();
    super::super::agent::step(
        pair.q.path(),
        &Local::load(pair.q.path()).unwrap(),
        &NoRunner,
    )
    .await
    .unwrap();
    for record in super::super::agent::open_records(pair.q.path())
        .await
        .unwrap()
    {
        super::super::agent::decide(
            pair.q.path(),
            &record.id,
            super::super::agent::Action::InsertAsNew,
        )
        .await
        .unwrap();
    }
    let pool = super::super::store::open(pair.p.path()).await.unwrap();
    sqlx::query("UPDATE change_records SET attempted_at=NULL WHERE state!='closed'")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 100)
        .await
        .unwrap();
    let pool = crate::db::open_read_only(&pair.q.path().join("memory/tasks.db"))
        .await
        .unwrap();
    let target: String = sqlx::query_scalar("SELECT target FROM task_links WHERE rel='intake'")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    let arrival = scalar(
        &pair.q.path().join("memory/intake.db"),
        "SELECT id FROM arrivals WHERE external_id='p-seven'",
    )
    .await;
    assert_ne!(arrival, 7);
    assert_eq!(target, format!("arrival-{arrival}"));
});

regression!(
    f2_a_deliberately_unsent_parent_reaches_the_operator_with_its_child,
    {
        let pair = Pair::new(1000).await;
        shared_schema(&pair, "whatsapp.db").await;
        sql(&pair.p.path().join("memory/whatsapp.db"), &["INSERT INTO session_inbox (id,chat,sender,payload,source,enqueued_at) VALUES (7,'dm','operator','text','test','now')"]).await;
        sql(
            &pair.p.path().join("memory/tasks.db"),
            &["UPDATE tasks SET delivery_inbox_ref=7 WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"],
        )
        .await;
        changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 100)
            .await
            .unwrap();
        super::super::agent::step(
            pair.q.path(),
            &Local::load(pair.q.path()).unwrap(),
            &NoRunner,
        )
        .await
        .unwrap();
        let board = super::super::agent::open_records(pair.q.path())
            .await
            .unwrap();
        let task = board
            .iter()
            .find(|r| r.table == "tasks")
            .expect("the dependency group reaches the operator");
        assert_eq!(task.dependencies.len(), 1);
        assert!(
            task.cannot_undo.contains_key("apply-update"),
            "inserting a settled inbox parent cannot be undone by deleting it"
        );
        super::super::agent::decide(
            pair.q.path(),
            &task.id,
            super::super::agent::Action::ApplyUpdate,
        )
        .await
        .unwrap();
        let pool = crate::db::open_read_only(&pair.q.path().join("memory/whatsapp.db"))
            .await
            .unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM session_inbox WHERE id=7")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert_eq!(
            status, "delivered",
            "importing history cannot start another session"
        );
        assert_eq!(
            scalar(
                &pair.q.path().join("memory/tasks.db"),
                "SELECT delivery_inbox_ref FROM tasks WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"
            )
            .await,
            7
        );
        assert!(super::super::agent::undo(pair.q.path(), &task.id)
            .await
            .unwrap_err()
            .to_string()
            .contains("cannot be undone"));
    }
);

regression!(
    f3_a_database_absent_on_the_primary_does_not_block_comparison,
    {
        let pair = Pair::new(1000).await;
        let plain = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(plain.path().join("memory")).unwrap();
        let pool = crate::db::open(&plain.path().join("memory/agent_messages.db"))
            .await
            .unwrap();
        crate::migrate::migrate(&pool, &crate::agent_msg::SCHEMA)
            .await
            .unwrap();
        pool.close().await;
        fold(&plain.path().join("memory/agent_messages.db")).await;
        std::fs::copy(
            plain.path().join("memory/agent_messages.db"),
            pair.p.path().join("memory/agent_messages.db"),
        )
        .unwrap();
        sql(&pair.p.path().join("memory/agent_messages.db"), &["INSERT INTO agent_messages(id,at,sender,target,hop,preview,delivered) VALUES(7,'now','fixture','fixture',0,'local only',1)"]).await;
        std::fs::create_dir_all(pair.p.path().join(changes::COMPARE_DIR)).unwrap();
        std::fs::write(
            pair.p
                .path()
                .join(changes::COMPARE_DIR)
                .join("agent_messages.empty-tmp"),
            b"interrupted empty-schema creation",
        )
        .unwrap();
        changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 0)
            .await
            .unwrap();
        assert!(records(pair.p.path()).await.iter().any(|r| r.db == "agent_messages.db"), "an explicitly absent primary database has an empty comparison, not a permanent need-copy marker");
        changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 100)
            .await
            .unwrap();
        let board = super::super::agent::open_records(pair.q.path())
            .await
            .unwrap();
        let record = board.iter().find(|r| r.db == "agent_messages.db").unwrap();
        super::super::agent::decide(
            pair.q.path(),
            &record.id,
            super::super::agent::Action::InsertAsNew,
        )
        .await
        .unwrap();
        assert_eq!(
            scalar(
                &pair.q.path().join("memory/agent_messages.db"),
                "SELECT COUNT(*) FROM agent_messages WHERE preview='local only'"
            )
            .await,
            1
        );
    }
);

regression!(f4_an_imported_event_returns_its_actual_integer_key, {
    let plain = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(plain.path().join("memory")).unwrap();
    crate::work::store::open(plain.path())
        .await
        .unwrap()
        .close()
        .await;
    let event = rec(
        "work.db",
        "events",
        json!({"id":7}),
        json!({"id":7,"source":"test","external_id":"p-event","kind":"words","title":"t","body":"b","labels_json":"[]","state":"new","raw_json":"{}","accepted":1,"first_seen_at":"now","last_seen_at":"now"}),
    );
    let applied = crate::work::store::apply_change(plain.path(), &event, Rule::BothKept)
        .await
        .unwrap();
    let id = scalar(
        &plain.path().join("memory/work.db"),
        "SELECT id FROM events WHERE external_id='p-event'",
    )
    .await;
    assert_eq!(
        applied,
        if id == 7 {
            Applied::Applied
        } else {
            Applied::NewId {
                old: "7".into(),
                new: id.to_string(),
            }
        }
    );
    assert_eq!(
        changes::resolve_origin_key(plain.path(), &event)
            .await
            .unwrap(),
        Some(serde_json::from_value(json!({"id":id})).unwrap()),
        "the mapping must use the real primary key, never the natural-key fields"
    );
    let mut duplicate = event.clone();
    duplicate.id = uuid::Uuid::new_v4().simple().to_string();
    duplicate.key.insert("id".into(), json!(9));
    duplicate
        .after
        .as_mut()
        .unwrap()
        .insert("id".into(), json!(9));
    duplicate
        .origin
        .as_mut()
        .unwrap()
        .key
        .insert("id".into(), json!(9));
    assert_eq!(
        crate::work::store::apply_change(plain.path(), &duplicate, Rule::BothKept)
            .await
            .unwrap(),
        Applied::NewId {
            old: "9".into(),
            new: id.to_string()
        }
    );
    assert_eq!(
        changes::resolve_origin_key(plain.path(), &duplicate)
            .await
            .unwrap(),
        Some(serde_json::from_value(json!({"id":id})).unwrap())
    );
    duplicate.operator_only = true;
    super::super::agent::hold(plain.path(), "node-p", &duplicate)
        .await
        .unwrap();
    let board = super::super::agent::open_records(plain.path())
        .await
        .unwrap();
    assert_eq!(board[0].primary_now.as_ref().unwrap().get("id"),Some(&json!(id)),"the board and decision evidence must show the resolved row, not an unrelated row under the old integer");
});

regression!(f5_a_failed_second_promotion_never_serves_old_hashes, {
    let pair = Pair::new(1000).await;
    let q = pair.q.path();
    let local = Local::load(q).unwrap();
    role::store(
        q,
        &answer_now(q, &pair.kd, "node-q", Some("node-p"), 5, &pair.nodes()),
    )
    .unwrap();
    std::fs::remove_dir_all(q.join(super::super::clone::BASE_DIR)).unwrap();
    std::fs::write(q.join(super::super::clone::BASE_DIR), b"snapshot failure").unwrap();
    state::store_answer(
        q,
        &local,
        &answer_now(q, &pair.kd, "node-q", Some("node-q"), 6, &pair.nodes()),
    )
    .unwrap();
    // Leave a signed-answer source from the wrong term in place, as can
    // happen if the new manifest could not be written at all.
    let mut old = changes::promotion_manifest(q, 5, &[]);
    let hash = "a".repeat(64);
    old.hashes.insert("tasks.db".into(), hash.clone());
    old.databases.insert("tasks.db".into(), wire::TakeOverDatabase::Hash { sha256: hash });
    changes::save_promotion(q, &old).unwrap();
    let signed = changes::take_over_answer(q, "node-p").unwrap();
    let snapshot: wire::TakeOver =
        wire::open(&pair.kq.public_key_b64(), local.instance, &signed).unwrap();
    assert_eq!(
        snapshot.term, 6,
        "a failed snapshot must say unknown for the serving term, never the old promotion"
    );
    assert!(snapshot.hashes.is_empty());
    assert_eq!(snapshot.databases.get("tasks.db"), Some(&wire::TakeOverDatabase::Unknown));
});

regression!(a_stale_takeover_response_never_freezes_a_kept_file, {
    struct OldAnswer<'a> {
        direct: Direct,
        key: &'a SigningKey,
    }

    #[async_trait::async_trait]
    impl Sender for OldAnswer<'_> {
        async fn send(&self, primary: &str, record: &ChangeRecord) -> anyhow::Result<wire::Signed> {
            self.direct.send(primary, record).await
        }

        async fn complete(&self, primary: &str, completion: &changes::Completion) -> anyhow::Result<wire::Signed> {
            self.direct.complete(primary, completion).await
        }

        async fn take_over(&self, primary: &str) -> anyhow::Result<wire::Signed> {
            let signed = self.direct.take_over(primary).await?;
            let mut snapshot: wire::TakeOver = wire::open(&self.key.public_key_b64(), InstanceKind::Live, &signed)
                .map_err(anyhow::Error::msg)?;
            assert!(snapshot.hashes.contains_key("tasks.db"));
            snapshot.term -= 1;
            Ok(wire::seal(self.key, &snapshot))
        }
    }

    let pair = Pair::new(1000).await;
    let p = pair.p.path();
    changes::step(p, &pair.p_local(), &OldAnswer { direct: direct(&pair), key: &pair.kq }, 0)
        .await.unwrap();
    assert!(!p.join(changes::RETURN_BASE_DIR).join("tasks.db").exists());
    assert!(changes::wants_copy(p, "tasks.db"));
});

regression!(f6_a_return_journal_never_moves_a_new_primarys_files, {
    let pair = Pair::new(1000).await;
    let p = pair.p.path();
    let dir = p.join(changes::RETURNED_DIR).join("partial");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        p.join(changes::END_JOURNAL),
        br#"{"stamp":"partial","dbs":["tasks.db"]}"#,
    )
    .unwrap();
    std::fs::rename(p.join("memory/tasks.db"), dir.join("tasks.db")).unwrap();
    role::store(
        p,
        &answer_now(p, &pair.kd, "node-p", Some("node-p"), 5, &pair.nodes()),
    )
    .unwrap();
    schema_into(p, "tasks.db").await;
    sql(
        &p.join("memory/tasks.db"),
        &[&task_row("cccccccccccccccccccccccccccccccc", "done")],
    )
    .await;
    let result = changes::step(p, &pair.p_local(), &direct(&pair), 100)
        .await
        .unwrap();
    assert!(
        p.join("memory/tasks.db").exists(),
        "the resumed journal removed the file serving new work: {result:?}"
    );
    assert_eq!(
        scalar(
            &p.join("memory/tasks.db"),
            "SELECT COUNT(*) FROM tasks WHERE id='cccccccccccccccccccccccccccccccc'"
        )
        .await,
        1
    );
    assert!(matches!(result, Stepped::Superseded { .. }));
});

regression!(f7_workdir_and_process_group_never_cross_nodes, {
    let plain = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(plain.path().join("memory")).unwrap();
    crate::tasks::open(plain.path())
        .await
        .unwrap()
        .close()
        .await;
    let task = rec(
        "tasks.db",
        "tasks",
        json!({"id":"a".repeat(32)}),
        json!({"id":"a".repeat(32),"kind":"general","title":"t","brief":"b","origin":"cli","requested_by":"operator","status":"done","created_at":"now","workdir":"/node-p/only","run_group":"{\"pid\":4242}"}),
    );
    crate::tasks::apply_change(
        plain.path(),
        &task,
        rules::rule_of("tasks.db", "tasks").unwrap().rule,
    )
    .await
    .unwrap();
    let pool = crate::db::open_read_only(&plain.path().join("memory/tasks.db"))
        .await
        .unwrap();
    let row: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT workdir,run_group FROM tasks")
            .fetch_one(&pool)
            .await
            .unwrap();
    pool.close().await;
    assert_eq!(row, (None, None));
});

regression!(f8_one_missing_base_makes_the_whole_return_uncertain, {
    let pair = Pair::new(1000).await;
    shared_schema(&pair, "whatsapp.db").await;
    std::fs::remove_file(
        pair.p
            .path()
            .join(super::super::clone::SENT_DIR)
            .join("node-q/tasks.db"),
    )
    .unwrap();
    std::fs::create_dir_all(pair.p.path().join(changes::COMPARE_DIR)).unwrap();
    std::fs::copy(
        pair.q.path().join("memory/tasks.db"),
        pair.p.path().join(changes::COMPARE_DIR).join("tasks.db"),
    )
    .unwrap();
    sql(&pair.p.path().join("memory/whatsapp.db"), &["INSERT INTO outbound_queue(target,body,source,enqueued_at,status) VALUES('t','new from p','s','now','pending')"]).await;
    sql(
        &pair.p.path().join("memory/tasks.db"),
        &[&task_row("cccccccccccccccccccccccccccccccc", "done")],
    )
    .await;
    changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 0)
        .await
        .unwrap();
    let outbound = records(pair.p.path())
        .await
        .into_iter()
        .find(|r| r.table == "outbound_queue")
        .unwrap();
    assert!(
        outbound.for_agent,
        "a different database's matching hash cannot bypass return-wide uncertainty"
    );
    let mut pending = outbound.clone();
    pending.operator_only = false;
    super::super::agent::hold(pair.q.path(), "node-p", &pending)
        .await
        .unwrap();
    super::super::agent::hold(pair.q.path(), "node-p", &outbound)
        .await
        .unwrap();
    assert!(
        super::super::agent::open_records(pair.q.path())
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == outbound.id),
        "an earlier pending agent offer is escalated when the return becomes operator-only"
    );
});

struct CloneFiles {
    peers: Vec<(String, PathBuf)>,
}
#[async_trait::async_trait]
impl super::super::clone::Transfer for CloneFiles {
    async fn copy_local(&self, origin: &Path, kept: &Path, _limit: Duration) -> anyhow::Result<()> {
        std::fs::copy(origin, kept)?;
        Ok(())
    }
    async fn send(
        &self,
        peer: &str,
        db: &str,
        dir: &Path,
        _term: u64,
        _sha: &str,
        _nonce: &str,
        _limit: Duration,
    ) -> anyhow::Result<()> {
        let p = &self.peers.iter().find(|(n, _)| n == peer).unwrap().1;
        std::fs::copy(dir.join(db), p.join("memory").join(db))?;
        Ok(())
    }
    async fn confirm(&self, _p: &str, _d: &str, _s: &str, _n: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

regression!(
    f9_a_third_primary_recognizes_a_native_row_it_received_in_a_clone,
    {
        let (kd, _) = key();
        let (a, ka) = node_ws("node-p", &kd, 1000);
        let (b, kb) = node_ws("node-q", &kd, 1000);
        let (c, kc) = node_ws("node-r", &kd, 1000);
        let nodes = [("node-p", &ka), ("node-q", &kb), ("node-r", &kc)];
        for p in [a.path(), b.path(), c.path()] {
            schema_into(p, "whatsapp.db").await;
        }
        let name = |primary: &str, term: u64| {
            for (n, p) in [
                ("node-p", a.path()),
                ("node-q", b.path()),
                ("node-r", c.path()),
            ] {
                role::store(p, &answer_now(p, &kd, n, Some(primary), term, &nodes)).unwrap();
            }
        };
        name("node-p", 3);
        let transfers = CloneFiles {
            peers: vec![
                ("node-q".into(), b.path().into()),
                ("node-r".into(), c.path().into()),
            ],
        };
        let permits = super::super::clone::LivePermit(a.path().into());
        let mut cloner = super::super::clone::Sender {
            ws: a.path().into(),
            transfer: &transfers,
            permit: &permits,
            limit: Duration::from_secs(1),
            last: Default::default(),
        };
        assert!(cloner
            .cycle(&["node-q".into()])
            .await
            .iter()
            .all(|o| !matches!(
                o,
                super::super::clone::Outcome::Failed { .. }
                    | super::super::clone::Outcome::NoPermit { .. }
            )));
        sql(&a.path().join("memory/whatsapp.db"), &["INSERT INTO outbound_queue(id,target,body,source,enqueued_at,status) VALUES(7,'t','message-M','s','now','pending')"]).await;
        fold(&a.path().join("memory/whatsapp.db")).await;
        assert!(cloner
            .cycle(&["node-r".into()])
            .await
            .iter()
            .all(|o| !matches!(
                o,
                super::super::clone::Outcome::Failed { .. }
                    | super::super::clone::Outcome::NoPermit { .. }
            )));
        name("node-q", 4);
        record_take_over(b.path());
        std::fs::write(
            a.path().join(state::RETURNING_FILE),
            br#"{"since_term":4,"primary":"node-q","wrote_terms":[3],"at_wall":0}"#,
        )
        .unwrap();
        let send = Sim {
            nodes: vec![
                ("node-q".into(), b.path().into()),
                ("node-r".into(), c.path().into()),
            ],
            from: "node-p".into(),
        };
        changes::step(a.path(), &Local::load(a.path()).unwrap(), &send, 0)
            .await
            .unwrap();
        name("node-r", 5);
        sql(
            &c.path().join("memory/whatsapp.db"),
            &["UPDATE outbound_queue SET status='sent',sent_at='now' WHERE id=7"],
        )
        .await;
        changes::step(a.path(), &Local::load(a.path()).unwrap(), &send, 100)
            .await
            .unwrap();
        assert_eq!(
            scalar(
                &c.path().join("memory/whatsapp.db"),
                "SELECT COUNT(*) FROM outbound_queue WHERE body='message-M'"
            )
            .await,
            1,
            "a recorded send was re-added as another pending row after a third-node takeover"
        );
        assert_eq!(
            scalar(
                &c.path().join("memory/whatsapp.db"),
                "SELECT COUNT(*) FROM outbound_queue WHERE body='message-M' AND status='pending'"
            )
            .await,
            0
        );
    }
);

regression!(a_decision_and_undo_share_the_owners_terminal_floor, {
    use super::super::agent::{self, Action};
    let pair = Pair::new(1000).await;
    let task_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    sql(
        &pair.q.path().join("memory/tasks.db"),
        &["UPDATE tasks SET status='queued' WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"],
    )
    .await;
    let mut task = rec(
        "tasks.db",
        "tasks",
        json!({"id":task_id}),
        json!({"id":task_id,"status":"done"}),
    );
    task.origin = None;
    let offered = agent::options(pair.q.path(), &task, false).await.unwrap();
    let forward = offered
        .iter()
        .find(|p| p.action == Action::ApplyUpdate)
        .unwrap();
    assert!(forward
        .cannot_undo
        .as_ref()
        .unwrap()
        .contains("terminal-state floor"));
    assert!(agent::options(pair.q.path(), &task, true)
        .await
        .unwrap()
        .iter()
        .all(|p| p.action == Action::AskOperator));
    task.operator_only = true;
    agent::hold(pair.q.path(), "node-p", &task).await.unwrap();
    agent::decide(pair.q.path(), &task.id, Action::ApplyUpdate)
        .await
        .unwrap();
    let history = agent::decision_history(pair.q.path()).await.unwrap();
    assert!(history
        .iter()
        .find(|h| h.id == task.id)
        .unwrap()
        .cannot_undo
        .is_some());
    assert!(agent::undo(pair.q.path(), &task.id)
        .await
        .unwrap_err()
        .to_string()
        .contains("terminal-state floor"));
    let mut reopen = task.clone();
    reopen.id = "reopen-final-task".into();
    reopen
        .after
        .as_mut()
        .unwrap()
        .insert("status".into(), json!("queued"));
    assert!(!agent::options(pair.q.path(), &reopen, false)
        .await
        .unwrap()
        .iter()
        .any(|p| p.action == Action::ApplyUpdate));
    reopen.op = Op::Update;
    assert!(changes::apply_record_exact(pair.q.path(), &reopen)
        .await
        .unwrap_err()
        .contains("terminal-state floor"));
    reopen
        .after
        .as_mut()
        .unwrap()
        .insert("status".into(), json!("interrupted"));
    assert!(
        !agent::options(pair.q.path(), &reopen, false)
            .await
            .unwrap()
            .iter()
            .any(|p| p.action == Action::ApplyUpdate),
        "done cannot be rewound even to another owner-terminal state"
    );
    reopen
        .after
        .as_mut()
        .unwrap()
        .insert("status".into(), json!("queued"));
    // A plan computed before another writer finishes the row is still
    // refused inside the actual owner transaction.
    let mut raced = reopen.clone();
    raced.id = "raced-final-task".into();
    sql(
        &pair.q.path().join("memory/tasks.db"),
        &["UPDATE tasks SET status='running' WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"],
    )
    .await;
    let stale = agent::options(pair.q.path(), &raced, false)
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.action == Action::ApplyUpdate)
        .unwrap();
    sql(
        &pair.q.path().join("memory/tasks.db"),
        &["UPDATE tasks SET status='done' WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"],
    )
    .await;
    assert!(
        changes::apply_record_exact(pair.q.path(), stale.forward.as_ref().unwrap())
            .await
            .unwrap_err()
            .contains("terminal-state floor")
    );
    shared_schema(&pair, "whatsapp.db").await;
    sql(&pair.q.path().join("memory/whatsapp.db"), &["INSERT INTO outbound_queue(id,target,body,source,enqueued_at,status) VALUES(7,'t','m','s','now','sent')"]).await;
    let mut message = rec(
        "whatsapp.db",
        "outbound_queue",
        json!({"id":7}),
        json!({"id":7,"status":"pending","body":"m","target":"t","source":"s","enqueued_at":"now"}),
    );
    message.origin = None;
    message.op = Op::Update;
    assert!(!agent::options(pair.q.path(), &message, false)
        .await
        .unwrap()
        .iter()
        .any(|p| p.action == Action::ApplyUpdate));
    assert!(changes::apply_record_exact(pair.q.path(), &message)
        .await
        .unwrap_err()
        .contains("terminal-state floor"));
    message
        .after
        .as_mut()
        .unwrap()
        .insert("status".into(), json!("failed"));
    assert!(
        !agent::options(pair.q.path(), &message, false)
            .await
            .unwrap()
            .iter()
            .any(|p| p.action == Action::ApplyUpdate),
        "a recorded send cannot become a final failure either"
    );
    shared_schema(&pair, "work.db").await;
    let mut before = serde_json::Map::new();
    before.insert("stage".into(), json!("merged"));
    let mut after = before.clone();
    after.insert("stage".into(), json!("building"));
    assert!(changes::check_floor("work.db", "runs", Some(&before), Some(&after)).is_err());
});

regression!(dependency_order_is_observable_in_the_first_sending_unit, {
    let pair = Pair::new(1000).await;
    shared_schema(&pair, "whatsapp.db").await;
    sql(&pair.p.path().join("memory/whatsapp.db"), &["INSERT INTO outbound_queue(id,target,body,source,enqueued_at,status) VALUES(7,'t','parent','s','now','pending')"]).await;
    sql(&pair.p.path().join("memory/tasks.db"), &["UPDATE tasks SET delivery_ref=7,status='done' WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"]).await;
    let sender = direct(&pair);
    changes::step(pair.p.path(), &pair.p_local(), &sender, 1)
        .await
        .unwrap();
    let sent = sender.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let first = records(pair.p.path())
        .await
        .into_iter()
        .find(|r| r.id == sent[0].1)
        .unwrap();
    assert_eq!(
        first.table, "outbound_queue",
        "the first actual sending unit must be the parent, before its dependent task"
    );
});

regression!(
    a_role_lock_released_by_its_owner_admits_another_thread,
    {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().to_path_buf();
        let guard = state::role_lock(&path).unwrap();
        drop(guard);
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let second = path.clone();
        let thread = std::thread::spawn(move || {
            let _guard = state::role_lock(&second).unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        // The original Tokio task owns no guard now. Its next acquisition
        // must wait for the new owner, rather than trusting stale thread depth.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            release_tx.send(()).unwrap();
        });
        let start = std::time::Instant::now();
        let _guard = state::role_lock(&path).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(80));
        thread.join().unwrap();
        releaser.join().unwrap();
    }
);

/// Walk the actual persisted state after each generated transition, not
/// only the final rows. A refusal cannot escape its bound, a returning node
/// cannot claim eligibility, and an irreversible decision cannot be an agent
/// decision.
async fn audit_return_state(ws: &Path) {
    if state::returning(ws).unwrap().is_some() {
        assert!(!changes::report_state(ws).await.0);
    }
    if !ws.join(super::super::store::DB_PATH).exists() {
        return;
    }
    let pool = crate::db::open_read_only(&ws.join(super::super::store::DB_PATH))
        .await
        .unwrap();
    let rows: Vec<(String, String, i64, String)> =
        sqlx::query_as("SELECT state,rule,refusals,record FROM change_records")
            .fetch_all(&pool)
            .await
            .unwrap();
    for (state, rule, refusals, record) in rows {
        assert!(["open", "waiting", "closed"].contains(&state.as_str()));
        let record: ChangeRecord = serde_json::from_str(&record).unwrap();
        if refusals >= 3 && state != "closed" {
            assert_eq!(rule, "agent");
            assert!(record.for_agent && record.operator_only);
        }
        if record.operator_only && state != "closed" {
            assert_eq!(rule, "agent");
        }
    }
    let unsafe_agent:i64=sqlx::query_scalar("SELECT COUNT(*) FROM held_records WHERE state='applied' AND decided_by='agent' AND cannot_undo IS NOT NULL").fetch_one(&pool).await.unwrap();
    assert_eq!(unsafe_agent, 0);
    pool.close().await;
}

struct VerifiedFiles {
    from: PathBuf,
    peers: Vec<(String, PathBuf)>,
    lose: Mutex<bool>,
}
struct ReplicaFile(PathBuf);
#[async_trait::async_trait]
impl super::super::receive::ReplicaSide for ReplicaFile {
    async fn run(&self, _db: &str, staging: &Path, _limit: Duration) -> anyhow::Result<()> {
        std::fs::copy(&self.0, staging)?;
        Ok(())
    }
}
#[async_trait::async_trait]
impl super::super::clone::Transfer for VerifiedFiles {
    async fn copy_local(&self, origin: &Path, kept: &Path, _limit: Duration) -> anyhow::Result<()> {
        std::fs::copy(origin, kept)?;
        Ok(())
    }
    async fn send(
        &self,
        peer: &str,
        db: &str,
        dir: &Path,
        term: u64,
        sha: &str,
        nonce: &str,
        limit: Duration,
    ) -> anyhow::Result<()> {
        let ws = &self.peers.iter().find(|(n, _)| n == peer).unwrap().1;
        let from = Local::load(&self.from)?.node;
        let local = Local::load(ws)?;
        let into_compare = changes::wants_copy(ws, db);
        let inc = super::super::receive::Incoming {
            db: super::super::shared::shared_name(db).unwrap(),
            sender: &from,
            term,
            sha256: sha,
            limit,
            into_compare,
        };
        super::super::receive::receive(
            ws,
            &local,
            &SystemClock,
            &inc,
            &ReplicaFile(dir.join(db)),
            &state::NoStop,
        )
        .await?;
        super::super::receive::record_receipt(ws, &local, &from, db, sha, term, nonce, None)
            .await?;
        // The receiving side's bookkeeping, as `nucleus swarm receive` does
        // it (an installed clone is recorded in `swarm.db clones`).
        changes::after_receive(ws, &from, db, term, sha, into_compare).await
    }
    async fn confirm(&self, peer: &str, db: &str, sha: &str, nonce: &str) -> anyhow::Result<()> {
        if std::mem::take(&mut *self.lose.lock().unwrap()) {
            anyhow::bail!("injected receipt lost after installation");
        }
        let ws = &self.peers.iter().find(|(n, _)| n == peer).unwrap().1;
        let local = Local::load(&self.from)?;
        let text = super::super::store::receipt(ws, &local.node, db, sha, nonce)
            .await?
            .unwrap();
        let signed: wire::Signed = serde_json::from_str(&text)?;
        super::super::receive::confirmed(
            &local,
            &role::load(&self.from).map_err(anyhow::Error::msg)?.unwrap(),
            peer,
            db,
            sha,
            nonce,
            &signed,
        )
        .map_err(anyhow::Error::msg)
    }
}

async fn verified_clone(
    paths: &[PathBuf; 3],
    names: &[&str; 3],
    from: usize,
    to: usize,
    lose: bool,
) {
    let transfer = VerifiedFiles {
        from: paths[from].clone(),
        peers: names
            .iter()
            .zip(paths)
            .map(|(n, p)| (n.to_string(), p.clone()))
            .collect(),
        lose: Mutex::new(lose),
    };
    let permit = super::super::clone::LivePermit(paths[from].clone());
    let mut sender = super::super::clone::Sender {
        ws: paths[from].clone(),
        transfer: &transfer,
        permit: &permit,
        limit: Duration::from_secs(1),
        last: Default::default(),
    };
    let outcomes = sender.cycle(&[names[to].into()]).await;
    for outcome in outcomes {
        match outcome {
            super::super::clone::Outcome::Failed { why, .. }
                if lose && why.contains("injected receipt lost") => {}
            super::super::clone::Outcome::Failed { db, why, .. }
                if state::returning(&paths[to]).unwrap().is_some()
                    && !changes::wants_copy(&paths[to], db)
                    && why.contains("this node is returning") => {}
            super::super::clone::Outcome::Failed { why, .. } => panic!("verified clone: {why}"),
            super::super::clone::Outcome::NoPermit { why } => panic!("clone permit: {why}"),
            _ => {}
        }
    }
    audit_return_state(&paths[from]).await;
    audit_return_state(&paths[to]).await;
}

struct ThreeNodeSender<'a> {
    direct: Sim,
    missing_receipt: Option<&'a Mutex<bool>>,
}

#[async_trait::async_trait]
impl Sender for ThreeNodeSender<'_> {
    async fn send(&self, primary: &str, record: &ChangeRecord) -> anyhow::Result<wire::Signed> {
        self.direct.send(primary, record).await
    }

    async fn take_over(&self, primary: &str) -> anyhow::Result<wire::Signed> {
        self.direct.take_over(primary).await
    }

    async fn complete(&self, primary: &str, completion: &changes::Completion) -> anyhow::Result<wire::Signed> {
        let ws = &self.direct.nodes.iter().find(|(node, _)| node == primary).unwrap().1;
        if let Some(loss) = self.missing_receipt {
            if let Some(db) = completion.databases.keys().next() {
                let already_lost = std::mem::replace(&mut *loss.lock().unwrap(), true);
                if !already_lost {
                    let pool = crate::db::open(&ws.join("memory").join(db)).await?;
                    let deleted = sqlx::query("DELETE FROM swarm_return_receipts WHERE rowid IN
                        (SELECT rowid FROM swarm_return_receipts WHERE node = ?1 AND term = ?2 LIMIT 1)")
                        .bind(&self.direct.from).bind(completion.return_term as i64).execute(&pool).await?;
                    assert_eq!(deleted.rows_affected(), 1, "the promoted node has lost a confirmed receipt");
                    pool.close().await;
                }
            }
        }
        changes::serve_completion(ws, &self.direct.from, completion.clone()).await.map_err(|(status, message)| {
            anyhow::Error::new(crate::node::client::NodeAnswered { node: primary.into(), status, message })
        })
    }
}

struct CompletionMismatch {
    direct: Direct,
    comparisons: std::sync::atomic::AtomicUsize,
    outcomes: Mutex<Vec<bool>>,
}

#[async_trait::async_trait]
impl Sender for CompletionMismatch {
    async fn send(&self, primary: &str, record: &ChangeRecord) -> anyhow::Result<wire::Signed> {
        self.direct.send(primary, record).await
    }

    async fn take_over(&self, primary: &str) -> anyhow::Result<wire::Signed> {
        self.comparisons.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.direct.take_over(primary).await
    }

    async fn complete(&self, primary: &str, completion: &changes::Completion) -> anyhow::Result<wire::Signed> {
        self.outcomes.lock().unwrap().push(completion.retries_exhausted);
        let mut mismatch = completion.clone();
        mismatch.databases.insert("tasks.db".into(), "different".into());
        let ws = &self.direct.primaries.iter().find(|(name, _)| name == primary).unwrap().1;
        changes::serve_completion(ws, "node-p", mismatch).await.map_err(|(status, message)| {
            anyhow::Error::new(crate::node::client::NodeAnswered { node: primary.into(), status, message })
        })
    }
}

regression!(completion_mismatches_stop_after_three_recomparisons_and_can_be_retried, {
    use std::sync::atomic::Ordering;
    let pair = Pair::new(1000).await;
    let sender = CompletionMismatch {
        direct: direct(&pair), comparisons: Default::default(), outcomes: Default::default(),
    };
    for _ in 0..8 {
        assert!(matches!(changes::step(pair.p.path(), &pair.p_local(), &sender, 100).await.unwrap(), changes::Stepped::Holding));
    }
    assert_eq!(sender.comparisons.load(Ordering::Relaxed), 4);
    assert_eq!(*sender.outcomes.lock().unwrap(), [false, false, false, true]);
    let store = super::super::store::open(pair.q.path()).await.unwrap();
    let problems: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM returns WHERE completion_problem IS NOT NULL")
        .fetch_one(&store).await.unwrap();
    assert_eq!(problems, 1);
    changes::retry_completion(pair.p.path()).unwrap();
    assert!(matches!(changes::step(pair.p.path(), &pair.p_local(), &sender, 100).await.unwrap(), changes::Stepped::Holding));
    assert_eq!(*sender.outcomes.lock().unwrap(), [false, false, false, true, false]);
});

async fn settle_three(
    paths: &[PathBuf; 3],
    names: &[&str; 3],
    primary: usize,
    max: usize,
    crash: Option<(usize, changes::EndStep)>,
    unavailable: Option<usize>,
    missing_receipt: Option<&Mutex<bool>>,
) -> bool {
    use super::super::agent::{self, Action};
    if state::returning(&paths[primary]).unwrap().is_some() {
        let sender = Sim {
            nodes: names
                .iter()
                .zip(paths)
                .map(|(n, p)| (n.to_string(), p.clone()))
                .collect(),
            from: names[primary].into(),
        };
        changes::step(
            &paths[primary],
            &Local::load(&paths[primary]).unwrap(),
            &sender,
            max,
        )
        .await
        .unwrap();
    }
    for i in 0..3 {
        if i == primary || unavailable == Some(i) {
            continue;
        }
        let ws = &paths[i];
        if state::returning(ws).unwrap().is_some() {
            let sender = ThreeNodeSender {
                direct: Sim {
                    nodes: names.iter().zip(paths).map(|(n, p)| (n.to_string(), p.clone())).collect(),
                    from: names[i].into(),
                },
                missing_receipt: missing_receipt.filter(|_| i == 0),
            };
            let pool = super::super::store::open(ws).await.unwrap();
            sqlx::query("UPDATE change_records SET attempted_at=NULL WHERE state!='closed'")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
            let result = changes::step_with_end_stops(
                ws,
                &Local::load(ws).unwrap(),
                &sender,
                max,
                &|step| {
                    if crash == Some((i, step)) {
                        anyhow::bail!("injected return-end boundary");
                    }
                    Ok(())
                },
            )
            .await;
            audit_return_state(ws).await;
            match result {
                Err(e) if e.to_string().contains("injected return-end boundary") => return true,
                other => {
                    other.unwrap();
                }
            }

            if std::fs::read_dir(ws.join(changes::NEED_COPY_DIR))
                .map(|mut d| d.next().is_some())
                .unwrap_or(false)
            {
                verified_clone(paths, names, primary, i, false).await;
            }
        }
        agent::step(
            &paths[primary],
            &Local::load(&paths[primary]).unwrap(),
            &NoRunner,
        )
        .await
        .unwrap();
        let mut board = agent::open_records(&paths[primary]).await.unwrap();
        board.sort_by_key(|r| rules::depth(&r.db, &r.table));
        for record in board {
            let token = |m: &Option<Map<String, Value>>| {
                m.as_ref()
                    .and_then(|m| {
                        m.get("body")
                            .or_else(|| m.get("brief"))
                            .or_else(|| m.get("external_id"))
                    })
                    .cloned()
            };
            let different = token(&record.returning_after) != token(&record.primary_now);
            let action = if record.primary_now.is_none() || different {
                if record.options.contains(&Action::InsertAsNew) {
                    Action::InsertAsNew
                } else {
                    Action::KeepPrimary
                }
            } else if record.options.contains(&Action::ApplyUpdate) {
                Action::ApplyUpdate
            } else {
                Action::KeepPrimary
            };
            agent::decide(&paths[primary], &record.id, action)
                .await
                .unwrap();
            audit_return_state(&paths[primary]).await;
        }
        if state::returning(ws).unwrap().is_none() && !changes::report_state(ws).await.0 {
            verified_clone(paths, names, primary, i, false).await;
        }
    }
    false
}

async fn three_node_history(seed: u64) {
    let (kd, _) = key();
    let (a, ka) = node_ws("node-a", &kd, 10000);
    let (b, kb) = node_ws("node-b", &kd, 10000);
    let (c, kc) = node_ws("node-c", &kd, 10000);
    let paths = [
        a.path().to_path_buf(),
        b.path().to_path_buf(),
        c.path().to_path_buf(),
    ];
    let names = ["node-a", "node-b", "node-c"];
    let nodes = [(names[0], &ka), (names[1], &kb), (names[2], &kc)];
    for ws in &paths {
        schema_into(ws, "whatsapp.db").await;
        schema_into(ws, "tasks.db").await;
    }
    let promote = |p: usize, term: u64| {
        for (i, ws) in paths.iter().enumerate() {
            state::store_answer(
                ws,
                &Local::load(ws).unwrap(),
                &answer_now(ws, &kd, names[i], Some(names[p]), term, &nodes),
            )
            .unwrap();
        }
        super::super::beat::record(&paths[p], super::super::beat::Beat::Generations);
    };
    promote(0, 1);
    for ws in &paths {
        audit_return_state(ws).await;
    }
    verified_clone(&paths, &names, 0, 1, seed % 2 == 0).await;
    verified_clone(&paths, &names, 0, 2, false).await;
    // Every pair of nodes once exchanged a clone in an earlier term: the
    // returns here have evidence of a shared base (the rare cases, rule B,
    // a return with no base at all, has its own tests in no_base_tests).
    for (i, ws) in paths.iter().enumerate() {
        for (j, peer) in names.iter().enumerate() {
            if i != j {
                super::super::store::record(ws, peer, "tasks.db", "received", 0, None).await.unwrap();
            }
        }
    }
    let mut tokens = Vec::new();
    let mut tasks = Vec::new();
    let mut sent_tokens = Vec::new();
    let mut rng = Lcg(seed);
    // All three use the same low integer range. A native row is cloned to
    // the third node before its recorded send; the middle primary lacks it.
    for phase in 0..3 {
        let p = phase;
        state::admit_write(&paths[p]).unwrap();
        let count = 1 + rng.next(3);
        for n in 0..count {
            let token = format!("case-{seed}-node-{p}-row-{n}");
            let tid = format!("{:032x}", (seed << 16) + (p as u64) * 256 + n);
            sql(&paths[p].join("memory/whatsapp.db"), &[&format!("INSERT INTO outbound_queue(target,body,source,enqueued_at,status) VALUES('t','{token}','s','now','pending')")]).await;
            let id = scalar(
                &paths[p].join("memory/whatsapp.db"),
                &format!("SELECT id FROM outbound_queue WHERE body='{token}'"),
            )
            .await;
            sql(&paths[p].join("memory/tasks.db"), &[&format!("INSERT INTO tasks(id,title,brief,origin,requested_by,kind,status,created_at,delivery_ref,workdir,run_group) VALUES('{tid}','t','{token}','cli','operator','general','done','now',{id},'/node-{p}/private','{{\"pid\":4242}}')")]).await;
            tokens.push(token.clone());
            tasks.push((tid, token, p));
        }
        for db in ["whatsapp.db", "tasks.db"] {
            fold(&paths[p].join("memory").join(db)).await;
        }
        if phase == 0 {
            verified_clone(&paths, &names, 0, 2, seed % 3 == 0).await;
            if seed % 2 == 0 {
                let base_only = format!("older-third-node-base-{seed}");
                sql(&paths[0].join("memory/whatsapp.db"), &[&format!(
                    "INSERT INTO outbound_queue(target,body,source,enqueued_at,status) VALUES('t','{base_only}','s','now','sent')"
                )]).await;
                fold(&paths[0].join("memory/whatsapp.db")).await;
                verified_clone(&paths, &names, 0, 1, false).await;
                let late = format!("after-the-middle-base-{seed}");
                sql(&paths[0].join("memory/whatsapp.db"), &[&format!(
                    "INSERT INTO outbound_queue(target,body,source,enqueued_at,status) VALUES('t','{late}','s','now','pending')"
                )]).await;
                tokens.push(base_only.clone());
                tokens.push(late);
                sent_tokens.push(base_only);
            }
            // A shared database created only on the isolated writer: the
            // other two primaries explicitly advertise it absent.
            let plain = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(plain.path().join("memory")).unwrap();
            crate::intake::store::open(plain.path())
                .await
                .unwrap()
                .close()
                .await;
            fold(&plain.path().join("memory/intake.db")).await;
            std::fs::copy(
                plain.path().join("memory/intake.db"),
                paths[0].join("memory/intake.db"),
            )
            .unwrap();
            sql(&paths[0].join("memory/intake.db"),&[&format!("INSERT INTO arrivals(id,source,external_id,origin,received_at,state) VALUES({},'test','arrival-{seed}','words','now','started')",7+seed)]).await;
            sql(
                &paths[0].join("memory/tasks.db"),
                &[&format!(
                    "INSERT INTO task_links VALUES('{}','intake','arrival-{}','now')",
                    tasks[0].0,
                    7 + seed
                )],
            )
            .await;
            fold(&paths[0].join("memory/tasks.db")).await;
            fold(&paths[0].join("memory/intake.db")).await;
            // C already received A's outbound snapshot; deliberately do not
            // clone the newly created intake file before the takeover.
            promote(1, 2);
            for ws in &paths {
                audit_return_state(ws).await;
            }
            // A begins its return to B, then C takes over before it ends.
            let sender = Sim {
                nodes: names
                    .iter()
                    .zip(&paths)
                    .map(|(n, p)| (n.to_string(), p.clone()))
                    .collect(),
                from: names[0].into(),
            };
            changes::step(
                &paths[0],
                &Local::load(&paths[0]).unwrap(),
                &sender,
                rng.next(2) as usize,
            )
            .await
            .unwrap();
        } else if phase == 1 {
            promote(2, 3);
            for ws in &paths {
                audit_return_state(ws).await;
            }
        } else {
            let token = tokens[0].clone();
            sql(
                &paths[2].join("memory/whatsapp.db"),
                &[&format!(
                    "UPDATE outbound_queue SET status='sent',sent_at='now' WHERE body='{token}'"
                )],
            )
            .await;
            sent_tokens.push(token);
        }
    }
    let boundary = [
        changes::EndStep::Journal,
        changes::EndStep::ArchivedDb,
        changes::EndStep::Cleared,
    ][(seed % 3) as usize];
    let mut crashed = false;
    let missing_receipt = Mutex::new(false);
    for _ in 0..20 {
        if settle_three(
            &paths,
            &names,
            2,
            1 + rng.next(5) as usize,
            Some((0, boundary)),
            (seed % 2 == 0).then_some(1),
            (seed == 1).then_some(&missing_receipt),
        )
        .await
        {
            crashed = true;
            break;
        }
    }
    assert!(
        crashed,
        "seed {seed}: the real return end reached its crash boundary"
    );
    if seed == 1 {
        assert!(*missing_receipt.lock().unwrap());
    }
    if seed % 2 == 0 {
        assert_eq!(scalar(&paths[2].join("memory/whatsapp.db"), &format!(
            "SELECT COUNT(*) FROM outbound_queue WHERE body='older-third-node-base-{seed}' AND status='sent'"
        )).await, 1, "a row present in the first base reaches the older third node before the return ends");
    }
    // Promotion between the journalled step and its resume: A's current
    // files must survive; C's newer rows return in the other direction.
    promote(0, 4);
    for ws in &paths {
        audit_return_state(ws).await;
    }
    state::admit_write(&paths[0]).unwrap();
    let fresh = format!("new-serving-{seed}");
    sql(&paths[0].join("memory/whatsapp.db"),&[&format!("INSERT INTO outbound_queue(target,body,source,enqueued_at,status) VALUES('t','{fresh}','s','now','pending')")]).await;
    tokens.push(fresh);
    for _ in 0..30 {
        settle_three(&paths, &names, 0, 1 + rng.next(5) as usize, None, None, None).await;
    }
    let final_primary = 0;
    for (i, ws) in paths.iter().enumerate() {
        assert!(
            state::returning(ws).unwrap().is_none(),
            "seed {seed}, {} remains returning",
            names[i]
        );
        assert!(
            changes::report_state(ws).await.0,
            "seed {seed}: clone admission"
        );
    }
    for token in tokens {
        assert_eq!(
            scalar(
                &paths[final_primary].join("memory/whatsapp.db"),
                &format!("SELECT COUNT(*) FROM outbound_queue WHERE body='{token}'")
            )
            .await,
            1,
            "seed {seed}: one logical message"
        );
    }
    for token in sent_tokens {
        assert_eq!(
            scalar(
                &paths[final_primary].join("memory/whatsapp.db"),
                &format!(
                    "SELECT COUNT(*) FROM outbound_queue WHERE body='{token}' AND status='sent'"
                )
            )
            .await,
            1,
            "seed {seed}: recorded send remains sent"
        );
    }
    for (tid, token, writer) in tasks {
        let id = scalar(
            &paths[final_primary].join("memory/tasks.db"),
            &format!("SELECT delivery_ref FROM tasks WHERE id='{tid}'"),
        )
        .await;
        assert_eq!(
            scalar(
                &paths[final_primary].join("memory/whatsapp.db"),
                &format!("SELECT COUNT(*) FROM outbound_queue WHERE id={id} AND body='{token}'")
            )
            .await,
            1,
            "seed {seed}: real parent identity"
        );
        if writer != final_primary {
            let pool = crate::db::open_read_only(&paths[final_primary].join("memory/tasks.db"))
                .await
                .unwrap();
            let local: (Option<String>, Option<String>) =
                sqlx::query_as("SELECT workdir,run_group FROM tasks WHERE id=?1")
                    .bind(&tid)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            pool.close().await;
            assert_eq!(
                local,
                (None, None),
                "seed {seed}: private path and process-reference JSON stay on their node"
            );
        }
    }
    let pool = crate::db::open_read_only(&paths[final_primary].join("memory/tasks.db"))
        .await
        .unwrap();
    let target: String = sqlx::query_scalar("SELECT target FROM task_links WHERE rel='intake'")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    let arrival = scalar(
        &paths[final_primary].join("memory/intake.db"),
        &format!("SELECT id FROM arrivals WHERE external_id='arrival-{seed}'"),
    )
    .await;
    assert_eq!(
        target,
        format!("arrival-{arrival}"),
        "seed {seed}: embedded text reference"
    );
    for i in 1..3 {
        verified_clone(&paths, &names, final_primary, i, false).await;
        for db in ["tasks.db", "whatsapp.db"] {
            assert_eq!(
                super::super::receive::content_sha256(
                    &paths[final_primary]
                        .join(super::super::clone::SENT_DIR)
                        .join(names[i])
                        .join(db)
                )
                .unwrap(),
                super::super::receive::content_sha256(&paths[i].join("memory").join(db)).unwrap(),
                "seed {seed}: verified receiver installs the primary snapshot"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_node_property_over_promotions_clones_and_partial_returns() {
    let cases = std::env::var("NUCLEUS_PROPERTY_CASES")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(25);
    for seed in 1..=cases {
        tokio::time::timeout(Duration::from_secs(180), three_node_history(seed))
            .await
            .unwrap_or_else(|_| panic!("three-node scenario did not finish for seed {seed}"));
    }
}

regression!(
    every_repeated_owner_refusal_reaches_the_operator_after_its_bound,
    {
        let pair = Pair::new(1000).await;
        sql(
            &pair.p.path().join("memory/tasks.db"),
            &[&task_row("invalid-task-id", "done")],
        )
        .await;
        let sender = direct(&pair);
        for attempt in 1..=3 {
            changes::step(pair.p.path(), &pair.p_local(), &sender, 100)
                .await
                .unwrap();
            audit_return_state(pair.p.path()).await;
            audit_return_state(pair.q.path()).await;
            let pool = super::super::store::open(pair.p.path()).await.unwrap();
            let (refusals,rule,state):(i64,String,String)=sqlx::query_as("SELECT refusals,rule,state FROM change_records WHERE json_extract(record,'$.key.id')='invalid-task-id'").fetch_one(&pool).await.unwrap();
            assert_eq!(refusals, attempt);
            assert_eq!(state, "open");
            assert_eq!(rule, if attempt == 3 { "agent" } else { "later-state" });
            sqlx::query("UPDATE change_records SET attempted_at=NULL WHERE state!='closed'")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        changes::step(pair.p.path(), &pair.p_local(), &sender, 100)
            .await
            .unwrap();
        audit_return_state(pair.p.path()).await;
        assert_eq!(
            changes::counts(pair.p.path()).await.waiting,
            1,
            "the refused record reaches waiting-for-operator"
        );
        let board = super::super::agent::open_records(pair.q.path())
            .await
            .unwrap();
        let record = board
            .iter()
            .find(|r| {
                r.returning_after
                    .as_ref()
                    .and_then(|r| r.get("id"))
                    .and_then(|v| v.as_str())
                    == Some("invalid-task-id")
            })
            .unwrap();
        assert!(super::super::agent::decide(
            pair.q.path(),
            &record.id,
            super::super::agent::Action::InsertAsNew
        )
        .await
        .is_err());
        super::super::agent::decide(
            pair.q.path(),
            &record.id,
            super::super::agent::Action::KeepPrimary,
        )
        .await
        .unwrap();
        let pool = super::super::store::open(pair.p.path()).await.unwrap();
        sqlx::query("UPDATE change_records SET attempted_at=NULL")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert_eq!(
            changes::step(pair.p.path(), &pair.p_local(), &sender, 100)
                .await
                .unwrap(),
            Stepped::Ended
        );
        let archive = std::fs::read_dir(pair.p.path().join(changes::RETURNED_DIR))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("records.json");
        let closed: Vec<(String, String, Option<String>, Option<String>)> =
            serde_json::from_slice(&std::fs::read(archive).unwrap()).unwrap();
        assert!(closed.iter().all(|(_, state, _, _)| state == "closed"));
    }
);

regression!(
    an_origin_alias_to_a_deleted_parent_is_not_a_valid_cross_database_reference,
    {
        let pair = Pair::new(1000).await;
        shared_schema(&pair, "whatsapp.db").await;
        let parent = rec(
            "whatsapp.db",
            "outbound_queue",
            json!({"id":7}),
            json!({"id":7,"target":"t","body":"parent","source":"s","enqueued_at":"now","status":"pending"}),
        );
        changes::apply_record_exact(pair.q.path(), &parent)
            .await
            .unwrap();
        sql(
            &pair.q.path().join("memory/whatsapp.db"),
            &["DELETE FROM outbound_queue WHERE id=7"],
        )
        .await;
        let child:ChangeRecord=serde_json::from_value(json!({"id":"04".repeat(16),"db":"tasks.db","table":"tasks","op":"insert","key":{"id":"c".repeat(32)},"before":null,"after":{"id":"c".repeat(32),"title":"fixture","brief":"fixture","origin":"cli","requested_by":"operator","kind":"general","status":"done","created_at":"now","delivery_ref":7},"refs":[{"column":"delivery_ref","target_db":"whatsapp.db","target_table":"outbound_queue","idents":[{"node":{"node":"node-p@0","key":7}}]}]})).unwrap();
        assert!(changes::apply_record_exact(pair.q.path(), &child)
            .await
            .unwrap_err()
            .contains("no longer exists"));
        assert_eq!(
            scalar(
                &pair.q.path().join("memory/tasks.db"),
                "SELECT COUNT(*) FROM tasks WHERE id='cccccccccccccccccccccccccccccccc'"
            )
            .await,
            0
        );
    }
);

regression!(schema_evolution_keeps_a_write_confined_to_a_new_column, {
    let pair = Pair::new(1000).await;
    shared_schema(&pair, "whatsapp.db").await;
    for ws in [pair.p.path(), pair.q.path()] {
        sql(
            &ws.join("memory/tasks.db"),
            &["UPDATE tasks SET status='done'"],
        )
        .await;
    }
    let old = tempfile::tempdir().unwrap();
    let path = old.path().join("tasks.db");
    let pool = crate::db::open(&path).await.unwrap();
    crate::migrate::migrate_steps(&pool, &crate::tasks::MIGRATIONS[..1])
        .await
        .unwrap();
    pool.close().await;
    sql(
        &path,
        &[
            &task_row("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "done"),
            &task_row("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "done"),
        ],
    )
    .await;
    fold(&path).await;
    let kept = pair
        .p
        .path()
        .join(super::super::clone::SENT_DIR)
        .join("node-q/tasks.db");
    std::fs::copy(&path, &kept).unwrap();
    std::fs::copy(&path, pair.q.path().join("memory/tasks.db")).unwrap();
    record_take_over(pair.q.path());
    crate::tasks::open(pair.q.path())
        .await
        .unwrap()
        .close()
        .await;
    let original = super::super::receive::content_sha256(&kept).unwrap();
    let defaulted = super::super::base_schema::prepare(
        pair.p.path(),
        "tasks.db",
        &pair.p.path().join("memory/tasks.db"),
        Base::Kept(kept.clone()),
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    let baseline = match defaulted.base {
        Base::Kept(path) => path,
        other => panic!("the old base migrates: {other:?}"),
    };
    assert!(
        !compare::compare(&baseline, &defaulted.current)
            .await
            .unwrap()
            .iter()
            .any(|row| row.table == "tasks"),
        "migration defaults alone do not create task changes"
    );
    sql(&pair.p.path().join("memory/whatsapp.db"),&["INSERT INTO outbound_queue(id,target,body,source,enqueued_at,status) VALUES(7,'t','new reference','s','now','sent')"]).await;
    sql(
        &pair.p.path().join("memory/tasks.db"),
        &["UPDATE tasks SET delivery_ref=7 WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"],
    )
    .await;
    let source =
        super::super::receive::content_sha256(&pair.p.path().join("memory/tasks.db")).unwrap();
    changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 0)
        .await
        .unwrap();
    let record = records(pair.p.path())
        .await
        .into_iter()
        .find(|r| r.table == "tasks")
        .expect("new-column write is a record");
    assert_eq!(
        record.before.as_ref().unwrap().get("delivery_ref"),
        Some(&json!(null))
    );
    assert_eq!(
        record.after.as_ref().unwrap().get("delivery_ref"),
        Some(&json!(7))
    );
    assert!(
        record.operator_only,
        "schema evolution must not let an ordinary status tie silently discard a new field"
    );
    assert_eq!(
        super::super::receive::content_sha256(&kept).unwrap(),
        original,
        "the kept file is never migrated"
    );
    assert_eq!(
        super::super::receive::content_sha256(&pair.p.path().join("memory/tasks.db")).unwrap(),
        source,
        "the returning file is not migrated either"
    );
    changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 100)
        .await
        .unwrap();
    let mut board = super::super::agent::open_records(pair.q.path())
        .await
        .unwrap();
    board.sort_by_key(|r| rules::depth(&r.db, &r.table));
    for row in board {
        let choice = if row.primary_now.is_none() {
            super::super::agent::Action::InsertAsNew
        } else {
            super::super::agent::Action::ApplyUpdate
        };
        super::super::agent::decide(pair.q.path(), &row.id, choice)
            .await
            .unwrap();
    }
    assert_eq!(
        scalar(
            &pair.q.path().join("memory/tasks.db"),
            "SELECT delivery_ref FROM tasks WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"
        )
        .await,
        7
    );
});

regression!(
    a_base_migration_failure_waits_for_its_own_copy_and_blocks_no_other_comparison,
    {
        let pair = Pair::new(1000).await;
        shared_schema(&pair, "whatsapp.db").await;
        let kept = pair
            .p
            .path()
            .join(super::super::clone::SENT_DIR)
            .join("node-q/tasks.db");
        sql(
            &kept,
            &[
                "DELETE FROM schema_migrations WHERE version>1",
                "DROP TABLE tasks",
            ],
        )
        .await;
        fold(&kept).await;
        let hash = super::super::receive::content_sha256(&kept).unwrap();
        let mut manifest: changes::TakeOverManifest = serde_json::from_slice(
            &std::fs::read(pair.q.path().join(changes::TAKE_OVER_FILE)).unwrap(),
        )
        .unwrap();
        manifest.hashes.insert("tasks.db".into(), hash.clone());
        manifest.databases.insert(
            "tasks.db".into(),
            wire::TakeOverDatabase::Hash {
                sha256: hash.clone(),
            },
        );
        changes::save_promotion(pair.q.path(), &manifest).unwrap();
        sql(&pair.p.path().join("memory/whatsapp.db"),&["INSERT INTO outbound_queue(target,body,source,enqueued_at,status) VALUES('t','another database still compares','s','now','pending')"]).await;
        changes::step(pair.p.path(), &pair.p_local(), &direct(&pair), 0)
            .await
            .unwrap();
        assert!(changes::wants_copy(pair.p.path(), "tasks.db"));
        let outbound = records(pair.p.path())
            .await
            .into_iter()
            .find(|r| r.table == "outbound_queue")
            .unwrap();
        assert!(outbound.operator_only);
        assert_eq!(super::super::receive::content_sha256(&kept).unwrap(), hash);
        assert!(pair
            .p
            .path()
            .join(changes::RETURN_BASE_DIR)
            .join("schema/tasks.db.failed")
            .exists());
    }
);

regression!(an_owning_applier_refuses_an_unknown_column_by_name, {
    let pair = Pair::new(1000).await;
    let mut row = rec(
        "tasks.db",
        "tasks",
        json!({"id":"c".repeat(32)}),
        json!({"id":"c".repeat(32),"kind":"general","title":"t","brief":"b","origin":"cli","requested_by":"operator","status":"done","created_at":"now","future_shared_field":"must not disappear"}),
    );
    row.origin = None;
    let error = changes::apply_record_exact(pair.q.path(), &row)
        .await
        .unwrap_err();
    assert!(error.starts_with("unsupported-column:"));
    assert!(error.contains("future_shared_field"));
    assert_eq!(
        scalar(
            &pair.q.path().join("memory/tasks.db"),
            "SELECT COUNT(*) FROM tasks WHERE id='cccccccccccccccccccccccccccccccc'"
        )
        .await,
        0
    );
});

regression!(a_normalized_primary_copy_keeps_colliding_references_uncertain, {
    let pair=Pair::new(1000).await;shared_schema(&pair,"whatsapp.db").await;
    for (ws,body) in [(pair.p.path(),"returning-parent"),(pair.q.path(),"primary-parent")] {
        sql(&ws.join("memory/whatsapp.db"),&[&format!("INSERT INTO outbound_queue(id,target,body,source,enqueued_at,status) VALUES(7,'t','{body}','s','now','pending')")]).await;
    }
    sql(&pair.p.path().join("memory/tasks.db"),&["UPDATE tasks SET status='done',delivery_ref=7 WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"]).await;
    let copy=pair.p.path().join(changes::COMPARE_DIR).join("whatsapp.db");std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fold(&pair.q.path().join("memory/whatsapp.db")).await;std::fs::copy(pair.q.path().join("memory/whatsapp.db"),&copy).unwrap();
    let mut manifest:changes::TakeOverManifest=serde_json::from_slice(&std::fs::read(pair.q.path().join(changes::TAKE_OVER_FILE)).unwrap()).unwrap();
    manifest.hashes.remove("whatsapp.db");manifest.databases.insert("whatsapp.db".into(),wire::TakeOverDatabase::Unknown);changes::save_promotion(pair.q.path(),&manifest).unwrap();
    changes::step(pair.p.path(),&pair.p_local(),&direct(&pair),0).await.unwrap();
    let task=records(pair.p.path()).await.into_iter().find(|r|r.table=="tasks").unwrap();
    let reference=task.refs.iter().find(|r|r.column=="delivery_ref").unwrap();
    assert!(matches!(reference.idents.as_slice(),[changes::Ident::Node{..}]),"a different primary row under the same integer is never a certain-base reference");
    changes::step(pair.p.path(),&pair.p_local(),&direct(&pair),100).await.unwrap();
    let mut board=super::super::agent::open_records(pair.q.path()).await.unwrap();board.sort_by_key(|r|rules::depth(&r.db,&r.table));
    for row in board {
        let action=if row.table=="outbound_queue"{super::super::agent::Action::InsertAsNew}else{super::super::agent::Action::ApplyUpdate};
        super::super::agent::decide(pair.q.path(),&row.id,action).await.unwrap();
    }
    let id=scalar(&pair.q.path().join("memory/tasks.db"),"SELECT delivery_ref FROM tasks WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'").await;
    assert_eq!(scalar(&pair.q.path().join("memory/whatsapp.db"),&format!("SELECT COUNT(*) FROM outbound_queue WHERE id={id} AND body='returning-parent'")).await,1);
});

regression!(a_group_inverse_refuses_a_parent_referenced_by_a_later_row, {
    let pair = Pair::new(1000).await;
    shared_schema(&pair, "whatsapp.db").await;
    let ws = pair.q.path();
    sql(&ws.join("memory/whatsapp.db"), &[
        "INSERT INTO outbound_queue(id,target,body,source,enqueued_at,status) VALUES(7,'t','parent','s','now','pending')",
    ]).await;
    sql(&ws.join("memory/tasks.db"), &[
        "UPDATE tasks SET delivery_ref=7 WHERE id='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'",
    ]).await;
    let mut parent = rec("whatsapp.db", "outbound_queue", json!({"id":7}), json!({"id":7}));
    parent.op = Op::Delete;
    let mut child = rec("tasks.db", "tasks", json!({"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}), json!({}));
    child.op = Op::Delete;
    child.dependencies = vec![parent];
    let error = changes::check_group_inverse(ws, &child).await.unwrap_err();
    assert!(error.to_string().contains("still refers to whatsapp.db:outbound_queue"));
    assert_eq!(scalar(&ws.join("memory/whatsapp.db"),"SELECT COUNT(*) FROM outbound_queue WHERE id=7").await,1);
});

regression!(a_delayed_reply_with_a_proven_matching_quote_is_marked_in_its_receipt, {
    let pair = Pair::new(1000).await;
    shared_schema(&pair, "whatsapp.db").await;
    let ws = pair.q.path();
    let quote = json!({"key":{"remoteJid":"fixture-chat","id":"same-message"}}).to_string();
    let pool = crate::whatsapp_queue::open(ws).await.unwrap();
    sqlx::query("INSERT INTO outbound_queue (target,body,source,enqueued_at,status,quoted_json)
        VALUES ('fixture-chat','new answer','chat-reply','now','sent',?1)")
        .bind(&quote).execute(&pool).await.unwrap();
    pool.close().await;
    let record = rec("whatsapp.db", "outbound_queue", json!({"id":7}), json!({
        "id":7,"target":"fixture-chat","body":"old answer","source":"chat-reply",
        "enqueued_at":"now","status":"pending","quoted_json":quote
    }));
    let signed = changes::serve(ws, "node-p", record).await.unwrap();
    let decoded: wire::ChangeAnswer = wire::open(&pair.kq.public_key_b64(), InstanceKind::Live, &signed).unwrap();
    assert_eq!(decoded.reason.as_deref(), Some("possible-delayed-reply-duplicate"));
});
