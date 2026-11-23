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
/// The live database keeps its journal mode, and gets the mode and group of
/// the policy (`nucleus_core::memory_files`, review H1).
pub fn restore(snapshot: &Path, live: &Path) -> Result<()> {
    restore_contents(snapshot, live)?;
    nucleus_core::memory_files::apply_db(live)
}

fn restore_contents(snapshot: &Path, live: &Path) -> Result<()> {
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct TableDiff {
    pub table: String,
    /// Rows present now and not in the snapshot.
    pub added: u64,
    /// Rows present in both with different values (in the columns both have).
    pub changed: u64,
    /// Rows in the snapshot that are gone now.
    pub removed: u64,
    /// Rows present in both that hold a value (other than the column's
    /// default) in a column the snapshot does not have: the restore drops
    /// those values (review M6).
    #[serde(default)]
    pub dropped_values: u64,
    /// The columns of `dropped_values`.
    #[serde(default)]
    pub dropped_columns: Vec<String>,
    /// How the rows were compared when not by a key both versions share, or
    /// why the table could not be compared (review M5).
    #[serde(default)]
    pub note: Option<String>,
}

impl TableDiff {
    fn has_loss(&self) -> bool {
        self.added + self.changed + self.removed + self.dropped_values > 0 || self.note.is_some()
    }
}

/// Writes in one database that a restore loses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DbDiff {
    pub db: String,
    pub tables: Vec<TableDiff>,
    /// Set when the database could not be compared at all.
    #[serde(default)]
    pub note: Option<String>,
}

impl DbDiff {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty() && self.note.is_none()
    }
}

/// The comparison of `now` with `then`, or a [`DbDiff`] that says why there
/// is none. A comparison never stops a rollback: the copy of the live
/// database is kept either way (review M5).
pub fn diff_or_note(db: &str, now: &Path, then: Option<&Path>) -> DbDiff {
    let res = match then {
        Some(t) => diff(db, now, t),
        None => diff_against_nothing(db, now),
    };
    res.unwrap_or_else(|e| DbDiff { db: db.to_string(), tables: Vec::new(), note: Some(format!("not compared: {e:#}")) })
}

