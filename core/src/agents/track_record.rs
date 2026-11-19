//! The track record of every agent profile (ADR-042 §8), counted by code
//! from the stores of each subsystem, never from an agent's own report:
//!
//! - all kinds: sessions and estimated cost in the last 30 days and the
//!   last day of use (`usage.db`, ADR-034, by the profile's agent label);
//! - engineers: items of the repository by result, Nucleus's test runs,
//!   refinement rounds, merged pull requests that a later merged pull
//!   request reverted (`work.db`, recorded by the review poll), work-log
//!   entries, knowledge suggestions accepted, rejected and reverted
//!   (`skill_learner.db`);
//! - areas: tasks done and failed under the profile's label (`tasks.db`),
//!   approval requests the operator denied in the last 30 days
//!   (`approvals.db`, ADR-040, by the profile's agent label, MAC-verified
//!   rows only), work-log entries, knowledge suggestions;
//! - engineers and areas: the operator's corrections in the last 30 days,
//!   found by the learner's review of his own sessions in the repository or
//!   area folder (`skill_learner.db` `agent_corrections`, each a quote code
//!   found in his typed turns);
//! - venues: turns, failed turns and ⚠️ notes in the last 30 days
//!   (`whatsapp.db` for WhatsApp; the `venue_turns` rows of `discord.db` and
//!   `chat.db` for Discord and the dashboard chat).
//!
//! A counter whose store does not exist yet is `null` and named in
//! `not_counted`, never 0.
//!
//! Once a month [`monthly_review`] files one review item per agent with
//! code's recommendation (keep, split or retire) and the numbers; the
//! operator decides each item ([`decide`]). A retire archives the profile
//! ([`super::profiles::archive_profile`]); nothing is deleted.

use super::profiles::{Profile, ProfileKind};
use crate::config::AgentsConfig;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct TrackRecord {
    pub name: String,
    pub kind: Option<ProfileKind>,
    pub agent_label: String,
    #[ts(type = "number | null")]
    pub sessions_30d: Option<i64>,
    pub cost_30d_usd: Option<f64>,
    pub last_use: Option<String>,
    #[ts(type = "number | null")]
    pub items: Option<i64>,
    #[ts(type = "number | null")]
    pub items_30d: Option<i64>,
    #[ts(type = "number | null")]
    pub merged: Option<i64>,
    #[ts(type = "number | null")]
    pub not_merged: Option<i64>,
    #[ts(type = "number | null")]
    pub failed: Option<i64>,
    #[ts(type = "number | null")]
    pub tests_passed: Option<i64>,
    #[ts(type = "number | null")]
    pub tests_failed: Option<i64>,
    #[ts(type = "number | null")]
    pub refinement_rounds: Option<i64>,
    #[ts(type = "number | null")]
    pub reverted_prs: Option<i64>,
    #[ts(type = "number | null")]
    pub tasks_done: Option<i64>,
    #[ts(type = "number | null")]
    pub tasks_failed: Option<i64>,
    #[ts(type = "number | null")]
    pub approvals_denied: Option<i64>,
    #[ts(type = "number | null")]
    pub corrections: Option<i64>,
    #[ts(type = "number | null")]
    pub turns: Option<i64>,
    #[ts(type = "number | null")]
    pub failed_turns: Option<i64>,
    #[ts(type = "number | null")]
    pub warning_notes: Option<i64>,
    #[ts(type = "number | null")]
    pub worklog_entries: Option<i64>,
    #[ts(type = "number | null")]
    pub knowledge_accepted: Option<i64>,
    #[ts(type = "number | null")]
    pub knowledge_rejected: Option<i64>,
    #[ts(type = "number | null")]
    pub knowledge_reverted: Option<i64>,
    #[ts(type = "number | null")]
    pub knowledge_chars: Option<i64>,
    #[ts(type = "number")]
    pub knowledge_limit: i64,
    /// Counters of this kind that have no source yet, with the reason.
    pub not_counted: Vec<String>,
}

