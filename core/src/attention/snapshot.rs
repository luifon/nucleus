//! The homelab's published copy of the ledger (ADR-051, "One list on the
//! homelab"), and a content digest of a ledger file.
//!
//! The homelab job writes `<sync>/snapshot/attention.db`: a `VACUUM INTO`
//! copy, switched to a rollback journal, with a `snapshot_info` row (the
//! time of the copy and the digest of its ledger tables computed on the
//! copy itself), synced to disk under a temporary name and renamed. It
//! publishes again when the ledger's content differs from the published
//! copy, when the copy is older than the maximum age, or when the
//! published file cannot be read or its tables do not match its stored
//! digest. The Mac opens it read-only and immutable, so a read writes
//! nothing into the synced folder.
use super::files::{give_mode, private_dir, sync_dir};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The hidden sync folder of the vault (`<vault>/.needs-me`); it holds only
/// the snapshot.
#[derive(Clone, Debug)]
pub struct SyncDir {
    pub root: PathBuf,
}

impl SyncDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn snapshot_dir(&self) -> PathBuf {
        self.root.join("snapshot")
    }
    pub fn snapshot(&self) -> PathBuf {
        self.snapshot_dir().join("attention.db")
    }
}

/// The tables whose content the snapshot carries and compares.
pub const LEDGER_TABLES: &[&str] = &[
    "categories",
    "attention_items",
    "attention_events",
    "attention_series",
    "attention_series_events",
    "holidays",
];

/// Tables of the homelab's own records, left out of the snapshot: the Mac
/// does not read them, and the operation records grow with every change.
const NOT_IN_SNAPSHOT: &[&str] = &["operations", "problems"];

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TableDigest {
    /// `name type notnull default pk`, one per column in order.
    pub columns: Vec<String>,
    pub rows: i64,
    pub sha256: String,
}

/// The content of a ledger file, table by table.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Digest {
    pub tables: BTreeMap<String, TableDigest>,
    /// SHA-256 over every table's name and digest.
    pub content_sha256: String,
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The digest of `tables` (every table of the file when `None`). Each row is
/// read as a JSON array of its values in column order, so a text `1` and a
/// number 1, or NULL and an empty text, give different digests; rows are
/// ordered by every column. Any SQLite error, and a missing table, is an
/// error.
pub async fn digest(db: &SqlitePool, tables: Option<&[&str]>) -> Result<Digest> {
    let mut conn = db.acquire().await?;
    // One read transaction, so every table comes from the same state.
    sqlx::query("BEGIN").execute(&mut *conn).await?;
    let result = digest_in(&mut conn, tables, None).await;
    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
    result
}

/// [`digest`] on one connection, inside the caller's transaction. With
/// `columns`, each table is read with those columns only (the columns of a
/// reference copy), so a copy can be compared with the same rows after a
/// migration added columns.
pub async fn digest_in(
    conn: &mut sqlx::SqliteConnection,
    tables: Option<&[&str]>,
    columns: Option<&BTreeMap<String, Vec<String>>>,
) -> Result<Digest> {
    let names: Vec<String> = match (tables, columns) {
        (Some(list), _) => list.iter().map(|t| (*t).to_owned()).collect(),
        (None, Some(reference)) => reference.keys().cloned().collect(),
        (None, None) => sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(&mut *conn)
        .await?,
    };
    let mut out = BTreeMap::new();
    for table in &names {
        let found: Vec<(String, String, i64, Option<String>, i64)> = sqlx::query_as(
            "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?) ORDER BY cid",
        )
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
        ensure!(!found.is_empty(), "the table {table} is missing");
        let found: Vec<(String, String)> = found
            .into_iter()
            .map(|(name, ty, notnull, default, pk)| {
                let line = format!("{name} {ty} {notnull} {} {pk}", default.unwrap_or_default());
                (name, line)
            })
            .collect();
        let chosen: Vec<(String, String)> = match columns.and_then(|c| c.get(table)) {
            Some(wanted) => wanted
                .iter()
                .map(|line| {
                    let name = line.split(' ').next().unwrap_or_default();
                    found
                        .iter()
                        .find(|(n, _)| n == name)
                        .cloned()
                        .with_context(|| format!("the column {table}.{name} is missing"))
                })
                .collect::<Result<_>>()?,
            None => found,
        };
        let list = chosen.iter().map(|c| quote_ident(&c.0)).collect::<Vec<_>>().join(",");
        let rows: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT json_array({list}) FROM {} ORDER BY {list}",
            quote_ident(table)
        ))
        .fetch_all(&mut *conn)
        .await
        .with_context(|| format!("reading the table {table}"))?;
        let columns: Vec<String> = match columns.and_then(|c| c.get(table)) {
            // The reference's own column lines, so equal content gives
            // equal digests across a migration that changed nothing else.
            Some(wanted) => wanted.clone(),
            None => chosen.into_iter().map(|(_, line)| line).collect(),
        };
        let mut hash = Sha256::new();
        for column in &columns {
            hash.update(column.as_bytes());
            hash.update(b"\n");
        }
        hash.update(b"--\n");
        for row in &rows {
            hash.update(row.as_bytes());
            hash.update(b"\n");
        }
        out.insert(table.clone(), TableDigest { columns, rows: rows.len() as i64, sha256: hex(&hash.finalize()) });
    }
    let mut all = Sha256::new();
    for (name, table) in &out {
        all.update(format!("{name} {}\n", table.sha256).as_bytes());
    }
    Ok(Digest { tables: out, content_sha256: hex(&all.finalize()) })
}

