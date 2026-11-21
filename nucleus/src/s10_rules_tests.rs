//! ADR-049 S10 (a test module of the binary, which has the schema list): every table of every shared database has a rule of the
//! return or the explicit mark "agent" (`core/src/swarm/rules.rs`). The
//! tables come from each store's owner: the registered migrations
//! (`nucleus/src/schemas.rs`) run on a fresh file, the Rust queue tables of
//! `whatsapp.db`, and the WhatsApp package's own `CREATE TABLE` statements.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

async fn tables_of(path: &Path) -> BTreeSet<String> {
    let pool = nucleus_core::db::open_read_only(path).await.unwrap();
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'").fetch_all(&pool).await.unwrap();
    pool.close().await;
    names.into_iter().collect()
}

/// The WhatsApp package's tables by database, from its sources.
fn typescript_tables() -> BTreeMap<&'static str, BTreeSet<String>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp/src");
    let mut out: BTreeMap<&'static str, BTreeSet<String>> = BTreeMap::new();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let p = e.path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".ts") || name.contains(".test.") {
            continue;
        }
        let db = if name.starts_with("docstore") { "documents.db" } else if name == "jobs.ts" { "jobs.db" } else { "whatsapp.db" };
        let text = std::fs::read_to_string(&p).unwrap();
        let mut rest = text.as_str();
        while let Some(i) = rest.find("CREATE TABLE ") {
            let tail = &rest[i + "CREATE TABLE ".len()..];
            let tail = tail.strip_prefix("IF NOT EXISTS ").unwrap_or(tail);
            let t: String = tail.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            if !t.is_empty() && t != "t" {
                out.entry(db).or_default().insert(t);
            }
            rest = &rest[i + 1..];
        }
    }
    out
}

#[tokio::test]
async fn every_shared_table_has_a_rule_or_the_agent_mark() {
    let d = tempfile::tempdir().unwrap();
    let mut by_db: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let shared: BTreeSet<&str> = nucleus_core::swarm::shared::shared_names().collect();
    // The registered migrations, on fresh files.
    for (i, s) in crate::schemas::ALL.iter().enumerate() {
        let name = s.db.trim_start_matches("memory/");
        if !shared.contains(name) {
            continue;
        }
        let path = d.path().join(format!("{i}-{name}"));
        let pool = nucleus_core::db::open(&path).await.unwrap();
        nucleus_core::migrate::migrate_steps(&pool, s.migrations).await.unwrap();
        pool.close().await;
        by_db.entry(name.to_string()).or_default().extend(tables_of(&path).await);
    }
    // The Rust queue tables of whatsapp.db.
    let ws = d.path().join("ws");
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    nucleus_core::whatsapp_queue::open(&ws).await.unwrap().close().await;
    by_db.entry("whatsapp.db".into()).or_default().extend(tables_of(&ws.join("memory/whatsapp.db")).await);
    for (db, ts) in typescript_tables() {
        by_db.entry(db.to_string()).or_default().extend(ts);
    }
    // Every shared database exists in the inventory.
    for db in &shared {
        assert!(by_db.contains_key(*db), "{db}: no table found for a shared database");
    }
    let mut missing = Vec::new();
    for (db, tables) in &by_db {
        for t in tables {
            if nucleus_core::swarm::rules::ignored(t) {
                continue;
            }
            if nucleus_core::swarm::rules::rule_of(db, t).is_none() {
                missing.push(format!("{db}:{t}"));
            }
        }
    }
    assert!(missing.is_empty(), "shared tables without a rule or the agent mark: {}", missing.join(" "));
    // Every listed rule names a table that exists.
    let gone: Vec<String> = nucleus_core::swarm::rules::RULES
        .iter()
        .filter(|r| !by_db.get(r.db).is_some_and(|t| t.contains(r.table)))
        .map(|r| format!("{}:{}", r.db, r.table))
        .collect();
    assert!(gone.is_empty(), "the rules name tables that do not exist: {}", gone.join(" "));
}