/// The stores read, each optional (a missing store counts nothing).
#[derive(Default)]
pub struct Sources {
    pub usage: Option<SqlitePool>,
    pub work: Option<SqlitePool>,
    pub tasks: Option<SqlitePool>,
    pub learner: Option<SqlitePool>,
    pub whatsapp: Option<SqlitePool>,
    /// `memory/approvals.db` (ADR-040); missing until the first request.
    pub approvals: Option<SqlitePool>,
    /// `memory/discord.db` (its `venue_turns`).
    pub discord: Option<SqlitePool>,
    /// `memory/chat.db`, the dashboard chat (its `venue_turns`).
    pub chat: Option<SqlitePool>,
}

async fn ro(path: &Path) -> Option<SqlitePool> {
    if !path.exists() {
        return None;
    }
    crate::db::open_read_only(path).await.ok()
}

impl Sources {
    /// Open every store of the workspace read-only.
    pub async fn open(ws: &Path) -> Sources {
        let m = ws.join("memory");
        Sources {
            usage: ro(&ws.join(crate::usage::DB_PATH)).await,
            work: ro(&m.join("work.db")).await,
            tasks: ro(&ws.join(crate::tasks::TASKS_DB_PATH)).await,
            learner: ro(&ws.join(crate::skill_learner::DB_PATH)).await,
            whatsapp: ro(&ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH)).await,
            approvals: ro(&ws.join(crate::approvals::APPROVALS_DB_PATH)).await,
            discord: ro(&m.join("discord.db")).await,
            chat: ro(&m.join("chat.db")).await,
        }
    }
}

fn days_ago(days: i64) -> String {
    (chrono::Local::now().date_naive() - chrono::Duration::days(days)).to_string()
}

