//! Operator actions surfaced by the vault home and other local clients.
pub mod holidays;
pub mod series;

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, SqlitePool};
use std::path::Path;

/// Ledger tables of the first rollout (migration v1).
const SCHEMA: &str = "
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

const MIGRATIONS: &[crate::migrate::Migration] = &[
    crate::migrate::Migration {
        version: 1,
        name: "baseline",
        step: crate::migrate::Step::Sql(SCHEMA),
    },
    crate::migrate::Migration {
        version: 2,
        name: "recurring-series",
        step: crate::migrate::Step::Rust(series_v2),
    },
];

/// Idempotent: a ledger opened by the build that introduced series already
/// has these tables and the column, and two processes may run it at once.
fn series_v2(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        sqlx::raw_sql(SERIES_SCHEMA).execute(pool).await?;
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('attention_items')")
                .fetch_all(pool)
                .await?;
        if !columns.iter().any(|name| name == "series_id") {
            if let Err(err) = sqlx::query(
                "ALTER TABLE attention_items ADD COLUMN series_id TEXT REFERENCES attention_series(id)",
            )
            .execute(pool)
            .await
            {
                if !err.to_string().contains("duplicate column name") {
                    return Err(err.into());
                }
            }
        }
        Ok(())
    })
}

#[derive(FromRow, Serialize, ts_rs::TS)]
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
    #[serde(skip_serializing)]
    pub source_record: Option<String>,
    /// The recurring series that filed this item.
    pub series_id: Option<String>,
    /// Set by the listing when the deadline is a holiday in one of the
    /// series' calendars.
    #[sqlx(skip)]
    pub holiday: Option<String>,
}

#[derive(Serialize)]
pub struct Listing {
    pub categories: Vec<String>,
    pub items: Vec<Item>,
}

#[derive(Deserialize)]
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
            ensure!(fields.get(field).is_none(), "{field} cannot be edited");
        }
        Ok(serde_json::from_value(fields.clone())?)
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
    open_at(&workspace.join("memory/attention.db")).await
}

pub(crate) async fn open_at(path: &Path) -> Result<SqlitePool> {
    // Task descriptions may include personal information. Set permissions
    // before SQLite opens the file and creates its sidecars.
    std::fs::create_dir_all(path.parent().context("task database parent")?)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let pool = crate::db::open(path).await?;
    crate::migrate::migrate(&pool, MIGRATIONS).await?;
    Ok(pool)
}

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn required(value: &str, field: &str, max: usize) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && value.len() <= max && !value.contains('\0'),
        "{field} must contain 1 to {max} bytes"
    );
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
            _ => bail!("use YYYY-MM-DD or an RFC 3339 timestamp"),
        })
        .transpose()
}

