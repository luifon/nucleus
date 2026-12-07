use crate::attention::{AttentionDate, AttentionHistory, Item, Listing};
use chrono::{DateTime, Days, TimeDelta, TimeZone, Utc};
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
    /// Set when the list is on the homelab: the homelab itself, or its copy
    /// when the homelab is not reachable.
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::attention::remote::Origin>,
    /// Offline notes in the vault's notes folder that are not on the list
    /// yet.
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<crate::attention::notes::NotesBlock>,
}

fn instant(value: AttentionDate, zone: Tz, deadline: bool) -> Option<DateTime<Utc>> {
    match value {
        AttentionDate::Day(day) if deadline => {
            super::calendar::day_start(day.checked_add_days(Days::new(1))?, zone)
                .map(|instant| instant - TimeDelta::nanoseconds(1))
        }
        AttentionDate::Day(day) => super::calendar::day_start(day, zone),
        AttentionDate::Instant(instant) => Some(instant),
        AttentionDate::Local(local) => zone
            .from_local_datetime(&local)
            .earliest()
            .map(|time| time.to_utc()),
    }
}

fn local_day(value: AttentionDate, zone: Tz) -> String {
    match value {
        AttentionDate::Day(day) => day,
        AttentionDate::Instant(instant) => instant.with_timezone(&zone).date_naive(),
        AttentionDate::Local(local) => local.date(),
    }
    .to_string()
}

/// Canonical timestamps and civil dates travel on the wire. Keep invalid
/// historical strings for display fallback and preserve the stored version.
fn display_date(value: &str, zone: Tz) -> String {
    match AttentionDate::parse(value) {
        Some(AttentionDate::Day(day)) => day.to_string(),
        Some(date) => instant(date, zone, false)
            .map(|date| date.to_rfc3339())
            .unwrap_or_else(|| value.to_owned()),
        None => value.to_owned(),
    }
}

pub fn project_history(mut history: AttentionHistory, zone: Tz) -> AttentionHistory {
    history.events.sort_by_cached_key(|event| {
        let time =
            AttentionDate::parse(&event.occurred_at).and_then(|date| instant(date, zone, false));
        (time.is_none(), time)
    });
    for event in &mut history.events {
        event.occurred_at = display_date(&event.occurred_at, zone);
    }
    history
}

fn done(item: &Item) -> bool {
    matches!(item.status.as_str(), "completed" | "cancelled")
}

