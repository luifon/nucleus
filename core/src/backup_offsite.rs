//! The off-site copy of the backups (ADR-039 amendment, 2026-11-11): the
//! status file the homelab job writes and the workspace store that turns it
//! into open items (`nucleus backup offsite report` prints them) and WhatsApp
//! alerts.
//!
//! The copy itself (`nucleus backup offsite run`, the `backup` crate) runs on
//! the homelab as root or a dedicated OS user, not as the workspace user, so
//! it cannot write the workspace's stores. It reports through a fact the
//! workspace side reads: a [`Status`] file holding only code-owned fields
//! (failure kinds, counts, sizes, times; never a path, a repository name, a
//! host or command output). The workspace side (`nucleus backup offsite
//! report`, run by every wake of the ADR-039 scheduled job) reads it and
//! calls [`observe`], which keeps `memory/backup_offsite.db`:
//!
//! - `offsite_runs`: every run seen, once;
//! - `offsite_items`: at most one open row per [`Problem`] (a failed run, a
//!   size near the limit, no run for longer than the overdue window); the
//!   row id is the item's number ([`open_items`]). Until ADR-052's eighth
//!   round the Blocked list (ADR-046) showed these rows; now the alerts and
//!   `nucleus backup offsite report` are what the operator sees.
//!
//! [`observe`] returns the WhatsApp alerts to queue, each with a source key
//! that makes it go out once (one per failed run, one per warning or
//! overdue period, one recovery note after a failure). Every word of an
//! alert is code; only counts, sizes and times come from the
//! status file.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::Path;

pub const DB_PATH: &str = "memory/backup_offsite.db";

/// The off-site job's root-owned configuration file (`nucleus backup
/// offsite run --config`, default). Also read by `nucleus instance check`.
pub const DEFAULT_CONFIG: &str = "/etc/nucleus-backup/offsite.toml";

/// The status file's format version.
pub const STATUS_VERSION: u32 = 1;

/// Why the job has no storage key. Fixed words only reach a status file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyRefusal {
    /// No key file: the systemd credential is not loaded, or `key_file`
    /// names a file that does not exist.
    Missing,
    /// The key file, or a directory above it, can be changed by a user
    /// other than root and the job's user, or the file can be read by
    /// group or others.
    Unprotected,
    /// The key file is not TOML with exactly `key_id` and
    /// `application_key`, or a value is empty.
    Malformed,
    /// Any other reason. A status file written while the key came from the
    /// logins broker (removed in ADR-052's fifth round) names a broker
    /// reason (`locked`, `not_allowed` …); it reads as this.
    #[serde(other)]
    Other,
}

impl KeyRefusal {
    fn text(self) -> &'static str {
        match self {
            KeyRefusal::Missing => "the storage key file is missing",
            KeyRefusal::Unprotected => "the storage key file is not protected",
            KeyRefusal::Malformed => "the storage key file is not valid",
            KeyRefusal::Other => "the storage key could not be read",
        }
    }
}

/// Why a run failed. Code-owned: counts only, never names or paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Failure {
    /// The configuration file is missing, unprotected or invalid, or
    /// `restic_bin` is not a protected absolute path.
    Config,
    /// The storage key could not be obtained; nothing was uploaded.
    KeyUnavailable { reason: KeyRefusal },
    /// Source repositories that do not exist or could not be measured.
    SourceMissing { count: u32 },
    /// Source repositories that were replaced or re-initialised, are empty,
    /// lost snapshots since the last good run, or hold unreadable or
    /// future-dated snapshots. Nothing was uploaded or pruned.
    SourceChanged { count: u32 },
    /// The bucket could not be reached, or it refused the key (the usage
    /// listing or an off-site repository's check). Nothing was uploaded.
    Unreachable,
    /// The bucket's stored bytes plus the upload would pass the limit;
    /// nothing was uploaded.
    SizeLimit,
    /// Off-site repositories that could not be opened (wrong password, a
    /// missing or replaced `config` of a repository created before) or
    /// created.
    Init { count: u32 },
    /// Repositories whose `restic copy` failed.
    Copy { count: u32 },
    /// Off-site repositories whose retention (forget and prune) failed.
    Retention { count: u32 },
    /// An error of the job itself.
    Internal,
}

