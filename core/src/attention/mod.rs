//! Operator actions surfaced by the vault home and other local clients.
pub mod backup;
pub mod files;
pub mod holidays;
pub mod notes;
pub mod ops;
pub mod problems;
pub mod remote;
pub mod series;
pub mod snapshot;
pub mod transfer;

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use std::path::Path;

const INITIAL_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS categories (
    name TEXT PRIMARY KEY COLLATE NOCASE
);
CREATE TABLE IF NOT EXISTS attention_items (
    id TEXT PRIMARY KEY,
    category TEXT NOT NULL REFERENCES categories(name),
    title TEXT NOT NULL,
    description TEXT,
    source TEXT NOT NULL,
    source_key TEXT,
    source_url TEXT,
    status TEXT NOT NULL,
    owner TEXT NOT NULL,
    priority TEXT NOT NULL,
    due_at TEXT,
    planned_at TEXT,
    deferred_until TEXT,
    completed_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    source_record TEXT,
    UNIQUE(source, source_key)
);
CREATE INDEX IF NOT EXISTS attention_category ON attention_items(category, status);
CREATE TABLE IF NOT EXISTS attention_events (
    id TEXT PRIMARY KEY,
    item_id TEXT NOT NULL REFERENCES attention_items(id),
    event_type TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    detail TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS attention_history ON attention_events(item_id, occurred_at);
";

/// Recurring series and holidays (migration v2).
const SERIES_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS attention_series (
    id TEXT PRIMARY KEY,
    category TEXT NOT NULL REFERENCES categories(name),
    title TEXT NOT NULL,
    description TEXT,
    parts TEXT NOT NULL,
    rrule TEXT,
    reminder_id INTEGER,
    lead_days INTEGER NOT NULL,
    holiday_calendars TEXT NOT NULL,
    active INTEGER NOT NULL,
    starts_on TEXT NOT NULL,
    materialized_through TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK ((rrule IS NULL) <> (reminder_id IS NULL))
);
CREATE TABLE IF NOT EXISTS attention_series_events (
    id TEXT PRIMARY KEY,
    series_id TEXT NOT NULL REFERENCES attention_series(id),
    event_type TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    detail TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS holidays (
    calendar TEXT NOT NULL,
    day TEXT NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY (calendar, day, name)
);
";

pub(crate) const DB: &str = "memory/attention.db";
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema {
    db: DB,
    migrations: &[
        crate::migrate::Migration {
            version: 1,
            name: "baseline",
            step: crate::migrate::Step::Sql(INITIAL_SCHEMA),
        },
        crate::migrate::Migration {
            version: 2,
            name: "recurring-series",
            step: crate::migrate::Step::Rust(series_v2),
        },
        // The old branch already recorded this number for field_times.
        crate::migrate::Migration {
            version: 3,
            name: "per-field attention edit times",
            step: crate::migrate::Step::Sql("SELECT 1"),
        },
        crate::migrate::Migration {
            version: 4,
            name: "attention item versions",
            step: crate::migrate::Step::Rust(item_versions),
        },
        crate::migrate::Migration {
            version: 5,
            name: "per-field attention edit times",
            step: crate::migrate::Step::Rust(item_field_times),
        },
        crate::migrate::Migration {
            version: 6,
            name: "operations and problems",
            step: crate::migrate::Step::Rust(homelab_tables),
        },
    ],
};

/// Tables of the ledger on the homelab (ADR-051, "One list on the
/// homelab"). `operations`: every change that came with an operation id
/// (a change sent from the Mac over SSH) with the digest of its content and
/// its result, written in the change's own transaction (`ops`).
/// `problems`: notes the filing job could not read and failed runs of the
/// job, for the agents to report (`problems`).
const HOMELAB_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS operations (
    op_id TEXT PRIMARY KEY,
    command TEXT NOT NULL,
    payload_sha256 TEXT NOT NULL,
    result TEXT NOT NULL,
    requested_at TEXT NOT NULL,
    recorded_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS problems (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    subject TEXT NOT NULL,
    detail TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    reported_at TEXT,
    UNIQUE(kind, subject)
);
";

fn homelab_tables(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        for statement in HOMELAB_SCHEMA.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query(statement).execute(&mut *tx).await?;
            let table = statement
                .trim_start_matches("CREATE TABLE IF NOT EXISTS ")
                .split_whitespace()
                .next()
                .context("missing table name")?;
            crate::migrate::require_table_definition(&mut tx, table, statement).await?;
        }
        tx.commit().await?;
        Ok(())
    })
}

fn series_v2(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        ensure_series(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    })
}

async fn ensure_series(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    for statement in SERIES_SCHEMA
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sqlx::query(statement).execute(&mut *conn).await?;
        let table = statement.trim_start_matches("CREATE TABLE IF NOT EXISTS ")
            .split_whitespace().next().context("missing attention series table name")?;
        crate::migrate::require_table_definition(conn, table, statement).await?;
    }
    add_item_column(
        conn,
        "series_id",
        "ALTER TABLE attention_items ADD COLUMN series_id TEXT REFERENCES attention_series(id)",
        ("TEXT", 0, None, 0),
    )
    .await?;
    let fk: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
        r#"SELECT "table", "from", "to", on_update, on_delete, "match"
             FROM pragma_foreign_key_list('attention_items') WHERE "from" = 'series_id'"#,
    ).fetch_all(&mut *conn).await?;
    if fk.is_empty() {
        // A pre-migration build created the series tables and a nullable
        // TEXT series_id without its reference. That layout is repairable
        // only when every populated id already has a parent.
        let orphan: Option<String> = sqlx::query_scalar(
            "SELECT i.series_id FROM attention_items i
             WHERE i.series_id IS NOT NULL AND NOT EXISTS
               (SELECT 1 FROM attention_series s WHERE s.id = i.series_id)
             LIMIT 1",
        ).fetch_optional(&mut *conn).await?;
        ensure!(orphan.is_none(),
            "unexpected schema for attention_items.series_id: the legacy layout contains an orphan reference");
        for statement in [
            "CREATE TEMP TABLE saved_attention_series AS SELECT id, series_id FROM attention_items WHERE series_id IS NOT NULL",
            "ALTER TABLE attention_items DROP COLUMN series_id",
            "ALTER TABLE attention_items ADD COLUMN series_id TEXT REFERENCES attention_series(id)",
            "UPDATE attention_items SET series_id = (SELECT s.series_id FROM saved_attention_series s WHERE s.id = attention_items.id)
                WHERE id IN (SELECT id FROM saved_attention_series)",
            "DROP TABLE saved_attention_series",
        ] {
            sqlx::query(statement).execute(&mut *conn).await?;
        }
        return Ok(());
    }
    ensure!(fk == [("attention_series".into(), "series_id".into(), "id".into(),
                    "NO ACTION".into(), "NO ACTION".into(), "NONE".into())],
            "unexpected schema for attention_items.series_id: expected a foreign key to attention_series(id)");
    Ok(())
}