pub fn attention_home(mut listing: Listing, now: DateTime<Utc>, zone: Tz) -> AttentionHome {
    listing.items.sort_by_cached_key(|item| {
        std::cmp::Reverse(
            AttentionDate::parse(&item.updated_at).and_then(|date| instant(date, zone, false)),
        )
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
        .map(|mut item| {
            let due_date = item.due_at.as_deref().and_then(AttentionDate::parse);
            let due = due_date.and_then(|value| instant(value, zone, true));
            let is_urgent = item.priority == "urgent"
                || due.is_some_and(|due| due >= now && due - now <= TimeDelta::days(1));
            let level = if due.is_some_and(|due| due < now) {
                AttentionLevel::Overdue
            } else if is_urgent {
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
                urgent += usize::from(is_urgent);
            }
            let deferred = item
                .deferred_until
                .as_deref()
                .and_then(AttentionDate::parse)
                .and_then(|value| instant(value, zone, false))
                .is_some_and(|until| until > now);
            let visible = open && (level != AttentionLevel::Normal || !deferred);
            let date = item
                .planned_at
                .as_deref()
                .and_then(AttentionDate::parse)
                .or(due_date)
                .map(|date| local_day(date, zone));
            for field in [
                &mut item.due_at,
                &mut item.planned_at,
                &mut item.deferred_until,
            ] {
                if let Some(value) = field {
                    *value = display_date(value, zone);
                }
            }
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
        origin: None,
        notes: None,
    }
}

/// [`attention_home`] of a list read from the homelab or its copy, with
/// where it came from and the offline notes (shown apart from the list).
pub fn attention_home_from(
    listing: Listing,
    origin: crate::attention::remote::Origin,
    notes: crate::attention::notes::NotesBlock,
    now: DateTime<Utc>,
    zone: Tz,
) -> AttentionHome {
    let mut home = attention_home(listing, now, zone);
    home.origin = Some(origin);
    home.notes = (!notes.is_empty()).then_some(notes);
    home
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, due: &str, urgent: bool) -> Item {
        Item {
            id: id.into(),
            category: "Example".into(),
            title: id.into(),
            description: None,
            source: "fixture".into(),
            source_key: None,
            source_url: None,
            status: "open".into(),
            owner: "operator".into(),
            priority: if urgent { "urgent" } else { "normal" }.into(),
            due_at: Some(due.into()),
            planned_at: None,
            deferred_until: None,
            completed_at: None,
            created_at: "2025-01-01T00:00:00Z".into(),
            updated_at: "2025-01-01T00:00:00Z".into(),
            blocked_by: None,
            source_record: None,
            field_times: "{}".into(),
            series_id: None,
            holiday: None,
        }
    }

    #[test]
    fn legacy_dates_group_and_sort_with_a_safe_invalid_fallback() {
        let zone = chrono_tz::America::Los_Angeles;
        let now = "2025-01-03T12:00:00Z".parse().unwrap();
        let mut early = task("early", "2025-1-2", false);
        early.planned_at = Some("undated import".into());
        early.updated_at = "2025-01-05 12:00:00".into();
        let result = attention_home(
            Listing {
                categories: vec![],
                items: vec![
                    task("bad", "undated import", false),
                    task("later", "2025-01-04T06:00:00Z", false),
                    early,
                ],
            },
            now,
            zone,
        );
        let row = &result.rows[result.by_date[0]];
        assert_eq!(row.item.id, "early");
        assert_eq!(row.date.as_deref(), Some("2025-01-02"));
        assert_eq!(row.item.due_at.as_deref(), Some("2025-01-02"));
        assert_eq!(result.overdue, 1);
        assert_eq!(result.rows[0].item.id, "early");
        assert_eq!(result.rows[*result.by_date.last().unwrap()].item.id, "bad");
        assert_eq!(display_date("undated import", zone), "undated import");
    }

    #[test]
    fn mixed_history_timestamps_sort_before_malformed_entries() {
        use crate::attention::AttentionEvent;
        let original = Some(serde_json::json!({"due_at": "2025-1-2"}));
        let history = project_history(
            AttentionHistory {
                original: original.clone(),
                events: [
                    ("bad", "unknown"),
                    ("later", "2025-01-02 12:00:00"),
                    ("early", "2025-01-02T12:00:00+0400"),
                ]
                .into_iter()
                .map(|(id, occurred_at)| AttentionEvent {
                    id: id.into(),
                    event_type: "updated".into(),
                    occurred_at: occurred_at.into(),
                    detail: serde_json::json!({"source_date": occurred_at}),
                })
                .collect(),
                origin: None,
            },
            chrono_tz::America::Los_Angeles,
        );
        assert_eq!(history.original, original);
        assert_eq!(
            history
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["early", "later", "bad"]
        );
        assert_eq!(history.events[0].occurred_at, "2025-01-02T08:00:00+00:00");
        assert_eq!(
            history.events[0].detail["source_date"],
            "2025-01-02T12:00:00+0400"
        );
    }

    #[test]
    fn explicit_urgency_and_overdueness_count_independently() {
        let zone = chrono_tz::America::Los_Angeles;
        let now = "2025-01-04T08:00:00Z".parse().unwrap();
        let result = attention_home(
            Listing {
                categories: vec![],
                items: vec![
                    task("past urgent", "2025-01-03", true),
                    task("past normal", "2025-01-03", false),
                    task("exact boundary", "2025-01-05T00:00:00-08:00", false),
                    task("outside boundary", "2025-01-05T00:00:01-08:00", false),
                ],
            },
            now,
            zone,
        );
        assert_eq!((result.overdue, result.urgent), (2, 2));
        assert!(matches!(
            result.rows[result.attention[0]].level,
            AttentionLevel::Overdue
        ));
        assert_eq!(result.rows[result.attention[2]].item.id, "exact boundary");
    }
}
