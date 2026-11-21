//! The comparison of a returning node's database with its base (ADR-049
//! §2.5 step 1, package S10, ruling D-S10.3 after fact F2).
//!
//! `sqldiff` compares two files with no common base, needs `--primarykey`
//! for tables without an integer key and skips the full-text tables in its
//! default build, so the comparison is Rust code: both files are read, and
//! for every table of the current file each row is matched by its key (the
//! declared primary key, or the rowid; every column for a `WITHOUT ROWID`
//! table without one). The result is the changes of the current file since
//! the base: rows inserted, updated and deleted, with both versions.
//! Virtual tables and their shadow tables are indexes of other rows and are
//! not compared ([`super::rules::ignored`]).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::{Column, ConnectOptions, Connection, Row, SqliteConnection, TypeInfo, ValueRef};

/// The kind of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Insert,
    Update,
    Delete,
}

impl Op {
    pub fn word(&self) -> &'static str {
        match self {
            Op::Insert => "insert",
            Op::Update => "update",
            Op::Delete => "delete",
        }
    }
}

/// One changed row.
#[derive(Debug, Clone, PartialEq)]
pub struct Diff {
    pub table: String,
    pub op: Op,
    /// The key columns and their values.
    pub key: Map<String, Value>,
    /// The base's row (update, delete).
    pub before: Option<Map<String, Value>>,
    /// The current row (insert, update).
    pub after: Option<Map<String, Value>>,
}

pub(crate) async fn open_ro(path: &Path) -> Result<SqliteConnection> {
    use std::str::FromStr;
    sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5))
        .connect()
        .await
        .with_context(|| format!("opening {} read-only", path.display()))
}

/// A cell as JSON: integers and reals as numbers, text as a string, a blob
/// as `{"$blob": "<hex>"}`, NULL as null.
fn cell(row: &sqlx::sqlite::SqliteRow, i: usize) -> Value {
    let raw = match row.try_get_raw(i) {
        Ok(r) => r,
        Err(_) => return Value::Null,
    };
    if raw.is_null() {
        return Value::Null;
    }
    match raw.type_info().name() {
        "INTEGER" => row.try_get::<i64, _>(i).map(Value::from).unwrap_or(Value::Null),
        "REAL" => row.try_get::<f64, _>(i).ok().and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null),
        "BLOB" => {
            let b: Vec<u8> = row.try_get(i).unwrap_or_default();
            serde_json::json!({ "$blob": b.iter().map(|x| format!("{x:02x}")).collect::<String>() })
        }
        _ => row.try_get::<String, _>(i).map(Value::from).unwrap_or(Value::Null),
    }
}

/// The tables to compare in a file: ordinary tables, not virtual ones, not
/// ignored ones.
pub async fn tables(conn: &mut SqliteConnection) -> Result<Vec<String>> {
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND (sql IS NULL OR sql NOT LIKE 'CREATE VIRTUAL%') ORDER BY name")
            .fetch_all(&mut *conn)
            .await?;
    Ok(names.into_iter().filter(|n| !super::rules::ignored(n) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).collect())
}

/// The key columns of `table`: the primary key, or `rowid`, or every column
/// of a `WITHOUT ROWID` table without one.
pub(crate) async fn key_columns(conn: &mut SqliteConnection, table: &str) -> Result<(Vec<String>, bool)> {
    let info: Vec<(String, i64)> = sqlx::query_as(&format!("SELECT name, pk FROM pragma_table_info('{table}') ORDER BY pk"))
        .fetch_all(&mut *conn)
        .await?;
    let mut pk: Vec<String> = info.iter().filter(|(_, p)| *p > 0).map(|(n, _)| n.clone()).collect();
    if !pk.is_empty() {
        return Ok((pk, false));
    }
    let sql: Option<String> = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = ?1").bind(table).fetch_optional(&mut *conn).await?.flatten();
    if sql.is_some_and(|s| s.to_uppercase().contains("WITHOUT ROWID")) {
        pk = info.into_iter().map(|(n, _)| n).collect();
        return Ok((pk, false));
    }
    Ok((vec!["rowid".into()], true))
}

/// Every row of `table` keyed by its key's JSON text.
pub(crate) async fn rows(conn: &mut SqliteConnection, table: &str, key: &[String], rowid: bool) -> Result<BTreeMap<String, (Map<String, Value>, Map<String, Value>)>> {
    let select = if rowid { format!("SELECT rowid AS rowid, * FROM \"{table}\"") } else { format!("SELECT * FROM \"{table}\"") };
    let all = sqlx::query(&select).fetch_all(&mut *conn).await?;
    let mut out = BTreeMap::new();
    for row in &all {
        let mut m = Map::new();
        for (i, c) in row.columns().iter().enumerate() {
            m.insert(c.name().to_string(), cell(row, i));
        }
        let mut k = Map::new();
        for c in key {
            k.insert(c.clone(), m.get(c).cloned().unwrap_or(Value::Null));
        }
        if rowid {
            m.remove("rowid");
        }
        out.insert(serde_json::to_string(&k)?, (k, m));
    }
    Ok(out)
}

/// The changes of `current` since `base`, table by table. A table missing
/// from `base` counts as empty there.
/// One row of `table` by its single key column, as column → value.
pub async fn row_by(conn: &mut SqliteConnection, table: &str, pk: &str, v: &Value) -> Option<Map<String, Value>> {
    use sqlx::{Column, Row};
    let sql = format!("SELECT * FROM \"{table}\" WHERE \"{pk}\" = ?1");
    let row = bind_value(sqlx::query(&sql), v).fetch_optional(&mut *conn).await.ok().flatten()?;
    Some(row.columns().iter().enumerate().map(|(i, c)| (c.name().to_string(), cell(&row, i))).collect())
}