fn ts_days_ago(days: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn scalar(pool: &SqlitePool, sql: &str, binds: &[&str]) -> Option<i64> {
    let mut q = sqlx::query_scalar::<_, i64>(sql);
    for b in binds {
        q = q.bind(*b);
    }
    q.fetch_one(pool).await.ok()
}

/// The track record of `profile`.
pub async fn compute(ws: &Path, src: &Sources, cfg: &AgentsConfig, profile: &Profile) -> TrackRecord {
    let mut t = TrackRecord {
        name: profile.name.clone(),
        kind: Some(profile.kind),
        agent_label: profile.agent_label.clone(),
        knowledge_limit: cfg.knowledge_max_chars as i64,
        ..Default::default()
    };
    let label = profile.agent_label.as_str();
    if let Some(u) = &src.usage {
        let row: Option<(i64, f64, Option<String>)> = sqlx::query_as(
            "SELECT COUNT(DISTINCT CASE WHEN u.local_day >= ?2 THEN u.session_id END),
                    COALESCE(SUM(CASE WHEN u.local_day >= ?2 THEN u.cost_usd ELSE 0.0 END), 0.0),
                    MAX(u.local_day)
               FROM usage_rows u JOIN sessions s ON s.session_id = u.session_id WHERE s.agent = ?1",
        )
        .bind(label)
        .bind(days_ago(29))
        .fetch_optional(u)
        .await
        .ok()
        .flatten();
        if let Some((n, cost, last)) = row {
            t.sessions_30d = Some(n);
            t.cost_30d_usd = Some(cost);
            t.last_use = last;
        }
    } else {
        t.not_counted.push("usage: memory/usage.db does not exist (run nucleus usage refresh)".into());
    }
    if let Ok(k) = super::profiles::read_knowledge(ws, &profile.name) {
        t.knowledge_chars = Some(k.chars().count() as i64);
    }
    if let Some(l) = &src.learner {
        let sql = "SELECT COUNT(*) FROM knowledge_suggestions WHERE profile = ?1 AND status = ?2";
        t.knowledge_accepted = scalar(l, sql, &[&profile.name, "accepted"]).await;
        t.knowledge_rejected = scalar(l, sql, &[&profile.name, "rejected"]).await;
        t.knowledge_reverted = scalar(
            l,
            "SELECT COUNT(*) FROM auto_edits WHERE target_kind = 'knowledge' AND name = ?1 AND reverted_at IS NOT NULL",
            &[&profile.name],
        )
        .await;
    }
    if profile.kind != ProfileKind::Venue {
        if let Some(l) = &src.learner {
            t.worklog_entries = super::worklog::count(l, &profile.name).await.ok();
            t.corrections = super::knowledge_review::corrections_since(l, &profile.name, &ts_days_ago(30)).await.ok();
        } else {
            t.not_counted.push("operator corrections: memory/skill_learner.db does not exist".into());
        }
    }
    match profile.kind {
        ProfileKind::Engineer => {
            let repo = profile.engineer.as_ref().and_then(|e| e.github.clone());
            match (&src.work, repo) {
                (Some(w), Some(repo)) => {
                    let by = |extra: &str| format!("SELECT COUNT(*) FROM runs WHERE lower(repo) = lower(?1){extra}");
                    t.items = scalar(w, &by(""), &[&repo]).await;
                    t.items_30d = scalar(w, &by(" AND created_at >= ?2"), &[&repo, &ts_days_ago(30)]).await;
                    t.merged = scalar(w, &by(" AND stage = 'merged'"), &[&repo]).await;
                    t.not_merged = scalar(w, &by(" AND stage = 'not_merged'"), &[&repo]).await;
                    t.failed = scalar(w, &by(" AND stage = 'failed'"), &[&repo]).await;
                    t.tests_passed = scalar(w, &by(" AND tests_status = 'passed'"), &[&repo]).await;
                    t.tests_failed = scalar(w, &by(" AND tests_status IN ('failed','timeout')"), &[&repo]).await;
                    // Lead turns: `refinement` before ADR-049 P11, `planning`
                    // since (review P11-10).
                    t.refinement_rounds = scalar(
                        w,
                        "SELECT COUNT(*) FROM run_tasks t JOIN runs i ON i.id = t.run_id
                          WHERE lower(i.repo) = lower(?1) AND t.stage IN ('refinement', 'planning')",
                        &[&repo],
                    )
                    .await;
                    t.reverted_prs = scalar(
                        w,
                        "SELECT COUNT(*) FROM runs i JOIN meta m ON m.key = 'revert:' || i.id
                          WHERE lower(i.repo) = lower(?1) AND m.value LIKE 'https://%'",
                        &[&repo],
                    )
                    .await;
                }
                (None, _) => t.not_counted.push("items: memory/work.db does not exist".into()),
                (_, None) => t.not_counted.push("items: the engineer has no GitHub repository".into()),
            }
        }
        ProfileKind::Area => {
            if let Some(tk) = &src.tasks {
                t.tasks_done = scalar(tk, "SELECT COUNT(*) FROM tasks WHERE agent_label = ?1 AND status = 'done'", &[label]).await;
                t.tasks_failed = scalar(
                    tk,
                    "SELECT COUNT(*) FROM tasks WHERE agent_label = ?1 AND status IN ('failed','interrupted')",
                    &[label],
                )
                .await;
            }
            // No approvals.db: no request was ever made, so none was denied.
            t.approvals_denied = match &src.approvals {
                Some(a) => match crate::approvals::store::denied_count(a, label, &ts_days_ago(30)).await {
                    Ok(n) => Some(n),
                    Err(e) => {
                        t.not_counted.push(format!("approvals denied: memory/approvals.db could not be read ({e:#})"));
                        None
                    }
                },
                None => Some(0),
            };
        }
        ProfileKind::Venue => {
            if profile.name == "whatsapp" {
                if let Some(wa) = &src.whatsapp {
                    t.turns = scalar(wa, "SELECT COUNT(*) FROM chat_turns WHERE started_at >= ?1", &[&ts_days_ago(30)]).await;
                    t.failed_turns = scalar(
                        wa,
                        "SELECT COUNT(*) FROM chat_turns WHERE started_at >= ?1 AND status IN ('failed','interrupted','lost')",
                        &[&ts_days_ago(30)],
                    )
                    .await;
                    t.warning_notes = scalar(
                        wa,
                        "SELECT COUNT(*) FROM outbound_queue WHERE source = 'chat-note' AND created_at >= ?1",
                        &[&ts_days_ago(30)],
                    )
                    .await;
                }
            } else {
                let pool = match profile.name.as_str() {
                    "discord" => src.discord.as_ref(),
                    "chat" => src.chat.as_ref(),
                    _ => None,
                };
                match pool {
                    Some(p) => match crate::venue_turns::counts(p, &ts_days_ago(30)).await {
                        Ok((turns, failed, notes)) => {
                            t.turns = Some(turns);
                            t.failed_turns = Some(failed);
                            t.warning_notes = Some(notes);
                        }
                        Err(e) => t.not_counted.push(format!("turns: the {} venue's turn records could not be read ({e:#})", profile.name)),
                    },
                    None => t.not_counted.push(format!("turns: the {} venue has no turn records yet", profile.name)),
                }
            }
        }
    }
    t
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum Recommendation {
    Keep,
    Split,
    Merge,
    Retire,
}

impl Recommendation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Split => "split",
            Self::Merge => "merge",
            Self::Retire => "retire",
        }
    }
}

