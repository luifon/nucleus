//! Database snapshots before a schema change, their restore, and the list of
//! writes a restore loses (ADR-043 §2, §3).
//!
//! Copies use SQLite's online backup API and `PRAGMA quick_check`, through
//! `backup::sqlite::snapshot` (ADR-039). A restore copies the snapshot back
//! into the live database with the same API, so other connections see the
//! old or the new content, never a partial file.

use crate::schema::{Change, open_existing};
use crate::store::{self, Layout, SnapshotDb, SnapshotRef, SnapshotSet};
use anyhow::{Context, Result, bail};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BUSY_DEADLINE: Duration = Duration::from_secs(120);
const BUSY_PAUSE: Duration = Duration::from_millis(250);

/// Copy every changed database into `<gen stored_with>/snapshots/for-<for_gen>/`.
/// All or nothing: on any failure the partial directory is removed and the
/// error returned, so the install stops.
pub fn take(l: &Layout, stored_with: u64, for_gen: u64, changes: &[Change]) -> Result<SnapshotRef> {
    let final_dir = l.snapshot_dir(stored_with, for_gen);
    if final_dir.exists() {
        bail!("{} already exists", final_dir.display());
    }
    let parent = final_dir.parent().expect("snapshot dir has a parent").to_path_buf();
    std::fs::create_dir_all(&parent)?;
    let staging = parent.join(format!(".staging-for-{for_gen:06}"));
    let _ = std::fs::remove_dir_all(&staging);
    let result = (|| {
        let mut dbs = Vec::new();
        for c in changes {
            let dest = staging.join(&c.db);
            let bytes = backup::sqlite::snapshot(&l.root.join(&c.db), &dest)
                .with_context(|| format!("snapshot of {}", c.db))?;
            dbs.push(SnapshotDb { db: c.db.clone(), file: c.db.clone(), ledger: c.ledger.clone(), pending: c.pending.clone(), bytes });
        }
        let set = SnapshotSet { format: store::FORMAT, taken_at: store::now(), stored_with, for_generation: for_gen, databases: dbs };
        store::write_json(&staging.join("snapshot.json"), &set)?;
        std::fs::rename(&staging, &final_dir)?;
        store::sync_dir(&parent)?;
        Ok(SnapshotRef { stored_with, databases: changes.iter().map(|c| c.db.clone()).collect() })
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

/// Copy `snapshot` back into the live database at `live`, then check it.
/// The live database keeps its journal mode.
pub fn restore(snapshot: &Path, live: &Path) -> Result<()> {
    let src = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", snapshot.display()))?;
    let check: String = src.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        bail!("{} failed quick_check before the restore: {check}", snapshot.display());
    }
    let mut dest = Connection::open(live).with_context(|| format!("opening {}", live.display()))?;
    dest.busy_timeout(Duration::from_secs(10))?;
    let mode: String = dest.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    {
        let backup = Backup::new(&src, &mut dest)?;
        let started = Instant::now();
        loop {
            match backup.step(-1).with_context(|| format!("restoring {}", live.display()))? {
                StepResult::Done => break,
                StepResult::More => continue,
                StepResult::Busy | StepResult::Locked => {
                    if started.elapsed() > BUSY_DEADLINE {
                        bail!("{} stayed locked for {}s", live.display(), BUSY_DEADLINE.as_secs());
                    }
                    std::thread::sleep(BUSY_PAUSE);
                }
                _ => bail!("unexpected backup step result for {}", live.display()),
            }
        }
    }
    let now_mode: String = dest.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if !now_mode.eq_ignore_ascii_case(&mode) {
        dest.pragma_update(None, "journal_mode", &mode)?;
    }
    let check: String = dest.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        bail!("{} failed quick_check after the restore: {check}", live.display());
    }
    Ok(())
}

/// Writes in one table that a restore loses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableDiff {
    pub table: String,
    /// Rows present now and not in the snapshot.
    pub added: u64,
    /// Rows present in both with different values (in the columns both have).
    pub changed: u64,
    /// Rows in the snapshot that are gone now.
    pub removed: u64,
}

