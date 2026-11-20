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