impl Failure {
    pub fn text(&self) -> String {
        match self {
            Failure::Config => "the off-site configuration is invalid".into(),
            Failure::KeyUnavailable { reason } => format!("no storage key: {}", reason.text()),
            Failure::SourceMissing { count } => format!("{count} source repositor{} missing", if *count == 1 { "y is" } else { "ies are" }),
            Failure::SourceChanged { count } => format!(
                "{count} source repositor{} replaced or emptied, or lost or damaged snapshots; nothing was uploaded or pruned. Check the source, then accept it as the notes describe",
                if *count == 1 { "y was" } else { "ies were" }
            ),
            Failure::Unreachable => "the bucket could not be reached or refused the key".into(),
            Failure::SizeLimit => "the bucket's usage plus this upload would pass the size limit".into(),
            Failure::Init { count } => format!("{count} off-site repositor{} could not be opened or created", if *count == 1 { "y" } else { "ies" }),
            Failure::Copy { count } => format!("restic copy failed for {count} repositor{}", if *count == 1 { "y" } else { "ies" }),
            Failure::Retention { count } => format!("the off-site retention failed for {count} repositor{}", if *count == 1 { "y" } else { "ies" }),
            Failure::Internal => "an internal error stopped the run".into(),
        }
    }

    /// True when the failure stopped the run before anything was uploaded.
    pub fn blocks_upload(&self) -> bool {
        matches!(
            self,
            Failure::Config
                | Failure::KeyUnavailable { .. }
                | Failure::SizeLimit
                | Failure::SourceMissing { .. }
                | Failure::SourceChanged { .. }
                | Failure::Unreachable
        )
    }
}

/// The size check of one run, before anything is uploaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SizeCheck {
    /// What the bucket holds, read from the provider: every stored version
    /// of every object (unused restic data included) and the parts of
    /// unfinished multipart uploads.
    pub stored_bytes: u64,
    /// An upper bound of what this run uploads (the source data of the
    /// snapshots to copy, plus a margin).
    pub upload_bytes: u64,
    /// `stored_bytes + upload_bytes`: what the limit applies to.
    pub total_bytes: u64,
    /// The configured limit.
    pub limit_bytes: u64,
    /// The warning level (below the limit).
    pub warn_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeLevel {
    Below,
    Warn,
    Over,
}

impl SizeCheck {
    pub fn level(&self) -> SizeLevel {
        if self.total_bytes > self.limit_bytes {
            SizeLevel::Over
        } else if self.total_bytes >= self.warn_bytes {
            SizeLevel::Warn
        } else {
            SizeLevel::Below
        }
    }

    pub fn percent(&self) -> u64 {
        if self.limit_bytes == 0 {
            return 100;
        }
        ((self.total_bytes as u128 * 100) / self.limit_bytes as u128) as u64
    }
}

/// What the homelab job writes after each run (`status.json` in its state
/// directory).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub version: u32,
    /// The run's id: its start time (RFC 3339).
    pub run_id: String,
    pub finished_at: String,
    pub failures: Vec<Failure>,
    /// Absent when the run stopped before the sources were measured.
    pub size: Option<SizeCheck>,
    /// Source repositories configured.
    pub repositories: u32,
    /// Source repositories copied and retained without a failure.
    pub copied: u32,
}

impl Status {
    pub fn ok(&self) -> bool {
        self.failures.is_empty()
    }

    pub fn reason(&self) -> String {
        self.failures.iter().map(Failure::text).collect::<Vec<_>>().join("; ")
    }

    /// Parse a status file's text: a known version, and times that parse.
    pub fn parse(text: &str) -> Result<Self> {
        let s: Status = serde_json::from_str(text).context("the off-site status is not valid")?;
        if s.version != STATUS_VERSION {
            anyhow::bail!("the off-site status has version {}, expected {STATUS_VERSION}", s.version);
        }
        DateTime::parse_from_rfc3339(&s.run_id).context("the off-site status's run id is not a time")?;
        DateTime::parse_from_rfc3339(&s.finished_at).context("the off-site status's finish time is not a time")?;
        Ok(s)
    }
}

/// Human-readable bytes (decimal units, as the provider bills).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

/// What an open item is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The last `runs` runs failed.
    Failed { runs: i64 },
    /// The repositories are at or above the warning level (`percent` of the
    /// limit at the last run).
    NearLimit { percent: i64 },
    /// No run reported within the overdue window.
    Overdue,
}