/// The row a published snapshot carries.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Info {
    /// When the homelab made the copy (its own clock).
    pub taken_at: String,
    pub content_sha256: String,
}

/// Open a published snapshot and check it: its `snapshot_info` row exists
/// and its ledger tables match the stored digest. The pool reads only.
pub async fn open(path: &Path) -> Result<(SqlitePool, Info)> {
    let db = crate::db::open_immutable(path)
        .await
        .with_context(|| format!("opening the copy {}", path.display()))?;
    match check(&db).await {
        Ok(info) => Ok((db, info)),
        Err(e) => {
            db.close().await;
            Err(e.context(format!("the copy {} is damaged or incomplete", path.display())))
        }
    }
}

async fn check(db: &SqlitePool) -> Result<Info> {
    let (taken_at, content_sha256): (String, String) =
        sqlx::query_as("SELECT taken_at, content_sha256 FROM snapshot_info")
            .fetch_one(db)
            .await
            .context("reading snapshot_info")?;
    let found = digest(db, Some(LEDGER_TABLES)).await?;
    ensure!(found.content_sha256 == content_sha256, "its tables do not match its stored digest");
    Ok(Info { taken_at, content_sha256 })
}

/// Publish the snapshot when it is needed (see the module text). Returns
/// the new snapshot's row, or `None` when the published one is current.
pub async fn publish(db: &SqlitePool, dir: &SyncDir, now: DateTime<Utc>, max_age: TimeDelta) -> Result<Option<Info>> {
    let current = digest(db, Some(LEDGER_TABLES)).await?;
    let path = dir.snapshot();
    if path.exists() {
        match open(&path).await {
            Ok((published, info)) => {
                published.close().await;
                let fresh = DateTime::parse_from_rfc3339(&info.taken_at)
                    .is_ok_and(|taken| now - taken.to_utc() < max_age && taken.to_utc() <= now);
                if info.content_sha256 == current.content_sha256 && fresh {
                    // Private also when the folder or file existed with
                    // other modes.
                    private_dir(&dir.snapshot_dir())?;
                    give_mode(&path, 0o600)?;
                    return Ok(None);
                }
            }
            Err(e) => tracing::warn!(err = %format!("{e:#}"), "replacing the published snapshot"),
        }
    }
    let folder = dir.snapshot_dir();
    private_dir(&folder)?;
    let temp = folder.join(format!(".attention.db.{}.tmp", std::process::id()));
    for side in ["", "-journal", "-wal", "-shm"] {
        let file = format!("{}{side}", temp.display());
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("deleting {file}")),
        }
    }
    let temp_text = temp.to_str().context("the snapshot folder's path must be UTF-8")?;
    sqlx::query("VACUUM INTO ?").bind(temp_text).execute(db).await.context("copying the ledger")?;
    let info = {
        let copy = crate::db::open_own_copy(&temp).await?;
        let made = async {
            for table in NOT_IN_SNAPSHOT {
                sqlx::query(&format!("DROP TABLE IF EXISTS {table}")).execute(&copy).await?;
            }
            sqlx::query("VACUUM").execute(&copy).await?;
            let found = digest(&copy, Some(LEDGER_TABLES)).await?;
            let info = Info {
                taken_at: now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                content_sha256: found.content_sha256,
            };
            sqlx::query("CREATE TABLE snapshot_info (taken_at TEXT NOT NULL, content_sha256 TEXT NOT NULL)")
                .execute(&copy)
                .await?;
            sqlx::query("INSERT INTO snapshot_info VALUES (?, ?)")
                .bind(&info.taken_at)
                .bind(&info.content_sha256)
                .execute(&copy)
                .await?;
            Ok::<_, anyhow::Error>(info)
        }
        .await;
        copy.close().await;
        made?
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::File::open(&temp)?.sync_all()?;
    std::fs::rename(&temp, &path).with_context(|| format!("publishing {}", path.display()))?;
    sync_dir(&folder)?;
    Ok(Some(info))
}
