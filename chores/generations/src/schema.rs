//! Which databases a build changes (ADR-043 §2).
//!
//! A build lists its migration versions per database with `nucleus
//! schema-versions`. A build changes a database's schema when its list holds
//! a version that the database's `schema_migrations` ledger does not.

use anyhow::{Context, Result, bail};
use nucleus_core::migrate::Schema;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

/// Output of `nucleus schema-versions`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SchemaVersions {
    pub format: u32,
    pub databases: Vec<DbVersions>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbVersions {
    /// Relative to the workspace root.
    pub db: String,
    pub versions: Vec<i64>,
}

impl SchemaVersions {
    pub fn from_schemas(schemas: &[&Schema]) -> Result<Self> {
        let mut seen = BTreeSet::new();
        let mut databases = Vec::new();
        for s in schemas {
            if !seen.insert(s.db) {
                bail!("{} is listed twice in the schema registry", s.db);
            }
            check_db_path(s.db)?;
            databases.push(DbVersions { db: s.db.to_string(), versions: s.versions() });
        }
        Ok(Self { format: crate::store::FORMAT, databases })
    }

    pub fn as_map(&self) -> BTreeMap<String, Vec<i64>> {
        self.databases.iter().map(|d| (d.db.clone(), d.versions.clone())).collect()
    }

    /// Parse and check the output of a candidate build.
    pub fn parse(text: &str) -> Result<Self> {
        let v: Self = serde_json::from_str(text.trim()).context("parsing `schema-versions` output")?;
        if v.format != crate::store::FORMAT {
            bail!("`schema-versions` has format {}, this build reads {}", v.format, crate::store::FORMAT);
        }
        for d in &v.databases {
            check_db_path(&d.db)?;
        }
        Ok(v)
    }
}

/// A registry path must stay inside the workspace's `memory/` directory, so a
/// snapshot or a restore can never write elsewhere.
fn check_db_path(db: &str) -> Result<()> {
    let p = Path::new(db);
    let ok = db.starts_with("memory/")
        && db.ends_with(".db")
        && p.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if !ok {
        bail!("schema registry path {db:?} is not a plain memory/<name>.db path");
    }
    Ok(())
}

/// Open an existing database for reading. Read-write without CREATE (the
/// method of ADR-039's snapshot): a missing database is an error, never a
/// new empty file, and a read-only connection cannot open a WAL database
/// whose `-shm` file is missing. Nothing is written through it.
pub fn open_existing(path: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", path.display()))?;
    c.busy_timeout(Duration::from_secs(10))?;
    Ok(c)
}

/// The versions in a database's `schema_migrations` ledger; empty when the
/// table does not exist.
pub fn ledger(conn: &Connection) -> Result<Vec<i64>> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT version FROM schema_migrations ORDER BY version")?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub fn ledger_of(path: &Path) -> Result<Vec<i64>> {
    ledger(&open_existing(path)?)
}

/// The versions of Rust migration steps that started and were never
/// recorded as applied (`schema_migration_attempts`, review r3 H3); empty
/// when the table does not exist.
pub fn attempts(conn: &Connection) -> Result<Vec<i64>> {
    let table = nucleus_core::migrate::ATTEMPTS_TABLE;
    let exists: bool =
        conn.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [table], |r| r.get(0))?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!("SELECT version FROM {table} ORDER BY version"))?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub fn attempts_of(path: &Path) -> Result<Vec<i64>> {
    attempts(&open_existing(path)?)
}

/// The schema of a database: every table, index, view and trigger with its
/// SQL, without SQLite's own objects and the two migration ledgers. Two
/// databases with the same fingerprint have the same structure (review r3
/// H3: a migration that changed the structure without its ledger row shows
/// here).
pub fn fingerprint(conn: &Connection) -> Result<Vec<(String, String, String, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_master
         WHERE name NOT LIKE 'sqlite_%' AND name NOT IN ('schema_migrations', ?1)
         ORDER BY type, name",
    )?;
    let rows = stmt.query_map([nucleus_core::migrate::ATTEMPTS_TABLE], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub fn fingerprint_of(path: &Path) -> Result<Vec<(String, String, String, Option<String>)>> {
    fingerprint(&open_existing(path)?)
}

/// A database the new build changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub db: String,
    pub ledger: Vec<i64>,
    /// Versions of the build that the ledger does not hold.
    pub pending: Vec<i64>,
}

/// The databases under `root` whose schema `build` changes. A database
/// that does not exist yet has nothing to lose and is not listed.
pub fn changes(root: &Path, build: &SchemaVersions) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    for d in &build.databases {
        let path = root.join(&d.db);
        if !path.exists() {
            continue;
        }
        let ledger = ledger_of(&path).with_context(|| format!("reading the ledger of {}", d.db))?;
        let have: BTreeSet<i64> = ledger.iter().copied().collect();
        let pending: Vec<i64> = d.versions.iter().copied().filter(|v| !have.contains(v)).collect();
        if !pending.is_empty() {
            out.push(Change { db: d.db.clone(), ledger, pending });
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn make_db(path: &Path, versions: &[i64]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, v TEXT);",
        )
        .unwrap();
        for v in versions {
            c.execute("INSERT OR IGNORE INTO schema_migrations VALUES (?1, 'm', 'now')", [v]).unwrap();
        }
    }

    fn build(dbs: &[(&str, &[i64])]) -> SchemaVersions {
        SchemaVersions {
            format: 1,
            databases: dbs.iter().map(|(d, v)| DbVersions { db: d.to_string(), versions: v.to_vec() }).collect(),
        }
    }

    #[test]
    fn only_a_database_with_a_missing_version_is_changed() {
        let t = tempfile::tempdir().unwrap();
        make_db(&t.path().join("memory/a.db"), &[1, 2]);
        make_db(&t.path().join("memory/b.db"), &[1]);
        let same = build(&[("memory/a.db", &[1, 2]), ("memory/b.db", &[1]), ("memory/new.db", &[1])]);
        assert!(changes(t.path(), &same).unwrap().is_empty(), "no added migration: no snapshot");
        let added = build(&[("memory/a.db", &[1, 2, 3]), ("memory/b.db", &[1])]);
        let c = changes(t.path(), &added).unwrap();
        assert_eq!(c, vec![Change { db: "memory/a.db".into(), ledger: vec![1, 2], pending: vec![3] }]);
        assert!(!t.path().join("memory/new.db").exists(), "a missing database is not created");
    }

    #[test]
    fn registry_paths_stay_in_memory() {
        assert!(SchemaVersions::parse(r#"{"format":1,"databases":[{"db":"memory/../x.db","versions":[1]}]}"#).is_err());
        assert!(SchemaVersions::parse(r#"{"format":1,"databases":[{"db":"/etc/x.db","versions":[1]}]}"#).is_err());
        assert!(SchemaVersions::parse(r#"{"format":2,"databases":[]}"#).is_err());
        assert!(SchemaVersions::parse(r#"{"format":1,"databases":[{"db":"memory/x.db","versions":[1]}]}"#).is_ok());
    }
}