/// Code's recommendation for one agent, with its reasons:
/// - **retire**: no session in 30 days, no use for 60 days (or never), and
///   for an engineer no item in 30 days;
/// - **split**: an engineer whose knowledge file is at
///   `size_review_percent` of its limit (ADR-042 §3.1: a repository is
///   split by area when one file outgrows its limit);
/// - **keep** otherwise. `merge` needs a judgment code does not make; the
///   operator can still decide it.
pub fn recommend(t: &TrackRecord, cfg: &AgentsConfig) -> (Recommendation, Vec<String>) {
    let idle_60 = match &t.last_use {
        None => true,
        Some(d) => d.as_str() < days_ago(60).as_str(),
    };
    let no_sessions = t.sessions_30d.unwrap_or(0) == 0;
    let no_items = t.items_30d.unwrap_or(0) == 0;
    if no_sessions && idle_60 && (t.kind != Some(ProfileKind::Engineer) || no_items) {
        let last = t.last_use.clone().unwrap_or_else(|| "never".into());
        return (Recommendation::Retire, vec![format!("no session in 30 days; last use {last}")]);
    }
    if t.kind == Some(ProfileKind::Engineer) {
        if let Some(c) = t.knowledge_chars {
            if c * 100 >= t.knowledge_limit * cfg.size_review_percent as i64 {
                return (
                    Recommendation::Split,
                    vec![format!("the knowledge file has {c} of {} characters; split the repository by area", t.knowledge_limit)],
                );
            }
        }
    }
    (Recommendation::Keep, vec![format!("{} sessions in 30 days", t.sessions_30d.unwrap_or(0))])
}

/// One review item (an entry of the ADR-046 "what needs you" view).
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct ReviewItem {
    #[ts(type = "number")]
    pub id: i64,
    pub month: String,
    pub profile: String,
    pub kind: String,
    pub recommendation: Recommendation,
    pub reasons: Vec<String>,
    pub numbers: TrackRecord,
    pub status: String,
    pub decided_at: Option<String>,
    pub detail: Option<String>,
    pub created_at: String,
}

/// The month a review covers (local `YYYY-MM`).
pub fn this_month() -> String {
    chrono::Local::now().format("%Y-%m").to_string()
}

/// File this month's review items for every profile that has none yet.
/// Returns the ids filed.
pub async fn monthly_review(ws: &Path, pool: &SqlitePool, cfg: &AgentsConfig, profiles: &[Profile], month: &str) -> Result<Vec<i64>> {
    let src = Sources::open(ws).await;
    let mut filed = Vec::new();
    for p in profiles {
        let t = compute(ws, &src, cfg, p).await;
        let (rec, reasons) = recommend(&t, cfg);
        let id: Option<i64> = sqlx::query_scalar(
            "INSERT INTO agent_review_items (month, profile, kind, recommendation, reasons, numbers, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT(month, profile) DO NOTHING RETURNING id",
        )
        .bind(month)
        .bind(&p.name)
        .bind(p.kind.as_str())
        .bind(rec.as_str())
        .bind(serde_json::to_string(&reasons)?)
        .bind(serde_json::to_string(&t)?)
        .bind(crate::timestamp::now())
        .fetch_optional(pool)
        .await?;
        filed.extend(id);
    }
    Ok(filed)
}

