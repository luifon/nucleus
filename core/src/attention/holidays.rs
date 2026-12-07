//! Holiday calendars for the attention ledger (ADR-051).
//!
//! Two calendars are computed from their rules: `BR` (Brazilian national
//! holidays and the two federal optional days off) and `US` (US federal
//! holidays with their observed weekdays). The operator adds one-off,
//! state or municipal holidays to the `holidays` table, under a built-in
//! calendar or a new one (for example `BR-SP`). A holiday only adds a note
//! to an item; it never moves a date.
use anyhow::{ensure, Result};
use chrono::{Datelike, Days, NaiveDate, Weekday};
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

pub const BUILT_IN: [&str; 2] = ["BR", "US"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Holiday {
    pub calendar: String,
    pub day: String,
    pub name: String,
    /// `computed` for the built-in rules, `operator` for table rows.
    pub origin: &'static str,
}

/// Gregorian Easter Sunday (anonymous Gregorian algorithm).
fn easter(year: i32) -> NaiveDate {
    let a = year % 19;
    let b = year / 100;
    let c = year % 100;
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month = (h + l - 7 * m + 114) / 31;
    let day = (h + l - 7 * m + 114) % 31 + 1;
    NaiveDate::from_ymd_opt(year, month as u32, day as u32).expect("valid Easter date")
}

fn ymd(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid fixed holiday")
}

fn offset(day: NaiveDate, days: i64) -> NaiveDate {
    if days >= 0 {
        day.checked_add_days(Days::new(days as u64))
    } else {
        day.checked_sub_days(Days::new(days.unsigned_abs()))
    }
    .expect("holiday date in range")
}

fn nth_weekday(year: i32, month: u32, weekday: Weekday, n: u8) -> NaiveDate {
    NaiveDate::from_weekday_of_month_opt(year, month, weekday, n).expect("valid weekday holiday")
}

fn last_weekday(year: i32, month: u32, weekday: Weekday) -> NaiveDate {
    let mut day = offset(ymd(year, month + 1, 1), -1);
    while day.weekday() != weekday {
        day = offset(day, -1);
    }
    day
}

fn brazil(year: i32) -> Vec<(NaiveDate, String)> {
    let easter = easter(year);
    let mut days = vec![
        (ymd(year, 1, 1), "New Year's Day".to_owned()),
        (offset(easter, -48), "Carnival (optional day off)".to_owned()),
        (offset(easter, -47), "Carnival (optional day off)".to_owned()),
        (offset(easter, -2), "Good Friday".to_owned()),
        (ymd(year, 4, 21), "Tiradentes Day".to_owned()),
        (ymd(year, 5, 1), "Labour Day".to_owned()),
        (offset(easter, 60), "Corpus Christi (optional day off)".to_owned()),
        (ymd(year, 9, 7), "Independence Day".to_owned()),
        (ymd(year, 10, 12), "Our Lady of Aparecida".to_owned()),
        (ymd(year, 11, 2), "All Souls' Day".to_owned()),
        (ymd(year, 11, 15), "Republic Proclamation Day".to_owned()),
        (ymd(year, 12, 25), "Christmas Day".to_owned()),
    ];
    // Law 14.759/2023 made it a national holiday from 2024.
    if year >= 2024 {
        days.push((ymd(year, 11, 20), "Black Consciousness Day".to_owned()));
    }
    days
}

/// US federal holidays of `year`, each with its observed weekday: a
/// Saturday holiday is observed on the Friday before, a Sunday holiday on
/// the Monday after (5 U.S.C. 6103). An observed day can fall in the
/// previous year (New Year's Day on a Saturday).
fn united_states(year: i32) -> Vec<(NaiveDate, String)> {
    let mut fixed = vec![
        (ymd(year, 1, 1), "New Year's Day"),
        (ymd(year, 7, 4), "Independence Day"),
        (ymd(year, 11, 11), "Veterans Day"),
        (ymd(year, 12, 25), "Christmas Day"),
    ];
    if year >= 2021 {
        fixed.push((ymd(year, 6, 19), "Juneteenth"));
    }
    let mut days = Vec::new();
    for (day, name) in fixed {
        match day.weekday() {
            Weekday::Sat => days.push((offset(day, -1), format!("{name} (observed)"))),
            Weekday::Sun => days.push((offset(day, 1), format!("{name} (observed)"))),
            _ => {}
        }
        days.push((day, name.to_owned()));
    }
    days.extend([
        (nth_weekday(year, 1, Weekday::Mon, 3), "Martin Luther King Jr. Day".to_owned()),
        (nth_weekday(year, 2, Weekday::Mon, 3), "Washington's Birthday".to_owned()),
        (last_weekday(year, 5, Weekday::Mon), "Memorial Day".to_owned()),
        (nth_weekday(year, 9, Weekday::Mon, 1), "Labor Day".to_owned()),
        (nth_weekday(year, 10, Weekday::Mon, 2), "Columbus Day".to_owned()),
        (nth_weekday(year, 11, Weekday::Thu, 4), "Thanksgiving Day".to_owned()),
    ]);
    days
}

fn computed(calendar: &str, day: NaiveDate) -> Vec<String> {
    let rules: fn(i32) -> Vec<(NaiveDate, String)> = match calendar {
        "BR" => brazil,
        "US" => united_states,
        _ => return Vec::new(),
    };
    // The next year's rules can place an observed day in this year.
    [day.year(), day.year() + 1]
        .into_iter()
        .flat_map(rules)
        .filter(|(date, _)| *date == day)
        .map(|(_, name)| name)
        .collect()
}

pub fn valid_calendar_name(name: &str) -> Result<()> {
    ensure!(
        (2..=16).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-'),
        "calendar names use 2 to 16 uppercase letters, digits or hyphens"
    );
    Ok(())
}

/// A calendar a series may name: a built-in one or one with operator rows.
pub async fn known_calendar(db: &mut SqliteConnection, name: &str) -> Result<bool> {
    if BUILT_IN.contains(&name) {
        return Ok(true);
    }
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM holidays WHERE calendar=?")
            .bind(name)
            .fetch_one(db)
            .await?
            > 0,
    )
}

