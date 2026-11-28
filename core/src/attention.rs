//! Operator actions surfaced by the vault home and other local clients.
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, SqlitePool};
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

pub(crate) const DB: &str = "memory/attention.db";
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema {
    db: DB,
    migrations: &[
        crate::migrate::Migration {
            version: 1,
            name: "operator attention ledger",
            step: crate::migrate::Step::Sql(INITIAL_SCHEMA),
        },
        crate::migrate::Migration {
            version: 2,
            name: "attention item versions",
            step: crate::migrate::Step::Sql(
                "ALTER TABLE attention_items ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
            ),
        },
        crate::migrate::Migration {
            version: 3,
            name: "per-field attention edit times",
            step: crate::migrate::Step::Sql(
                "ALTER TABLE attention_items ADD COLUMN field_times TEXT NOT NULL DEFAULT '{}'",
            ),
        },
    ],
};

#[derive(FromRow, Serialize, Deserialize, ts_rs::TS)]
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
}

#[derive(Serialize)]
pub struct Listing {
    pub categories: Vec<String>,
    pub items: Vec<Item>,
}

#[derive(Deserialize, Serialize)]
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
    let pool = crate::db::open(&workspace.join(DB)).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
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

async fn canonical_category(conn: &mut sqlx::SqliteConnection, name: &str) -> Result<String> {
    sqlx::query_scalar("SELECT name FROM categories WHERE name = ?")
        .bind(name)
        .fetch_one(conn)
        .await
        .context("category not found")
}

pub async fn add(db: &SqlitePool, input: NewItem) -> Result<Item> {
    required(&input.title, "title", 300)?;
    required(&input.source, "source", 120)?;
    if let Some(key) = &input.source_key {
        required(key, "source key", 500)?;
    }
    let due_at = date(input.due_at.as_deref())?;
    let planned_at = date(input.planned_at.as_deref())?;
    let urgent = input.urgent == Some(true);
    let id = uuid::Uuid::new_v4().to_string();
    let now = timestamp();
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let category = canonical_category(&mut tx, &input.category).await?;
    let filing = serde_json::json!({
        "title": input.title.trim(), "category": category, "description": input.description,
        "source_url": input.source_url, "due_at": due_at, "planned_at": planned_at, "urgent": urgent,
    });
    let item = sqlx::query_as::<_, Item>(
        "INSERT INTO attention_items
         (id,category,title,description,source,source_key,source_url,status,owner,priority,due_at,planned_at,created_at,updated_at)
         VALUES (?,?,?,?,?,?,?,'open','operator',?,?,?,?,?)
         ON CONFLICT(source,source_key) DO NOTHING RETURNING *")
        .bind(&id).bind(&category).bind(input.title.trim())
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
                Some(original) => {
                    let mut original = original.clone();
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
                None => {
                    prior.title == input.title.trim()
                        && prior.category.eq_ignore_ascii_case(&category)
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
    let item = sqlx::query_as(
        "UPDATE attention_items SET status=?,priority=?,due_at=?,planned_at=?,deferred_until=?,completed_at=?,updated_at=?,field_times=?,version=version+1 WHERE id=? RETURNING *")
        .bind(status).bind(priority).bind(due_at).bind(planned_at).bind(deferred_until)
        .bind(completed_at).bind(&now).bind(Value::Object(times).to_string())
        .bind(id).fetch_one(&mut *tx).await?;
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
    let category = canonical_category(&mut tx, &input.category).await?;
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
    tx.commit().await?;
    Ok(serde_json::json!({"tasks":task_ids.len(),"events":event_ids.len()}))
}

pub(crate) fn merge_edit(
    before: &serde_json::Map<String, Value>,
    current: &serde_json::Map<String, Value>,
    returning: &serde_json::Map<String, Value>,
    version: i64,
) -> (
    serde_json::Map<String, Value>,
    serde_json::Map<String, Value>,
) {
    type Row = serde_json::Map<String, Value>;
    let times = |row: &Row| {
        row.get("field_times")
            .and_then(Value::as_str)
            .and_then(|json| serde_json::from_str::<Row>(json).ok())
            .unwrap_or_default()
    };
    let mut current_times = times(current);
    let return_times = times(returning);
    let mut merged = current.clone();
    let mut replaced = Row::new();
    for field in [
        "status",
        "priority",
        "due_at",
        "planned_at",
        "deferred_until",
    ] {
        let Some(incoming) = returning.get(field) else {
            continue;
        };
        let canonical = |value: &Value| {
            if matches!(field, "due_at" | "planned_at" | "deferred_until") {
                if let Ok(Some(canonical)) = date(value.as_str()) {
                    return Value::String(canonical);
                }
            }
            value.clone()
        };
        let incoming = canonical(incoming);
        let saved = current.get(field).map(canonical);
        let before = before.get(field).map(canonical);
        if Some(&incoming) == before.as_ref() || Some(&incoming) == saved.as_ref() {
            continue;
        }
        let incoming_at = return_times
            .get(field)
            .or_else(|| returning.get("updated_at"));
        if saved != before {
            let saved_at = current_times
                .get(field)
                .or_else(|| current.get("updated_at"));
            let parsed = |value: Option<&Value>| {
                value
                    .and_then(Value::as_str)
                    .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            };
            let incoming_later = parsed(incoming_at) > parsed(saved_at);
            let (kept, displaced) = if incoming_later {
                (Some(&incoming), saved.as_ref())
            } else {
                (saved.as_ref(), Some(&incoming))
            };
            replaced.insert(
                field.into(),
                serde_json::json!({"kept": kept, "replaced": displaced}),
            );
            if !incoming_later {
                continue;
            }
        }
        merged.insert(field.into(), incoming);
        if field == "status" {
            // Completion time follows the accepted status, as in a local edit.
            let completed_at = returning
                .get("completed_at")
                .cloned()
                .unwrap_or(Value::Null);
            merged.insert("completed_at".into(), completed_at);
        }
        if let Some(at) = incoming_at {
            current_times.insert(field.into(), at.clone());
        }
    }
    if &merged != current {
        let current_version = current.get("version").and_then(Value::as_i64).unwrap_or(0);
        merged.insert(
            "version".into(),
            Value::from(current_version.max(version).saturating_add(1)),
        );
        merged.insert("updated_at".into(), Value::from(timestamp()));
        merged.insert(
            "field_times".into(),
            Value::Object(current_times).to_string().into(),
        );
    }
    (merged, replaced)
}

pub(crate) async fn apply_change(
    workspace: &Path,
    record: &crate::swarm::changes::ChangeRecord,
    rule: crate::swarm::rules::Rule,
) -> std::result::Result<crate::swarm::changes::Applied, String> {
    let pool = open(workspace)
        .await
        .map_err(|error| format!("{error:#}"))?;
    crate::swarm::changes::apply_with(&pool, record, rule, &|_| Ok(())).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returning_edit_compares_and_stores_canonical_dates() {
        let before = serde_json::json!({"due_at":"2025-1-2", "planned_at":null});
        let current = serde_json::json!({"due_at":"2025-01-03", "planned_at":null});
        let returning = serde_json::json!({
            "due_at":"2025-01-02", "planned_at":"2025-01-04T02:00:00+02:00"
        });
        let (merged, replaced) = merge_edit(
            before.as_object().unwrap(),
            current.as_object().unwrap(),
            returning.as_object().unwrap(),
            1,
        );
        assert_eq!(merged["due_at"], "2025-01-03");
        assert_eq!(merged["planned_at"], "2025-01-04T00:00:00+00:00");
        assert!(replaced.is_empty());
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
