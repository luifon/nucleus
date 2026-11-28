use crate::attention::{Item, Listing};
use chrono::{DateTime, Days, NaiveDate, TimeDelta, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use std::collections::HashMap;
use ts_rs::TS;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum AttentionLevel {
    Overdue,
    Urgent,
    Normal,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct AttentionRow {
    pub item: Item,
    pub level: AttentionLevel,
    pub date: Option<String>,
    pub visible: bool,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct AttentionHome {
    pub categories: Vec<String>,
    /// History order. The two arrays index rows in their respective display orders.
    pub rows: Vec<AttentionRow>,
    pub attention: Vec<usize>,
    pub by_date: Vec<usize>,
    pub overdue: usize,
    pub urgent: usize,
}

fn date_only(value: &str) -> Option<NaiveDate> {
    if value.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

fn local_date(value: &str, zone: Tz) -> Option<NaiveDate> {
    date_only(value).or_else(|| {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|instant| instant.with_timezone(&zone).date_naive())
    })
}

fn instant(value: &str, zone: Tz, deadline: bool) -> Option<DateTime<Utc>> {
    if let Some(day) = date_only(value) {
        if deadline {
            return super::calendar::day_start(day.checked_add_days(Days::new(1))?, zone)
                .map(|instant| instant - TimeDelta::milliseconds(1));
        }
        return super::calendar::day_start(day, zone);
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|instant| instant.to_utc())
}

fn done(item: &Item) -> bool {
    matches!(item.status.as_str(), "completed" | "cancelled")
}

pub fn attention_home(mut listing: Listing, now: DateTime<Utc>, zone: Tz) -> AttentionHome {
    listing.items.sort_by_cached_key(|item| {
        std::cmp::Reverse(DateTime::parse_from_rfc3339(&item.updated_at).ok())
    });
    let blockers: HashMap<_, _> = listing
        .items
        .iter()
        .map(|item| (item.id.clone(), !done(item)))
        .collect();
    let mut overdue = 0;
    let mut urgent = 0;
    let mut deadlines = Vec::new();
    let rows: Vec<_> = listing
        .items
        .into_iter()
        .map(|item| {
            let due = item
                .due_at
                .as_deref()
                .and_then(|value| instant(value, zone, true));
            let level = if due.is_some_and(|due| due < now) {
                AttentionLevel::Overdue
            } else if item.priority == "urgent"
                || due.is_some_and(|due| due - now <= TimeDelta::days(1))
            {
                AttentionLevel::Urgent
            } else {
                AttentionLevel::Normal
            };
            let blocked = item
                .blocked_by
                .as_ref()
                .is_some_and(|id| blockers.get(id) == Some(&true));
            let open = item.owner == "operator"
                && !done(&item)
                && (level != AttentionLevel::Normal || (item.status != "waiting" && !blocked));
            if open {
                overdue += usize::from(level == AttentionLevel::Overdue);
                urgent += usize::from(level == AttentionLevel::Urgent);
            }
            let deferred = item
                .deferred_until
                .as_deref()
                .and_then(|value| instant(value, zone, false))
                .is_some_and(|until| until > now);
            let visible = open && (level != AttentionLevel::Normal || !deferred);
            let date = item
                .planned_at
                .as_deref()
                .or(item.due_at.as_deref())
                .and_then(|value| local_date(value, zone))
                .map(|date| date.to_string());
            deadlines.push(due);
            AttentionRow {
                item,
                level,
                date,
                visible,
            }
        })
        .collect();
    let mut by_date: Vec<_> = (0..rows.len()).filter(|&i| rows[i].visible).collect();
    by_date.sort_by_key(|&i| (rows[i].date.is_none(), &rows[i].date));
    let mut attention = by_date.clone();
    attention.sort_by_key(|&i| (rows[i].level, deadlines[i].is_none(), deadlines[i]));
    AttentionHome {
        categories: listing.categories,
        rows,
        attention,
        by_date,
        overdue,
        urgent,
    }
}