/// One open item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenItem {
    pub id: i64,
    pub problem: Problem,
    pub since: String,
}

/// A WhatsApp alert to queue once (`source` is the dedup key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub source: String,
    pub text: String,
}

pub const MIGRATIONS: &[crate::migrate::Migration] = &[crate::migrate::Migration {
    version: 1,
    name: "adr039-offsite-items",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS offsite_runs (
            run_id TEXT PRIMARY KEY,
            finished_at TEXT NOT NULL,
            ok INTEGER NOT NULL,
            observed_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS offsite_items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('failed', 'size', 'overdue')),
            opened_at TEXT NOT NULL,
            runs INTEGER NOT NULL DEFAULT 0,
            percent INTEGER NOT NULL DEFAULT 0,
            alert_text TEXT,
            closed_at TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS offsite_items_one_open ON offsite_items(kind) WHERE closed_at IS NULL;",
    ),
}];

/// This database and its migrations (ADR-020).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let path = workspace_root.join(DB_PATH);
    let pool = crate::db::open(&path).await.with_context(|| format!("opening {}", path.display()))?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

const FAILED_TAIL: &str = "Details: the job's journal on the homelab (journalctl -u nucleus-backup-offsite).";

fn failed_alert(status: &Status) -> String {
    let uploaded = if status.failures.iter().any(Failure::blocks_upload) {
        "Nothing was uploaded."
    } else if status.copied > 0 {
        "Some repositories were copied."
    } else {
        "No repository was copied."
    };
    format!("⚠️ Nucleus off-site backup failed: {}. {uploaded} {FAILED_TAIL}", status.reason())
}

fn size_alert(size: &SizeCheck) -> String {
    format!(
        "⚠️ The off-site backup bucket is at {}% of its size limit ({} of {}: {} stored, up to {} to upload). Decide which repositories go off-site, or raise the limit, before it is reached.",
        size.percent(),
        bytes(size.total_bytes),
        bytes(size.limit_bytes),
        bytes(size.stored_bytes),
        bytes(size.upload_bytes)
    )
}

fn overdue_alert(hours: i64) -> String {
    format!("⚠️ No off-site backup run was reported for over {hours} hours. Check the off-site timer on the homelab.")
}

pub const RECOVERED_TEXT: &str = "✅ Nucleus off-site backup recovered: the latest run succeeded.";