async fn add_item_column(
    conn: &mut sqlx::SqliteConnection,
    name: &str,
    ddl: &str,
    expected: (&str, i64, Option<&str>, i64),
) -> Result<()> {
    let shape: Option<(String, i64, Option<String>, i64)> = sqlx::query_as(
        r#"SELECT type, "notnull", dflt_value, pk FROM pragma_table_xinfo('attention_items') WHERE name = ? AND hidden = 0"#,
    ).bind(name).fetch_optional(&mut *conn).await?;
    if let Some((ty, required, default, key)) = shape {
        ensure!((ty.as_str(), required, default.as_deref(), key) == expected,
            "unexpected schema for attention_items.{name}: expected {expected:?}");
    } else {
        sqlx::query(ddl).execute(conn).await?;
    }
    Ok(())
}

fn item_versions(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        // The old branch used v2 for version and had no recurring tables.
        ensure_series(&mut tx).await?;
        sqlx::query("UPDATE schema_migrations SET name = 'recurring-series' WHERE version = 2 AND name = 'attention item versions'")
            .execute(&mut *tx).await?;
        add_item_column(
            &mut tx,
            "version",
            "ALTER TABLE attention_items ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
            ("INTEGER", 1, Some("1"), 0),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    })
}

fn item_field_times(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        add_item_column(
            &mut tx,
            "field_times",
            "ALTER TABLE attention_items ADD COLUMN field_times TEXT NOT NULL DEFAULT '{}'",
            ("TEXT", 1, Some("'{}'"), 0),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    })
}

#[derive(FromRow, Serialize, Deserialize, Debug, Clone, ts_rs::TS)]
#[ts(export, rename = "AttentionItem")]
pub struct Item {
    pub id: String,
    pub category: String,
    pub title: String,
    pub description: Option<String>,
    pub source: String,
    pub source_key: Option<String>,
    pub source_url: Option<String>,
    pub status: String,
    pub owner: String,
    pub priority: String,
    pub due_at: Option<String>,
    pub planned_at: Option<String>,
    pub deferred_until: Option<String>,
    pub completed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[sqlx(skip)]
    pub blocked_by: Option<String>,
    #[serde(skip)]
    #[ts(skip)]
    pub source_record: Option<String>,
    #[serde(skip)]
    #[ts(skip)]
    pub(crate) field_times: String,
    /// The recurring series that filed this item.
    pub series_id: Option<String>,
    /// Set by the listing when the deadline is a holiday in one of the
    /// series' calendars.
    #[sqlx(skip)]
    pub holiday: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Listing {
    pub categories: Vec<String>,
    pub items: Vec<Item>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NewItem {
    pub category: String,
    pub title: String,
    pub description: Option<String>,
    pub source: String,
    pub source_key: Option<String>,
    pub source_url: Option<String>,
    pub due_at: Option<String>,
    pub planned_at: Option<String>,
    pub urgent: Option<bool>,
}

#[derive(Deserialize, ts_rs::TS)]
#[ts(export, rename = "AttentionEdit")]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub expected_updated_at: String,
    #[ts(optional)]
    pub category: Option<String>,
    #[ts(optional)]
    pub title: Option<String>,
    #[ts(optional = nullable)]
    pub description: Option<String>,
    #[ts(optional = nullable)]
    pub source_url: Option<String>,
    // Missing means preserve. Explicit null clears a date.
    #[ts(optional = nullable)]
    pub planned_at: Option<String>,
    #[ts(optional = nullable)]
    pub deferred_until: Option<String>,
    #[ts(optional = nullable)]
    pub due_at: Option<String>,
    #[ts(optional)]
    pub status: Option<String>,
    #[ts(optional)]
    pub urgent: Option<bool>,
}

impl Edit {
    pub fn parse(fields: &Value) -> Result<Self> {
        for field in ["id", "source", "source_key", "created_at"] {
            if fields.get(field).is_some() {
                return Err(Refused(format!("{field} cannot be edited")).into());
            }
        }
        serde_json::from_value(fields.clone()).map_err(|e| Refused(e.to_string()).into())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub source: String,
    pub category: String,
    pub tasks: Vec<Value>,
    pub events: Vec<Value>,
}

pub async fn open(workspace: &Path) -> Result<SqlitePool> {
    open_at(&workspace.join(DB)).await
}

/// Open and migrate the ledger if it already exists. A replica uses the
/// same query-only connection as the CLI.
pub async fn open_existing(workspace: &Path) -> Result<Option<SqlitePool>> {
    let path = workspace.join(DB);
    if !path.try_exists()? {
        return Ok(None);
    }
    open_at(&path).await.map(Some)
}

/// The local ledger.
pub(crate) async fn open_at(path: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open_private(path).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// Open the ledger at a literal file path outside a Nucleus workspace (the
/// homelab program). A missing file is created only with `create`; without
/// it, neither the file nor its folder is ever created (also when the file
/// disappears after the check), so a mistyped path is an error, not a new
/// empty list. The file gets mode 0600 and its folder 0700 when this
/// account owns them. A file written by a newer program and a file whose
/// tables differ from this program's schema after migration are refused.
pub async fn open_file(path: &Path, create: bool) -> Result<SqlitePool> {
    let pool = open_file_unmigrated(path, create).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    if let Err(e) = check_shape(&pool).await {
        pool.close().await;
        return Err(e);
    }
    Ok(pool)
}

/// [`open_file`] without the migration (`restore` checks versions itself).
pub async fn open_file_unmigrated(path: &Path, create: bool) -> Result<SqlitePool> {
    ensure!(
        path.parent().and_then(Path::file_name).is_none_or(|name| name != "memory"),
        "keep the homelab ledger in a folder that is not named memory: {}",
        path.display()
    );
    if !create && !path.try_exists()? {
        bail!(
            "there is no ledger at {}; check the path, or create it with `needs-me init`",
            path.display()
        );
    }
    crate::migrate::fence_file_as(path, &SCHEMA).await?;
    let pool = if create { crate::db::open_private(path).await? } else { crate::db::open_private_existing(path).await? };
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(parent)?;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(pool)
}

/// The tables, columns, foreign keys and indexes of a ledger, in a form
/// that does not depend on the order of migration steps.
pub(crate) async fn shape(db: &SqlitePool) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
    let mut conn = db.acquire().await?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out = std::collections::BTreeMap::new();
    for table in tables {
        let mut lines: Vec<String> = sqlx::query_as::<_, (String, String, i64, Option<String>, i64)>(
            r#"SELECT name, type, "notnull", dflt_value, pk FROM pragma_table_info(?)"#,
        )
        .bind(&table)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(name, ty, notnull, default, pk)| format!("column {name} {ty} {notnull} {} {pk}", default.unwrap_or_default()))
        .collect();
        let keys: Vec<(String, String, String)> =
            sqlx::query_as(r#"SELECT "table", "from", "to" FROM pragma_foreign_key_list(?)"#)
                .bind(&table)
                .fetch_all(&mut *conn)
                .await?;
        lines.extend(keys.into_iter().map(|(to, from, col)| format!("foreign key {from} -> {to}({col})")));
        let indexes: Vec<(String, i64)> =
            sqlx::query_as(r#"SELECT name, "unique" FROM pragma_index_list(?) WHERE name NOT LIKE 'sqlite_autoindex_%'"#)
                .bind(&table)
                .fetch_all(&mut *conn)
                .await?;
        for (index, unique) in indexes {
            let columns: Vec<String> = sqlx::query_scalar("SELECT coalesce(name, '') FROM pragma_index_info(?) ORDER BY seqno")
                .bind(&index)
                .fetch_all(&mut *conn)
                .await?;
            lines.push(format!("index {index} unique={unique} ({})", columns.join(",")));
        }
        lines.sort();
        out.insert(table, lines);
    }
    Ok(out)
}

/// Refuse a ledger whose shape differs from what this program's migrations
/// make (for example a version number another branch used for other
/// tables).
async fn check_shape(db: &SqlitePool) -> Result<()> {
    let expected = {
        let memory = crate::db::open_memory().await?;
        crate::migrate::migrate_steps(&memory, SCHEMA.migrations).await?;
        let expected = shape(&memory).await;
        memory.close().await;
        expected?
    };
    let mut found = shape(db).await?;
    found.remove("schema_migrations");
    let mut expected = expected;
    expected.remove("schema_migrations");
    if found != expected {
        let mut differences = Vec::new();
        for table in expected.keys().chain(found.keys()).collect::<std::collections::BTreeSet<_>>() {
            match (expected.get(table), found.get(table)) {
                (Some(_), None) => differences.push(format!("{table} is missing")),
                (None, Some(_)) => differences.push(format!("{table} is not part of this program's schema")),
                (Some(a), Some(b)) if a != b => differences.push(format!("{table}: expected {a:?}, found {b:?}")),
                _ => {}
            }
        }
        bail!("the list's schema differs from this program's: {}", differences.join("; "));
    }
    Ok(())
}

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// The request breaks the ledger's rules (an empty title, a bad date, an
/// unknown status). The homelab program answers it as a refusal of the
/// input, so the Mac reports it as refused, not as a failure of the
/// homelab (ADR-051, "One list on the homelab").
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Refused(pub String);

/// The request names a category the ledger does not have.
#[derive(Debug, thiserror::Error)]
#[error("category not found: {0}. Existing categories: {1}")]
pub struct UnknownCategory(pub String, pub String);

/// True when `error` is the ledger refusing the request itself, as opposed
/// to a busy database, a missing file or another failure of the machine.
pub fn is_refusal(error: &anyhow::Error) -> bool {
    refusal_kind(error).is_some()
}

/// What kind of refusal `error` is: `unknown_category`, `operation_reused`,
/// `note_changed` (a note changed after it was read) or `rules` (any other
/// rule of the list). `None` for a failure of the machine.
pub fn refusal_kind(error: &anyhow::Error) -> Option<&'static str> {
    error.chain().find_map(|cause| {
        if cause.is::<UnknownCategory>() {
            Some("unknown_category")
        } else if cause.is::<ops::OperationReused>() {
            Some("operation_reused")
        } else if cause.is::<notes::NoteChanged>() {
            Some("note_changed")
        } else if cause.is::<Refused>()
            || cause.is::<FilingConflict>()
            || cause.is::<Conflict>()
            || matches!(cause.downcast_ref::<sqlx::Error>(), Some(sqlx::Error::RowNotFound))
        {
            Some("rules")
        } else {
            None
        }
    })
}

fn required(value: &str, field: &str, max: usize) -> Result<()> {
    if value.trim().is_empty() || value.len() > max || value.contains('\0') {
        return Err(Refused(format!("{field} must contain 1 to {max} bytes")).into());
    }
    Ok(())
}

/// Parse the ledger's civil dates and instants. Imported timestamps can also
/// be offset-less local date-times from older stores.
#[derive(Clone, Copy)]
pub(crate) enum AttentionDate {
    Day(NaiveDate),
    Instant(DateTime<Utc>),
    Local(NaiveDateTime),
}

impl AttentionDate {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if let Ok(date) = DateTime::parse_from_rfc3339(value) {
            return Some(Self::Instant(date.to_utc()));
        }
        for format in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f%z"] {
            if let Ok(date) = DateTime::parse_from_str(value, format) {
                return Some(Self::Instant(date.to_utc()));
            }
        }
        if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
            return Some(Self::Day(date));
        }
        [
            "%Y-%m-%dT%H:%M:%S%.f",
            "%Y-%m-%d %H:%M:%S%.f",
            "%Y-%m-%dT%H:%M",
            "%Y-%m-%d %H:%M",
        ]
        .into_iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
        .map(Self::Local)
    }
}