fn item_from(r: &sqlx::sqlite::SqliteRow) -> Result<ReviewItem> {
    use sqlx::Row;
    let rec: String = r.get("recommendation");
    Ok(ReviewItem {
        id: r.get("id"),
        month: r.get("month"),
        profile: r.get("profile"),
        kind: r.get("kind"),
        recommendation: serde_json::from_value(serde_json::Value::String(rec.clone())).with_context(|| format!("unknown recommendation {rec}"))?,
        reasons: serde_json::from_str(&r.get::<String, _>("reasons")).unwrap_or_default(),
        numbers: serde_json::from_str(&r.get::<String, _>("numbers")).unwrap_or_default(),
        status: r.get("status"),
        decided_at: r.get("decided_at"),
        detail: r.get("detail"),
        created_at: r.get("created_at"),
    })
}

/// Review items, pending only or all, newest first.
pub async fn items(pool: &SqlitePool, pending_only: bool) -> Result<Vec<ReviewItem>> {
    let sql = if pending_only {
        "SELECT * FROM agent_review_items WHERE status = 'pending' ORDER BY id DESC"
    } else {
        "SELECT * FROM agent_review_items ORDER BY id DESC"
    };
    sqlx::query(sql).fetch_all(pool).await?.iter().map(item_from).collect()
}