/// Every rule states its reason, and the notes' rules table has its row.
#[test]
fn every_rule_has_a_reason_and_a_row_in_the_notes() {
    let notes = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/ADR-049-implementation-notes.md")).unwrap();
    let section = notes.split("## Package S10: the return of a node").nth(1).expect("the S10 notes section");
    for r in nucleus_core::swarm::rules::RULES {
        assert!(!r.why.trim().is_empty(), "{}:{} has no reason", r.db, r.table);
        let row = format!("| {} | `{}` | {} |", r.db, r.table, r.rule.notes_word());
        assert!(section.contains(&row), "the notes have no row {row}");
    }
}


/// Every column of every shared table: (db, table) → [(column, declared
/// reference target table)]. The WhatsApp package's `CREATE TABLE`
/// statements are run on a scratch file.
pub(crate) async fn all_columns(d: &Path) -> BTreeMap<(String, String), Vec<(String, Option<String>)>> {
    let mut out: BTreeMap<(String, String), Vec<(String, Option<String>)>> = BTreeMap::new();
    let shared: BTreeSet<&str> = nucleus_core::swarm::shared::shared_names().collect();
    let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
    for (i, s) in crate::schemas::ALL.iter().enumerate() {
        let name = s.db.trim_start_matches("memory/");
        if !shared.contains(name) {
            continue;
        }
        let path = d.join(format!("c{i}-{name}"));
        let pool = nucleus_core::db::open(&path).await.unwrap();
        nucleus_core::migrate::migrate_steps(&pool, s.migrations).await.unwrap();
        pool.close().await;
        files.push((name.to_string(), path));
    }
    let ws = d.join("cws");
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    nucleus_core::whatsapp_queue::open(&ws).await.unwrap().close().await;
    files.push(("whatsapp.db".into(), ws.join("memory/whatsapp.db")));
    // The WhatsApp package's statements.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp/src");
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let p = e.path();
        let fname = p.file_name().unwrap().to_string_lossy().into_owned();
        if !fname.ends_with(".ts") || fname.contains(".test.") {
            continue;
        }
        let db = if fname.starts_with("docstore") { "documents.db" } else if fname == "jobs.ts" { "jobs.db" } else { "whatsapp.db" };
        let text = std::fs::read_to_string(&p).unwrap();
        let path = d.join(format!("ts-{fname}.db"));
        let pool = nucleus_core::db::open(&path).await.unwrap();
        let mut rest = text.as_str();
        while let Some(i) = rest.find("CREATE TABLE ") {
            let tail = &rest[i..];
            // The statement up to its matching closing parenthesis.
            let mut depth = 0;
            let mut end = None;
            for (k, c) in tail.char_indices() {
                if c == '(' {
                    depth += 1;
                } else if c == ')' {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(k + 1);
                        break;
                    }
                }
            }
            if let Some(e) = end {
                let stmt = tail[..e].replace("CREATE TABLE IF NOT EXISTS", "CREATE TABLE IF NOT EXISTS").replace("${", "x_");
                let stmt = stmt.replacen("CREATE TABLE ", "CREATE TABLE IF NOT EXISTS ", 1).replace("IF NOT EXISTS IF NOT EXISTS", "IF NOT EXISTS");
                if !stmt.contains("${") && !stmt.starts_with("CREATE TABLE IF NOT EXISTS t ") {
                    sqlx::query(&stmt).execute(&pool).await.unwrap_or_else(|error|panic!("{fname}: inventory statement must be readable: {error}; {stmt}"));
                }
            }
            rest = &rest[i + 1..];
        }
        pool.close().await;
        files.push((db.to_string(), path));
    }
    for (db, path) in files {
        let pool = nucleus_core::db::open_read_only(&path).await.unwrap();
        let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'").fetch_all(&pool).await.unwrap();
        for t in tables {
            if nucleus_core::swarm::rules::ignored(&t) || t == "t" {
                continue;
            }
            let cols: Vec<String> = sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{t}')")).fetch_all(&pool).await.unwrap_or_default();
            let fks: Vec<(String, String)> = sqlx::query_as(&format!("SELECT \"from\", \"table\" FROM pragma_foreign_key_list('{t}')")).fetch_all(&pool).await.unwrap_or_default();
            let e = out.entry((db.clone(), t.clone())).or_default();
            for c in cols {
                if e.iter().any(|(x, _)| *x == c) {
                    continue;
                }
                let fk = fks.iter().find(|(f, _)| *f == c).map(|(_, to)| to.clone());
                e.push((c, fk));
            }
        }
        pool.close().await;
    }
    out
}

