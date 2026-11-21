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
                let _ = sqlx::query(&stmt).execute(&pool).await;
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