/// The operator's decision on a review item. `retire` archives the profile
/// (venue agents are retired by editing `agents.toml`, so it is refused
/// for them); the other decisions are recorded.
pub async fn decide(
    ws: &Path,
    pool: &SqlitePool,
    registry: &super::Registry,
    pipeline_repos: &[String],
    id: i64,
    decision: Recommendation,
) -> Result<String> {
    let row = sqlx::query("SELECT * FROM agent_review_items WHERE id = ?1").bind(id).fetch_optional(pool).await?;
    let Some(row) = row else { bail!("there is no review item {id}") };
    let item = item_from(&row)?;
    if item.status != "pending" {
        bail!("review item {id} is {}, not pending", item.status);
    }
    let mut detail = None;
    if decision == Recommendation::Retire {
        let p = registry.profile(&item.profile).with_context(|| format!("there is no profile `{}`", item.profile))?;
        let archived = super::profiles::archive_profile(ws, registry, pipeline_repos, p)?;
        // Retired means retired: automatic mode off (an attempt in flight
        // stops at its generation check) and pending suggestions closed.
        let rejected = {
            let _auto = crate::skill_learner::auto::lock(ws).await?;
            crate::skill_learner::knowledge::retire_profile_state(pool, &p.name).await?
        };
        super::trust::record_registry(pool, ws, super::trust::BY_OPERATOR).await?;
        detail = Some(format!(
            "archived as {archived}{}",
            if rejected.is_empty() { String::new() } else { format!("; pending knowledge suggestion(s) {rejected:?} rejected") }
        ));
    }
    let status = match decision {
        Recommendation::Keep => "kept",
        Recommendation::Split => "split",
        Recommendation::Merge => "merged",
        Recommendation::Retire => "retired",
    };
    sqlx::query("UPDATE agent_review_items SET status = ?2, decided_at = ?3, detail = ?4 WHERE id = ?1 AND status = 'pending'")
        .bind(id)
        .bind(status)
        .bind(crate::timestamp::now())
        .bind(detail.as_deref())
        .execute(pool)
        .await?;
    Ok(format!("review item {id} ({}): {status}{}", item.profile, detail.map(|d| format!(", {d}")).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::profiles::{self, EngineerRepo, ProfileSource, RepoOutput};

    fn profile(name: &str, kind: ProfileKind, label: &str) -> Profile {
        Profile {
            allowed: vec![],
            services: vec![],
            name: name.into(),
            kind,
            source: ProfileSource::Registry,
            agent_label: label.into(),
            description: None,
            skills: vec![],
            permission: None,
            workdir: None,
            engineer: (kind == ProfileKind::Engineer).then(|| EngineerRepo {
                github: Some("acme/widget".into()),
                root_commit: None,
                output: RepoOutput::Off,
                related: vec![],
                checkout: None,
            }),
        }
    }

    async fn exec(pool: &SqlitePool, sql: &str) {
        for stmt in sql.split(';').filter(|s| !s.trim().is_empty()) {
            sqlx::query(stmt).execute(pool).await.unwrap();
        }
    }

    /// Fixture stores with the columns the counters read.
    async fn fixture_sources(d: &Path) -> Sources {
        let open = |n: &str| {
            let p = d.join(n);
            async move { crate::db::open(&p).await.unwrap() }
        };
        let usage = open("usage.db").await;
        let today = chrono::Local::now().date_naive().to_string();
        exec(
            &usage,
            &format!(
                "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, agent TEXT);
                 CREATE TABLE usage_rows (key TEXT PRIMARY KEY, session_id TEXT, local_day TEXT, cost_usd REAL);
                 INSERT INTO sessions VALUES ('s1','engineer-widget'),('s2','engineer-widget'),('s3','whatsapp');
                 INSERT INTO usage_rows VALUES ('k1','s1','{today}',1.5),('k2','s2','{today}',0.5),('k3','s1','2020-01-01',9.0)"
            ),
        )
        .await;
        let work = open("work.db").await;
        exec(
            &work,
            &format!(
                "CREATE TABLE runs (id INTEGER PRIMARY KEY, repo TEXT, stage TEXT, tests_status TEXT, created_at TEXT);
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta VALUES ('revert:1','https://example.invalid/acme/widget/pull/9'),('revertpoll:2','t'),('revert:3','https://example.invalid/acme/other/pull/4');
                 CREATE TABLE run_tasks (run_id INTEGER, task_id TEXT, stage TEXT, created_at TEXT);
                 INSERT INTO runs VALUES (1,'Acme/Widget','merged','passed','{n}'),(2,'acme/widget','not_merged','failed','{n}'),(3,'acme/other','merged','passed','{n}');
                 INSERT INTO run_tasks VALUES (1,'a','eval','t'),(1,'b','refinement','t'),(1,'c','planning','t'),(3,'d','refinement','t')",
                n = crate::timestamp::now()
            ),
        )
        .await;
        let tasks = open("tasks.db").await;
        exec(
            &tasks,
            "CREATE TABLE tasks (id TEXT, agent_label TEXT, status TEXT);
             INSERT INTO tasks VALUES ('1','area-errands','done'),('2','area-errands','failed'),('3','engineer-widget','done')",
        )
        .await;
        let wa = open("wa.db").await;
        exec(
            &wa,
            &format!(
                "CREATE TABLE chat_turns (id TEXT, status TEXT, started_at TEXT);
                 CREATE TABLE outbound_queue (id INTEGER, source TEXT, created_at TEXT);
                 INSERT INTO chat_turns VALUES ('1','done','{n}'),('2','interrupted','{n}'),('3','done','{n}');
                 INSERT INTO outbound_queue VALUES (1,'chat-note','{n}'),(2,'reply','{n}')",
                n = crate::timestamp::now()
            ),
        )
        .await;
        let discord = open("discord.db").await;
        sqlx::raw_sql(crate::venue_turns::TABLE_SQL).execute(&discord).await.unwrap();
        crate::venue_turns::record(&discord, &crate::timestamp::now(), true, false).await.unwrap();
        crate::venue_turns::record(&discord, &crate::timestamp::now(), false, false).await.unwrap();
        crate::venue_turns::record(&discord, &crate::timestamp::now(), true, true).await.unwrap();
        crate::venue_turns::record(&discord, "2020-01-01T00:00:00Z", true, true).await.unwrap();
        Sources {
            usage: Some(usage),
            work: Some(work),
            tasks: Some(tasks),
            learner: None,
            whatsapp: Some(wa),
            approvals: None,
            discord: Some(discord),
            chat: None,
        }
    }

    #[tokio::test]
    async fn every_counter_comes_from_the_stores() {
        let d = tempfile::tempdir().unwrap();
        let src = fixture_sources(d.path()).await;
        let cfg = AgentsConfig::default();
        let eng = compute(d.path(), &src, &cfg, &profile("widget", ProfileKind::Engineer, "engineer-widget")).await;
        assert_eq!((eng.sessions_30d, eng.cost_30d_usd), (Some(2), Some(2.0)));
        assert_eq!((eng.items, eng.merged, eng.not_merged), (Some(2), Some(1), Some(1)));
        // One lead turn before P11 (`refinement`), one after (`planning`;
        // review P11-10).
        assert_eq!((eng.tests_passed, eng.tests_failed, eng.refinement_rounds), (Some(1), Some(1), Some(2)));
        assert_eq!(eng.reverted_prs, Some(1), "the revert of item 1; item 3 is another repository's");
        assert!(!eng.not_counted.iter().any(|n| n.contains("reverted")));
        let area = compute(d.path(), &src, &cfg, &profile("errands", ProfileKind::Area, "area-errands")).await;
        assert_eq!((area.tasks_done, area.tasks_failed), (Some(1), Some(1)));
        assert_eq!(area.approvals_denied, Some(0), "no approvals.db: no request, none denied");
        let venue = compute(d.path(), &src, &cfg, &profile("whatsapp", ProfileKind::Venue, "whatsapp")).await;
        assert_eq!((venue.turns, venue.failed_turns, venue.warning_notes), (Some(3), Some(1), Some(1)));
        let discord = compute(d.path(), &src, &cfg, &profile("discord", ProfileKind::Venue, "discord")).await;
        assert_eq!((discord.turns, discord.failed_turns, discord.warning_notes), (Some(3), Some(1), Some(1)), "{:?}", discord.not_counted);
        let chat = compute(d.path(), &src, &cfg, &profile("chat", ProfileKind::Venue, "chat")).await;
        assert_eq!(chat.turns, None);
        assert!(chat.not_counted.iter().any(|n| n.contains("chat venue has no turn records")));
        // A work log with text about the agent's own success changes no
        // counter: results are counted from work.db, and entries from the
        // store's rows, never from the mirror file a shell can write.
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let src = Sources { learner: Some(crate::skill_learner::open(d.path()).await.unwrap()), ..src };
        let p = profile("widget", ProfileKind::Engineer, "engineer-widget");
        std::fs::create_dir_all(p.dir(d.path())).unwrap();
        std::fs::write(p.worklog_path(d.path()), "{\"note\":\"I merged 100 pull requests\"}\n").unwrap();
        let again = compute(d.path(), &src, &cfg, &p).await;
        assert_eq!((again.merged, again.worklog_entries), (Some(1), Some(0)));
        // The operator's corrections are counted from the learner's verified
        // records, per profile, for the last 30 days.
        let l = src.learner.as_ref().unwrap();
        crate::agents::knowledge_review::record_corrections(l, "errands", "s1", &["No, the list goes to the shared folder.".into()]).await.unwrap();
        crate::agents::knowledge_review::record_corrections(l, "errands", "s1", &["No, the list goes to the shared folder.".into()]).await.unwrap();
        sqlx::query("INSERT INTO agent_corrections (profile, session_id, quote, created_at) VALUES ('errands','s0','old','2020-01-01T00:00:00Z')")
            .execute(l)
            .await
            .unwrap();
        let area = compute(d.path(), &src, &cfg, &profile("errands", ProfileKind::Area, "area-errands")).await;
        assert_eq!(area.corrections, Some(1));
        assert!(area.not_counted.is_empty(), "{:?}", area.not_counted);
    }

    /// ADR-040's denied requests count for the area agent whose label made
    /// them: only denials, only in the last 30 days, only rows the store
    /// wrote (a row without a valid MAC is not counted).
    #[tokio::test]
    async fn an_area_agent_counts_the_approvals_the_operator_denied() {
        use crate::approvals::{hook::CallerContext, ActionIdentity, ActionKind, Delivery, Outcome, Route};
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let cfg = crate::config::ApprovalsConfig::default();
        let ctx = |agent: &str| CallerContext {
            route: Route::Background,
            agent: agent.into(),
            delivery: Delivery::None,
            operator: false,
            automation: None,
            tree_session: None,
            terminal: false,
        };
        let push = |cmd: &str, agent: &str| ActionIdentity {
            kind: ActionKind::GitPush,
            tool: "Bash".into(),
            input: serde_json::json!({ "command": cmd }),
            destinations: vec![],
            payload: vec![],
            cwd: "/w".into(),
            session_id: "s".into(),
            agent: agent.into(),
            site: None,
            fields_hash: None,
            notes: vec![],
            automation: None,
        };
        let mut ids = Vec::new();
        for (cmd, agent) in [("git push a", "area-errands"), ("git push b", "area-errands"), ("git push c", "area-errands"), ("git push d", "engineer-widget")] {
            match crate::approvals::hook::submit(d.path(), &cfg, &push(cmd, agent), None, None, &ctx(agent)).await.unwrap() {
                Outcome::Pending { request, .. } => ids.push(request),
                o => panic!("{o:?}"),
            }
        }
        let pool = crate::approvals::store::open(d.path()).await.unwrap();
        let ep = crate::approvals::epoch::current(d.path()).unwrap();
        for (n, allow) in [(ids[0], false), (ids[1], false), (ids[2], true), (ids[3], false)] {
            let dec = crate::approvals::store::Decision { allow, expected_hash: None, via: "terminal", cause: "t", notify: false, chat_session: None };
            crate::approvals::store::decide(&pool, &ep.token, &cfg, n, &dec).await.unwrap().unwrap();
        }
        // A denial older than 30 days does not count; neither does an allowed
        // row a session changed to denied without the key.
        sqlx::query("UPDATE requests SET decided_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1").bind(ids[1]).execute(&pool).await.unwrap();
        crate::approvals::store::reseal_for_tests(&pool, ids[1]).await;
        sqlx::query("UPDATE requests SET state = 'denied', decided_at = ?2 WHERE id = ?1")
            .bind(ids[2])
            .bind(crate::timestamp::now())
            .execute(&pool)
            .await
            .unwrap();
        let src = Sources { approvals: Some(pool), ..Default::default() };
        let area = compute(d.path(), &src, &AgentsConfig::default(), &profile("errands", ProfileKind::Area, "area-errands")).await;
        assert_eq!(area.approvals_denied, Some(1), "{:?}", area.not_counted);
        assert!(!area.not_counted.iter().any(|n| n.contains("approvals")));
    }

    #[test]
    fn recommendations_follow_the_numbers() {
        let cfg = AgentsConfig::default();
        let mut t = TrackRecord { kind: Some(ProfileKind::Engineer), knowledge_limit: 12_000, ..Default::default() };
        assert_eq!(recommend(&t, &cfg).0, Recommendation::Retire);
        t.sessions_30d = Some(3);
        t.last_use = Some(chrono::Local::now().date_naive().to_string());
        assert_eq!(recommend(&t, &cfg).0, Recommendation::Keep);
        t.knowledge_chars = Some(11_000);
        assert_eq!(recommend(&t, &cfg).0, Recommendation::Split);
    }

    #[tokio::test]
    async fn one_item_per_agent_per_month_and_a_retire_archives() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        crate::agents::private_git::init_for_test(&crate::skills::private_dir(ws));
        std::fs::create_dir_all(profiles::agents_dir(ws)).unwrap();
        std::fs::write(profiles::registry_path(ws), "[[area]]\nname = \"errands\"\n").unwrap();
        std::fs::write(ws.join("agents.toml"), "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"in-process\"\npersona_venue = \"whatsapp\"\n").unwrap();
        let reg = crate::agents::Registry::load_workspace(ws, &[]).unwrap();
        let pool = crate::skill_learner::open(ws).await.unwrap();
        let cfg = AgentsConfig::default();
        let filed = monthly_review(ws, &pool, &cfg, &reg.profiles, "2026-11").await.unwrap();
        assert_eq!(filed.len(), 2);
        assert!(monthly_review(ws, &pool, &cfg, &reg.profiles, "2026-11").await.unwrap().is_empty(), "once a month");
        let all = items(&pool, true).await.unwrap();
        let errands = all.iter().find(|i| i.profile == "errands").unwrap();
        assert_eq!(errands.recommendation, Recommendation::Retire);
        let venue = all.iter().find(|i| i.profile == "whatsapp").unwrap();
        assert!(decide(ws, &pool, &reg, &[], venue.id, Recommendation::Retire).await.is_err(), "a venue agent is retired in agents.toml");
        decide(ws, &pool, &reg, &[], errands.id, Recommendation::Retire).await.unwrap();
        let reg = crate::agents::Registry::load_workspace(ws, &[]).unwrap();
        assert!(reg.profile("errands").is_none());
        let archive = profiles::agents_dir(ws).join(profiles::ARCHIVE_DIR);
        assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 1, "archived, not deleted");
    }
}
