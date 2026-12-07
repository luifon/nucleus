//! Recurring series (ADR-051): rules that file ledger items at the right
//! time, ahead of their deadlines.
//!
//! A series has one of two triggers. A schedule series carries an RFC 5545
//! RRULE whose occurrences are deadlines; each occurrence is filed
//! `lead_days` before its deadline. A reminder series names a reminder;
//! each successful fire of that reminder files one occurrence with no
//! deadline. Every part of the series becomes its own item. An item's key
//! is `<series id>|<occurrence day>|<part>`, so filing the same occurrence
//! again changes nothing.
use super::{holidays, required, timestamp, Item};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Days, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, SqliteConnection, SqlitePool};

/// Occurrences one materialization pass may file per series. A schedule
/// that has been off for years stops here instead of filing thousands.
const MAX_OCCURRENCES_PER_PASS: u16 = 400;
const MAX_PARTS: usize = 20;
const MAX_LEAD_DAYS: i64 = 366;

#[derive(FromRow)]
struct Row {
    id: String,
    category: String,
    title: String,
    description: Option<String>,
    parts: String,
    rrule: Option<String>,
    reminder_id: Option<i64>,
    lead_days: i64,
    holiday_calendars: String,
    active: bool,
    starts_on: String,
    materialized_through: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Series {
    pub id: String,
    pub category: String,
    pub title: String,
    pub description: Option<String>,
    pub parts: Vec<String>,
    pub rrule: Option<String>,
    pub reminder_id: Option<i64>,
    pub lead_days: i64,
    pub holiday_calendars: Vec<String>,
    pub active: bool,
    pub starts_on: String,
    pub materialized_through: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl TryFrom<Row> for Series {
    type Error = anyhow::Error;
    fn try_from(row: Row) -> Result<Self> {
        Ok(Series {
            parts: serde_json::from_str(&row.parts).context("series parts")?,
            holiday_calendars: serde_json::from_str(&row.holiday_calendars)
                .context("series holiday calendars")?,
            id: row.id,
            category: row.category,
            title: row.title,
            description: row.description,
            rrule: row.rrule,
            reminder_id: row.reminder_id,
            lead_days: row.lead_days,
            active: row.active,
            starts_on: row.starts_on,
            materialized_through: row.materialized_through,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewSeries {
    pub category: String,
    pub title: String,
    pub description: Option<String>,
    #[serde(default)]
    pub parts: Vec<String>,
    pub rrule: Option<String>,
    pub reminder_id: Option<i64>,
    #[serde(default)]
    pub lead_days: i64,
    #[serde(default)]
    pub holiday_calendars: Vec<String>,
    /// First deadline the schedule may produce. Defaults to today.
    pub starts_on: Option<String>,
}

/// Fields absent from the JSON keep their value; `description`, `rrule`
/// and `reminder_id` accept null to clear them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesEdit {
    pub expected_updated_at: String,
    pub category: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub parts: Option<Vec<String>>,
    pub rrule: Option<String>,
    pub reminder_id: Option<i64>,
    pub lead_days: Option<i64>,
    pub holiday_calendars: Option<Vec<String>>,
    pub active: Option<bool>,
}

fn rule_body(rule: &str) -> Result<String> {
    let body = rule.trim();
    let body = body.strip_prefix("RRULE:").unwrap_or(body);
    ensure!(
        !body.is_empty() && body.len() <= 500 && !body.contains(['\n', '\r']),
        "the rrule is one RRULE line of at most 500 bytes"
    );
    let upper = body.to_ascii_uppercase();
    ensure!(
        !upper.contains("DTSTART"),
        "omit DTSTART; the series' starts_on is the start"
    );
    let freq = upper
        .split(';')
        .find_map(|part| part.strip_prefix("FREQ="))
        .context("the rrule needs FREQ")?;
    ensure!(
        matches!(freq, "DAILY" | "WEEKLY" | "MONTHLY" | "YEARLY"),
        "deadlines are days: FREQ must be DAILY, WEEKLY, MONTHLY or YEARLY"
    );
    // One occurrence per day at most, so the occurrence cap counts days.
    ensure!(
        !upper
            .split(';')
            .any(|part| ["BYHOUR=", "BYMINUTE=", "BYSECOND="].iter().any(|key| part.starts_with(key))),
        "deadlines are days: leave out BYHOUR, BYMINUTE and BYSECOND"
    );
    Ok(body.to_owned())
}

/// Deadlines of `rule` from `from` to `to`, both inclusive, counted from
/// `starts_on` in `zone`.
pub fn occurrences(
    rule: &str,
    starts_on: NaiveDate,
    from: NaiveDate,
    to: NaiveDate,
    zone: Tz,
) -> Result<Vec<NaiveDate>> {
    if from > to {
        return Ok(Vec::new());
    }
    // Occurrences are evaluated at local noon: a time change never skips
    // noon, while some zones skip midnight on their DST day.
    let set: rrule::RRuleSet = format!(
        "DTSTART;TZID={}:{}T120000\nRRULE:{rule}",
        zone.name(),
        starts_on.format("%Y%m%d")
    )
    .parse()
    .map_err(|err| anyhow::anyhow!("invalid rrule: {err}"))?;
    let tz = rrule::Tz::Tz(zone);
    let at = |day: NaiveDate| {
        tz.from_local_datetime(&day.and_hms_opt(12, 0, 0).expect("noon"))
            .earliest()
            .context("local noon does not exist")
    };
    let result = set.after(at(from)?).before(at(to)?).all(MAX_OCCURRENCES_PER_PASS);
    let mut days: Vec<NaiveDate> = result
        .dates
        .into_iter()
        .map(|date| date.date_naive())
        .filter(|day| *day >= from && *day <= to)
        .collect();
    days.dedup();
    Ok(days)
}

fn civil_day(value: &str, field: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .with_context(|| format!("{field} must be YYYY-MM-DD"))
}

struct Checked {
    category: String,
    title: String,
    description: Option<String>,
    parts: Vec<String>,
    rrule: Option<String>,
    reminder_id: Option<i64>,
    lead_days: i64,
    holiday_calendars: Vec<String>,
}

async fn check(db: &mut SqliteConnection, mut value: Checked, starts_on: NaiveDate, zone: Tz) -> Result<Checked> {
    required(&value.title, "title", 300)?;
    value.title = value.title.trim().to_owned();
    if let Some(text) = &value.description {
        ensure!(text.len() <= 4000, "the description is at most 4000 bytes");
    }
    let known: Option<String> = sqlx::query_scalar("SELECT name FROM categories WHERE name=?")
        .bind(&value.category)
        .fetch_optional(&mut *db)
        .await?;
    value.category = known.with_context(|| {
        format!("unknown category {:?}; add it with `needs-me category-add`", value.category)
    })?;
    ensure!(value.parts.len() <= MAX_PARTS, "a series has at most {MAX_PARTS} parts");
    for (i, part) in value.parts.iter().enumerate() {
        required(part, "part", 120)?;
        ensure!(part.trim() == part && !part.contains('|'), "trim each part and leave out '|'");
        ensure!(!value.parts[..i].contains(part), "part {part:?} is listed twice");
    }
    match (&value.rrule, value.reminder_id) {
        (Some(rule), None) => {
            let body = rule_body(rule)?;
            // Parse once now so a bad rule fails at filing, not every minute.
            occurrences(&body, starts_on, starts_on, starts_on, zone)?;
            value.rrule = Some(body);
            ensure!(
                (0..=MAX_LEAD_DAYS).contains(&value.lead_days),
                "lead_days is 0 to {MAX_LEAD_DAYS}"
            );
        }
        (None, Some(id)) => {
            ensure!(id > 0, "reminder_id is a reminder number");
            ensure!(
                value.lead_days == 0,
                "a reminder series files at the fire; lead_days must be 0"
            );
            ensure!(
                value.holiday_calendars.is_empty(),
                "a reminder series has no deadline, so it takes no holiday calendars"
            );
        }
        _ => bail!("a series has exactly one trigger: rrule or reminder_id"),
    }
    for (i, calendar) in value.holiday_calendars.iter().enumerate() {
        ensure!(
            holidays::known_calendar(&mut *db, calendar).await?,
            "unknown holiday calendar {calendar:?}; built-in ones are {:?}",
            holidays::BUILT_IN
        );
        ensure!(!value.holiday_calendars[..i].contains(calendar), "calendar {calendar:?} is listed twice");
    }
    Ok(value)
}

async fn record(
    tx: &mut SqliteConnection,
    series: &str,
    kind: &str,
    now: &str,
    detail: Value,
) -> Result<()> {
    sqlx::query("INSERT INTO attention_series_events VALUES (?,?,?,?,?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(series)
        .bind(kind)
        .bind(now)
        .bind(detail.to_string())
        .execute(&mut *tx)
        .await?;
    Ok(())
}

async fn fetch(tx: &mut SqliteConnection, id: &str) -> Result<Series> {
    let row: Row = sqlx::query_as("SELECT * FROM attention_series WHERE id=?")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("series not found")?;
    row.try_into()
}

pub async fn list(db: &SqlitePool) -> Result<Vec<Series>> {
    list_in(&mut *db.acquire().await?).await
}

/// [`list`] on one connection (inside the caller's read transaction).
pub(crate) async fn list_in(db: &mut SqliteConnection) -> Result<Vec<Series>> {
    let rows: Vec<Row> =
        sqlx::query_as("SELECT * FROM attention_series ORDER BY active DESC, title, id")
            .fetch_all(db)
            .await?;
    rows.into_iter().map(Series::try_from).collect()
}

pub async fn add(db: &SqlitePool, input: NewSeries, now: DateTime<Utc>, zone: Tz) -> Result<Series> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let series = add_in(&mut tx, input, now, zone).await?;
    tx.commit().await?;
    Ok(series)
}

/// [`add`] inside the caller's transaction.
pub(crate) async fn add_in(tx: &mut SqliteConnection, input: NewSeries, now: DateTime<Utc>, zone: Tz) -> Result<Series> {
    let today = now.with_timezone(&zone).date_naive();
    let starts_on = match &input.starts_on {
        Some(day) => civil_day(day, "starts_on")?,
        None => today,
    };
    let value = check(
        &mut *tx,
        Checked {
            category: input.category,
            title: input.title,
            description: input.description,
            parts: input.parts,
            rrule: input.rrule,
            reminder_id: input.reminder_id,
            lead_days: input.lead_days,
            holiday_calendars: input.holiday_calendars,
        },
        starts_on,
        zone,
    )
    .await?;
    let id = uuid::Uuid::new_v4().to_string();
    let stamp = timestamp();
    sqlx::query(
        "INSERT INTO attention_series
         (id,category,title,description,parts,rrule,reminder_id,lead_days,holiday_calendars,
          active,starts_on,materialized_through,created_at,updated_at)
         VALUES (?,?,?,?,?,?,?,?,?,1,?,NULL,?,?)",
    )
    .bind(&id)
    .bind(&value.category)
    .bind(&value.title)
    .bind(&value.description)
    .bind(serde_json::to_string(&value.parts)?)
    .bind(&value.rrule)
    .bind(value.reminder_id)
    .bind(value.lead_days)
    .bind(serde_json::to_string(&value.holiday_calendars)?)
    .bind(starts_on.to_string())
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *tx)
    .await?;
    let series = fetch(&mut *tx, &id).await?;
    record(&mut *tx, &id, "created", &stamp, serde_json::to_value(&series)?).await?;
    Ok(series)
}

/// Changes apply to occurrences filed after the edit. Items already filed
/// keep their titles and deadlines.
pub async fn edit(
    db: &SqlitePool,
    id: &str,
    input: SeriesEdit,
    fields: &Value,
    now: DateTime<Utc>,
    zone: Tz,
) -> Result<Series> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let series = edit_in(&mut tx, id, input, fields, now, zone).await?;
    tx.commit().await?;
    Ok(series)
}

/// [`edit`] inside the caller's transaction.
pub(crate) async fn edit_in(
    tx: &mut SqliteConnection,
    id: &str,
    input: SeriesEdit,
    fields: &Value,
    now: DateTime<Utc>,
    zone: Tz,
) -> Result<Series> {
    let previous = fetch(&mut *tx, id).await?;
    if previous.updated_at != input.expected_updated_at {
        return Err(super::Conflict.into());
    }
    let present = |key: &str| fields.get(key).is_some();
    let starts_on = civil_day(&previous.starts_on, "starts_on")?;
    let value = check(
        &mut *tx,
        Checked {
            category: input.category.unwrap_or(previous.category.clone()),
            title: input.title.unwrap_or(previous.title.clone()),
            description: if present("description") { input.description } else { previous.description.clone() },
            parts: input.parts.unwrap_or(previous.parts.clone()),
            rrule: if present("rrule") { input.rrule } else { previous.rrule.clone() },
            reminder_id: if present("reminder_id") { input.reminder_id } else { previous.reminder_id },
            lead_days: input.lead_days.unwrap_or(previous.lead_days),
            holiday_calendars: input.holiday_calendars.unwrap_or(previous.holiday_calendars.clone()),
        },
        starts_on,
        zone,
    )
    .await?;
    let active = input.active.unwrap_or(previous.active);
    let through = cursor_after_edit(&previous, &value, active, now.with_timezone(&zone).date_naive())?;
    let stamp = timestamp();
    let changed = sqlx::query(
        "UPDATE attention_series SET category=?,title=?,description=?,parts=?,rrule=?,reminder_id=?,
         lead_days=?,holiday_calendars=?,active=?,materialized_through=?,updated_at=?
         WHERE id=? AND updated_at=?",
    )
    .bind(&value.category)
    .bind(&value.title)
    .bind(&value.description)
    .bind(serde_json::to_string(&value.parts)?)
    .bind(&value.rrule)
    .bind(value.reminder_id)
    .bind(value.lead_days)
    .bind(serde_json::to_string(&value.holiday_calendars)?)
    .bind(active)
    .bind(through.map(|day| day.to_string()))
    .bind(&stamp)
    .bind(id)
    .bind(&previous.updated_at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Err(super::Conflict.into());
    }
    record(&mut *tx, id, "updated", &stamp, fields.clone()).await?;
    fetch(&mut *tx, id).await
}

/// The cursor after an edit. A changed rule, lead time or trigger moves it
/// back to yesterday, so the next pass files deadlines from today on that
/// the new settings make due (filed keys stop duplicates). Resuming a
/// paused series moves it forward to yesterday, so deadlines that passed
/// while it was paused are not filed.
fn cursor_after_edit(
    previous: &Series,
    value: &Checked,
    active: bool,
    today: NaiveDate,
) -> Result<Option<NaiveDate>> {
    let yesterday = today.pred_opt().context("date out of range")?;
    let mut through = previous
        .materialized_through
        .as_deref()
        .map(|day| civil_day(day, "materialized_through"))
        .transpose()?;
    if active && !previous.active {
        through = Some(through.map_or(yesterday, |day| day.max(yesterday)));
    }
    let schedule_changed = value.rrule != previous.rrule
        || value.lead_days != previous.lead_days
        || value.reminder_id != previous.reminder_id;
    if schedule_changed {
        through = through.map(|day| day.min(yesterday));
    }
    Ok(through)
}

async fn file(
    tx: &mut SqliteConnection,
    series: &Series,
    day: NaiveDate,
    due: Option<NaiveDate>,
    stamp: &str,
) -> Result<Vec<Item>> {
    let parts: Vec<Option<&str>> = if series.parts.is_empty() {
        vec![None]
    } else {
        series.parts.iter().map(|part| Some(part.as_str())).collect()
    };
    let mut filed = Vec::new();
    for part in parts {
        let key = format!("{}|{day}|{}", series.id, part.unwrap_or(""));
        let title = match part {
            Some(part) => format!("{} — {part}", series.title),
            None => series.title.clone(),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let due = due.map(|day| day.to_string());
        let item: Option<Item> = sqlx::query_as(
            "INSERT INTO attention_items
             (id,category,title,description,source,source_key,source_url,status,owner,priority,
              due_at,planned_at,created_at,updated_at,series_id)
             VALUES (?,?,?,?,'series',?,NULL,'open','operator','normal',?,NULL,?,?,?)
             ON CONFLICT(source,source_key) DO NOTHING RETURNING *",
        )
        .bind(&id)
        .bind(&series.category)
        .bind(&title)
        .bind(&series.description)
        .bind(&key)
        .bind(&due)
        .bind(stamp)
        .bind(stamp)
        .bind(&series.id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(item) = item {
            sqlx::query("INSERT INTO attention_events VALUES (?,?,'created',?,?)")
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(&id)
                .bind(stamp)
                .bind(
                    serde_json::json!({
                        "series": series.id, "occurrence": day.to_string(), "part": part,
                        "filing": {"title": title, "category": series.category,
                                   "description": series.description, "due_at": due},
                    })
                    .to_string(),
                )
                .execute(&mut *tx)
                .await?;
            filed.push(item);
        }
    }
    Ok(filed)
}

#[derive(Default, Serialize)]
pub struct Pass {
    pub filed: Vec<Item>,
    /// Series whose pass failed, with the error. The other series still ran.
    pub failed: Vec<SeriesError>,
}

#[derive(Serialize)]
pub struct SeriesError {
    pub series: String,
    pub error: String,
}

/// File every schedule occurrence whose filing day (deadline minus
/// `lead_days`) has arrived. A series catches up on occurrences missed
/// while nothing ran, up to [`MAX_OCCURRENCES_PER_PASS`] per pass. Each
/// series runs in its own transaction; a failing series is reported and
/// the others still run.
pub async fn materialize(db: &SqlitePool, now: DateTime<Utc>, zone: Tz) -> Result<Pass> {
    let today = now.with_timezone(&zone).date_naive();
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM attention_series WHERE active AND rrule IS NOT NULL ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    let mut pass = Pass::default();
    for id in ids {
        match materialize_one(db, &id, today, zone).await {
            Ok(items) => pass.filed.extend(items),
            Err(err) => pass.failed.push(SeriesError { series: id, error: format!("{err:#}") }),
        }
    }
    Ok(pass)
}

async fn materialize_one(db: &SqlitePool, id: &str, today: NaiveDate, zone: Tz) -> Result<Vec<Item>> {
    let mut filed = Vec::new();
    {
        let stamp = timestamp();
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        super::handover::refuse_if_handed_over(&mut tx).await?;
        let series = fetch(&mut tx, id).await?;
        let (Some(rule), true) = (&series.rrule, series.active) else {
            return Ok(filed);
        };
        let horizon = today
            .checked_add_days(Days::new(series.lead_days as u64))
            .context("lead time out of range")?;
        let starts_on = civil_day(&series.starts_on, "starts_on")?;
        let from = match &series.materialized_through {
            Some(day) => civil_day(day, "materialized_through")?
                .succ_opt()
                .context("date out of range")?,
            None => starts_on,
        }
        .max(starts_on);
        if from > horizon {
            return Ok(filed);
        }
        let days = occurrences(rule, starts_on, from, horizon, zone)?;
        let through = if days.len() == usize::from(MAX_OCCURRENCES_PER_PASS) {
            *days.last().expect("non-empty")
        } else {
            horizon
        };
        for day in &days {
            filed.extend(file(&mut tx, &series, *day, Some(*day), &stamp).await?);
        }
        sqlx::query("UPDATE attention_series SET materialized_through=? WHERE id=?")
            .bind(through.to_string())
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(filed)
}

/// File the occurrence of every active series linked to `reminder_id`.
/// `slot` is the local day of the fire's scheduled time, so a retried
/// fire of the same slot files nothing new.
pub async fn reminder_fired(db: &SqlitePool, reminder_id: i64, slot: NaiveDate) -> Result<Vec<Item>> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let filed = reminder_fired_in(&mut tx, reminder_id, slot).await?;
    tx.commit().await?;
    Ok(filed)
}

/// [`reminder_fired`] inside the caller's transaction: every series of the
/// reminder in one transaction.
pub(crate) async fn reminder_fired_in(tx: &mut SqliteConnection, reminder_id: i64, slot: NaiveDate) -> Result<Vec<Item>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM attention_series WHERE active AND reminder_id=? ORDER BY id",
    )
    .bind(reminder_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut filed = Vec::new();
    let stamp = timestamp();
    for id in ids {
        let series = fetch(&mut *tx, &id).await?;
        filed.extend(file(&mut *tx, &series, slot, None, &stamp).await?);
        sqlx::query(
            "UPDATE attention_series SET materialized_through=max(coalesce(materialized_through,''),?) WHERE id=?",
        )
        .bind(slot.to_string())
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    }
    Ok(filed)
}

/// Holiday calendars of each series, for the listing's notes.
pub(super) async fn calendars(db: &mut SqliteConnection) -> Result<std::collections::HashMap<String, Vec<String>>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id,holiday_calendars FROM attention_series")
            .fetch_all(db)
            .await?;
    rows.into_iter()
        .map(|(id, calendars)| Ok((id, serde_json::from_str(&calendars)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attention;

    const ZONE: Tz = chrono_tz::America::Sao_Paulo;

    fn d(value: &str) -> NaiveDate {
        value.parse().unwrap()
    }

    /// Local noon of `day` in the test zone.
    fn at(day: &str) -> DateTime<Utc> {
        ZONE.from_local_datetime(&d(day).and_hms_opt(12, 0, 0).unwrap())
            .unwrap()
            .to_utc()
    }

    async fn ledger() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let db = attention::open_at(&dir.path().join("attention.db")).await.unwrap();
        attention::add_category(&db, "Work").await.unwrap();
        (dir, db)
    }

    fn schedule(rule: &str, lead: i64, parts: &[&str], starts: &str) -> NewSeries {
        NewSeries {
            category: "Work".into(),
            title: "Weekly report".into(),
            description: None,
            parts: parts.iter().map(|part| part.to_string()).collect(),
            rrule: Some(rule.into()),
            reminder_id: None,
            lead_days: lead,
            holiday_calendars: vec!["BR".into(), "US".into()],
            starts_on: Some(starts.into()),
        }
    }

    #[test]
    fn rules_give_weekly_and_month_end_deadlines() {
        assert_eq!(
            occurrences("FREQ=WEEKLY;BYDAY=FR", d("2026-11-29"), d("2026-11-29"), d("2026-12-31"), ZONE).unwrap(),
            [d("2026-12-04"), d("2026-12-11"), d("2026-12-18"), d("2026-12-25")]
        );
        assert_eq!(
            occurrences("FREQ=MONTHLY;BYMONTHDAY=-1", d("2026-11-29"), d("2026-11-29"), d("2027-02-28"), ZONE).unwrap(),
            [d("2026-11-30"), d("2026-12-31"), d("2027-01-31"), d("2027-02-28")]
        );
        assert!(rule_body("FREQ=HOURLY").is_err());
        assert!(rule_body("FREQ=DAILY;BYHOUR=0,12").is_err());
        assert!(rule_body("DTSTART:20260101\nRRULE:FREQ=DAILY").is_err());
        assert_eq!(rule_body("RRULE:FREQ=WEEKLY;BYDAY=FR").unwrap(), "FREQ=WEEKLY;BYDAY=FR");
    }

    #[tokio::test]
    async fn schedule_files_each_part_lead_days_early_once() {
        let (_dir, db) = ledger().await;
        let series = add(&db, schedule("FREQ=WEEKLY;BYDAY=FR", 1, &["A", "B", "C"], "2026-11-29"), at("2026-11-29"), ZONE)
            .await
            .unwrap();
        // Wednesday: the Friday deadline is two days away.
        assert!(materialize(&db, at("2026-12-02"), ZONE).await.unwrap().filed.is_empty());
        // Thursday: one day before the deadline, all three parts appear.
        let filed = materialize(&db, at("2026-12-03"), ZONE).await.unwrap().filed;
        assert_eq!(
            filed.iter().map(|item| item.title.as_str()).collect::<Vec<_>>(),
            ["Weekly report — A", "Weekly report — B", "Weekly report — C"]
        );
        assert!(filed.iter().all(|item| item.due_at.as_deref() == Some("2026-12-04")
            && item.series_id.as_deref() == Some(series.id.as_str())));
        assert!(materialize(&db, at("2026-12-03"), ZONE).await.unwrap().filed.is_empty());
        // Two weeks with no tick: both missed weeks are filed on return.
        let filed = materialize(&db, at("2026-12-17"), ZONE).await.unwrap().filed;
        assert_eq!(filed.len(), 6);
        // Christmas falls on the Friday deadline in both calendars.
        let filed = materialize(&db, at("2026-12-24"), ZONE).await.unwrap().filed;
        let listing = attention::listing(&db, false).await.unwrap();
        let christmas = listing.items.iter().find(|item| item.id == filed[0].id).unwrap();
        assert_eq!(
            christmas.holiday.as_deref(),
            Some("The deadline, Fri 2026-12-25, is a holiday: Christmas Day (BR, US)")
        );
        let plain = listing.items.iter().find(|item| item.due_at.as_deref() == Some("2026-12-18")).unwrap();
        assert_eq!(plain.holiday, None);
    }

    #[tokio::test]
    async fn editing_an_occurrence_preserves_the_series_template() {
        let (_dir, db) = ledger().await;
        let mut input = schedule("FREQ=DAILY", 0, &[], "2026-12-01");
        input.description = Some("Template details".into());
        let series = add(&db, input, at("2026-12-01"), ZONE).await.unwrap();
        let first = materialize(&db, at("2026-12-01"), ZONE).await.unwrap().filed;
        let item = &first[0];
        let fields = serde_json::json!({
            "expected_updated_at": item.updated_at,
            "title": "Occurrence title", "description": "Occurrence details"
        });
        let updated = attention::edit(&db, &item.id, attention::Edit::parse(&fields).unwrap(), &fields, "cli")
            .await.unwrap();
        assert_eq!(updated.title, "Occurrence title");
        assert_eq!(updated.description.as_deref(), Some("Occurrence details"));
        assert_eq!(updated.series_id.as_deref(), Some(series.id.as_str()));
        let next = materialize(&db, at("2026-12-02"), ZONE).await.unwrap().filed;
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].title, series.title);
        assert_eq!(next[0].description, series.description);
    }

    #[tokio::test]
    async fn month_end_series_appears_three_days_before() {
        let (_dir, db) = ledger().await;
        let mut input = schedule("FREQ=MONTHLY;BYMONTHDAY=-1", 3, &[], "2026-12-01");
        input.title = "Month-end task".into();
        add(&db, input, at("2026-11-29"), ZONE).await.unwrap();
        assert!(materialize(&db, at("2026-12-27"), ZONE).await.unwrap().filed.is_empty());
        let filed = materialize(&db, at("2026-12-28"), ZONE).await.unwrap().filed;
        assert_eq!(filed.len(), 1);
        assert_eq!(filed[0].title, "Month-end task");
        assert_eq!(filed[0].due_at.as_deref(), Some("2026-12-31"));
    }

    #[tokio::test]
    async fn reminder_series_files_once_per_slot() {
        let (_dir, db) = ledger().await;
        let series = add(
            &db,
            NewSeries {
                category: "Work".into(),
                title: "Monthly statements".into(),
                description: None,
                parts: vec![],
                rrule: None,
                reminder_id: Some(46),
                lead_days: 0,
                holiday_calendars: vec![],
                starts_on: None,
            },
            at("2026-11-29"),
            ZONE,
        )
        .await
        .unwrap();
        assert!(reminder_fired(&db, 7, d("2026-12-01")).await.unwrap().is_empty());
        let filed = reminder_fired(&db, 46, d("2026-12-01")).await.unwrap();
        assert_eq!(filed.len(), 1);
        assert_eq!(filed[0].due_at, None);
        assert!(reminder_fired(&db, 46, d("2026-12-01")).await.unwrap().is_empty());
        // Schedule passes never file reminder series.
        assert!(materialize(&db, at("2027-01-05"), ZONE).await.unwrap().filed.is_empty());
        // A paused series files nothing.
        let fields = serde_json::json!({"expected_updated_at": series.updated_at, "active": false});
        edit(&db, &series.id, serde_json::from_value(fields.clone()).unwrap(), &fields, at("2026-11-29"), ZONE)
            .await
            .unwrap();
        assert!(reminder_fired(&db, 46, d("2027-01-01")).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn validation_rejects_mixed_triggers_and_stale_edits() {
        let (_dir, db) = ledger().await;
        let mut both = schedule("FREQ=WEEKLY", 0, &[], "2026-11-29");
        both.reminder_id = Some(1);
        assert!(add(&db, both, at("2026-11-29"), ZONE).await.is_err());
        let mut calendar = schedule("FREQ=WEEKLY", 0, &[], "2026-11-29");
        calendar.holiday_calendars = vec!["XX".into()];
        assert!(add(&db, calendar, at("2026-11-29"), ZONE).await.is_err());
        let mut category = schedule("FREQ=WEEKLY", 0, &[], "2026-11-29");
        category.category = "Missing".into();
        assert!(add(&db, category, at("2026-11-29"), ZONE).await.is_err());
        let series = add(&db, schedule("FREQ=WEEKLY", 0, &[], "2026-11-29"), at("2026-11-29"), ZONE)
            .await
            .unwrap();
        let fields = serde_json::json!({"expected_updated_at": "stale", "lead_days": 2});
        let err = edit(&db, &series.id, serde_json::from_value(fields.clone()).unwrap(), &fields, at("2026-11-29"), ZONE)
            .await
            .unwrap_err();
        assert!(err.is::<attention::Conflict>());
        // Switching trigger: clearing rrule and naming a reminder at once.
        let fields = serde_json::json!({
            "expected_updated_at": series.updated_at, "rrule": null, "reminder_id": 46,
            "holiday_calendars": []
        });
        let changed = edit(&db, &series.id, serde_json::from_value(fields.clone()).unwrap(), &fields, at("2026-11-29"), ZONE)
            .await
            .unwrap();
        assert_eq!((changed.rrule, changed.reminder_id), (None, Some(46)));
    }

    fn edit_fields(series: &Series, extra: Value) -> (SeriesEdit, Value) {
        let mut fields = serde_json::json!({"expected_updated_at": series.updated_at});
        fields.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        (serde_json::from_value(fields.clone()).unwrap(), fields)
    }

    #[tokio::test]
    async fn a_rule_edit_files_deadlines_inside_the_old_lead_window() {
        let (_dir, db) = ledger().await;
        let series = add(&db, schedule("FREQ=WEEKLY;BYDAY=FR", 1, &[], "2026-11-29"), at("2026-11-29"), ZONE)
            .await
            .unwrap();
        // Wednesday's pass moves the cursor to Thursday without filing.
        assert!(materialize(&db, at("2026-12-02"), ZONE).await.unwrap().filed.is_empty());
        let (input, fields) = edit_fields(&series, serde_json::json!({"rrule": "FREQ=WEEKLY;BYDAY=TH"}));
        edit(&db, &series.id, input, &fields, at("2026-12-02"), ZONE).await.unwrap();
        let filed = materialize(&db, at("2026-12-02"), ZONE).await.unwrap().filed;
        assert_eq!(filed.len(), 1);
        assert_eq!(filed[0].due_at.as_deref(), Some("2026-12-03"));
    }

    #[tokio::test]
    async fn resuming_a_paused_series_skips_the_paused_deadlines() {
        let (_dir, db) = ledger().await;
        let series = add(&db, schedule("FREQ=WEEKLY;BYDAY=FR", 1, &[], "2026-11-29"), at("2026-11-29"), ZONE)
            .await
            .unwrap();
        let (input, fields) = edit_fields(&series, serde_json::json!({"active": false}));
        let paused = edit(&db, &series.id, input, &fields, at("2026-11-29"), ZONE).await.unwrap();
        // Resumed on Thursday 2026-12-17: the Fridays of Dec 4 and 11 passed.
        let (input, fields) = edit_fields(&paused, serde_json::json!({"active": true}));
        edit(&db, &series.id, input, &fields, at("2026-12-17"), ZONE).await.unwrap();
        let filed = materialize(&db, at("2026-12-17"), ZONE).await.unwrap().filed;
        assert_eq!(
            filed.iter().map(|item| item.due_at.as_deref().unwrap()).collect::<Vec<_>>(),
            ["2026-12-18"]
        );
    }

    #[tokio::test]
    async fn a_broken_series_does_not_stop_the_others() {
        let (_dir, db) = ledger().await;
        let broken = add(&db, schedule("FREQ=WEEKLY;BYDAY=FR", 1, &[], "2026-11-29"), at("2026-11-29"), ZONE)
            .await
            .unwrap();
        add(&db, schedule("FREQ=WEEKLY;BYDAY=FR", 1, &["ok"], "2026-11-29"), at("2026-11-29"), ZONE)
            .await
            .unwrap();
        sqlx::query("UPDATE attention_series SET rrule='FREQ=WEEKLY;BYDAY=XX' WHERE id=?")
            .bind(&broken.id)
            .execute(&db)
            .await
            .unwrap();
        let pass = materialize(&db, at("2026-12-03"), ZONE).await.unwrap();
        assert_eq!(pass.filed.len(), 1);
        assert_eq!(pass.failed.len(), 1);
        assert_eq!(pass.failed[0].series, broken.id);
    }

    #[test]
    fn noon_evaluation_survives_a_day_without_local_midnight() {
        // 2026-09-06 has no local midnight in America/Santiago.
        let zone = chrono_tz::America::Santiago;
        assert_eq!(
            occurrences("FREQ=DAILY", d("2026-09-05"), d("2026-09-06"), d("2026-09-07"), zone).unwrap(),
            [d("2026-09-06"), d("2026-09-07")]
        );
    }
}