pub async fn add_category(db: &SqlitePool, name: &str) -> Result<()> {
    required(name, "category", 80)?;
    ensure!(name.trim() == name, "trim the category name");
    sqlx::query("INSERT OR IGNORE INTO categories(name) VALUES (?)")
        .bind(name)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn listing(db: &SqlitePool, history: bool) -> Result<Listing> {
    let categories = sqlx::query_scalar("SELECT name FROM categories ORDER BY name COLLATE NOCASE")
        .fetch_all(db)
        .await?;
    let mut items: Vec<Item> = sqlx::query_as(
        "SELECT * FROM attention_items
        WHERE ? OR (owner = 'operator' AND status NOT IN ('completed','cancelled'))
        ORDER BY created_at DESC, id",
    )
    .bind(history)
    .fetch_all(db)
    .await?;
    let calendars = series::calendars(db).await?;
    for item in &mut items {
        if let (Some(series), Some(AttentionDate::Day(day))) = (
            &item.series_id,
            item.due_at.as_deref().and_then(AttentionDate::parse),
        ) {
            if let Some(names) = calendars.get(series).filter(|names| !names.is_empty()) {
                item.holiday = holidays::note(db, names, day).await?;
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

#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
pub struct AttentionHistory {
    #[ts(type = "unknown")]
    pub original: Option<Value>,
    pub events: Vec<AttentionEvent>,
}

#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
pub struct AttentionEvent {
    pub id: String,
    pub event_type: String,
    pub occurred_at: String,
    #[ts(type = "unknown")]
    pub detail: Value,
}

pub async fn history(db: &SqlitePool, id: &str) -> Result<AttentionHistory> {
    let original: Option<String> =
        sqlx::query_scalar("SELECT source_record FROM attention_items WHERE id=?")
            .bind(id)
            .fetch_one(db)
            .await
            .context("task not found")?;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id,event_type,occurred_at,detail FROM attention_events
         WHERE item_id=? ORDER BY occurred_at,id",
    )
    .bind(id)
    .fetch_all(db)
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
    })
}

const TITLE_MAX_BYTES: usize = 300;

pub async fn add(db: &SqlitePool, input: NewItem) -> Result<Item> {
    required(&input.title, "title", TITLE_MAX_BYTES)?;
    required(&input.source, "source", 120)?;
    if let Some(key) = &input.source_key {
        required(key, "source key", 500)?;
    }
    let due_at = date(input.due_at.as_deref())?;
    let planned_at = date(input.planned_at.as_deref())?;
    let urgent = input.urgent == Some(true);
    let filing = serde_json::json!({
        "title": input.title.trim(), "category": input.category, "description": input.description,
        "source_url": input.source_url, "due_at": due_at, "planned_at": planned_at, "urgent": urgent,
    });
    let id = uuid::Uuid::new_v4().to_string();
    let now = timestamp();
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let item = sqlx::query_as::<_, Item>(
        "INSERT INTO attention_items
         (id,category,title,description,source,source_key,source_url,status,owner,priority,due_at,planned_at,created_at,updated_at)
         VALUES (?,?,?,?,?,?,?,'open','operator',?,?,?,?,?)
         ON CONFLICT(source,source_key) DO NOTHING RETURNING *")
        .bind(&id).bind(&input.category).bind(input.title.trim())
        .bind(&input.description).bind(&input.source).bind(&input.source_key)
        .bind(&input.source_url).bind(if urgent {"urgent"} else {"normal"})
        .bind(&due_at).bind(&planned_at).bind(&now).bind(&now).fetch_optional(&mut *tx).await?;
    let item = match item {
        Some(item) => {
            sqlx::query("INSERT INTO attention_events VALUES (?,?, 'created',?, ?)")
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(&id)
                .bind(&now)
                .bind(serde_json::json!({"filing": filing}).to_string())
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
            let detail: Option<String> = sqlx::query_scalar(
                "SELECT detail FROM attention_events WHERE item_id=? AND event_type='created' ORDER BY occurred_at, id LIMIT 1"
            ).bind(&prior.id).fetch_optional(&mut *tx).await?;
            let detail: Value = detail
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            let matches = match detail.get("filing") {
                Some(original) => original == &filing,
                // Older rows have no original filing receipt. Compare values
                // still present on the row and refuse an ambiguous mismatch.
                None => {
                    prior.title == input.title.trim()
                        && prior.category == input.category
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
    };
    tx.commit().await?;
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
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let previous: Item = sqlx::query_as("SELECT * FROM attention_items WHERE id=?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .context("task not found")?;
    if previous.updated_at != input.expected_updated_at {
        return Err(Conflict.into());
    }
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
    ensure!(
        matches!(
            status,
            "open" | "in_progress" | "waiting" | "deferred" | "completed" | "cancelled"
        ),
        "invalid task status"
    );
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
    let item: Item = sqlx::query_as(
        "UPDATE attention_items SET title=?,description=?,source_url=?,status=?,priority=?,due_at=?,planned_at=?,deferred_until=?,completed_at=?,updated_at=? WHERE id=? RETURNING *")
        .bind(title).bind(description).bind(source_url).bind(status).bind(priority)
        .bind(changed_date("due_at", fields, &input.due_at, &previous.due_at)?)
        .bind(changed_date("planned_at", fields, &input.planned_at, &previous.planned_at)?)
        .bind(changed_date("deferred_until", fields, &input.deferred_until, &previous.deferred_until)?)
        .bind(completed_at).bind(&now).bind(id).fetch_one(&mut *tx).await?;
    let mut changes = serde_json::Map::new();
    let values = [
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
    tx.commit().await?;
    Ok(item)
}

fn text<'a>(row: &'a Value, key: &str) -> Result<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("import record missing {key}"))
}

pub async fn import(db: &SqlitePool, input: Import) -> Result<Value> {
    required(&input.source, "source", 120)?;
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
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
        .bind(&input.category)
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
    tx.commit().await?;
    Ok(serde_json::json!({"tasks":task_ids.len(),"events":event_ids.len()}))
}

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
                sqlx::raw_sql(SCHEMA).execute(&pool).await.unwrap();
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
            let versions: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version")
                    .fetch_all(&db)
                    .await
                    .unwrap();
            assert_eq!(versions, [1, 2]);
            // Opening again runs nothing.
            open_at(&path).await.unwrap();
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