/// Writes in one database that a restore loses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbDiff {
    pub db: String,
    pub tables: Vec<TableDiff>,
}

impl DbDiff {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }
}

/// Compare a consistent copy of the live database (`now`) with the snapshot
/// taken before the install (`then`), table by table. Tables the migrations
/// added count all their rows as added; `schema_migrations` and SQLite's
/// internal tables are left out. Only tables with a difference are listed.
pub fn diff(db: &str, now: &Path, then: &Path) -> Result<DbDiff> {
    let c = Connection::open_with_flags(now, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.execute("ATTACH DATABASE ?1 AS snap", [then.to_string_lossy().as_ref()])?;
    let now_tables = tables(&c, "main")?;
    let then_tables = tables(&c, "snap")?;
    let mut out = Vec::new();
    for (t, without_rowid) in &now_tables {
        let d = match then_tables.iter().find(|(n, _)| n == t) {
            None => TableDiff { table: t.clone(), added: count(&c, &format!("SELECT count(*) FROM main.{}", q(t)))?, changed: 0, removed: 0 },
            Some(_) => {
                let cols = common_columns(&c, t)?;
                if cols.is_empty() {
                    continue;
                }
                let list = cols.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
                let tq = q(t);
                if *without_rowid {
                    TableDiff {
                        table: t.clone(),
                        added: count(&c, &format!("SELECT count(*) FROM (SELECT {list} FROM main.{tq} EXCEPT SELECT {list} FROM snap.{tq})"))?,
                        changed: 0,
                        removed: count(&c, &format!("SELECT count(*) FROM (SELECT {list} FROM snap.{tq} EXCEPT SELECT {list} FROM main.{tq})"))?,
                    }
                } else {
                    TableDiff {
                        table: t.clone(),
                        added: count(&c, &format!("SELECT count(*) FROM main.{tq} WHERE rowid NOT IN (SELECT rowid FROM snap.{tq})"))?,
                        changed: count(
                            &c,
                            &format!(
                                "SELECT count(*) FROM (SELECT rowid, {list} FROM main.{tq} WHERE rowid IN (SELECT rowid FROM snap.{tq}) \
                                 EXCEPT SELECT rowid, {list} FROM snap.{tq})"
                            ),
                        )?,
                        removed: count(&c, &format!("SELECT count(*) FROM snap.{tq} WHERE rowid NOT IN (SELECT rowid FROM main.{tq})"))?,
                    }
                }
            }
        };
        if d.added + d.changed + d.removed > 0 {
            out.push(d);
        }
    }
    for (t, _) in &then_tables {
        if !now_tables.iter().any(|(n, _)| n == t) {
            let removed = count(&c, &format!("SELECT count(*) FROM snap.{}", q(t)))?;
            if removed > 0 {
                out.push(TableDiff { table: t.clone(), added: 0, changed: 0, removed });
            }
        }
    }
    Ok(DbDiff { db: db.to_string(), tables: out })
}

/// Ordinary tables of a schema: (name, WITHOUT ROWID). Virtual tables and
/// their shadow tables (FTS) are left out: they are derived from other
/// tables.
fn tables(c: &Connection, schema: &str) -> Result<Vec<(String, bool)>> {
    let mut stmt = c.prepare(&format!(
        "SELECT name, sql FROM {schema}.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name != 'schema_migrations' ORDER BY name"
    ))?;
    let rows: Vec<(String, Option<String>)> =
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    let virtual_names: Vec<String> = rows
        .iter()
        .filter(|(_, sql)| sql.as_deref().is_some_and(|s| s.trim_start().to_ascii_uppercase().starts_with("CREATE VIRTUAL")))
        .map(|(n, _)| n.clone())
        .collect();
    Ok(rows
        .into_iter()
        .filter(|(n, _)| !virtual_names.iter().any(|v| n == v || n.starts_with(&format!("{v}_"))))
        .map(|(n, sql)| {
            let wr = sql.as_deref().is_some_and(|s| s.to_ascii_uppercase().contains("WITHOUT ROWID"));
            (n, wr)
        })
        .collect())
}

fn common_columns(c: &Connection, table: &str) -> Result<Vec<String>> {
    let cols = |schema: &str| -> Result<Vec<String>> {
        let mut stmt = c.prepare(&format!("SELECT name FROM pragma_table_info(?1, '{schema}')"))?;
        let v = stmt.query_map([table], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    };
    let then = cols("snap")?;
    Ok(cols("main")?.into_iter().filter(|c| then.contains(c)).collect())
}

fn count(c: &Connection, sql: &str) -> Result<u64> {
    let n: i64 = c.query_row(sql, [], |r| r.get(0)).with_context(|| sql.to_string())?;
    Ok(n as u64)
}

fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Check that a database exists and opens (used before a restore plan).
pub fn exists_and_opens(path: &Path) -> Result<()> {
    open_existing(path).map(|_| ())
}

/// The newest snapshot file of `db` among `dirs`, searched in order; the
/// first directory that holds it wins.
pub fn find_in(dirs: &[PathBuf], db: &str) -> Result<Option<PathBuf>> {
    for d in dirs {
        let set = store::load_snapshot_set(d)?;
        if let Some(s) = set.databases.iter().find(|s| s.db == db) {
            return Ok(Some(d.join(&s.file)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::tests::make_db;

    #[test]
    fn take_restore_and_diff() {
        let t = tempfile::tempdir().unwrap();
        let l = Layout::new(t.path(), &t.path().join("generations"));
        let live = t.path().join("memory/a.db");
        make_db(&live, &[1]);
        {
            let c = Connection::open(&live).unwrap();
            c.execute_batch("INSERT INTO items (v) VALUES ('one'), ('two'), ('three');").unwrap();
        }
        let change = Change { db: "memory/a.db".into(), ledger: vec![1], pending: vec![2] };
        let r = take(&l, 1, 2, std::slice::from_ref(&change)).unwrap();
        assert_eq!(r.databases, vec!["memory/a.db".to_string()]);
        let set = store::load_snapshot_set(&l.snapshot_dir(1, 2)).unwrap();
        assert_eq!(set.databases[0].pending, vec![2]);

        // The candidate migrates and writes.
        {
            let c = Connection::open(&live).unwrap();
            c.execute_batch(
                "ALTER TABLE items ADD COLUMN extra TEXT;
                 CREATE TABLE fresh (id INTEGER PRIMARY KEY);
                 INSERT INTO fresh VALUES (1);
                 INSERT INTO schema_migrations VALUES (2, 'm', 'now');
                 INSERT INTO items (v) VALUES ('four');
                 UPDATE items SET v = 'TWO' WHERE v = 'two';
                 DELETE FROM items WHERE v = 'three';",
            )
            .unwrap();
        }
        let copy = t.path().join("copy.db");
        backup::sqlite::snapshot(&live, &copy).unwrap();
        let d = diff("memory/a.db", &copy, &l.snapshot_dir(1, 2).join("memory/a.db")).unwrap();
        assert_eq!(
            d.tables,
            vec![
                TableDiff { table: "fresh".into(), added: 1, changed: 0, removed: 0 },
                TableDiff { table: "items".into(), added: 1, changed: 1, removed: 1 },
            ]
        );

        restore(&l.snapshot_dir(1, 2).join("memory/a.db"), &live).unwrap();
        let c = Connection::open(&live).unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM items", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
        assert_eq!(crate::schema::ledger(&c).unwrap(), vec![1]);
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal", "the live database stays in WAL mode");
    }

    #[test]
    fn a_failed_snapshot_leaves_nothing() {
        let t = tempfile::tempdir().unwrap();
        let l = Layout::new(t.path(), &t.path().join("generations"));
        make_db(&t.path().join("memory/a.db"), &[1]);
        let changes = [
            Change { db: "memory/a.db".into(), ledger: vec![1], pending: vec![2] },
            Change { db: "memory/gone.db".into(), ledger: vec![], pending: vec![1] },
        ];
        assert!(take(&l, 1, 2, &changes).is_err());
        assert!(!l.snapshot_dir(1, 2).exists());
        let left: Vec<_> = std::fs::read_dir(l.gen_dir(1).join("snapshots")).unwrap().collect();
        assert!(left.is_empty(), "no staging directory left");
    }
}