pub async fn compare(base: &Path, current: &Path) -> Result<Vec<Diff>> {
    let mut cur = open_ro(current).await?;
    let mut old = open_ro(base).await?;
    let base_tables = tables(&mut old).await?;
    let mut out = Vec::new();
    for t in tables(&mut cur).await? {
        let (key, rowid) = key_columns(&mut cur, &t).await?;
        let now = rows(&mut cur, &t, &key, rowid).await?;
        let then = if base_tables.contains(&t) { rows(&mut old, &t, &key, rowid).await.unwrap_or_default() } else { BTreeMap::new() };
        // Known migration defaults have already been materialised in the
        // private snapshots. A missing column here is data uncertainty, not
        // permission to ignore a value.
        for (k, (keymap, row)) in &now {
            match then.get(k) {
                None => out.push(Diff { table: t.clone(), op: Op::Insert, key: keymap.clone(), before: None, after: Some(row.clone()) }),
                Some((_, b)) if row != b => out.push(Diff { table: t.clone(), op: Op::Update, key: keymap.clone(), before: Some(b.clone()), after: Some(row.clone()) }),
                Some(_) => {}
            }
        }
        for (k, (keymap, row)) in &then {
            if !now.contains_key(k) {
                out.push(Diff { table: t.clone(), op: Op::Delete, key: keymap.clone(), before: Some(row.clone()), after: None });
            }
        }
    }
    cur.close().await.ok();
    old.close().await.ok();
    Ok(out)
}

/// Package S11: each table's depth in its foreign keys (0: it names no
/// other table; a child is one more than its deepest parent), so records of
/// a parent are applied before its children's (a parent's new id is known
/// when a child names it).
pub async fn depths(path: &Path) -> Result<BTreeMap<String, i64>> {
    let mut conn = open_ro(path).await?;
    let mut parents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in tables(&mut conn).await? {
        let ps: Vec<String> = sqlx::query_scalar(&format!("SELECT \"table\" FROM pragma_foreign_key_list('{t}')")).fetch_all(&mut conn).await.unwrap_or_default();
        parents.insert(t, ps.into_iter().filter(|p| p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).collect());
    }
    conn.close().await.ok();
    fn depth(t: &str, parents: &BTreeMap<String, Vec<String>>, seen: &mut Vec<String>) -> i64 {
        if seen.iter().any(|s| s == t) || seen.len() > 8 {
            return 0;
        }
        seen.push(t.to_string());
        let d = parents.get(t).map(|ps| ps.iter().filter(|p| *p != t).map(|p| 1 + depth(p, parents, seen)).max().unwrap_or(0)).unwrap_or(0);
        seen.pop();
        d
    }
    Ok(parents.keys().map(|t| (t.clone(), depth(t, &parents, &mut Vec::new()))).collect())
}

/// A JSON cell back to a value to bind: a number, text, a blob, or NULL.
pub fn bind_value<'q>(q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>, v: &Value) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
    match v {
        Value::Null => q.bind(None::<String>),
        Value::Bool(b) => q.bind(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => q.bind(i),
            None => q.bind(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => q.bind(s.clone()),
        Value::Object(o) => match o.get("$blob").and_then(|h| h.as_str()) {
            Some(h) => q.bind((0..h.len() / 2).filter_map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()).collect::<Vec<u8>>()),
            None => q.bind(v.to_string()),
        },
        Value::Array(_) => q.bind(v.to_string()),
    }
}

/// An absent primary database is compared with its schema and no rows.
/// Only ordinary tables are created; no trigger, virtual table or external
/// program from a returning database is executed.
pub async fn empty_like(source:&Path,target:&Path)->Result<()> {
    let mut source=open_ro(source).await?;
    let mut statements=Vec::new();
    for table in tables(&mut source).await? {
        if table.starts_with("sqlite_"){continue;}
        if let Some(sql)=sqlx::query_scalar::<_,Option<String>>("SELECT sql FROM sqlite_master WHERE type='table' AND name=?1").bind(&table).fetch_optional(&mut source).await?.flatten() { statements.push(sql); }
    }
    source.close().await?;
    if let Some(p)=target.parent(){std::fs::create_dir_all(p)?;}
    let tmp=target.with_extension("empty-tmp");
    // A previous attempt may have stopped after creating only some tables.
    // This file is ours, never an input or a serving database.
    for suffix in ["","-wal","-shm","-journal"] {
        match std::fs::remove_file(format!("{}{suffix}",tmp.display())) {Err(e) if e.kind()!=std::io::ErrorKind::NotFound=>return Err(e.into()),_=>{}}
    }
    let mut c=sqlx::sqlite::SqliteConnectOptions::new().filename(&tmp).create_if_missing(true).foreign_keys(false).journal_mode(sqlx::sqlite::SqliteJournalMode::Delete).connect().await?;
    let result:Result<()>=async {for sql in statements {sqlx::query(&sql).execute(&mut c).await?;}Ok(())}.await;
    let closed=c.close().await;
    if let Err(error)=result {let _=std::fs::remove_file(&tmp);return Err(error);}
    closed?;
    std::fs::rename(tmp,target)?;Ok(())
}