/// Apply what the workspace side knows now: the status file's content
/// (`None` when there is none or it could not be read) and the time. Returns
/// the alerts to queue; each carries a source key that is new only once.
pub async fn observe(pool: &SqlitePool, status: Option<&Status>, now: DateTime<Utc>, overdue_after: Duration) -> Result<Vec<Alert>> {
    let now_s = now.to_rfc3339();
    let mut alerts = Vec::new();
    let mut tx = pool.begin().await?;
    if let Some(st) = status {
        let new = sqlx::query("INSERT OR IGNORE INTO offsite_runs (run_id, finished_at, ok, observed_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(&st.run_id)
            .bind(&st.finished_at)
            .bind(st.ok())
            .bind(&now_s)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        if new {
            // A run arrived: the overdue period, if any, ended.
            sqlx::query("UPDATE offsite_items SET closed_at = ?1 WHERE kind = 'overdue' AND closed_at IS NULL").bind(&now_s).execute(&mut *tx).await?;
            if st.ok() {
                let closed: Option<(i64,)> =
                    sqlx::query_as("UPDATE offsite_items SET closed_at = ?1 WHERE kind = 'failed' AND closed_at IS NULL RETURNING id")
                        .bind(&now_s)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some((id,)) = closed {
                    alerts.push(Alert { source: format!("backup-offsite:failed:{id}:recovered"), text: RECOVERED_TEXT.into() });
                }
            } else {
                let text = failed_alert(st);
                let existing: Option<(i64,)> =
                    sqlx::query_as("SELECT id FROM offsite_items WHERE kind = 'failed' AND closed_at IS NULL").fetch_optional(&mut *tx).await?;
                match existing {
                    Some((id,)) => {
                        sqlx::query("UPDATE offsite_items SET runs = runs + 1, alert_text = ?1 WHERE id = ?2").bind(&text).bind(id).execute(&mut *tx).await?;
                    }
                    None => {
                        sqlx::query("INSERT INTO offsite_items (kind, opened_at, runs, alert_text) VALUES ('failed', ?1, 1, ?2)")
                            .bind(&now_s)
                            .bind(&text)
                            .execute(&mut *tx)
                            .await?;
                    }
                }
            }
            match st.size.map(|s| (s, s.level())) {
                Some((s, SizeLevel::Warn | SizeLevel::Over)) => {
                    let text = size_alert(&s);
                    let existing: Option<(i64,)> =
                        sqlx::query_as("SELECT id FROM offsite_items WHERE kind = 'size' AND closed_at IS NULL").fetch_optional(&mut *tx).await?;
                    match existing {
                        Some((id,)) => {
                            sqlx::query("UPDATE offsite_items SET percent = ?1, runs = runs + 1 WHERE id = ?2").bind(s.percent() as i64).bind(id).execute(&mut *tx).await?;
                        }
                        None => {
                            sqlx::query("INSERT INTO offsite_items (kind, opened_at, runs, percent, alert_text) VALUES ('size', ?1, 1, ?2, ?3)")
                                .bind(&now_s)
                                .bind(s.percent() as i64)
                                .bind(&text)
                                .execute(&mut *tx)
                                .await?;
                        }
                    }
                }
                Some((_, SizeLevel::Below)) => {
                    sqlx::query("UPDATE offsite_items SET closed_at = ?1 WHERE kind = 'size' AND closed_at IS NULL").bind(&now_s).execute(&mut *tx).await?;
                }
                // Not measured: the size item keeps its state.
                None => {}
            }
        }
    }
    // Overdue: the latest finished run (of every run seen) is older than the
    // window. Before the first run there is nothing to be late for.
    let last: Option<(String,)> = sqlx::query_as("SELECT finished_at FROM offsite_runs ORDER BY finished_at DESC LIMIT 1").fetch_optional(&mut *tx).await?;
    if let Some(last) = last.and_then(|(t,)| DateTime::parse_from_rfc3339(&t).ok()) {
        if now - last.with_timezone(&Utc) > overdue_after {
            let open: Option<(i64,)> =
                sqlx::query_as("SELECT id FROM offsite_items WHERE kind = 'overdue' AND closed_at IS NULL").fetch_optional(&mut *tx).await?;
            if open.is_none() {
                sqlx::query("INSERT INTO offsite_items (kind, opened_at, alert_text) VALUES ('overdue', ?1, ?2)")
                    .bind(&now_s)
                    .bind(overdue_alert(overdue_after.num_hours()))
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    tx.commit().await?;
    // One alert per failed run (the run count is part of the key), one per
    // warning or overdue period. The text is the one stored when the item
    // was opened or last updated; recomputing the list each time makes a
    // queue that was not reachable last time catch up.
    let open: Vec<(i64, String, i64, Option<String>)> =
        sqlx::query_as("SELECT id, kind, runs, alert_text FROM offsite_items WHERE closed_at IS NULL ORDER BY id").fetch_all(pool).await?;
    for (id, kind, runs, text) in open {
        let Some(text) = text else { continue };
        let source = match kind.as_str() {
            "failed" => format!("backup-offsite:failed:{id}:{runs}"),
            other => format!("backup-offsite:{other}:{id}"),
        };
        alerts.push(Alert { source, text });
    }
    Ok(alerts)
}

/// Every open item, oldest first. A store that does not exist yet is an
/// empty list; the reader never creates it.
pub async fn open_items(workspace_root: &Path) -> Result<Vec<OpenItem>> {
    let path = workspace_root.join(DB_PATH);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let pool = crate::db::open_read_only(&path).await?;
    let rows: Result<Vec<(i64, String, i64, i64, String)>, _> =
        sqlx::query_as("SELECT id, kind, runs, percent, opened_at FROM offsite_items WHERE closed_at IS NULL ORDER BY id").fetch_all(&pool).await;
    pool.close().await;
    Ok(rows?
        .into_iter()
        .filter_map(|(id, kind, runs, percent, since)| {
            let problem = match kind.as_str() {
                "failed" => Problem::Failed { runs },
                "size" => Problem::NearLimit { percent },
                "overdue" => Problem::Overdue,
                _ => return None,
            };
            Some(OpenItem { id, problem, since })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(run: &str, failures: Vec<Failure>, size: Option<SizeCheck>) -> Status {
        Status {
            version: STATUS_VERSION,
            run_id: run.into(),
            finished_at: run.into(),
            failures,
            size,
            repositories: 2,
            copied: 0,
        }
    }

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn day() -> Duration {
        Duration::hours(30)
    }

    #[tokio::test]
    async fn a_failed_run_opens_one_item_and_one_alert_per_run_then_recovers() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        let locked = vec![Failure::KeyUnavailable { reason: KeyRefusal::Missing }];
        let s1 = status("2026-11-11T03:30:00+00:00", locked.clone(), None);
        let a = observe(&pool, Some(&s1), t("2026-11-11T04:00:00Z"), day()).await.unwrap();
        assert_eq!(a.len(), 1);
        assert!(a[0].text.contains("no storage key: the storage key file is missing"), "{}", a[0].text);
        assert!(a[0].text.contains("Nothing was uploaded."));
        // The same status read again: the same key, so the queue sends it once.
        let again = observe(&pool, Some(&s1), t("2026-11-11T04:15:00Z"), day()).await.unwrap();
        assert_eq!(again, a);
        let items = open_items(tmp.path()).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].problem, Problem::Failed { runs: 1 });

        // The next night fails too: a new key (one alert per failed run).
        let s2 = status("2026-11-12T03:30:00+00:00", vec![Failure::Copy { count: 1 }], None);
        let b = observe(&pool, Some(&s2), t("2026-11-12T04:00:00Z"), day()).await.unwrap();
        assert_eq!(b.len(), 1);
        assert_ne!(b[0].source, a[0].source);
        assert!(b[0].text.contains("restic copy failed for 1 repository"));
        assert_eq!(open_items(tmp.path()).await.unwrap()[0].problem, Problem::Failed { runs: 2 });

        // A good run closes it and sends one recovery note.
        let ok = status("2026-11-13T03:30:00+00:00", vec![], Some(SizeCheck { stored_bytes: 1, upload_bytes: 0, total_bytes: 1, limit_bytes: 100, warn_bytes: 80 }));
        let c = observe(&pool, Some(&ok), t("2026-11-13T04:00:00Z"), day()).await.unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, RECOVERED_TEXT);
        assert!(open_items(tmp.path()).await.unwrap().is_empty());
        let d = observe(&pool, Some(&ok), t("2026-11-13T04:15:00Z"), day()).await.unwrap();
        assert!(d.is_empty());
    }

    #[tokio::test]
    async fn a_size_near_the_limit_warns_once_until_it_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        let warn = SizeCheck { stored_bytes: 7_000_000_000, upload_bytes: 1_000_000_000, total_bytes: 8_000_000_000, limit_bytes: 9_000_000_000, warn_bytes: 7_200_000_000 };
        let a = observe(&pool, Some(&status("2026-11-11T03:30:00+00:00", vec![], Some(warn))), t("2026-11-11T04:00:00Z"), day()).await.unwrap();
        assert_eq!(a.len(), 1);
        assert!(a[0].text.contains("88% of its size limit (8.0 GB of 9.0 GB: 7.0 GB stored, up to 1.0 GB to upload)"), "{}", a[0].text);
        let b = observe(&pool, Some(&status("2026-11-12T03:30:00+00:00", vec![], Some(warn))), t("2026-11-12T04:00:00Z"), day()).await.unwrap();
        assert_eq!(b, a, "one alert per warning period");
        assert_eq!(open_items(tmp.path()).await.unwrap()[0].problem, Problem::NearLimit { percent: 88 });
        let below = SizeCheck { total_bytes: 1_000, ..warn };
        observe(&pool, Some(&status("2026-11-13T03:30:00+00:00", vec![], Some(below))), t("2026-11-13T04:00:00Z"), day()).await.unwrap();
        assert!(open_items(tmp.path()).await.unwrap().is_empty());
        // Over the limit: the run failed (size limit) and the size item opens.
        let over = SizeCheck { total_bytes: 9_500_000_000, ..warn };
        let c = observe(&pool, Some(&status("2026-11-14T03:30:00+00:00", vec![Failure::SizeLimit], Some(over))), t("2026-11-14T04:00:00Z"), day())
            .await
            .unwrap();
        assert_eq!(c.len(), 2);
        let kinds: Vec<Problem> = open_items(tmp.path()).await.unwrap().into_iter().map(|i| i.problem).collect();
        assert_eq!(kinds, vec![Problem::Failed { runs: 1 }, Problem::NearLimit { percent: 105 }]);
    }

    #[tokio::test]
    async fn no_run_for_longer_than_the_window_is_overdue_until_a_run_arrives() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        // Nothing seen yet: nothing is late.
        assert!(observe(&pool, None, t("2026-11-11T04:00:00Z"), day()).await.unwrap().is_empty());
        let s = status("2026-11-11T03:30:00+00:00", vec![], None);
        observe(&pool, Some(&s), t("2026-11-11T04:00:00Z"), day()).await.unwrap();
        assert!(observe(&pool, Some(&s), t("2026-11-12T09:00:00Z"), day()).await.unwrap().is_empty());
        let a = observe(&pool, Some(&s), t("2026-11-12T10:00:00Z"), day()).await.unwrap();
        assert_eq!(a.len(), 1);
        assert!(a[0].text.contains("for over 30 hours"));
        // The status file unreadable: still overdue, same key.
        assert_eq!(observe(&pool, None, t("2026-11-12T11:00:00Z"), day()).await.unwrap(), a);
        assert_eq!(open_items(tmp.path()).await.unwrap()[0].problem, Problem::Overdue);
        let s2 = status("2026-11-12T12:00:00+00:00", vec![], None);
        assert!(observe(&pool, Some(&s2), t("2026-11-12T12:10:00Z"), day()).await.unwrap().is_empty());
        assert!(open_items(tmp.path()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_changed_source_or_an_unreachable_bucket_says_nothing_was_uploaded() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        let s = status("2026-11-11T03:30:00+00:00", vec![Failure::SourceChanged { count: 1 }], None);
        let a = observe(&pool, Some(&s), t("2026-11-11T04:00:00Z"), day()).await.unwrap();
        assert!(a[0].text.contains("1 source repository was replaced or emptied, or lost or damaged snapshots"), "{}", a[0].text);
        assert!(a[0].text.contains("nothing was uploaded or pruned") && a[0].text.contains("Nothing was uploaded."));
        assert!(Failure::Unreachable.blocks_upload() && Failure::SourceChanged { count: 2 }.blocks_upload());
        assert!(!Failure::Copy { count: 1 }.blocks_upload());
        assert_eq!(Failure::SourceChanged { count: 2 }.text().split(';').next().unwrap(), "2 source repositories were replaced or emptied, or lost or damaged snapshots");
        let text = serde_json::to_string(&status("2026-11-12T03:30:00+00:00", vec![Failure::Unreachable], None)).unwrap();
        assert!(text.contains(r#"{"kind":"unreachable"}"#), "{text}");
    }

    #[test]
    fn the_status_parser_refuses_unknown_fields_and_versions() {
        let s = status("2026-11-11T03:30:00+00:00", vec![Failure::Init { count: 2 }], None);
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(Status::parse(&text).unwrap(), s);
        assert!(Status::parse(&text.replace("\"version\":1", "\"version\":2")).is_err());
        assert!(Status::parse(&text.replace("\"copied\":0", "\"copied\":0,\"note\":\"x\"")).is_err());
        assert!(Status::parse(&text.replace("init", "something_else")).is_err());
        assert!(Status::parse(&text.replace("\"init\"", "\"busy\"")).is_err(), "the removed kind is refused");
        assert!(Status::parse(&text.replace("2026-11-11T03:30:00+00:00", "yesterday")).is_err());
    }

    /// A status file written while the key came from the logins broker
    /// still reads; its broker reason becomes `other`.
    #[test]
    fn a_status_with_a_broker_reason_reads_as_other() {
        let s = status("2026-11-11T03:30:00+00:00", vec![Failure::KeyUnavailable { reason: KeyRefusal::Missing }], None);
        let text = serde_json::to_string(&s).unwrap();
        assert!(text.contains(r#""reason":"missing""#), "{text}");
        for old in ["locked", "store_unreachable", "not_allowed", "broker_unreachable"] {
            let parsed = Status::parse(&text.replace(r#""reason":"missing""#, &format!(r#""reason":"{old}""#))).unwrap();
            assert_eq!(parsed.failures, vec![Failure::KeyUnavailable { reason: KeyRefusal::Other }], "{old}");
        }
    }
}