fn date(value: Option<&str>) -> Result<Option<String>> {
    value
        .map(|value| match AttentionDate::parse(value) {
            Some(AttentionDate::Day(day)) => Ok(day.to_string()),
            Some(AttentionDate::Instant(instant)) => Ok(instant.to_rfc3339()),
            _ => Err(Refused("use YYYY-MM-DD or an RFC 3339 timestamp".into()).into()),
        })
        .transpose()
}

/// Begin a write transaction (`BEGIN IMMEDIATE`): it takes the write lock at
/// once, so two writers never both read and then both write.
pub(crate) async fn begin_write(db: &SqlitePool) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
    Ok(db.begin_with("BEGIN IMMEDIATE").await?)
}

pub async fn add_category(db: &SqlitePool, name: &str) -> Result<()> {
    let mut tx = begin_write(db).await?;
    add_category_in(&mut tx, name).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn add_category_in(conn: &mut SqliteConnection, name: &str) -> Result<()> {
    required(name, "category", 80)?;
    if name.trim() != name {
        return Err(Refused("trim the category name".into()).into());
    }
    sqlx::query("INSERT OR IGNORE INTO categories(name) VALUES (?)")
        .bind(name)
        .execute(conn)
        .await?;
    Ok(())
}

/// What [`remove_category_in`] did.
#[derive(Serialize, Debug)]
pub struct RemovedCategory {
    pub removed: String,
    pub moved_to: String,
    /// Items moved, open and closed.
    pub items: usize,
    /// Recurring series moved.
    pub series: usize,
}

/// Move every item (open and closed) and every series of the category
/// `name` to `move_to`, then delete `name`, inside the caller's transaction.
/// Each moved item gets the event of an edit of its category, with
/// `category_removed` next to it ([`removed_categories`] reads it). An
/// unknown name and a target equal to the name are refused before anything
/// changes.
pub(crate) async fn remove_category_in(
    conn: &mut SqliteConnection,
    name: &str,
    move_to: &str,
    actor: &str,
) -> Result<RemovedCategory> {
    let removed = canonical_category(&mut *conn, name).await?;
    let target = canonical_category(&mut *conn, move_to).await?;
    if removed == target {
        return Err(Refused(format!("{removed} cannot be moved to itself; name another category with --move-to")).into());
    }
    // Not through `edit_in`: it also checks and corrects the other fields,
    // and an imported row can hold values that it refuses or changes. The
    // rows go in the order of their last change, so a list sorted by the
    // last change keeps their order. The reference to `categories` ignores
    // letter case, so a row can hold the name in another spelling.
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, category, field_times FROM attention_items WHERE category = ? COLLATE NOCASE
         ORDER BY julianday(updated_at), updated_at, created_at, id DESC",
    )
    .bind(&removed)
    .fetch_all(&mut *conn)
    .await?;
    for (id, old, times) in &rows {
        let now = timestamp();
        let mut times: serde_json::Map<String, Value> = serde_json::from_str(times)?;
        times.insert("category".into(), Value::from(now.clone()));
        sqlx::query("UPDATE attention_items SET category=?,updated_at=?,field_times=?,version=version+1 WHERE id=?")
            .bind(&target)
            .bind(&now)
            .bind(Value::Object(times).to_string())
            .bind(id)
            .execute(&mut *conn)
            .await?;
        let detail = serde_json::json!({
            "category": target, "category_removed": removed, "actor": actor,
            "changes": {"category": {"old": old, "new": target}},
        });
        sqlx::query("INSERT INTO attention_events VALUES (?,?, 'updated',?, ?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(id)
            .bind(&now)
            .bind(detail.to_string())
            .execute(&mut *conn)
            .await?;
    }
    let series = series::move_category_in(&mut *conn, &removed, &target).await?;
    sqlx::query("DELETE FROM categories WHERE name = ?").bind(&removed).execute(&mut *conn).await?;
    Ok(RemovedCategory { removed, moved_to: target, items: rows.len(), series })
}

/// The removed categories the item was in before its present one: the old
/// names of its newest category changes, back to the last change that an
/// edit made.
async fn removed_categories(conn: &mut SqliteConnection, id: &str) -> Result<Vec<String>> {
    let details: Vec<String> = sqlx::query_scalar(
        "SELECT detail FROM attention_events WHERE item_id=? AND event_type='updated'
         ORDER BY occurred_at DESC, rowid DESC",
    )
    .bind(id)
    .fetch_all(conn)
    .await?;
    let mut names = Vec::new();
    for detail in details {
        let detail: Value = serde_json::from_str(&detail)?;
        if detail["changes"].get("category").is_none() {
            continue;
        }
        match detail["category_removed"].as_str() {
            Some(name) => names.push(name.to_owned()),
            None => break,
        }
    }
    Ok(names)
}

/// For an add that names a category the list does not have: the category to
/// compare the add with, when its source and source key name a task that was
/// filed under that category before the category was removed.
async fn category_before_removal(conn: &mut SqliteConnection, input: &NewItem) -> Result<Option<String>> {
    let Some(key) = &input.source_key else { return Ok(None) };
    let prior: Option<String> = sqlx::query_scalar("SELECT id FROM attention_items WHERE source=? AND source_key=?")
        .bind(&input.source)
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(id) = prior else { return Ok(None) };
    let names = match original_filing(&mut *conn, &id).await? {
        Some(filing) => filing["category"].as_str().map(str::to_owned).into_iter().collect(),
        // An older row without a filing receipt.
        None => removed_categories(&mut *conn, &id).await?,
    };
    Ok(names.into_iter().find(|name| name.eq_ignore_ascii_case(&input.category)))
}

/// The details an item was filed with, from its `created` event. Older rows
/// have none.
async fn original_filing(conn: &mut SqliteConnection, id: &str) -> Result<Option<Value>> {
    let detail: Option<String> = sqlx::query_scalar(
        "SELECT detail FROM attention_events WHERE item_id=? AND event_type='created' ORDER BY occurred_at, id LIMIT 1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    let detail: Value = detail.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();
    Ok(detail.get("filing").cloned())
}

pub async fn listing(db: &SqlitePool, history: bool) -> Result<Listing> {
    // One read transaction, so the categories and the items are of the same
    // moment, also while another program removes a category.
    listing_in(&mut *db.begin().await?, history).await
}

pub(crate) async fn listing_in(conn: &mut SqliteConnection, history: bool) -> Result<Listing> {
    let categories = category_names(conn).await?;
    let mut items: Vec<Item> = sqlx::query_as(
        "SELECT * FROM attention_items
        WHERE ? OR (owner = 'operator' AND status NOT IN ('completed','cancelled'))
        ORDER BY created_at DESC, id",
    )
    .bind(history)
    .fetch_all(&mut *conn)
    .await?;
    let calendars = series::calendars(&mut *conn).await?;
    for item in &mut items {
        if let (Some(series), Some(AttentionDate::Day(day))) = (
            &item.series_id,
            item.due_at.as_deref().and_then(AttentionDate::parse),
        ) {
            if let Some(names) = calendars.get(series).filter(|names| !names.is_empty()) {
                item.holiday = holidays::note(&mut *conn, names, day).await?;
            }
        }
        if let Some(record) = &item.source_record {
            let row: Value = serde_json::from_str(record)?;
            item.blocked_by = row["blocked_by_task_id"]
                .as_str()
                .map(|key| format!("{}:{key}", item.source));
        }
    }
    Ok(Listing { categories, items })
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct AttentionHistory {
    #[ts(type = "unknown")]
    pub original: Option<Value>,
    pub events: Vec<AttentionEvent>,
    /// With the list on the homelab: where this history was read from.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<remote::Origin>,
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct AttentionEvent {
    pub id: String,
    pub event_type: String,
    pub occurred_at: String,
    #[ts(type = "unknown")]
    pub detail: Value,
}

pub async fn history(db: &SqlitePool, id: &str) -> Result<AttentionHistory> {
    history_in(&mut *db.acquire().await?, id).await
}

pub(crate) async fn history_in(conn: &mut SqliteConnection, id: &str) -> Result<AttentionHistory> {
    let original: Option<String> =
        sqlx::query_scalar("SELECT source_record FROM attention_items WHERE id=?")
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .context("task not found")?;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id,event_type,occurred_at,detail FROM attention_events
         WHERE item_id=? ORDER BY occurred_at,id",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let events = rows
        .into_iter()
        .map(|(id, event_type, occurred_at, detail)| {
            Ok(AttentionEvent {
                id,
                event_type,
                occurred_at,
                detail: serde_json::from_str(&detail)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(AttentionHistory {
        original: original.as_deref().map(serde_json::from_str).transpose()?,
        events,
        origin: None,
    })
}

async fn category_names(conn: &mut SqliteConnection) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT name FROM categories ORDER BY name COLLATE NOCASE")
        .fetch_all(conn)
        .await
}

async fn canonical_category(conn: &mut SqliteConnection, name: &str) -> Result<String> {
    if let Some(category) = sqlx::query_scalar("SELECT name FROM categories WHERE name = ?")
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?
    {
        return Ok(category);
    }
    let names = category_names(conn).await?;
    let choices = if names.is_empty() { "none".into() } else { names.join(", ") };
    Err(UnknownCategory(name.to_owned(), choices).into())
}

const TITLE_MAX_BYTES: usize = 300;

/// The checked fields of an add, before any database work.
pub struct CheckedNew {
    input: NewItem,
    due_at: Option<String>,
    planned_at: Option<String>,
    urgent: bool,
}

impl CheckedNew {
    pub fn input(&self) -> &NewItem {
        &self.input
    }
}

/// Check an add's fields without the ledger: every rule except the
/// category, which only the ledger knows. The Mac runs this before it sends
/// an add or writes it into an offline note.
pub fn check_new(input: NewItem) -> Result<CheckedNew> {
    required(&input.title, "title", TITLE_MAX_BYTES)?;
    required(&input.source, "source", 120)?;
    required(&input.category, "category", 80)?;
    if let Some(key) = &input.source_key {
        required(key, "source key", 500)?;
    }
    let due_at = date(input.due_at.as_deref())?;
    let planned_at = date(input.planned_at.as_deref())?;
    let urgent = input.urgent == Some(true);
    Ok(CheckedNew { input, due_at, planned_at, urgent })
}

/// File a task: no operation id; each call files its own task, except an
/// add whose source and source key name an existing task (`add_in`).
pub async fn add(db: &SqlitePool, input: NewItem) -> Result<Item> {
    let value = ops::run(db, None, async |conn| Ok(serde_json::to_value(add_in(conn, input, None).await?)?)).await?;
    Ok(serde_json::from_value(value)?)
}

/// The content of an add that identifies it with its operation id: its
/// input. The time of the request is recorded with the operation but is not
/// part of its identity, so the same add sent again with the same id is
/// recognised whatever time a sender attaches to it.
pub fn add_payload(input: &NewItem) -> Value {
    serde_json::json!({"input": input})
}

/// File a task on the homelab. `op_id`, when given, is the operation id:
/// it is recorded with the task in the same transaction, the same id with
/// the same input returns the stored task and changes nothing, and the same
/// id with other input is refused (`ops`). `requested_at` is when the
/// sender asked for it, kept in the operation's record.
pub async fn add_with(
    db: &SqlitePool,
    input: NewItem,
    op_id: Option<&str>,
    requested_at: DateTime<Utc>,
) -> Result<Item> {
    let payload = add_payload(&input);
    let op = op_id.map(|id| ops::Op { id, command: "add", payload: &payload, requested_at });
    let value = ops::run(db, op, async |conn| Ok(serde_json::to_value(add_in(conn, input, op_id).await?)?)).await?;
    Ok(serde_json::from_value(value)?)
}

/// File a task inside the caller's transaction. An add with a source key
/// whose source and key name an existing task returns that task when its
/// original filing has the same details, and is refused
/// ([`FilingConflict`]) when they differ; this also holds when the category
/// of that filing was removed since, so that the repeated add names a
/// category the list no longer has. An add without a source key always
/// files a new task.
pub(crate) async fn add_in(conn: &mut SqliteConnection, input: NewItem, op_id: Option<&str>) -> Result<Item> {
    let CheckedNew { input, due_at, planned_at, urgent } = check_new(input)?;
    let now = timestamp();
    let tx = conn;
    let category = match canonical_category(&mut *tx, &input.category).await {
        Ok(category) => category,
        Err(e) if e.is::<UnknownCategory>() => match category_before_removal(&mut *tx, &input).await? {
            Some(category) => category,
            None => return Err(e),
        },
        Err(e) => return Err(e),
    };
    let filing = serde_json::json!({
        "title": input.title.trim(), "category": category, "description": input.description,
        "source_url": input.source_url, "due_at": due_at, "planned_at": planned_at, "urgent": urgent,
    });
    let item = {
        let id = uuid::Uuid::new_v4().to_string();
        let item = sqlx::query_as::<_, Item>(
            "INSERT INTO attention_items
             (id,category,title,description,source,source_key,source_url,status,owner,priority,due_at,planned_at,created_at,updated_at)
             VALUES (?,?,?,?,?,?,?,'open','operator',?,?,?,?,?)
             ON CONFLICT(source,source_key) DO NOTHING RETURNING *")
            .bind(&id).bind(&category).bind(input.title.trim())
            .bind(&input.description).bind(&input.source).bind(&input.source_key)
            .bind(&input.source_url).bind(if urgent {"urgent"} else {"normal"})
            .bind(&due_at).bind(&planned_at).bind(&now).bind(&now)
            .fetch_optional(&mut *tx).await?;
        match item {
            Some(item) => {
                let mut detail = serde_json::json!({"filing": filing});
                if let Some(op) = op_id {
                    detail["op_id"] = Value::from(op);
                }
                sqlx::query("INSERT INTO attention_events VALUES (?,?, 'created',?, ?)")
                    .bind(uuid::Uuid::new_v4().to_string())
                    .bind(&id)
                    .bind(&now)
                    .bind(detail.to_string())
                    .execute(&mut *tx)
                    .await?;
                item
            }
            None => {
                let prior: Item =
                    sqlx::query_as("SELECT * FROM attention_items WHERE source=? AND source_key=?")
                        .bind(&input.source)
                        .bind(&input.source_key)
                        .fetch_one(&mut *tx)
                        .await?;
                let matches = match original_filing(&mut *tx, &prior.id).await? {
                    Some(mut original) => {
                        if original
                            .get("category")
                            .and_then(Value::as_str)
                            .is_some_and(|name| name.eq_ignore_ascii_case(&category))
                        {
                            original["category"] = Value::from(category.as_str());
                        }
                        original == filing
                    }
                    // Older rows have no original filing receipt. Compare values
                    // still present on the row and refuse an ambiguous mismatch.
                    // A removed category the row was in counts as its category.
                    None => {
                        let mut names = removed_categories(&mut *tx, &prior.id).await?;
                        names.push(prior.category.clone());
                        names.iter().any(|name| name.eq_ignore_ascii_case(&category))
                            && prior.title == input.title.trim()
                            && prior.description == input.description
                            && prior.source_url == input.source_url
                            && date(prior.due_at.as_deref()).ok().as_ref() == Some(&due_at)
                            && date(prior.planned_at.as_deref()).ok().as_ref() == Some(&planned_at)
                            && (prior.priority == "urgent") == urgent
                    }
                };
                if !matches {
                    return Err(FilingConflict.into());
                }
                prior
            }
        }
    };
    Ok(item)
}

#[derive(Debug, thiserror::Error)]
#[error("task changed; reload it before editing")]
pub struct Conflict;

#[derive(Debug, thiserror::Error)]
#[error("This request already filed a task with different details. Close and reopen the form to file a separate task.")]
pub struct FilingConflict;

pub async fn edit(
    db: &SqlitePool,
    id: &str,
    input: Edit,
    fields: &Value,
    actor: &str,
) -> Result<Item> {
    let mut tx = begin_write(db).await?;
    let item = edit_in(&mut tx, id, input, fields, actor).await?;
    tx.commit().await?;
    Ok(item)
}

/// [`edit`] inside the caller's transaction.
pub(crate) async fn edit_in(
    conn: &mut SqliteConnection,
    id: &str,
    input: Edit,
    fields: &Value,
    actor: &str,
) -> Result<Item> {
    let tx = conn;
    let previous: Item = sqlx::query_as("SELECT * FROM attention_items WHERE id=?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .context("task not found")?;
    if previous.updated_at != input.expected_updated_at {
        return Err(Conflict.into());
    }
    let category = if fields.get("category").is_some() {
        let name = input.category.as_deref().ok_or_else(|| Refused("category must be a string".into()))?;
        required(name, "category", 80)?;
        canonical_category(&mut *tx, name).await?
    } else {
        previous.category.clone()
    };
    let title = if fields.get("title").is_some() {
        let title = input.title.as_deref().context("title must be a string")?;
        required(title, "title", TITLE_MAX_BYTES)?;
        title.trim()
    } else {
        &previous.title
    };
    let description = if fields.get("description").is_some() {
        &input.description
    } else {
        &previous.description
    };
    let source_url = if fields.get("source_url").is_some() {
        &input.source_url
    } else {
        &previous.source_url
    };
    let status = input.status.as_deref().unwrap_or(&previous.status);
    if !matches!(
        status,
        "open" | "in_progress" | "waiting" | "deferred" | "completed" | "cancelled"
    ) {
        return Err(Refused("invalid task status".into()).into());
    }
    let now = timestamp();
    let completed_at = if status == "completed" {
        previous.completed_at.as_deref().or(Some(now.as_str()))
    } else {
        None
    };
    let priority = match input.urgent {
        Some(true) => "urgent",
        Some(false) if previous.priority == "urgent" => "normal",
        _ => &previous.priority,
    };
    fn changed_date(
        key: &str,
        fields: &Value,
        proposed: &Option<String>,
        old: &Option<String>,
    ) -> Result<Option<String>> {
        if fields.get(key).is_none() {
            return Ok(old.clone());
        }
        date(proposed.as_deref())
    }
    let due_at = changed_date("due_at", fields, &input.due_at, &previous.due_at)?;
    let planned_at = changed_date(
        "planned_at",
        fields,
        &input.planned_at,
        &previous.planned_at,
    )?;
    let deferred_until = changed_date(
        "deferred_until",
        fields,
        &input.deferred_until,
        &previous.deferred_until,
    )?;
    let mut times: serde_json::Map<String, Value> = serde_json::from_str(&previous.field_times)?;
    for (column, old, new) in [
        ("category", Some(previous.category.as_str()), Some(category.as_str())),
        ("title", Some(previous.title.as_str()), Some(title)),
        ("description", previous.description.as_deref(), description.as_deref()),
        ("source_url", previous.source_url.as_deref(), source_url.as_deref()),
        ("status", Some(previous.status.as_str()), Some(status)),
        ("priority", Some(previous.priority.as_str()), Some(priority)),
        ("due_at", previous.due_at.as_deref(), due_at.as_deref()),
        (
            "planned_at",
            previous.planned_at.as_deref(),
            planned_at.as_deref(),
        ),
        (
            "deferred_until",
            previous.deferred_until.as_deref(),
            deferred_until.as_deref(),
        ),
    ] {
        if old != new {
            times.insert(column.into(), Value::from(now.clone()));
        }
    }
    let item: Item = sqlx::query_as(
        "UPDATE attention_items SET category=?,title=?,description=?,source_url=?,status=?,priority=?,due_at=?,planned_at=?,deferred_until=?,completed_at=?,updated_at=?,field_times=?,version=version+1 WHERE id=? RETURNING *")
        .bind(&category).bind(title).bind(description).bind(source_url).bind(status).bind(priority).bind(due_at).bind(planned_at).bind(deferred_until)
        .bind(completed_at).bind(&now).bind(Value::Object(times).to_string())
        .bind(id).fetch_one(&mut *tx).await?;
    let mut changes = serde_json::Map::new();
    let values = [
        (
            "category",
            serde_json::json!(previous.category),
            serde_json::json!(item.category),
        ),
        (
            "title",
            serde_json::json!(previous.title),
            serde_json::json!(item.title),
        ),
        (
            "description",
            serde_json::json!(previous.description),
            serde_json::json!(item.description),
        ),
        (
            "source_url",
            serde_json::json!(previous.source_url),
            serde_json::json!(item.source_url),
        ),
        (
            "status",
            serde_json::json!(previous.status),
            serde_json::json!(item.status),
        ),
        (
            "urgent",
            serde_json::json!(previous.priority == "urgent"),
            serde_json::json!(item.priority == "urgent"),
        ),
        (
            "due_at",
            serde_json::json!(previous.due_at),
            serde_json::json!(item.due_at),
        ),
        (
            "planned_at",
            serde_json::json!(previous.planned_at),
            serde_json::json!(item.planned_at),
        ),
        (
            "deferred_until",
            serde_json::json!(previous.deferred_until),
            serde_json::json!(item.deferred_until),
        ),
    ];
    for (field, old, new) in values {
        if old != new {
            changes.insert(field.into(), serde_json::json!({ "old": old, "new": new }));
        }
    }
    let mut detail = fields.clone();
    detail["actor"] = serde_json::json!(actor);
    detail["changes"] = Value::Object(changes);
    sqlx::query("INSERT INTO attention_events VALUES (?,?, 'updated',?, ?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(id)
        .bind(&now)
        .bind(detail.to_string())
        .execute(&mut *tx)
        .await?;
    Ok(item)
}

fn text<'a>(row: &'a Value, key: &str) -> Result<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("import record missing {key}"))
}

pub async fn import(db: &SqlitePool, input: Import) -> Result<Value> {
    let mut tx = begin_write(db).await?;
    let value = import_in(&mut tx, input).await?;
    tx.commit().await?;
    Ok(value)
}

/// [`import`] inside the caller's transaction.
pub(crate) async fn import_in(conn: &mut SqliteConnection, input: Import) -> Result<Value> {
    required(&input.source, "source", 120)?;
    let tx = conn;
    let category = canonical_category(&mut *tx, &input.category).await?;
    let mut task_ids = std::collections::HashSet::new();
    let mut event_ids = std::collections::HashSet::new();
    for row in &input.tasks {
        let key = text(row, "id")?;
        ensure!(task_ids.insert(key), "duplicate task ID in import");
        let id = format!("{}:{key}", input.source);
        let source_url = row["action_url"].as_str().or(row["evidence_url"].as_str());
        let result = sqlx::query(
            "INSERT INTO attention_items
            (id,category,title,description,source,source_key,source_url,status,owner,priority,
             due_at,planned_at,deferred_until,completed_at,created_at,updated_at,source_record)
            VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
            ON CONFLICT(source,source_key) DO NOTHING",
        )
        .bind(&id)
        .bind(&category)
        .bind(text(row, "title")?)
        .bind(row["description"].as_str())
        .bind(&input.source)
        .bind(key)
        .bind(source_url)
        .bind(text(row, "status")?)
        .bind(text(row, "owner")?)
        .bind(text(row, "priority")?)
        .bind(row["due_at"].as_str())
        .bind(row["planned_at"].as_str())
        .bind(row["deferred_until"].as_str())
        .bind(row["completed_at"].as_str())
        .bind(text(row, "created_at")?)
        .bind(text(row, "updated_at")?)
        .bind(row.to_string())
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            let saved: Option<String> =
                sqlx::query_scalar("SELECT source_record FROM attention_items WHERE id=?")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if saved.as_deref() != Some(&row.to_string()) {
                bail!("a previously imported task has different source data; no rows imported");
            }
        }
    }
    for row in &input.events {
        let key = text(row, "id")?;
        ensure!(event_ids.insert(key), "duplicate event ID in import");
        let task = text(row, "task_id")?;
        ensure!(
            task_ids.contains(task),
            "event references a task absent from import"
        );
        let id = format!("{}:{key}", input.source);
        let result = sqlx::query(
            "INSERT INTO attention_events VALUES (?,?,?,?,?) ON CONFLICT(id) DO NOTHING",
        )
        .bind(&id)
        .bind(format!("{}:{task}", input.source))
        .bind(text(row, "event_type")?)
        .bind(text(row, "occurred_at")?)
        .bind(row.to_string())
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            let saved: String =
                sqlx::query_scalar("SELECT detail FROM attention_events WHERE id=?")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            ensure!(
                saved == row.to_string(),
                "a previously imported event has different source data"
            );
        }
    }
    Ok(serde_json::json!({"tasks":task_ids.len(),"events":event_ids.len()}))
}

#[cfg(test)]
mod homelab_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migration_accepts_old_and_partly_upgraded_ledgers() {
        for with_series in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("attention.db");
            {
                // A ledger written before versioned migrations existed.
                let pool = crate::db::open(&path).await.unwrap();
                sqlx::raw_sql(INITIAL_SCHEMA).execute(&pool).await.unwrap();
                if with_series {
                    // The first series build added these without a version row.
                    sqlx::raw_sql(SERIES_SCHEMA).execute(&pool).await.unwrap();
                    sqlx::query("ALTER TABLE attention_items ADD COLUMN series_id TEXT")
                        .execute(&pool)
                        .await
                        .unwrap();
                }
                add_category(&pool, "Work").await.unwrap();
                sqlx::query(
                    "INSERT INTO attention_items(id,category,title,source,status,owner,priority,created_at,updated_at)
                     VALUES ('old','Work','Old','fixture','open','operator','normal','2026-01-01','2026-01-01')",
                )
                .execute(&pool)
                .await
                .unwrap();
                pool.close().await;
            }
            let db = open_at(&path).await.unwrap();
            let listing = listing(&db, false).await.unwrap();
            assert_eq!(listing.items.len(), 1);
            assert_eq!(listing.items[0].series_id, None);
            let enforced: i64 = sqlx::query_scalar(
                r#"SELECT count(*) FROM pragma_foreign_key_list('attention_items') WHERE "from" = 'series_id'"#,
            ).fetch_one(&db).await.unwrap();
            assert_eq!(enforced, 1);
            let versions: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version")
                    .fetch_all(&db)
                    .await
                    .unwrap();
            assert_eq!(versions, [1, 2, 3, 4, 5, 6]);
            // Opening again runs nothing.
            open_at(&path).await.unwrap();
        }
    }

    #[tokio::test]
    async fn upgrade_from_each_versioned_attention_history() {
        use crate::migrate::{migrate_steps, Migration, Step};

        // 16b90118's ledger DDL is identical to the v1 SQL in both tips.
        let v1 = |name| Migration {
            version: 1,
            name,
            step: Step::Sql(INITIAL_SCHEMA),
        };
        let branch = [
            v1("operator attention ledger"),
            Migration {
                version: 2,
                name: "attention item versions",
                step: Step::Sql(
                    "ALTER TABLE attention_items ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
                ),
            },
            Migration {
                version: 3,
                name: "per-field attention edit times",
                step: Step::Sql(
                    "ALTER TABLE attention_items ADD COLUMN field_times TEXT NOT NULL DEFAULT '{}'",
                ),
            },
        ];
        // b33f3f87's v2 creates SERIES_SCHEMA and adds the same series_id FK.
        let main = [
            v1("baseline"),
            Migration {
                version: 2,
                name: "recurring-series",
                step: Step::Rust(series_v2),
            },
        ];
        let baseline = [v1("baseline")];
        let mut final_schema = None;
        for history in [&baseline[..], &main[..], &branch[..]] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("attention.db");
            let db = crate::db::open(&path).await.unwrap();
            migrate_steps(&db, history).await.unwrap();
            sqlx::raw_sql(
                "INSERT INTO categories VALUES ('Example');
                 INSERT INTO attention_items(id,category,title,source,status,owner,priority,created_at,updated_at)
                 VALUES ('old','Example','Original','fixture','open','operator','normal','2026-01-01','2026-01-01');
                 INSERT INTO attention_events VALUES ('history','old','added','2026-01-01','{}');",
            ).execute(&db).await.unwrap();
            if history.len() == 2 {
                sqlx::raw_sql(
                    "INSERT INTO attention_series
                     (id, category, title, parts, rrule, lead_days, holiday_calendars, active, starts_on, created_at, updated_at)
                     VALUES ('s','Example','Series','[]','FREQ=DAILY',0,'[]',1,'2026-01-01','2026-01-01','2026-01-01');
                     UPDATE attention_items SET series_id = 's' WHERE id = 'old';
                     INSERT INTO holidays VALUES ('Example','2026-01-02','A holiday');",
                ).execute(&db).await.unwrap();
            }
            let field_times = r#"{"due_at":"2026-01-02T00:00:00Z"}"#;
            if history.len() == 3 {
                sqlx::query("UPDATE attention_items SET version = 7, field_times = ?")
                    .bind(field_times)
                    .execute(&db)
                    .await
                    .unwrap();
            }
            db.close().await;

            let db = open_at(&path).await.unwrap();
            assert_eq!(crate::migrate::migrate(&db, &SCHEMA).await.unwrap(), 0);
            let versions: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version")
                    .fetch_all(&db)
                    .await
                    .unwrap();
            assert_eq!(versions, [1, 2, 3, 4, 5, 6]);
            let name: String =
                sqlx::query_scalar("SELECT name FROM schema_migrations WHERE version = 2")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(name, "recurring-series");
            let row: (String, i64, String, Option<String>) = sqlx::query_as(
                "SELECT title, version, field_times, series_id FROM attention_items WHERE id = 'old'",
            ).fetch_one(&db).await.unwrap();
            assert_eq!(row.0, "Original");
            assert_eq!(row.1, if history.len() == 3 { 7 } else { 1 });
            assert_eq!(
                row.2,
                if history.len() == 3 {
                    field_times
                } else {
                    "{}"
                }
            );
            assert_eq!(
                row.3.as_deref(),
                if history.len() == 2 { Some("s") } else { None }
            );
            assert_eq!(super::history(&db, "old").await.unwrap().events.len(), 1);
            let holiday: Option<String> = sqlx::query_scalar("SELECT name FROM holidays")
                .fetch_optional(&db)
                .await
                .unwrap();
            assert_eq!(
                holiday.as_deref(),
                if history.len() == 2 {
                    Some("A holiday")
                } else {
                    None
                }
            );

            // Compare the schema semantically: appended column positions vary by history.
            let schema: Vec<(String, String, String, i64, Option<String>, i64)> = sqlx::query_as(
                "SELECT m.name, c.name, c.type, c.[notnull], c.dflt_value, c.pk
                 FROM sqlite_schema m, pragma_table_info(m.name) c WHERE m.type = 'table'
                 ORDER BY m.name, c.name",
            )
            .fetch_all(&db)
            .await
            .unwrap();
            if let Some(expected) = &final_schema {
                assert_eq!(&schema, expected);
            } else {
                final_schema = Some(schema);
            }
            let violations = sqlx::query("PRAGMA foreign_key_check")
                .fetch_all(&db)
                .await
                .unwrap();
            assert!(violations.is_empty());
        }
    }

    async fn apply(db: &SqlitePool, id: &str, fields: Value) -> Result<Item> {
        edit(db, id, Edit::parse(&fields)?, &fields, "cli").await
    }

    #[tokio::test]
    async fn edit_task_text_and_record_changes() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let db = open_at(&dir.path().join("attention.db")).await.unwrap();
        add_category(&db, "Work").await.unwrap();
        let original = add(
            &db,
            serde_json::from_value(json!({
                "category": "Work", "title": "Sample", "description": "Initial details",
                "source": "fixture", "source_key": "sample", "source_url": "https://example.invalid"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let id = &original.id;
        let renamed = apply(
            &db,
            id,
            json!({
                "expected_updated_at": original.updated_at, "title": "  Revised sample  "
            }),
        )
        .await
        .unwrap();
        assert_eq!(renamed.title, "Revised sample");
        assert_eq!(renamed.description, original.description);
        let described = apply(
            &db,
            id,
            json!({
                "expected_updated_at": renamed.updated_at, "description": "Revised details"
            }),
        )
        .await
        .unwrap();
        assert_eq!(described.title, renamed.title);
        assert_eq!(described.description.as_deref(), Some("Revised details"));
        let saved = apply(
            &db,
            id,
            json!({
                "expected_updated_at": described.updated_at, "title": "Final sample",
                "description": null, "source_url": null, "due_at": "2030-01-02"
            }),
        )
        .await
        .unwrap();
        assert_eq!(saved.title, "Final sample");
        assert_eq!(saved.description, None);
        assert_eq!(saved.source_url, None);
        assert_eq!(saved.due_at.as_deref(), Some("2030-01-02"));
        assert_eq!(saved.id, original.id);
        assert_eq!(saved.created_at, original.created_at);

        let stale = apply(
            &db,
            id,
            json!({
                "expected_updated_at": original.updated_at, "title": "Stale edit"
            }),
        )
        .await;
        assert!(matches!(stale, Err(error) if error.is::<Conflict>()));
        for invalid_title in [json!("  "), json!(null), json!("x".repeat(301))] {
            assert!(apply(
                &db,
                id,
                json!({
                    "expected_updated_at": saved.updated_at, "title": invalid_title
                })
            )
            .await
            .is_err());
        }
        for field in ["id", "source", "source_key", "created_at"] {
            let mut fields = json!({"expected_updated_at": saved.updated_at});
            fields[field] = Value::Null;
            let result = apply(&db, id, fields).await;
            assert!(
                matches!(result, Err(error) if error.to_string() == format!("{field} cannot be edited"))
            );
        }

        let listing = listing(&db, false).await.unwrap();
        assert_eq!(
            serde_json::to_value(&listing.items[0]).unwrap(),
            serde_json::to_value(&saved).unwrap()
        );
        let audit = history(&db, id).await.unwrap();
        assert_eq!(audit.events.len(), 4);
        for (event, item) in audit.events[1..].iter().zip([renamed, described, saved]) {
            assert_eq!(event.event_type, "updated");
            assert_eq!(event.occurred_at, item.updated_at);
            assert_eq!(event.detail["actor"], "cli");
        }
        assert_eq!(
            audit.events[1].detail["changes"],
            json!({
                "title": {"old": "Sample", "new": "Revised sample"}
            })
        );
        assert_eq!(
            audit.events[2].detail["changes"],
            json!({
                "description": {"old": "Initial details", "new": "Revised details"}
            })
        );
        assert_eq!(
            audit.events[3].detail["changes"],
            json!({
                "title": {"old": "Revised sample", "new": "Final sample"},
                "description": {"old": "Revised details", "new": null},
                "source_url": {"old": "https://example.invalid", "new": null},
                "due_at": {"old": null, "new": "2030-01-02"}
            })
        );
    }

    #[test]
    fn dates_are_canonical_for_new_writes() {
        assert_eq!(
            date(Some("2025-1-2")).unwrap().as_deref(),
            Some("2025-01-02")
        );
        assert_eq!(
            date(Some("2025-01-02T02:00:00+02:00")).unwrap().as_deref(),
            Some("2025-01-02T00:00:00+00:00")
        );
    }
}


#[cfg(test)]
mod migration_shape_tests {
    use super::*;

    #[tokio::test]
    async fn the_repair_rejects_lookalike_columns_and_tables() {
        for (ddl, message) in [
            ("ALTER TABLE attention_items ADD COLUMN version TEXT NOT NULL DEFAULT 'bad'", "attention_items.version"),
            ("ALTER TABLE attention_items ADD COLUMN series_id TEXT;
              INSERT INTO categories(name) VALUES ('Example');
              INSERT INTO attention_items(id,category,title,source,status,owner,priority,created_at,updated_at,series_id)
                VALUES ('scratch','Example','Item','fixture','open','operator','normal','2026-01-01','2026-01-01','orphan')",
             "attention_items.series_id"),
            ("CREATE TABLE holidays (day TEXT PRIMARY KEY)", "holidays"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let pool = crate::db::open(&dir.path().join("scratch.db")).await.unwrap();
            for statement in INITIAL_SCHEMA.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                sqlx::query(statement).execute(&pool).await.unwrap();
            }
            sqlx::raw_sql(ddl).execute(&pool).await.unwrap();
            let err = crate::migrate::migrate(&pool, &SCHEMA).await.unwrap_err();
            assert!(format!("{err:#}").contains(message), "{err:#}");
        }
    }
}
