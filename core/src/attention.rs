//! Operator actions surfaced by the vault home and other local clients.
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, SqlitePool};
use std::path::Path;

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub source: String,
    pub category: String,
    pub tasks: Vec<Value>,
    pub events: Vec<Value>,
}

pub async fn open(workspace: &Path) -> Result<SqlitePool> {
    let path = workspace.join("memory/attention.db");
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
    match options.open(&path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let pool = crate::db::open(&path).await?;
    sqlx::raw_sql(SCHEMA).execute(&pool).await?;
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

fn date(value: Option<&str>) -> Result<Option<&str>> {
    if let Some(value) = value {
        ensure!(
            DateTime::parse_from_rfc3339(value).is_ok()
                || NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok(),
            "use YYYY-MM-DD or an RFC 3339 timestamp"
        );
    }
    Ok(value)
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
    for item in &mut items {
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
                id, event_type, occurred_at, detail: serde_json::from_str(&detail)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(AttentionHistory {
        original: original.as_deref().map(serde_json::from_str).transpose()?,
        events,
    })
}

pub async fn add(db: &SqlitePool, input: NewItem) -> Result<Item> {
    required(&input.title, "title", 300)?;
    required(&input.source, "source", 120)?;
    if let Some(key) = &input.source_key {
        required(key, "source key", 500)?;
    }
    let due_at = date(input.due_at.as_deref())?;
    let planned_at = date(input.planned_at.as_deref())?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = timestamp();
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let item = sqlx::query_as::<_, Item>(
        "INSERT INTO attention_items
         (id,category,title,description,source,source_key,source_url,status,owner,priority,due_at,planned_at,created_at,updated_at)
         VALUES (?,?,?,?,?,?,?,'open','operator',?,?,?,?,?)
         ON CONFLICT(source,source_key) DO NOTHING RETURNING *")
        .bind(&id).bind(input.category).bind(input.title.trim())
        .bind(input.description).bind(&input.source).bind(&input.source_key)
        .bind(input.source_url).bind(if input.urgent == Some(true) {"urgent"} else {"normal"})
        .bind(due_at).bind(planned_at).bind(&now).bind(&now).fetch_optional(&mut *tx).await?;
    let item = match item {
        Some(item) => {
            sqlx::query("INSERT INTO attention_events VALUES (?,?, 'created',?, '{}')")
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(&id)
                .bind(&now)
                .execute(&mut *tx)
                .await?;
            item
        }
        None => {
            sqlx::query_as("SELECT * FROM attention_items WHERE source=? AND source_key=?")
                .bind(input.source)
                .bind(input.source_key)
                .fetch_one(&mut *tx)
                .await?
        }
    };
    tx.commit().await?;
    Ok(item)
}

#[derive(Debug, thiserror::Error)]
#[error("task changed; reload it before editing")]
pub struct Conflict;

pub async fn edit(db: &SqlitePool, id: &str, input: Edit, fields: &Value) -> Result<Item> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let previous: Item = sqlx::query_as("SELECT * FROM attention_items WHERE id=?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .context("task not found")?;
    if previous.updated_at != input.expected_updated_at {
        return Err(Conflict.into());
    }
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
    fn changed_date<'a>(
        key: &str,
        fields: &Value,
        proposed: &'a Option<String>,
        old: &'a Option<String>,
    ) -> Result<Option<&'a str>> {
        if fields.get(key).is_none() {
            return Ok(old.as_deref());
        }
        date(proposed.as_deref())
    }
    let item = sqlx::query_as(
        "UPDATE attention_items SET status=?,priority=?,due_at=?,planned_at=?,deferred_until=?,completed_at=?,updated_at=? WHERE id=? RETURNING *")
        .bind(status).bind(priority)
        .bind(changed_date("due_at", fields, &input.due_at, &previous.due_at)?)
        .bind(changed_date("planned_at", fields, &input.planned_at, &previous.planned_at)?)
        .bind(changed_date("deferred_until", fields, &input.deferred_until, &previous.deferred_until)?)
        .bind(completed_at).bind(&now).bind(id).fetch_one(&mut *tx).await?;
    sqlx::query("INSERT INTO attention_events VALUES (?,?, 'updated',?, ?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(id)
        .bind(&now)
        .bind(fields.to_string())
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