/// Every row of `now` counts as added: the database did not exist at the
/// baseline and the rollback moves it aside.
fn diff_against_nothing(db: &str, now: &Path) -> Result<DbDiff> {
    let c = Connection::open_with_flags(now, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let mut out = Vec::new();
    for (t, _) in tables(&c, "main")? {
        let added = count(&c, &format!("SELECT count(*) FROM main.{}", q(&t)))?;
        if added > 0 {
            out.push(TableDiff { table: t, added, ..Default::default() });
        }
    }
    Ok(DbDiff { db: db.to_string(), tables: out, note: None })
}

/// Compare a consistent copy of the live database (`now`) with the snapshot
/// taken before the install (`then`), table by table. Tables the migrations
/// added count all their rows as added; `schema_migrations` and SQLite's
/// internal tables are left out. Only tables with a difference are listed.
///
/// Rows are matched by the primary key when both versions declare the same
/// one, else by rowid when both are rowid tables, else by their content in
/// the columns both versions have (then a changed row counts as one removed
/// and one added, and the table carries a note). A table that cannot be
/// compared is listed with the error as its note.
pub fn diff(db: &str, now: &Path, then: &Path) -> Result<DbDiff> {
    let c = Connection::open_with_flags(now, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.execute("ATTACH DATABASE ?1 AS snap", [then.to_string_lossy().as_ref()])?;
    let now_tables = tables(&c, "main")?;
    let then_tables = tables(&c, "snap")?;
    let mut out = Vec::new();
    for (t, now_wr) in &now_tables {
        let d = match then_tables.iter().find(|(n, _)| n == t) {
            None => count(&c, &format!("SELECT count(*) FROM main.{}", q(t)))
                .map(|added| TableDiff { table: t.clone(), added, ..Default::default() })
                .unwrap_or_else(|e| TableDiff { table: t.clone(), note: Some(format!("not compared: {e:#}")), ..Default::default() }),
            Some((_, then_wr)) => table_diff(&c, t, !*now_wr && !*then_wr)
                .unwrap_or_else(|e| TableDiff { table: t.clone(), note: Some(format!("not compared: {e:#}")), ..Default::default() }),
        };
        if d.has_loss() {
            out.push(d);
        }
    }
    for (t, _) in &then_tables {
        if !now_tables.iter().any(|(n, _)| n == t) {
            let removed = count(&c, &format!("SELECT count(*) FROM snap.{}", q(t)))?;
            if removed > 0 {
                out.push(TableDiff { table: t.clone(), removed, ..Default::default() });
            }
        }
    }
    Ok(DbDiff { db: db.to_string(), tables: out, note: None })
}

/// One column of `pragma_table_info`.
struct Col {
    name: String,
    pk: i64,
    default: Option<String>,
}

fn columns(c: &Connection, schema: &str, table: &str) -> Result<Vec<Col>> {
    let mut stmt = c.prepare(&format!("SELECT name, pk, dflt_value FROM pragma_table_info(?1, '{schema}') ORDER BY cid"))?;
    let v = stmt
        .query_map([table], |r| Ok(Col { name: r.get(0)?, pk: r.get(1)?, default: r.get(2)? }))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(v)
}

fn primary_key(cols: &[Col]) -> Vec<String> {
    let mut pk: Vec<&Col> = cols.iter().filter(|c| c.pk > 0).collect();
    pk.sort_by_key(|c| c.pk);
    pk.into_iter().map(|c| c.name.clone()).collect()
}

fn table_diff(c: &Connection, t: &str, both_rowid: bool) -> Result<TableDiff> {
    let now_cols = columns(c, "main", t)?;
    let then_cols = columns(c, "snap", t)?;
    let then_names: Vec<&str> = then_cols.iter().map(|c| c.name.as_str()).collect();
    let common: Vec<String> = now_cols.iter().filter(|c| then_names.contains(&c.name.as_str())).map(|c| c.name.clone()).collect();
    let added_cols: Vec<&Col> = now_cols.iter().filter(|c| !then_names.contains(&c.name.as_str())).collect();
    let tq = q(t);
    let (pk_now, pk_then) = (primary_key(&now_cols), primary_key(&then_cols));
    let key: Option<Vec<String>> = if !pk_now.is_empty() && pk_now == pk_then {
        Some(pk_now.iter().map(|k| q(k)).collect())
    } else if both_rowid {
        Some(vec!["rowid".to_string()])
    } else {
        None
    };
    let Some(key) = key else {
        // No key both versions share: compare the rows by content.
        if common.is_empty() {
            return Ok(TableDiff { table: t.to_string(), note: Some("not compared: no column in common".into()), ..Default::default() });
        }
        let list = common.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
        return Ok(TableDiff {
            table: t.to_string(),
            added: count(c, &format!("SELECT count(*) FROM (SELECT {list} FROM main.{tq} EXCEPT SELECT {list} FROM snap.{tq})"))?,
            removed: count(c, &format!("SELECT count(*) FROM (SELECT {list} FROM snap.{tq} EXCEPT SELECT {list} FROM main.{tq})"))?,
            note: Some("compared by content: the versions share no key; a changed row counts as removed and added".into()),
            ..Default::default()
        });
    };
    let on = key.iter().map(|k| format!("m.{k} IS s.{k}")).collect::<Vec<_>>().join(" AND ");
    let differs = common
        .iter()
        .filter(|c| !key.contains(&q(c)))
        .map(|c| format!("m.{0} IS NOT s.{0}", q(c)))
        .collect::<Vec<_>>()
        .join(" OR ");
    let changed = if differs.is_empty() {
        0
    } else {
        count(c, &format!("SELECT count(*) FROM main.{tq} m JOIN snap.{tq} s ON {on} WHERE {differs}"))?
    };
    let mut d = TableDiff {
        table: t.to_string(),
        added: count(c, &format!("SELECT count(*) FROM main.{tq} m WHERE NOT EXISTS (SELECT 1 FROM snap.{tq} s WHERE {on})"))?,
        changed,
        removed: count(c, &format!("SELECT count(*) FROM snap.{tq} s WHERE NOT EXISTS (SELECT 1 FROM main.{tq} m WHERE {on})"))?,
        ..Default::default()
    };
    if !added_cols.is_empty() {
        let holds = added_cols
            .iter()
            .map(|col| match &col.default {
                Some(dflt) => format!("m.{} IS NOT ({dflt})", q(&col.name)),
                None => format!("m.{} IS NOT NULL", q(&col.name)),
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        d.dropped_values = count(c, &format!("SELECT count(*) FROM main.{tq} m JOIN snap.{tq} s ON {on} WHERE {holds}"))?;
        if d.dropped_values > 0 {
            d.dropped_columns = added_cols.iter().map(|c| c.name.clone()).collect();
        }
    }
    Ok(d)
}

/// Ordinary tables of a schema: (name, WITHOUT ROWID). Virtual tables and
/// their shadow tables (FTS) are left out: they are derived from other
/// tables.
fn tables(c: &Connection, schema: &str) -> Result<Vec<(String, bool)>> {
    let mut stmt = c.prepare(&format!(
        "SELECT name, sql FROM {schema}.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT IN ('schema_migrations', '{}') ORDER BY name",
        nucleus_core::migrate::ATTEMPTS_TABLE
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

fn count(c: &Connection, sql: &str) -> Result<u64> {
    let n: i64 = c.query_row(sql, [], |r| r.get(0)).with_context(|| sql.to_string())?;
    Ok(n as u64)
}

pub(crate) fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Check that a database exists and opens (used before a restore plan).
pub fn exists_and_opens(path: &Path) -> Result<()> {
    open_existing(path).map(|_| ())
}

/// A snapshot about to be restored must open and pass `quick_check`
/// before anything is changed (preflight of a rollback).
pub fn verify(snapshot: &Path) -> Result<()> {
    let c = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", snapshot.display()))?;
    let check: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        bail!("{} failed quick_check: {check}", snapshot.display());
    }
    Ok(())
}

/// Move a live database and its `-wal`, `-shm` and `-journal` files into
/// `dest_dir` (a database the rollback target never had, review H6). The
/// writers are stopped. Moving a file that is already gone is not an error,
/// so a resumed rollback can repeat it.
pub fn move_aside(live: &Path, dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut from = live.as_os_str().to_owned();
        from.push(suffix);
        let from = PathBuf::from(from);
        let name = from.file_name().context("database path has no file name")?.to_owned();
        let to = dest_dir.join(name);
        match std::fs::rename(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // The generations directory is on another file system (review
            // M2): copy, sync, then remove the original.
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                std::fs::copy(&from, &to).with_context(|| format!("copying {} aside", from.display()))?;
                std::fs::File::open(&to)?.sync_all()?;
                std::fs::remove_file(&from).with_context(|| format!("removing {} after copying it aside", from.display()))?;
            }
            Err(e) => return Err(e).with_context(|| format!("moving {} aside", from.display())),
        }
    }
    if let Some(parent) = live.parent() {
        store::sync_dir(parent)?;
    }
    store::sync_dir(dest_dir)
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
                TableDiff { table: "fresh".into(), added: 1, ..Default::default() },
                TableDiff { table: "items".into(), added: 1, changed: 1, removed: 1, ..Default::default() },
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

    fn db_with(path: &Path, sql: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        Connection::open(path).unwrap().execute_batch(sql).unwrap();
    }

    #[test]
    fn a_rowid_layout_migration_is_compared_by_the_primary_key() {
        // Review M5 (reproduction F): the snapshot's table is WITHOUT ROWID,
        // the migrated one is a rowid table with the same primary key.
        let t = tempfile::tempdir().unwrap();
        let then = t.path().join("then.db");
        let now = t.path().join("now.db");
        db_with(&then, "CREATE TABLE items(id TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID; INSERT INTO items VALUES('1','same'),('2','old');");
        db_with(&now, "CREATE TABLE items(id TEXT PRIMARY KEY, v TEXT); INSERT INTO items VALUES('1','same'),('2','new'),('3','added');");
        let d = diff("memory/a.db", &now, &then).unwrap();
        assert_eq!(d.tables, vec![TableDiff { table: "items".into(), added: 1, changed: 1, ..Default::default() }]);

        // No key in common: compared by content, with a note, never an error.
        let now2 = t.path().join("now2.db");
        db_with(&now2, "CREATE TABLE items(id TEXT, v TEXT) WITHOUT ROWID; INSERT INTO items VALUES('1','same');".replace(" WITHOUT ROWID", "").as_str());
        let d = diff("memory/a.db", &now2, &then).unwrap();
        assert_eq!((d.tables[0].added, d.tables[0].removed), (0, 1));
        assert!(d.tables[0].note.as_deref().unwrap().contains("by content"));

        // A database that cannot be compared still yields a report.
        let broken = t.path().join("broken.db");
        std::fs::write(&broken, b"not a database").unwrap();
        let d = diff_or_note("memory/a.db", &broken, Some(&then));
        assert!(d.note.as_deref().unwrap().starts_with("not compared"), "{d:?}");
        assert!(!d.is_empty());
    }

    #[test]
    fn values_in_an_added_column_are_reported_as_lost() {
        // Review M6 (reproduction E): an existing row changed only in a
        // column the migration added.
        let t = tempfile::tempdir().unwrap();
        let then = t.path().join("then.db");
        let now = t.path().join("now.db");
        db_with(&then, "CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO items VALUES(1,'same'),(2,'same');");
        db_with(
            &now,
            "CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, extra TEXT, n INTEGER NOT NULL DEFAULT 0);
             INSERT INTO items VALUES(1,'same','only lost write',0),(2,'same',NULL,0);",
        );
        let d = diff("memory/a.db", &now, &then).unwrap();
        assert_eq!(d.tables.len(), 1, "{d:?}");
        assert_eq!((d.tables[0].changed, d.tables[0].dropped_values), (0, 1));
        assert_eq!(d.tables[0].dropped_columns, vec!["extra".to_string(), "n".to_string()]);
        let text = crate::rollback::describe_lost(&[d]);
        assert!(!text.contains("no writes"), "{text}");
        assert!(text.contains("1 rows with values in columns added since the snapshot (extra, n)"), "{text}");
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