/// Fix round of S10 (H1, H6, M2): every column that a declared key or its
/// name marks as a reference is in `rules::REFS` or `rules::NOT_REFS`, every
/// declared foreign key is in `REFS`, and every column whose name marks it as
/// machine-local is in `MACHINE_LOCAL` or `NOT_MACHINE_LOCAL`. Candidates
/// come from the schemas: declared foreign keys and the names `*_id`,
/// `*_ids`, `*_ref`, `*_by`, `*_key`; the ids a scan cannot find (inside
/// JSON or prefixed text) are listed in `REFS` by hand (`news.briefs.item_ids`,
/// `intake.assignments.started_ref`, `item_key`).
#[tokio::test]
async fn every_reference_and_machine_local_column_is_listed() {
    use nucleus_core::swarm::rules::{MACHINE_LOCAL, NOT_MACHINE_LOCAL, NOT_REFS, REFS};
    let d = tempfile::tempdir().unwrap();
    let mut missing = Vec::new();
    for ((db, t), cols) in all_columns(d.path()).await {
        for (c, fk) in cols {
            let n = c.as_str();
            let listed = REFS.iter().any(|r| r.db == db && r.table == t && r.column == n);
            if let Some(target) = &fk {
                if !REFS.iter().any(|r| r.db == db && r.table == t && r.column == n && r.target_table == target) {
                    missing.push(format!("{db}:{t}.{c} (declared reference to {target}) is not in REFS"));
                }
                continue;
            }
            let named = n.ends_with("_id") || n.ends_with("_ids") || n.ends_with("_ref") || n.ends_with("_by") || n.ends_with("_key");
            let excused = NOT_REFS.iter().any(|(k, _)| *k == n || *k == format!("{t}.{c}"));
            if named && !listed && !excused {
                missing.push(format!("{db}:{t}.{c} looks like a reference and is in neither REFS nor NOT_REFS"));
            }
            let local = ["pid", "tmux", "window", "transcript", "socket"].iter().any(|w| n.contains(w)) || n.ends_with("session_id") || n.ends_with("_path");
            let in_local = MACHINE_LOCAL.iter().any(|(dd, tt, cs)| *dd == db && *tt == t && cs.contains(&n));
            let not_local = NOT_MACHINE_LOCAL.iter().any(|(k, _)| *k == n);
            if local && !in_local && !not_local {
                missing.push(format!("{db}:{t}.{c} looks machine-local and is in neither MACHINE_LOCAL nor NOT_MACHINE_LOCAL"));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// Value inventory, independent of column names: equality, prefixed text,
/// and recursively decoded JSON are checked against fixture row keys. The
/// schema walk visits every column, including columns with no stored value;
/// the nonempty fixtures below are deliberately independent of REFS.
#[tokio::test]
async fn every_column_value_is_scanned_for_embedded_keys_and_machine_state() {
    tokio::time::timeout(std::time::Duration::from_secs(90),async {
        use serde_json::{json,Value};
        use nucleus_core::swarm::rules::{REFS,NOT_REFS,MACHINE_LOCAL,NOT_MACHINE_LOCAL};
        let fixtures=vec![
            ("intake.db","arrivals",json!({"id":713,"external_id":"source-713","event_id":917})),
            ("tasks.db","tasks",json!({"id":"task-key-fixture","parent_id":"parent-key-fixture","delivery_ref":811,"delivery_inbox_ref":823,"workdir":"/node-fixture/private/work","run_group":"{\"pid\":4242,\"pgid\":4242}"})),
            ("tasks.db","task_links",json!({"task_id":"task-key-fixture","rel":"intake","target":"arrival-713"})),
            ("work.db","events",json!({"id":917,"external_id":"source-event-917"})),
            ("intake.db","assignments",json!({"arrival_id":713,"started_ref":"run:919"})),
            ("news.db","items",json!({"id":"item-key-fixture","source_id":929})),
            ("news.db","briefs",json!({"run_id":"fetch-key-fixture","item_ids":"[\"item-key-fixture\"]"})),
            ("news.db","votes",json!({"item_id":"item-key-fixture","reason_key":"reason-word"})),
            ("skill_learner.db","skill_uses",json!({"task_id":"task-key-fixture","session_id":"local-transcript-fixture"})),
            ("work.db","items",json!({"run_id":919,"current_task_id":"task-key-fixture","clone_path":"/node-fixture/private/clone"})),
            ("whatsapp.db","outbound_queue",json!({"id":811,"media_path":"/node-fixture/private/media"})),
            ("whatsapp.db","session_inbox",json!({"id":823,"reply_outbound_id":811})),
        ];
        let keys=vec![json!(713),json!(917),json!(919),json!(929),json!(811),json!(823),json!("task-key-fixture"),json!("parent-key-fixture"),json!("item-key-fixture"),json!("fetch-key-fixture")];
        fn contains(value:&Value,key:&Value)->bool {
            if value==key{return true;}
            match value {
                Value::String(s)=> {
                    if let Ok(json)=serde_json::from_str::<Value>(s) {if &json!=value && contains(&json,key){return true;}}
                    let word=key.as_str().map(String::from).unwrap_or_else(||key.to_string());
                    s.match_indices(&word).any(|(at,_)| {
                        let alnum=|b:u8|b.is_ascii_alphanumeric()||b==b'_';
                        (at==0 || !alnum(s.as_bytes()[at-1])) && (at+word.len()==s.len() || !alnum(s.as_bytes()[at+word.len()]))
                    })
                }
                Value::Array(a)=>a.iter().any(|v|contains(v,key)),
                Value::Object(m)=>m.values().any(|v|contains(v,key)),
                _=>false,
            }
        }
        let d=tempfile::tempdir().unwrap();let schema=all_columns(d.path()).await;
        let mut missing=Vec::new();let mut visited=0;let mut values=0;
        for ((db,table),columns) in &schema {
            for (column,_) in columns {
                visited+=1;
                for (_,_,row) in fixtures.iter().filter(|(d,t,_)|d==db && t==table) {
                    let Some(value)=row.get(column) else{continue};values+=1;
                    let listed=REFS.iter().any(|r|r.db==db && r.table==table && r.column==column);
                    let own=column=="id" || (table=="briefs" && column=="run_id");
                    let excused=NOT_REFS.iter().any(|(c,_)|*c==column || *c==format!("{table}.{column}"));
                    if !own && !listed && !excused && keys.iter().any(|key|contains(value,key)) {missing.push(format!("{db}:{table}.{column}: embedded row key"));}
                    let text=value.to_string();
                    let machine=text.contains("/node-fixture/") || text.contains("\\\"pid\\\"") || text.contains("\\\"pgid\\\"");
                    let listed_local=MACHINE_LOCAL.iter().any(|(d,t,cols)|*d==db && *t==table && cols.contains(&column.as_str()));
                    let excused_local=NOT_MACHINE_LOCAL.iter().any(|(c,_)|*c==column);
                    if machine && !listed_local && !excused_local {missing.push(format!("{db}:{table}.{column}: machine value"));}
                }
            }
        }
        assert!(visited>400 && values>20,"the actual registered schemas and the nonempty fixtures were scanned: {visited}/{values}");
        assert!(missing.is_empty(),"unlisted values: {}",missing.join("\n"));
        // These values defeat the old *_id/*_path heuristics. Removing the
        // listed entries must therefore be caught by this scan's predicates.
        assert!(contains(&json!("arrival-713"),&json!(713)));
        assert!(contains(&json!("{\"nested\":[\"item-key-fixture\"]}"),&json!("item-key-fixture")));
        assert!(REFS.iter().any(|r|r.db=="tasks.db" && r.table=="task_links" && r.column=="target"));
        println!("value inventory: {visited} schema columns visited, {values} nonempty fixture cells; opaque prose and source payloads require the manual audit recorded in the notes");
    }).await.expect("value-inventory time limit");
}

#[tokio::test]
async fn json_references_follow_the_actual_alias_through_a_third_nodes_clone() {
    use nucleus_core::swarm::{changes::{self,Applier,ChangeRecord,Applied},rules::Rule};
    use serde_json::json;
    let cases=std::env::var("NUCLEUS_PROPERTY_CASES").ok().and_then(|s|s.parse::<u64>().ok()).unwrap_or(25);
    tokio::time::timeout(std::time::Duration::from_secs(60+cases*3),async {
        for seed in 1..=cases {
            let a=tempfile::tempdir().unwrap();let b=tempfile::tempdir().unwrap();let c=tempfile::tempdir().unwrap();
            for ws in [a.path(),b.path(),c.path()] {std::fs::create_dir_all(ws.join("memory")).unwrap();}
            let mut old_ids=Vec::new();let mut new_ids=Vec::new();
            for ws in [a.path(),b.path()] {
                let pool=nucleus_core::db::open(&ws.join("memory/news.db")).await.unwrap();
                nucleus_core::migrate::migrate(&pool,&news_fetcher::store::SCHEMA).await.unwrap();
                sqlx::query("INSERT INTO sources(id,name,url) VALUES(1,'fixture','https://source.invalid')").execute(&pool).await.unwrap();
                pool.close().await;
            }
            let pool=nucleus_core::db::open(&b.path().join("memory/news.db")).await.unwrap();
            for index in 0..1+seed%3 {
                let old=format!("old-item-{seed}-{index}");let new=format!("primary-item-{seed}-{index}");let url=format!("https://item.invalid/{index}");
                sqlx::query("INSERT INTO items(id,source_id,url,canonical_url,title,published_at,published_date,fetched_at,fetch_date) VALUES(?1,1,?2,?2,'t','now','today','now','today')").bind(&new).bind(&url).execute(&pool).await.unwrap();
                let mut item:ChangeRecord=serde_json::from_value(json!({"id":format!("natural-item-alias-{seed}-{index}"),"db":"news.db","table":"items","op":"insert","key":{"id":old},"before":null,"after":{"id":old,"source_id":1,"url":url,"canonical_url":url,"title":"t","published_at":"now","published_date":"today","fetched_at":"now","fetch_date":"today"},"origin":{"node":"node-a@0","key":{"id":old}}})).unwrap();
                item.here=Some("node-b@0".into());
                // The source file exists separately, with the old key.
                news_fetcher::store::ChangeApplier.apply(a.path(),&item,Rule::Exact).await.unwrap();
                assert_eq!(changes::apply_with(&pool,&item,Rule::KeptBy(&["canonical_url"]),&|_|Ok(())).await.unwrap(),Applied::NewId{old:old.clone(),new:new.clone()});
                old_ids.push(old);new_ids.push(new);
            }
            sqlx::query("INSERT INTO fetcher_runs(run_id,started_at) VALUES('fixture-run','now')").execute(&pool).await.unwrap();pool.close().await;
            let refs:Vec<_>=old_ids.iter().map(|id|json!({"node":{"node":"node-a@0","key":id}})).collect();
            let mut brief:ChangeRecord=serde_json::from_value(json!({"id":format!("brief-with-json-ref-{seed}"),"db":"news.db","table":"briefs","op":"insert","key":{"run_id":"fixture-run"},"before":null,"after":{"run_id":"fixture-run","created_at":"now","text":"fixture","item_ids":serde_json::to_string(&old_ids).unwrap()},"refs":[{"column":"item_ids","target_db":"news.db","target_table":"items","idents":refs}]})).unwrap();
            // Briefs remain primary-owned derived data in automatic returns;
            // this explicit operator application exercises the real owner.
            news_fetcher::store::ChangeApplier.apply(b.path(),&brief,Rule::Exact).await.unwrap();
            let pool=nucleus_core::db::open(&b.path().join("memory/news.db")).await.unwrap();
            sqlx::query("VACUUM INTO ?1").bind(c.path().join("memory/news.db").to_str().unwrap()).execute(&pool).await.unwrap();pool.close().await;
            brief.op=nucleus_core::swarm::compare::Op::Update;brief.id=format!("third-node-json-update-{seed}");
            news_fetcher::store::ChangeApplier.apply(c.path(),&brief,Rule::Exact).await.unwrap();
            let pool=nucleus_core::db::open_read_only(&c.path().join("memory/news.db")).await.unwrap();
            let ids:String=sqlx::query_scalar("SELECT item_ids FROM briefs WHERE run_id='fixture-run'").fetch_one(&pool).await.unwrap();pool.close().await;
            assert_eq!(serde_json::from_str::<Vec<String>>(&ids).unwrap(),new_ids,"seed {seed}: every JSON reference follows its alias after a third-file clone");
        }
        println!("JSON owner property: {cases} cases, three separate source/import/clone files, 1-3 aliases per JSON array");
    }).await.expect("JSON owner property time limit");
}

#[tokio::test]
async fn reminder_decisions_and_undo_cannot_rewind_a_recorded_fire() {
    tokio::time::timeout(std::time::Duration::from_secs(60),async {
        use nucleus_core::swarm::{agent::{self,Action},changes::{self,Applier,ChangeRecord},rules::Rule};
        use serde_json::json;
        changes::register(std::sync::Arc::new(reminders::store::ChangeApplier));
        let d=tempfile::tempdir().unwrap();std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool=reminders::store::open(&d.path().join("memory/reminders.db")).await.unwrap();
        sqlx::query("INSERT INTO reminders(id,body,status,next_fire_at,created_at) VALUES(7,'fixture','active','2030-01-01T12:00:00Z','now')").execute(&pool).await.unwrap();pool.close().await;
        let record:ChangeRecord=serde_json::from_value(json!({"id":"fired-reminder-choice","db":"reminders.db","table":"reminders","op":"update","key":{"id":7},"before":null,"after":{"id":7,"body":"fixture","status":"fired","next_fire_at":null,"last_fired_at":"2030-01-01T12:00:00Z","created_at":"now"}})).unwrap();
        assert!(agent::options(d.path(),&record,true).await.unwrap().iter().all(|p|p.action==Action::AskOperator));
        let plan=agent::options(d.path(),&record,false).await.unwrap().into_iter().find(|p|p.action==Action::ApplyUpdate).unwrap();
        assert!(plan.cannot_undo.is_some());
        reminders::store::ChangeApplier.apply(d.path(),plan.forward.as_ref().unwrap(),Rule::Exact).await.unwrap();
        assert!(reminders::store::ChangeApplier.apply(d.path(),plan.inverse.as_ref().unwrap(),Rule::Exact).await.unwrap_err().contains("terminal-state floor"));
        // A repeating reminder stays active after a fire: its schedule slot
        // and recorded fire must also survive exact decisions.
        let pool=reminders::store::open(&d.path().join("memory/reminders.db")).await.unwrap();
        sqlx::query("UPDATE reminders SET status='active',cron='0 12 * * *',next_fire_at='2030-01-02T12:00:00Z' WHERE id=7").execute(&pool).await.unwrap();pool.close().await;
        let mut old=record.clone();old.id="repeat-slot-rewind".into();old.after.as_mut().unwrap().insert("status".into(),json!("active"));old.after.as_mut().unwrap().insert("next_fire_at".into(),json!("2030-01-01T12:00:00Z"));
        assert!(!agent::options(d.path(),&old,false).await.unwrap().iter().any(|p|p.action==Action::ApplyUpdate));
        assert!(reminders::store::ChangeApplier.apply(d.path(),&old,Rule::Exact).await.unwrap_err().contains("schedule slot"));
    }).await.expect("reminder floor time limit");
}

#[tokio::test]
async fn a_partially_applied_dependency_group_keeps_its_journal_and_has_an_operator_exit() {
    tokio::time::timeout(std::time::Duration::from_secs(60),async {
        use nucleus_core::swarm::{agent::{self,Action},changes::{self,ChangeRecord}};
        use serde_json::json;
        changes::register(std::sync::Arc::new(news_fetcher::store::ChangeApplier));
        let d=tempfile::tempdir().unwrap();std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool=nucleus_core::db::open(&d.path().join("memory/news.db")).await.unwrap();
        nucleus_core::migrate::migrate(&pool,&news_fetcher::store::SCHEMA).await.unwrap();
        sqlx::query("INSERT INTO sources(id,name,url) VALUES(7,'primary source','https://primary.invalid')").execute(&pool).await.unwrap();pool.close().await;
        let source=json!({"id":"01".repeat(16),"db":"news.db","table":"sources","op":"insert","key":{"id":7},"before":null,"after":{"id":7,"name":"returning source","url":"https://returning.invalid","kind":"feed","enabled":1},"origin":{"node":"node-a@0","key":{"id":7}}});
        let item=json!({"id":"02".repeat(16),"db":"news.db","table":"items","op":"insert","key":{"id":"returning-item"},"before":null,"after":{"id":"returning-item","source_id":7,"url":"https://item.invalid","canonical_url":"https://item.invalid","title":"fixture","published_at":"now","published_date":"today","fetched_at":"now","fetch_date":"today"},"origin":{"node":"node-a@0","key":{"id":"returning-item"}},"refs":[{"column":"source_id","target_db":"news.db","target_table":"sources","idents":[{"node":{"node":"node-a@0","key":7}}]}],"dependencies":[source]});
        let record:ChangeRecord=serde_json::from_value(json!({"id":"03".repeat(16),"db":"news.db","table":"votes","op":"insert","key":{"vote_id":"returning-vote"},"before":null,"after":{"vote_id":"returning-vote","item_id":"returning-item","vote":4,"origin":"fixture","created_at":"now"},"operator_only":true,"origin":{"node":"node-a@0","key":{"vote_id":"returning-vote"}},"refs":[{"column":"item_id","target_db":"news.db","target_table":"items","idents":[{"node":{"node":"node-a@0","key":"returning-item"}}]}],"dependencies":[item]})).unwrap();
        agent::hold(d.path(),"node-a",&record).await.unwrap();
        assert!(agent::decide(d.path(),&record.id,Action::InsertAsNew).await.is_err(),"the owner's vote constraint refuses after its valid parents committed");
        let pool=nucleus_core::db::open_read_only(&d.path().join("memory/news.db")).await.unwrap();
        let source_id:i64=sqlx::query_scalar("SELECT source_id FROM items WHERE id='returning-item'").fetch_one(&pool).await.unwrap();
        assert_ne!(source_id,7);pool.close().await;
        // Retrying uses the exact stored outcome ids, so parents stay once.
        assert!(agent::decide(d.path(),&record.id,Action::InsertAsNew).await.is_err());
        agent::decide(d.path(),&record.id,Action::KeepPrimary).await.unwrap();
        let history=agent::decision_history(d.path()).await.unwrap();
        let saved=history.iter().find(|h|h.id==record.id).unwrap();
        assert!(saved.cannot_undo.is_some());assert!(saved.evidence.as_ref().unwrap().contains("retained_partial_journal"));
        assert!(agent::undo(d.path(),&record.id).await.unwrap_err().to_string().contains("cannot be undone"));
        let pool=nucleus_core::db::open_read_only(&d.path().join("memory/news.db")).await.unwrap();
        let counts:(i64,i64,i64)=sqlx::query_as("SELECT (SELECT COUNT(*) FROM sources),(SELECT COUNT(*) FROM items),(SELECT COUNT(*) FROM votes)").fetch_one(&pool).await.unwrap();pool.close().await;
        assert_eq!(counts,(2,1,0));
    }).await.expect("partial group time limit");
}