/// Every holiday in the given calendars, from `from` to `to` inclusive,
/// ordered by day and calendar.
pub async fn between(
    db: &SqlitePool,
    calendars: &[String],
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<Holiday>> {
    between_in(&mut *db.acquire().await?, calendars, from, to).await
}

/// [`between`] on one connection (inside the caller's read transaction).
pub async fn between_in(
    db: &mut SqliteConnection,
    calendars: &[String],
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<Holiday>> {
    ensure!(from <= to, "the range ends before it starts");
    ensure!((to - from).num_days() <= 3660, "list at most ten years at once");
    let mut out = Vec::new();
    for calendar in calendars {
        for year in from.year()..=to.year() + 1 {
            let rules = match calendar.as_str() {
                "BR" => brazil(year),
                "US" => united_states(year),
                _ => Vec::new(),
            };
            for (day, name) in rules {
                if day >= from && day <= to {
                    out.push(Holiday {
                        calendar: calendar.clone(),
                        day: day.to_string(),
                        name,
                        origin: "computed",
                    });
                }
            }
        }
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT day,name FROM holidays WHERE calendar=? AND day>=? AND day<=? ORDER BY day,name",
        )
        .bind(calendar)
        .bind(from.to_string())
        .bind(to.to_string())
        .fetch_all(&mut *db)
        .await?;
        out.extend(rows.into_iter().map(|(day, name)| Holiday {
            calendar: calendar.clone(),
            day,
            name,
            origin: "operator",
        }));
    }
    out.sort_by(|a, b| (&a.day, &a.calendar, &a.name).cmp(&(&b.day, &b.calendar, &b.name)));
    out.dedup_by(|a, b| a.day == b.day && a.calendar == b.calendar && a.name == b.name);
    Ok(out)
}

/// The note shown on an item whose deadline is a holiday in one of its
/// series' calendars, or `None` when the day is no holiday there.
pub async fn note(db: &mut SqliteConnection, calendars: &[String], day: NaiveDate) -> Result<Option<String>> {
    let mut names: Vec<(String, Vec<String>)> = Vec::new();
    for calendar in calendars {
        let mut found = computed(calendar, day);
        found.extend(
            sqlx::query_scalar::<_, String>(
                "SELECT name FROM holidays WHERE calendar=? AND day=? ORDER BY name",
            )
            .bind(calendar)
            .bind(day.to_string())
            .fetch_all(&mut *db)
            .await?,
        );
        found.dedup();
        for name in found {
            match names.iter_mut().find(|(existing, _)| *existing == name) {
                Some((_, owners)) => owners.push(calendar.clone()),
                None => names.push((name, vec![calendar.clone()])),
            }
        }
    }
    if names.is_empty() {
        return Ok(None);
    }
    let list = names
        .into_iter()
        .map(|(name, owners)| format!("{name} ({})", owners.join(", ")))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(Some(format!(
        "The deadline, {} {day}, is a holiday: {list}",
        day.format("%a")
    )))
}

pub async fn add(db: &SqlitePool, calendar: &str, day: NaiveDate, name: &str) -> Result<()> {
    let mut tx = super::begin_write(db).await?;
    add_in(&mut tx, calendar, day, name).await?;
    tx.commit().await?;
    Ok(())
}

/// [`add`] inside the caller's transaction.
pub(crate) async fn add_in(db: &mut SqliteConnection, calendar: &str, day: NaiveDate, name: &str) -> Result<()> {
    valid_calendar_name(calendar)?;
    ensure!(
        !name.trim().is_empty() && name.len() <= 120 && name.trim() == name,
        "the holiday name must be 1 to 120 bytes with no surrounding spaces"
    );
    sqlx::query("INSERT OR IGNORE INTO holidays(calendar,day,name) VALUES (?,?,?)")
        .bind(calendar)
        .bind(day.to_string())
        .bind(name)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn remove(db: &SqlitePool, calendar: &str, day: NaiveDate, name: &str) -> Result<bool> {
    let mut tx = super::begin_write(db).await?;
    let removed = remove_in(&mut tx, calendar, day, name).await?;
    tx.commit().await?;
    Ok(removed)
}

/// [`remove`] inside the caller's transaction.
pub(crate) async fn remove_in(db: &mut SqliteConnection, calendar: &str, day: NaiveDate, name: &str) -> Result<bool> {
    Ok(
        sqlx::query("DELETE FROM holidays WHERE calendar=? AND day=? AND name=?")
            .bind(calendar)
            .bind(day.to_string())
            .bind(name)
            .execute(db)
            .await?
            .rows_affected()
            > 0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(value: &str) -> NaiveDate {
        value.parse().unwrap()
    }

    #[test]
    fn easter_based_brazilian_days() {
        assert_eq!(easter(2026), d("2026-04-05"));
        assert_eq!(easter(2027), d("2027-03-28"));
        assert_eq!(computed("BR", d("2026-02-16")), ["Carnival (optional day off)"]);
        assert_eq!(computed("BR", d("2026-02-17")), ["Carnival (optional day off)"]);
        assert_eq!(computed("BR", d("2026-04-03")), ["Good Friday"]);
        assert_eq!(computed("BR", d("2026-06-04")), ["Corpus Christi (optional day off)"]);
        assert_eq!(computed("BR", d("2026-11-20")), ["Black Consciousness Day"]);
        assert!(computed("BR", d("2023-11-20")).is_empty());
    }

    #[test]
    fn us_rules_and_observed_days() {
        assert_eq!(computed("US", d("2026-11-26")), ["Thanksgiving Day"]);
        assert_eq!(computed("US", d("2026-05-25")), ["Memorial Day"]);
        // July 4, 2026 is a Saturday.
        assert_eq!(computed("US", d("2026-07-03")), ["Independence Day (observed)"]);
        // January 1, 2028 is a Saturday: observed on Friday 2027-12-31.
        assert_eq!(computed("US", d("2027-12-31")), ["New Year's Day (observed)"]);
        assert!(computed("US", d("2026-11-20")).is_empty());
    }

    #[tokio::test]
    async fn notes_merge_calendars_and_operator_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::attention::open_at(&dir.path().join("a.db")).await.unwrap();
        let both = vec!["BR".to_owned(), "US".to_owned()];
        let mut conn = db.acquire().await.unwrap();
        assert_eq!(
            note(&mut conn, &both, d("2026-12-25")).await.unwrap().as_deref(),
            Some("The deadline, Fri 2026-12-25, is a holiday: Christmas Day (BR, US)")
        );
        assert_eq!(note(&mut conn, &both, d("2026-12-24")).await.unwrap(), None);
        add(&db, "BR-SP", d("2026-07-09"), "Constitutionalist Revolution").await.unwrap();
        assert!(known_calendar(&mut conn, "BR-SP").await.unwrap());
        assert_eq!(
            note(&mut conn, &["BR-SP".to_owned()], d("2026-07-09")).await.unwrap().as_deref(),
            Some("The deadline, Thu 2026-07-09, is a holiday: Constitutionalist Revolution (BR-SP)")
        );
        let listed = between(&db, &both, d("2026-12-24"), d("2027-01-01")).await.unwrap();
        assert_eq!(listed.len(), 4);
    }
}
