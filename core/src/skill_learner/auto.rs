//! Automatic mode per target (ADR-042 §6.5): a skill or a profile's
//! knowledge file.
//!
//! Code counts the operator's decisions per target: an accept without an
//! edit adds one to the streak; a reject, or an accept of an edited draft,
//! sets it to zero. Automatic mode is *proposed* once the streak reaches
//! `[agents] auto_after_accepts` (default 5) while the mode is off; only the
//! operator turns it on. A revert of an automatic edit turns it off and
//! sets the streak to zero.

use anyhow::{Result, bail};
use serde::Serialize;
use sqlx::SqlitePool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum TargetKind {
    Skill,
    Knowledge,
}

impl TargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Knowledge => "knowledge",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "skill" => Some(Self::Skill),
            "knowledge" => Some(Self::Knowledge),
            _ => None,
        }
    }
}

/// A target's automatic-mode state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct AutoTarget {
    pub kind: TargetKind,
    pub name: String,
    /// Automatic mode is on.
    pub on: bool,
    /// Accepts in a row without an edit.
    #[ts(type = "number")]
    pub streak: i64,
    /// Code proposes automatic mode (off, and the streak reached the
    /// threshold).
    pub proposed: bool,
    pub updated_at: Option<String>,
}

/// Record the operator's decision on a suggestion for a target.
pub async fn record_decision(pool: &SqlitePool, kind: TargetKind, name: &str, accepted: bool, edited: bool) -> Result<()> {
    let now = crate::timestamp::now();
    if accepted && !edited {
        sqlx::query(
            "INSERT INTO auto_targets (target_kind, name, mode, streak, updated_at) VALUES (?1, ?2, 'off', 1, ?3)
             ON CONFLICT(target_kind, name) DO UPDATE SET streak = streak + 1, updated_at = excluded.updated_at",
        )
        .bind(kind.as_str())
        .bind(name)
        .bind(&now)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO auto_targets (target_kind, name, mode, streak, updated_at) VALUES (?1, ?2, 'off', 0, ?3)
             ON CONFLICT(target_kind, name) DO UPDATE SET streak = 0, updated_at = excluded.updated_at",
        )
        .bind(kind.as_str())
        .bind(name)
        .bind(&now)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The state of one target. `threshold`: `[agents] auto_after_accepts`.
pub async fn target(pool: &SqlitePool, kind: TargetKind, name: &str, threshold: u32) -> Result<AutoTarget> {
    let row: Option<(String, i64, String)> =
        sqlx::query_as("SELECT mode, streak, updated_at FROM auto_targets WHERE target_kind = ?1 AND name = ?2")
            .bind(kind.as_str())
            .bind(name)
            .fetch_optional(pool)
            .await?;
    let (mode, streak, updated_at) = match row {
        Some((m, s, u)) => (m, s, Some(u)),
        None => ("off".to_string(), 0, None),
    };
    let on = mode == "on";
    Ok(AutoTarget { kind, name: name.to_string(), on, streak, proposed: !on && streak >= threshold.max(1) as i64, updated_at })
}

/// Every target with a row.
pub async fn targets(pool: &SqlitePool, threshold: u32) -> Result<Vec<AutoTarget>> {
    let rows: Vec<(String, String, String, i64, String)> =
        sqlx::query_as("SELECT target_kind, name, mode, streak, updated_at FROM auto_targets ORDER BY target_kind, name")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(k, name, mode, streak, updated_at)| {
            let kind = TargetKind::parse(&k)?;
            let on = mode == "on";
            Some(AutoTarget { kind, name, on, streak, proposed: !on && streak >= threshold.max(1) as i64, updated_at: Some(updated_at) })
        })
        .collect())
}

/// Turn automatic mode on or off (the operator only; the caller checks).
/// Turning it on requires the proposal (the streak reached the threshold).
pub async fn set_mode(pool: &SqlitePool, kind: TargetKind, name: &str, on: bool, threshold: u32) -> Result<()> {
    let t = target(pool, kind, name, threshold).await?;
    if on && !t.on && !t.proposed {
        bail!(
            "automatic mode for {} `{name}` is not proposed: {} of {threshold} accepts in a row without edits",
            kind.as_str(),
            t.streak
        );
    }
    sqlx::query(
        "INSERT INTO auto_targets (target_kind, name, mode, streak, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(target_kind, name) DO UPDATE SET mode = excluded.mode, updated_at = excluded.updated_at",
    )
    .bind(kind.as_str())
    .bind(name)
    .bind(if on { "on" } else { "off" })
    .bind(t.streak)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// A revert: automatic mode off, streak zero.
pub async fn turn_off_after_revert(pool: &SqlitePool, kind: TargetKind, name: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO auto_targets (target_kind, name, mode, streak, updated_at) VALUES (?1, ?2, 'off', 0, ?3)
         ON CONFLICT(target_kind, name) DO UPDATE SET mode = 'off', streak = 0, updated_at = excluded.updated_at",
    )
    .bind(kind.as_str())
    .bind(name)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn proposed_after_the_fifth_unedited_accept_in_a_row_and_not_the_fourth() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool = super::super::open(d.path()).await.unwrap();
        let k = TargetKind::Skill;
        for _ in 0..4 {
            record_decision(&pool, k, "s", true, false).await.unwrap();
        }
        assert!(!target(&pool, k, "s", 5).await.unwrap().proposed);
        assert!(set_mode(&pool, k, "s", true, 5).await.is_err());
        record_decision(&pool, k, "s", true, false).await.unwrap();
        assert!(target(&pool, k, "s", 5).await.unwrap().proposed);
        // An edited accept or a reject starts the count again.
        record_decision(&pool, k, "s", true, true).await.unwrap();
        assert_eq!(target(&pool, k, "s", 5).await.unwrap().streak, 0);
        for _ in 0..5 {
            record_decision(&pool, k, "s", true, false).await.unwrap();
        }
        set_mode(&pool, k, "s", true, 5).await.unwrap();
        assert!(target(&pool, k, "s", 5).await.unwrap().on);
        turn_off_after_revert(&pool, k, "s").await.unwrap();
        let t = target(&pool, k, "s", 5).await.unwrap();
        assert!(!t.on && t.streak == 0 && !t.proposed);
    }
}
